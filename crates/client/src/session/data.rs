//! 数据面：接流、按流头匹配本地隧道并双向转发（TCP/UDP）。
//!
//! 目标健康不是「探测」出来的，而是**顺便**判定：每条真实 TCP 数据流在连目标那一步
//! 的成败就是最可靠的证据（见 `table.rs` 的 `note_connect_*`），结论随 `StatsSync`
//! 上报。服务端不再下发探测流，PROXY protocol 目标上也就不会再出现周期性的
//! 空连接噪音。

use super::*;

/// 数据面：接受服务端开的流，按流头找到目标并双向转发
pub(super) async fn data_plane(
    session: Arc<dyn frl_transport::Session>,
    table: TunnelTable,
    stop: CancellationToken,
) {
    loop {
        let accepted = tokio::select! {
            _ = stop.cancelled() => break,
            result = session.accept_stream() => result,
        };
        let stream = match accepted {
            Ok(stream) => stream,
            Err(err) => {
                tracing::debug!(error = %err, "会话已关闭，数据面退出");
                break;
            }
        };
        let table = table.clone();
        tokio::spawn(async move {
            if let Err(err) = handle_data_stream(stream, &table).await {
                // `{err:#}` 会把 anyhow 的上下文链一并打出来：只看最外层
                // 「连接目标 … 失败」会把「临时端口用尽」这类系统原因藏掉
                tracing::warn!(error = %format!("{err:#}"), "数据流结束");
            }
        });
    }
    tracing::debug!("数据面已停止");
}

/// 处理一条服务端开来的数据流
pub(super) async fn handle_data_stream(
    mut stream: frl_transport::BoxStream,
    table: &TunnelTable,
) -> Result<()> {
    let mut fixed = [0u8; STREAM_HEAD_LEN];
    timeout(HEAD_TIMEOUT, stream.read_exact(&mut fixed))
        .await
        .map_err(|_| anyhow!("读取流头超时"))?
        .context("读取流头失败")?;
    // 固定头里带 PROXY 模式与地址族标记，据此算出地址块长度再续读一次
    let extra = StreamHead::extra_len(&fixed);
    let mut buf = [0u8; STREAM_HEAD_LEN + STREAM_ADDR_MAX_LEN];
    buf[..STREAM_HEAD_LEN].copy_from_slice(&fixed);
    if extra > 0 {
        timeout(
            HEAD_TIMEOUT,
            stream.read_exact(&mut buf[STREAM_HEAD_LEN..STREAM_HEAD_LEN + extra]),
        )
        .await
        .map_err(|_| anyhow!("读取流头地址块超时"))?
        .context("读取流头地址块失败")?;
    }
    let head = StreamHead::decode(&buf[..STREAM_HEAD_LEN + extra])?;

    let Some(entry) = table.get(head.tunnel_id).await else {
        bail!("未知隧道 {}（配置可能尚未同步）", head.tunnel_id);
    };
    // 服务端下发的类型白名单：tcp/udp 之外或未允许的类型直接拒绝
    let kind = match head.kind {
        StreamKind::Tcp => "tcp",
        StreamKind::Udp => "udp",
    };
    if !table.kind_allowed(kind).await {
        bail!("隧道 {} 的类型 {kind} 未被策略允许", head.tunnel_id);
    }
    // 目标白名单：客户端侧是最后一道闸门（服务端被改坏也越不过）
    if !table
        .target_allowed(&entry.def.target_host, entry.def.target_port)
        .await
    {
        bail!(
            "目标 {}:{} 不在 target_allowlist 内，已拒绝",
            entry.def.target_host,
            entry.def.target_port
        );
    }
    let _stream_slot = StreamGuard::new(Arc::clone(&entry.counters));

    match head.kind {
        StreamKind::Tcp => handle_tcp_stream(stream, &entry, &head, table).await,
        StreamKind::Udp => {
            // PROXY protocol 只对连接式协议成立：UDP 流带头会让目标把脏字节当载荷
            if head.proxy != ProxyMode::None {
                bail!("隧道 {} 的 UDP 流不允许携带 PROXY 地址", head.tunnel_id);
            }
            handle_udp_stream(stream, &entry).await
        }
    }
}

/// 连接失败是否算「目标不可达」的证据
///
/// 判定口径在协议层（`frl_proto::target`）：服务端本机转发用的是同一份规则，
/// 两种部署形态的健康结论必须一致。
fn counts_as_target_down(err: &std::io::Error) -> bool {
    frl_proto::target::counts_as_unreachable(err)
}

/// TCP 数据流：按流头写入 PROXY 前缀后，连目标双向透传
pub(super) async fn handle_tcp_stream(
    stream: frl_transport::BoxStream,
    entry: &TunnelEntry,
    head: &StreamHead,
    table: &TunnelTable,
) -> Result<()> {
    let target = format!("{}:{}", entry.def.target_host, entry.def.target_port);
    // 先核对再拨号：模式不一致时不该在内网留下一次「什么都没写就断」的空连接
    let configured = ProxyMode::parse(&entry.def.proxy_proto).unwrap_or_default();
    if configured != head.proxy {
        // 客户端是最后一道闸：本机配置必须与流头声明一致，否则服务端被改坏就能
        // 向任意内网目标写入伪造来源地址（与 target_allowlist 同一思路）
        bail!(
            "隧道 {} 的 PROXY 模式不一致（服务端 {} / 本地配置 {}）",
            entry.def.id,
            head.proxy.as_str(),
            configured.as_str()
        );
    }
    // 连目标的成败就是健康证据：成功一次即 up，连续失败即 down（只认网络层原因）
    let mut upstream = match timeout(CONNECT_TIMEOUT, TcpStream::connect(&target)).await {
        Ok(Ok(upstream)) => {
            note_connect_ok(entry, table);
            upstream
        }
        Ok(Err(err)) => {
            if counts_as_target_down(&err) {
                note_connect_fail(entry, table);
            }
            return Err(err).with_context(|| format!("连接目标 {target} 失败"));
        }
        Err(_) => {
            // 超时没有 io::Error，直接算证据：CONNECT_TIMEOUT 是明确的网络层判据
            note_connect_fail(entry, table);
            return Err(anyhow!("连接目标 {target} 超时"));
        }
    };
    upstream.set_nodelay(true).ok();

    if let Some(prefix) = head.proxy_prefix() {
        upstream
            .write_all(&prefix)
            .await
            .context("写入 PROXY 协议头失败")?;
    }

    // `relay(a, b)` 返回 a→b / b→a：a=会话流、b=内网目标。
    // `a_to_b` 是「服务端 → 目标」（用户上传），与字节方向口径保持一致。
    // 它比 `copy_bidirectional` 多一层兜底：一侧半关闭后另一侧静默超时，
    // 由我们主动收尾，不让连接永久挂住。
    let copied = frl_transport::relay(stream, upstream, frl_transport::HALF_CLOSE_IDLE).await;
    let (from_server, to_server) = match &copied {
        Ok(report) => (report.a_to_b, report.b_to_a),
        // 出错也要结算已传字节：RST / 会话中断前搬运的数据真实发生过，
        // 记 0 会让客户端视角的流量统计系统性偏低
        Err(failure) => (failure.report.a_to_b, failure.report.b_to_a),
    };
    entry
        .counters
        .bytes_in
        .fetch_add(from_server, Ordering::Relaxed);
    entry
        .counters
        .bytes_out
        .fetch_add(to_server, Ordering::Relaxed);
    if matches!(&copied, Ok(report) if report.stalled) {
        tracing::warn!(
            tunnel_id = entry.def.id,
            target = %target,
            from_server,
            to_server,
            idle_secs = frl_transport::HALF_CLOSE_IDLE.as_secs(),
            "半关闭后对端静默超时，数据流已强制收尾"
        );
    }
    // `relay` 已在两个方向结束时各自半关闭过两侧，这里不再重复调用：
    // 直接 drop 未关闭的流会被 yamux 以 RST 收掉（`on_drop_stream` 的
    // `State::Open` 分支），服务端可能因此拿不到干净 EOF。
    copied.context("双向转发失败")?;
    // 每条流一行，量大时开 debug 才可见
    tracing::debug!(
        tunnel_id = entry.def.id,
        target = %target,
        from_server,
        to_server,
        "数据流结束"
    );
    Ok(())
}

/// UDP 数据流：`[u16 len][payload]` 分帧，目标是 connected socket（地址固定，不做放大器）
pub(super) async fn handle_udp_stream(
    stream: frl_transport::BoxStream,
    entry: &TunnelEntry,
) -> Result<()> {
    let target = format!("{}:{}", entry.def.target_host, entry.def.target_port);
    let socket = tokio::net::UdpSocket::bind("0.0.0.0:0")
        .await
        .context("绑定本地 UDP 端口失败")?;
    socket
        .connect(&target)
        .await
        .with_context(|| format!("连接目标 {target} 失败"))?;
    let socket = Arc::new(socket);

    let (mut reader, mut writer) = tokio::io::split(stream);
    let (tunnel_id, counters) = (entry.def.id, Arc::clone(&entry.counters));

    // 上行：会话流 → 目标
    let up = {
        let socket = Arc::clone(&socket);
        let counters = Arc::clone(&counters);
        async move {
            // 按需增长一次后整条会话复用；逐包 `vec![0u8; len]` 在高 pps 下是纯浪费
            let mut payload = Vec::new();
            loop {
                let mut len_buf = [0u8; UDP_FRAME_LEN];
                if reader.read_exact(&mut len_buf).await.is_err() {
                    return;
                }
                let Ok(len) = decode_udp_len(len_buf) else {
                    tracing::warn!(tunnel_id, "UDP 分帧长度非法，关闭流");
                    return;
                };
                if payload.len() < len {
                    payload.resize(len, 0);
                }
                if reader.read_exact(&mut payload[..len]).await.is_err() {
                    return;
                }
                counters.bytes_in.fetch_add(len as u64, Ordering::Relaxed);
                if socket.send(&payload[..len]).await.is_err() {
                    return;
                }
            }
        }
    };

    // 下行：目标 → 会话流
    let down = {
        let counters = Arc::clone(&counters);
        async move {
            // 回包缓冲按 UDP 单包上限预置（`recv` 截断是静默的，不能靠按需增长发现超长包），
            // 但成帧缓冲复用一块，避免每个包一次分配 + 一次拷贝
            let mut reply = vec![0u8; UDP_MAX_PAYLOAD + 1];
            let mut frame = Vec::new();
            loop {
                let len = match socket.recv(&mut reply).await {
                    Ok(len) => len,
                    Err(_) => return,
                };
                let Ok(()) = encode_udp_frame_into(&mut frame, &reply[..len]) else {
                    continue;
                };
                counters.bytes_out.fetch_add(len as u64, Ordering::Relaxed);
                if writer.write_all(&frame).await.is_err() {
                    return;
                }
            }
        }
    };

    // 任一方向结束就收尾（UDP 没有半关闭语义）
    tokio::select! {
        _ = up => {}
        _ = down => {}
    }
    tracing::debug!(tunnel_id, target = %target, "UDP 数据流结束");
    Ok(())
}

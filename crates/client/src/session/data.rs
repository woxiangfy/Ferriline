//! 数据面：接流、按流头匹配本地隧道并双向转发（TCP/UDP）。
//!
//! 目标健康不是「探测」出来的，而是**顺便**判定：每条真实 TCP 数据流在连目标那一步
//! 的成败就是最可靠的证据（见 `table.rs` 的 `note_connect_*`），结论随 `StatsSync`
//! 上报。服务端不再下发探测流，PROXY protocol 目标上也就不会再出现周期性的
//! 空连接噪音。

use super::*;

/// 数据流失败日志的汇总窗口（60s）
const STREAM_FAIL_LOG_WINDOW_MS: i64 = 60_000;
/// 窗口内累计的数据流失败条数（被合并的条数）
static STREAM_FAIL_COUNT: AtomicU64 = AtomicU64::new(0);
/// 上次输出失败 warn 的墙上时间（ms）；0 = 尚未输出
static LAST_STREAM_FAIL_WARN_MS: AtomicI64 = AtomicI64::new(0);

/// UDP 写合并阈值：一次 `write_all` 最多攒这么多成帧字节
///
/// 达到阈值后先写出，再继续下一批；单批超过阈值的最后一个包照常并入（不拆包）。
const UDP_WRITE_BATCH: usize = 64 * 1024;

/// 记录一条数据流失败：同窗口只打首条 warn（带累计条数），其余降为 debug
///
/// 早先每条失败流都 `warn!`（目标不可达 / 白名单拒绝 / PROXY 模式不符都会走到），
/// 坏目标或扫描时客户端日志会被逐条刷爆、把有效记录冲掉。改为按窗口汇总：首条
/// 立刻可见，窗口内其余只累计，下一窗口首条带出上一窗口被合并的条数。
fn warn_stream_failure(err: &anyhow::Error) {
    let now = now_ms();
    STREAM_FAIL_COUNT.fetch_add(1, Ordering::Relaxed);
    let last = LAST_STREAM_FAIL_WARN_MS.load(Ordering::Relaxed);
    if now.saturating_sub(last) >= STREAM_FAIL_LOG_WINDOW_MS
        && LAST_STREAM_FAIL_WARN_MS
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        let suppressed = STREAM_FAIL_COUNT
            .swap(0, Ordering::Relaxed)
            .saturating_sub(1);
        tracing::warn!(
            error = %format!("{err:#}"),
            suppressed,
            interval_secs = STREAM_FAIL_LOG_WINDOW_MS / 1000,
            "数据流失败（同一窗口后续只累计）"
        );
        return;
    }
    if tracing::enabled!(tracing::Level::DEBUG) {
        tracing::debug!(error = %format!("{err:#}"), "数据流失败");
    }
}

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
                warn_stream_failure(&err);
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
    // 类型白名单与目标白名单在同一份策略快照上核对（一次读锁 + 指针克隆，
    // 不再逐流解析规则、也不再取两次锁）
    let policy = table.policy_snapshot();
    if !policy.kind_allowed(kind) {
        bail!("隧道 {} 的类型 {kind} 未被策略允许", head.tunnel_id);
    }
    // 目标白名单：客户端侧是最后一道闸门（服务端被改坏也越不过）
    if !policy.target_allowed(&entry.def.target_host, entry.def.target_port) {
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
            handle_udp_stream(stream, &entry, table).await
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
    // 目标地址解析结果带 TTL 缓存：同目标的后续连接不再逐次查 DNS。
    // 解析与拨号共用同一份 `CONNECT_TIMEOUT` 预算（单一 deadline），
    // 最坏首连耗时仍是一次超时，不会叠加成 2×。
    let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
    let addrs = match timeout_at(
        deadline,
        table.resolve_target(&entry.def.target_host, entry.def.target_port),
    )
    .await
    {
        Ok(Ok(addrs)) => addrs,
        Ok(Err(err)) => return Err(err).with_context(|| format!("解析目标 {target} 失败")),
        Err(_) => {
            // 解析超时同样算网络层不可达证据
            note_connect_fail(entry, table);
            return Err(anyhow!("解析目标 {target} 超时"));
        }
    };
    // 连目标的成败就是健康证据：成功一次即 up，连续失败即 down（只认网络层原因）。
    // 解析出多个地址时按序尝试，任一个成功即连上；整体受同一个 deadline 约束。
    let connected = timeout_at(deadline, async {
        let mut last_err = None;
        for addr in addrs.iter() {
            match TcpStream::connect(*addr).await {
                Ok(upstream) => return Ok(upstream),
                Err(err) => last_err = Some(err),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "目标没有可用地址")
        }))
    })
    .await;
    let mut upstream = match connected {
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

    // `relay_halves` 返回 a→b / b→a：a=会话流、b=内网目标。
    // `a_to_b` 是「服务端 → 目标」（用户上传），与字节方向口径保持一致。
    // 它比 `copy_bidirectional` 多一层兜底：一侧半关闭后另一侧静默超时，
    // 由我们主动收尾，不让连接永久挂住。
    // 目标侧是 TcpStream，用 into_split()（无每块读写互斥锁）；会话流仍走 tokio::io::split
    let (stream_r, stream_w) = tokio::io::split(stream);
    let (upstream_r, upstream_w) = upstream.into_split();
    let copied = frl_transport::relay_halves(
        stream_r,
        stream_w,
        upstream_r,
        upstream_w,
        frl_transport::HALF_CLOSE_IDLE,
    )
    .await;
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
    // `relay_halves` 已在两个方向结束时各自半关闭过两侧，这里不再重复调用：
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
    table: &TunnelTable,
) -> Result<()> {
    let target = format!("{}:{}", entry.def.target_host, entry.def.target_port);
    // 先解析目标（复用 DNS 缓存）再按地址族绑本地 UDP socket：写死 `0.0.0.0:0` 时连不上 IPv6 目标
    let addrs = table
        .resolve_target(&entry.def.target_host, entry.def.target_port)
        .await
        .with_context(|| format!("解析目标 {target} 失败"))?;
    let addr = *addrs
        .first()
        .ok_or_else(|| anyhow!("目标 {target} 没有可用地址"))?;
    let bind = if addr.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let socket = tokio::net::UdpSocket::bind(bind)
        .await
        .context("绑定本地 UDP 端口失败")?;
    socket
        .connect(addr)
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
            // 回包接收缓冲按需增长（初始 2 KiB，遇到更大数据报时丢弃该包并扩容，
            // 见 `udp_buf` 说明）：空闲会话不再各占 65 KiB，`recv` 截断也不会被静默放行。
            let mut reply = frl_transport::udp_buf::DatagramRecvBuf::new();
            // 成帧缓冲按实际攒到的数据增长，不再每个 UDP 流先预置 64 KiB
            let mut frame = Vec::new();
            loop {
                let len = match socket.recv(reply.buffer_mut()).await {
                    Ok(len) => len,
                    Err(_) => return,
                };
                frame.clear();
                if let Some(payload) = reply.accept(len) {
                    if append_udp_frame(&mut frame, payload).is_ok() {
                        counters.bytes_out.fetch_add(len as u64, Ordering::Relaxed);
                    }
                } else {
                    tracing::debug!(tunnel_id, len, "UDP 回包超出当前接收缓冲，已丢弃并扩容");
                }
                // 写合并：把 socket 接收缓冲里已经就绪的回包并进同一段连续帧再写一次，
                // 流上格式仍是 `[len][payload]` 连续排列，减少帧/TLS 记录/系统调用次数。
                // `try_recv` 只排空已就绪数据，不额外等待，不增加延迟。
                let mut failed = false;
                while frame.len() < UDP_WRITE_BATCH {
                    match socket.try_recv(reply.buffer_mut()) {
                        Ok(len) => {
                            if let Some(payload) = reply.accept(len) {
                                if append_udp_frame(&mut frame, payload).is_ok() {
                                    counters.bytes_out.fetch_add(len as u64, Ordering::Relaxed);
                                }
                            } else {
                                tracing::debug!(
                                    tunnel_id,
                                    len,
                                    "UDP 回包超出当前接收缓冲，已丢弃并扩容"
                                );
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => {
                            failed = true;
                            break;
                        }
                    }
                }
                if !frame.is_empty() && writer.write_all(&frame).await.is_err() {
                    return;
                }
                if failed {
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

//! 隧道公网监听：绑定、accept 限速与单连接转发。

use super::*;

/// 一条隧道监听的上下文
pub(super) struct TunnelCtx {
    pub(super) tunnel_id: i64,
    pub(super) client_id: i64,
    pub(super) client_name: String,
    pub(super) public_port: u16,
    pub(super) registry: Registry,
    pub(super) connlog: ConnLogger,
    pub(super) counters: Arc<TunnelCounters>,
    pub(super) security: Arc<Security>,
    pub(super) rate: Arc<AcceptRate>,
    pub(super) policy: Arc<TunnelPolicy>,
    pub(super) health: Arc<std::sync::atomic::AtomicU8>,
    pub(super) kind: String,
}

/// 在途连接计数：随转发任务结束自动减一
pub(crate) struct ActiveGuard(Arc<TunnelCounters>);

impl ActiveGuard {
    pub(crate) fn new(counters: Arc<TunnelCounters>) -> Self {
        counters.active.fetch_add(1, Ordering::Relaxed);
        counters.total.fetch_add(1, Ordering::Relaxed);
        Self(counters)
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}

/// 公网监听的 accept 队列长度
///
/// `TcpListener::bind` 固定用 1024 的 backlog：突发上万条连接时，超出部分会被对端
/// 直接 reset（Windows 尤其明显）。设计目标是单机万级并发，因此取值要 ≥ 1 万。
pub(super) const TUNNEL_BACKLOG: u32 = 16_384;

/// 按指定 backlog 绑定 TCP 监听
pub(super) fn bind_listener(bind: &str) -> std::io::Result<TcpListener> {
    let addr: SocketAddr = bind.parse().map_err(|err| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("{bind}: {err}"))
    })?;
    let socket = match addr {
        SocketAddr::V4(_) => tokio::net::TcpSocket::new_v4()?,
        SocketAddr::V6(_) => tokio::net::TcpSocket::new_v6()?,
    };
    socket.bind(addr)?;
    socket.listen(TUNNEL_BACKLOG)
}

pub(super) async fn accept_loop(
    ctx: Arc<TunnelCtx>,
    listener: TcpListener,
    cancel: CancellationToken,
) {
    tracing::info!(
        tunnel_id = ctx.tunnel_id,
        client = %ctx.client_name,
        port = ctx.public_port,
        "隧道已监听公网端口"
    );
    loop {
        let accepted = tokio::select! {
            _ = cancel.cancelled() => break,
            result = listener.accept() => result,
        };
        match accepted {
            Ok((socket, peer)) => {
                // 三条接入闸门（限速 / 来源 / 健康）在 admit 里，分流路径也必须过它
                if !admit(&ctx, peer) {
                    continue;
                }
                if let Err(err) = socket.set_nodelay(true) {
                    tracing::debug!(error = %err, "设置 TCP_NODELAY 失败");
                }
                let ctx = Arc::clone(&ctx);
                tokio::spawn(async move {
                    if let Err(err) = forward(&ctx, socket, peer).await {
                        tracing::debug!(
                            tunnel_id = ctx.tunnel_id,
                            %peer,
                            error = %err,
                            "公网连接结束"
                        );
                    }
                });
            }
            Err(err) => {
                tracing::warn!(tunnel_id = ctx.tunnel_id, error = %err, "公网端口 accept 失败");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
    tracing::info!(tunnel_id = ctx.tunnel_id, "隧道监听已停止");
}

/// 接入决策：accept 限速 → 来源 ACL → 目标健康
///
/// 三条必须放在同一个函数里，因为**监听不一定归单条隧道所有**：SNI 分流端口由路由表
/// 共享，连接在 `sni::handle` 里直接进入 `forward`，根本走不到 per-tunnel 的 accept
/// 循环。初版把三道闸门写在 accept 循环里，结果 SNI 隧道的 ACL、accept 限速与
/// 健康摘除全部静默失效（复审 R1）——配置看着生效，实际谁都能连。
pub(super) fn admit(ctx: &TunnelCtx, peer: SocketAddr) -> bool {
    // 每隧道 accept 限速：超限直接断开并计数（挡扫描与放大）
    let per_sec = ctx.security.current().settings.accept_rate_per_tunnel;
    if !ctx.rate.allow(per_sec) {
        ctx.counters.drop_inc(DropReason::RateLimit);
        tracing::warn!(
            tunnel_id = ctx.tunnel_id,
            %peer,
            per_sec,
            "公网 accept 速率超限，已丢弃连接"
        );
        return false;
    }
    // 来源白/黑名单：不匹配就直接断开。放在 accept 限速之后，是因为
    // 限速挡的是「量」，这里挡的是「谁」，两者的计数都进 dropped。
    if !ctx.policy.permits(peer.ip()) {
        ctx.counters.drop_inc(DropReason::Acl);
        tracing::debug!(
            tunnel_id = ctx.tunnel_id,
            %peer,
            "来源地址不在隧道允许范围，已拒绝"
        );
        // 直接丢弃即可：不写流头，客户端侧不会为此建流
        return false;
    }
    // 目标已被判死：握手照收再立刻断开，用户侧表现为「秒失败」而不是等到超时
    if ctx.health.load(Ordering::Relaxed) == super::health::HEALTH_DOWN {
        ctx.counters.drop_inc(DropReason::TargetDown);
        tracing::debug!(
            tunnel_id = ctx.tunnel_id,
            %peer,
            "目标不可用，已快速拒绝连接"
        );
        return false;
    }
    true
}

/// 一条公网连接：开流 → 写流头 → 双向转发 → 结算统计与连接日志
pub(super) async fn forward(ctx: &TunnelCtx, public: TcpStream, peer: SocketAddr) -> Result<()> {
    let started = Instant::now();
    let started_at = now_ms();
    let mut bytes_in = 0u64;
    let mut bytes_out = 0u64;

    let result = async {
        // 并发流配额：超出单客户端上限时拒绝，不占用会话资源
        let global_max = ctx.security.current().settings.max_streams_per_client;
        let Some(_slot) = ctx
            .registry
            .try_acquire_stream(ctx.client_id, global_max)
            .await
        else {
            bail!("客户端 {} 并发流已达上限", ctx.client_name);
        };
        let Some(session) = ctx.registry.session_of(ctx.client_id).await else {
            bail!("客户端 {} 不在线", ctx.client_name);
        };
        let mut tunnel = session.open_stream().await.context("会话上开流失败")?;

        let tunnel_id = u32::try_from(ctx.tunnel_id).context("隧道 id 超出 u32 范围")?;
        // 必须在写流头这一步就把首帧发出去：yamux 惰性建流，不写对端永远 accept 不到
        tunnel
            .write_all(&StreamHead::new(tunnel_id, StreamKind::Tcp).encode())
            .await
            .context("写流头失败")?;
        tunnel.flush().await.context("刷新流头失败")?;

        // 到这里才算「真的开了一条流」：`active`/`total` 从这一刻开始计。
        // 放在函数开头会把「客户端离线、配额用尽、开流失败」也当成连接，
        // 让「累计连接数」变成「尝试数」。
        let _active = ActiveGuard::new(Arc::clone(&ctx.counters));

        // 双向转发交给 `relay`：语义与 `copy_bidirectional` 一致，另加「一侧
        // 半关闭后另一侧静默超时」的兜底。对端迟迟不回 FIN 时由我们主动收尾，
        // 否则连接会永久占着 active_streams（F6 现场）。
        // 限速在 relay 内部按方向生效：把「读到的」和「写出去的」各限一次会让
        // 实际吞吐只剩一半，所以只作用于搬运字节的那一侧。
        let copied = frl_transport::relay_limited(
            tunnel,
            public,
            frl_transport::HALF_CLOSE_IDLE,
            ctx.policy.rate_bps(),
        )
        .await;
        // 失败也要结算：`RelayError` 里带着出错前已搬运的字节。RST / 会话中断
        // 打断的长连接往往已经传了几百 MB，按 0 记账等于让这部分流量凭空消失。
        match &copied {
            Ok(report) => {
                bytes_in = report.b_to_a;
                bytes_out = report.a_to_b;
                if report.stalled {
                    tracing::warn!(
                        tunnel_id = ctx.tunnel_id,
                        %peer,
                        bytes_in,
                        bytes_out,
                        idle_secs = frl_transport::HALF_CLOSE_IDLE.as_secs(),
                        "半关闭后对端静默超时，连接已强制收尾"
                    );
                }
            }
            Err(failure) => {
                bytes_in = failure.report.b_to_a;
                bytes_out = failure.report.a_to_b;
            }
        }
        copied.context("双向转发失败")?;
        Ok(())
    }
    .await;

    ctx.counters.add_in(bytes_in);
    ctx.counters.add_out(bytes_out);
    if result.is_err() {
        // 失败连接不抬高 total，但要单独计数：流量聚合的成功率曲线靠它
        ctx.counters.fail_inc();
    }
    ctx.connlog.record(ConnLogEntry {
        tunnel_id: ctx.tunnel_id,
        client_id: ctx.client_id,
        remote: peer.to_string(),
        started_at,
        ended_at: now_ms(),
        bytes_in: bytes_in as i64,
        bytes_out: bytes_out as i64,
        error: result.as_ref().err().map(|err| err.to_string()),
    });
    // 每条连接一行，量大时开 debug 才可见
    tracing::debug!(
        tunnel_id = ctx.tunnel_id,
        %peer,
        secs = started.elapsed().as_secs(),
        bytes_in,
        bytes_out,
        "公网连接结束"
    );
    result
}

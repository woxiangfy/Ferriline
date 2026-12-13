//! 隧道公网监听：绑定、accept 限速与单连接转发。

use super::*;

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use frl_proto::stream::StreamHead;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};

use crate::store::{ConnLogEntry, now_ms};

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
    pub(super) policy: Arc<SourcePolicy>,
    pub(super) health: Arc<super::health::HealthCell>,
    pub(super) geo: Arc<crate::geo::GeoStore>,
    pub(super) kind: String,
    /// 归属是「服务端自身」：不找客户端会话，直接连 `target`（见 `tunnel/local.rs`）
    pub(super) local: bool,
    /// 当前目标（本地隧道每次连接都读它，改目标无需重建监听）
    pub(super) target: Arc<StdRwLock<(String, u16)>>,
    /// 本机归属的在途连接计数：远端按客户端会话结算配额，本机没有会话，
    /// 只能按隧道计（见 `tunnel/local.rs` 的 `Inflight`）。远端隧道恒为 0。
    pub(super) local_inflight: Arc<std::sync::atomic::AtomicU64>,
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

/// 一道闸门的结论
///
/// 国家拒绝要带出「全局还是隧道拦的、来源属于哪个国家/地区」，所以不能只返回
/// [`DropReason`]——那会把归因与日志需要的两个事实一起丢掉，拒绝路径再想拿回来
/// 就得重算一遍规则。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Gate {
    Acl,
    Geo(super::policy::CountryGate),
    TargetDown,
    RateLimit,
}

impl Gate {
    pub(super) fn reason(self) -> DropReason {
        match self {
            Self::Acl => DropReason::Acl,
            Self::Geo(_) => DropReason::Geo,
            Self::TargetDown => DropReason::TargetDown,
            Self::RateLimit => DropReason::RateLimit,
        }
    }
}

/// 接入决策：来源 ACL → 国家名单 → 目标健康 → accept 限速
///
/// 四道必须放在同一个函数里，因为**监听不一定归单条隧道所有**：SNI 分流端口由路由表
/// 共享，连接在 `sni::handle` 里直接进入 `forward`，根本走不到 per-tunnel 的 accept
/// 循环。初版把三道闸门写在 accept 循环里，结果 SNI 隧道的 ACL、accept 限速与
/// 健康摘除全部静默失效（复审 R1）——配置看着生效，实际谁都能连。
///
/// 顺序理由：被来源规则拒绝的连接不能消耗 accept 配额，否则持续扫描可以把合法访客
/// 挡在限速之外；目标已判死时同样不消耗配额。限速只统计真正会进入转发的连接。
pub(super) fn admit(ctx: &TunnelCtx, peer: SocketAddr) -> bool {
    let per_sec = ctx.security.current().settings.accept_rate_per_tunnel;
    let Some(gate) = gate(
        per_sec,
        &ctx.rate,
        &ctx.policy,
        &ctx.health,
        &ctx.geo,
        &ctx.security,
        peer,
    ) else {
        return true;
    };
    ctx.counters.drop_inc(gate.reason());
    match gate {
        Gate::Acl => tracing::debug!(
            tunnel_id = ctx.tunnel_id,
            %peer,
            "来源地址不在隧道允许范围，已拒绝"
        ),
        // 国家拒绝的日志在 `note_country_denied` 里按 60s 窗口节流（含全局/隧道归属），
        // 这里不再逐连接打一行：扫描流量下那就是个日志放大器
        Gate::Geo(verdict) => ctx
            .policy
            .note_country_denied(ctx.tunnel_id, peer, &verdict),
        Gate::TargetDown => tracing::debug!(
            tunnel_id = ctx.tunnel_id,
            %peer,
            "目标不可用，已快速拒绝连接"
        ),
        Gate::RateLimit => tracing::warn!(
            tunnel_id = ctx.tunnel_id,
            %peer,
            per_sec,
            "公网 accept 速率超限，已丢弃连接"
        ),
    }
    false
}

/// 四道闸门的纯判定；`None` 表示放行
///
/// 抽出来是为了让单测能钉住顺序：ACL/Geo/健康拒绝后，accept 限速的令牌必须原样保留。
fn gate(
    per_sec: u32,
    rate: &AcceptRate,
    policy: &SourcePolicy,
    health: &super::health::HealthCell,
    geo: &crate::geo::GeoStore,
    security: &Security,
    peer: SocketAddr,
) -> Option<Gate> {
    // 来源白/黑名单：不匹配就直接断开。放在限速之前，被拒来源不消耗配额。
    if !policy.permits(peer.ip()) {
        // 直接丢弃即可：不写流头，客户端侧不会为此建流
        return Some(Gate::Acl);
    }
    // 国家名单（全局 ∧ 隧道）：两级都空时两次原子读就返回，不查库
    let verdict = policy.country_gate(peer.ip(), geo, security.global_geo());
    if verdict != super::policy::CountryGate::Allow {
        return Some(Gate::Geo(verdict));
    }
    // 目标已被客户端判定不可达：握手照收再立刻断开，用户侧表现为「秒失败」
    // 而不是等到超时。这里读的是最近一次上报的聚合值，过期会自动回到 unknown。
    if health.is_down() {
        return Some(Gate::TargetDown);
    }
    // 每隧道 accept 限速：只统计通过来源与健康检查的连接（挡扫描与放大）
    if !rate.allow(per_sec) {
        return Some(Gate::RateLimit);
    }
    None
}

/// 一条公网连接：开流 → 写流头 → 双向转发 → 结算统计与连接日志
pub(super) async fn forward(ctx: &TunnelCtx, public: TcpStream, peer: SocketAddr) -> Result<()> {
    let started = Instant::now();
    let started_at = now_ms();
    let mut bytes_in = 0u64;
    let mut bytes_out = 0u64;

    let result = async {
        // 本机归属：没有客户端会话可开，服务端自己连目标（`tunnel/local.rs`）
        if ctx.local {
            let (copied_in, copied_out, outcome) = super::local::forward(ctx, public, peer).await;
            bytes_in = copied_in;
            bytes_out = copied_out;
            return outcome;
        }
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
        // 真实来源地址随流头下发：客户端据此在连上内网目标后写一段 PROXY 前缀。
        // `local_addr` 是访客实际连到的地址（NAT 后也准确），失败时退回监听端口。
        let local = public
            .local_addr()
            .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], ctx.public_port)));
        let head = StreamHead::tcp(tunnel_id, ctx.policy.proxy_mode(), peer, local);
        // 必须在写流头这一步就把首帧发出去：yamux 惰性建流，不写对端永远 accept 不到
        tunnel
            .write_all(&head.encode())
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    use crate::geo::GeoStore;
    use crate::security::{Patch, Preset, Security};
    use crate::tunnel::health::{HEALTH_DOWN, HEALTH_UP, HealthCell};
    use crate::tunnel::{AcceptRate, SourcePolicy};

    fn peer(ip: &str) -> SocketAddr {
        format!("{ip}:1234").parse().expect("测试地址")
    }

    fn healthy() -> HealthCell {
        let cell = HealthCell::default();
        cell.apply(HEALTH_UP);
        cell
    }

    /// 默认安全策略（全局国家名单为空，等价未启用）
    fn security() -> Security {
        security_with("", "")
    }

    /// 带全局国家名单的安全策略
    fn security_with(allow: &str, deny: &str) -> Security {
        let settings = crate::security::Settings {
            allow_countries: allow.to_string(),
            deny_countries: deny.to_string(),
            ..Preset::Balanced.baseline()
        };
        Security::new(Preset::Balanced, settings, Patch::default(), false, false)
    }

    fn empty_geo() -> GeoStore {
        GeoStore::new(
            std::env::temp_dir().join(format!("frl-geo-tcp-empty-{}", std::process::id())),
        )
    }

    /// 回归：被 ACL 拒绝的来源不能消耗 accept 配额，否则扫描可以把合法访客挡在限速外
    #[test]
    fn acl_denial_does_not_consume_accept_rate() {
        let rate = AcceptRate::new();
        let global = crate::security::GlobalGeo::open();
        let policy = SourcePolicy::new(&global, "10.0.0.0/8", "", "", "", 0, "none");
        let health = healthy();
        let geo = empty_geo();

        assert_eq!(
            gate(
                1,
                &rate,
                &policy,
                &health,
                &geo,
                &security(),
                peer("203.0.113.9")
            )
            .map(Gate::reason),
            Some(DropReason::Acl)
        );
        // 唯一的一个令牌仍在：允许的来源第一次通过
        assert_eq!(
            gate(
                1,
                &rate,
                &policy,
                &health,
                &geo,
                &security(),
                peer("10.1.2.3")
            ),
            None
        );
        // 第二次才被限速
        assert_eq!(
            gate(
                1,
                &rate,
                &policy,
                &health,
                &geo,
                &security(),
                peer("10.1.2.3")
            )
            .map(Gate::reason),
            Some(DropReason::RateLimit)
        );
    }

    /// 目标已判死时也不应消耗 accept 配额
    #[test]
    fn target_down_does_not_consume_accept_rate() {
        let rate = AcceptRate::new();
        let global = crate::security::GlobalGeo::open();
        let policy = SourcePolicy::new(&global, "", "", "", "", 0, "none");
        let health = HealthCell::default();
        health.apply(HEALTH_DOWN);
        let geo = empty_geo();

        assert_eq!(
            gate(
                1,
                &rate,
                &policy,
                &health,
                &geo,
                &security(),
                peer("203.0.113.9")
            )
            .map(Gate::reason),
            Some(DropReason::TargetDown)
        );
        // 健康恢复后第一次仍能通过，说明上一轮没有消耗令牌
        health.apply(HEALTH_UP);
        assert_eq!(
            gate(
                1,
                &rate,
                &policy,
                &health,
                &geo,
                &security(),
                peer("203.0.113.9")
            ),
            None
        );
    }

    /// 国家拒绝同样先于限速，且不消耗配额
    #[test]
    fn geo_denial_does_not_consume_accept_rate() {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "frl-geo-tcp-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("创建测试目录");
        std::fs::write(dir.join("country-v4.csv"), "127.0.0.0,127.0.0.255,XK\n").expect("写测试库");
        let geo = GeoStore::new(dir.clone());
        geo.load().expect("加载测试库");

        let rate = AcceptRate::new();
        let security = security_with("", "");
        let policy = SourcePolicy::new(security.global_geo(), "", "", "", "XK", 0, "none");
        let health = healthy();

        assert_eq!(
            gate(
                1,
                &rate,
                &policy,
                &health,
                &geo,
                &security,
                peer("127.0.0.1")
            )
            .map(Gate::reason),
            Some(DropReason::Geo)
        );
        // 私网未知来源放行，且没有消耗唯一令牌
        assert_eq!(
            gate(
                1,
                &rate,
                &policy,
                &health,
                &geo,
                &security,
                peer("10.1.2.3")
            ),
            None
        );
        assert_eq!(
            gate(
                1,
                &rate,
                &policy,
                &health,
                &geo,
                &security,
                peer("10.1.2.3")
            )
            .map(Gate::reason),
            Some(DropReason::RateLimit)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// R1 回归（数据面视角）：隧道不限制，但全局配了 deny 时必须拦下来
    ///
    /// v1 的快路径会在这里放行——「配置看着生效、实际一条都不拦」。
    #[test]
    fn global_deny_blocks_tunnel_without_rules() {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "frl-geo-tcp-global-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("创建测试目录");
        std::fs::write(dir.join("country-v4.csv"), "203.0.113.0,203.0.113.255,XK\n")
            .expect("写测试库");
        let geo = GeoStore::new(dir.clone());
        geo.load().expect("加载测试库");

        let rate = AcceptRate::new();
        let security = security_with("", "XK");
        let policy = SourcePolicy::new(security.global_geo(), "", "", "", "", 0, "none");
        let health = healthy();

        let denied = gate(
            1,
            &rate,
            &policy,
            &health,
            &geo,
            &security,
            peer("203.0.113.9"),
        );
        assert_eq!(denied.map(Gate::reason), Some(DropReason::Geo));
        match denied {
            Some(Gate::Geo(super::super::policy::CountryGate::Deny { scope, class })) => {
                assert_eq!(scope, super::super::policy::DenyScope::Global);
                assert_eq!(class.label(), "XK");
            }
            other => panic!("全局 deny 的归属不对: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 热更新要如实上报「策略变了」：调用方据此落配置快照，漏报会让回滚丢字段
    #[test]
    fn policy_apply_reports_every_change() {
        let global = crate::security::GlobalGeo::open();
        let policy = SourcePolicy::new(&global, "", "", "", "", 0, "none");
        assert!(!policy.apply("", "", "", "", 0, "none"), "无变化不应上报");
        assert!(
            policy.apply("", "", "CN", "", 0, "none"),
            "国家名单变化要上报"
        );
        assert!(
            !policy.apply("", "", "CN", "", 0, "none"),
            "同一份名单不重复上报"
        );
        assert!(
            policy.apply("", "", "CN", "", 128, "none"),
            "只有限速变化也要上报"
        );
        assert!(!policy.apply("", "", "CN", "", 128, "none"));
        assert!(
            policy.apply("", "", "", "", 128, "none"),
            "清空国家名单要上报"
        );
        assert!(
            policy.apply("10.0.0.0/8", "", "", "", 128, "none"),
            "来源白名单变化要上报"
        );
        // PROXY 模式变了也必须上报：客户端要拿到新的 TunnelDef 才过得了注入前的核对
        assert!(
            policy.apply("10.0.0.0/8", "", "", "", 128, "v1"),
            "PROXY 模式变化要上报"
        );
        assert!(!policy.apply("10.0.0.0/8", "", "", "", 128, "v1"));
        assert_eq!(policy.proxy_mode(), frl_proto::stream::ProxyMode::V1);
    }
}

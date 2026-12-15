//! 隧道公网监听：绑定、accept 限速与单连接转发。

use super::*;

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use frl_proto::stream::StreamHead;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

use crate::store::{ConnLogEntry, now_ms};

/// 在会话上开流并写入流头的整体超时
///
/// yamux driver 停滞、ack backlog 满或 QUIC 并发流上限满时 `open_stream` 会无限等待，
/// 公网连接与 fd / 配额会被永久占住。与目标连接超时（`CONNECT_TIMEOUT`）同档即可。
const STREAM_OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// 开流接入阶段的失败原因（与 [`crate::registry::PickError`] 分开：后者是选路/配额）
#[derive(Debug)]
pub(crate) enum OpenError {
    /// 客户端没有任何在线会话
    Offline,
    /// 并发流配额已满
    Quota,
    /// 会话上开流 / 写流头失败（已摘除坏会话，必要时换另一条会话重试过一次）
    OpenStream(anyhow::Error),
}

/// 在客户端会话上开流并写流头；尚未写出业务字节前失败会摘除该会话并换另一条重试一次
///
/// 选路 + 配额由 [`crate::registry::Registry::pick_session_and_acquire`] 原子完成。
/// 若 `open_stream` 或写流头失败（含整体超时），这条承载已不可靠（半开 / 驱动停滞 /
/// 对端已死），继续留着只会让主备永远选到坏会话：摘除它并在同客户端其它会话上重试一次；
/// 若没有其它会话则直接失败，由客户端 supervisor 重连。
///
/// 重试只发生在「没写出任何业务字节」之前，不存在把同一条连接的字节拆到两条流上的问题。
pub(crate) async fn open_tunnel_stream(
    registry: &Registry,
    client_id: i64,
    head: &[u8],
) -> Result<(frl_transport::BoxStream, crate::registry::StreamSlot), OpenError> {
    let mut tried: Vec<u64> = Vec::new();
    let mut last_err: Option<anyhow::Error> = None;
    for _ in 0..2 {
        let (session_id, session, slot) =
            match registry.pick_session_and_acquire(client_id, &tried).await {
                Ok(picked) => picked,
                Err(crate::registry::PickError::Quota) => return Err(OpenError::Quota),
                Err(crate::registry::PickError::Offline) => {
                    // 首次选路就离线 → Offline；重试时已无其它会话 → 返回上次失败原因
                    return Err(match last_err {
                        Some(err) => OpenError::OpenStream(err),
                        None => OpenError::Offline,
                    });
                }
            };
        // 开流 + 写流头是一个整体：任一步卡住都会占着配额，统一加超时兜住
        let opened = timeout(STREAM_OPEN_TIMEOUT, async {
            let mut stream = session
                .open_stream()
                .await
                .map_err(|err| anyhow!("会话上开流失败：{err}"))?;
            stream.write_all(head).await.context("写流头失败")?;
            stream.flush().await.context("刷新流头失败")?;
            Ok::<_, anyhow::Error>(stream)
        })
        .await;
        match opened {
            Ok(Ok(stream)) => return Ok((stream, slot)),
            Ok(Err(err)) => {
                // 先归还款配额槽再摘除会话/重试
                drop(slot);
                registry.mark_failed(client_id, session_id).await;
                tried.push(session_id);
                last_err = Some(err);
            }
            Err(_) => {
                drop(slot);
                registry.mark_failed(client_id, session_id).await;
                tried.push(session_id);
                last_err = Some(anyhow!(
                    "会话上开流/写流头超时（{}s）",
                    STREAM_OPEN_TIMEOUT.as_secs()
                ));
            }
        }
    }
    Err(OpenError::OpenStream(
        last_err.unwrap_or_else(|| anyhow!("没有可用会话")),
    ))
}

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
    /// 隧道级并发连接上限（`0` = 不限）；管理面改完热生效，不必重建监听
    pub(super) max_conns: Arc<std::sync::atomic::AtomicUsize>,
    /// 拒绝连接入表：开关（全局 + 隧道三态合成）与 60s 汇总窗口，与数据面共享
    pub(super) reject_log: Arc<super::reject::RejectLog>,
    /// 本机归属的在途连接计数：远端按客户端会话结算配额，本机没有会话，
    /// 只能按隧道计（见 `tunnel/local.rs` 的 `Inflight`）。远端隧道恒为 0。
    pub(super) local_inflight: Arc<std::sync::atomic::AtomicU64>,
    /// 隧道级取消令牌：停用 / 删除 / 改端口时取消，**在途连接随之强制收尾**
    ///
    /// 监听停止只是「不再接新连接」，已建立的数据流不在 accept 循环里；不把令牌带到
    /// 转发任务，被关掉的隧道会继续传到对端关闭为止。
    pub(super) cancel: CancellationToken,
}

/// 在途连接计数：随转发任务结束自动减一
pub(crate) struct ActiveGuard(Arc<TunnelCounters>);

impl ActiveGuard {
    /// 接管 [`AdmitSlot`] 已预占的 active 槽：这里只补计 `total`
    fn adopted(counters: Arc<TunnelCounters>) -> Self {
        counters.total.fetch_add(1, Ordering::Relaxed);
        Self(counters)
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}

/// 准入预占的并发槽：从 `admit` 起就计入 `active`，未走到转发就被 drop 自动归还
///
/// 早先 `admit` 只读快照判断 `active >= max`，真正 +1 要等流建好之后：高并发 accept
/// 下会有一批连接同时通过检查，实际并发小幅突破上限。改成进入转发前原子预占，
/// 失败路径（ACL / 限速 / 开流失败等）靠 RAII 归还。
pub(crate) struct AdmitSlot {
    counters: Option<Arc<TunnelCounters>>,
}

impl AdmitSlot {
    /// 原子申请一个并发槽（`max == 0` 表示不限）；超限返回 `None`
    pub(crate) fn reserve(counters: Arc<TunnelCounters>, max: usize) -> Option<Self> {
        if max == 0 {
            counters.active.fetch_add(1, Ordering::Relaxed);
        } else {
            // 手写 CAS 循环（`fetch_update` 在 MSRV 1.94 上被标为已弃用，改名后的
            // `try_update` 需要 1.95）
            let mut current = counters.active.load(Ordering::Relaxed);
            loop {
                if current >= max {
                    return None;
                }
                match counters.active.compare_exchange_weak(
                    current,
                    current + 1,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(actual) => current = actual,
                }
            }
        }
        Some(Self {
            counters: Some(counters),
        })
    }

    /// 这条连接真的建立了：转为常规在途守卫（补计 `total`，drop 时释放 `active`）
    pub(crate) fn into_active(mut self) -> ActiveGuard {
        let counters = self.counters.take().expect("AdmitSlot 只能 commit 一次");
        ActiveGuard::adopted(counters)
    }
}

impl Drop for AdmitSlot {
    fn drop(&mut self) {
        if let Some(counters) = &self.counters {
            counters.active.fetch_sub(1, Ordering::Relaxed);
        }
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

/// 重建监听的退避：首次 200ms，逐次翻倍，上限 30s
///
/// 端口被别的进程抢走时（改端口后又被人占了），无限快速重试只会烧 CPU 与刷日志；
/// 30s 的重试间隔足够短到「别人释放后很快恢复」，也足够长到不再制造噪声。
const REBIND_BACKOFF_START: Duration = Duration::from_millis(200);
const REBIND_BACKOFF_MAX: Duration = Duration::from_secs(30);

/// 起一条「崩溃能自愈」的 accept 任务
///
/// 早先直接 `tokio::spawn(accept_loop(..))` 且不持有句柄：任务一旦 panic（数据面
/// 里一处 `unwrap`、一次越界索引），端口就再也没有人 accept，而 DB 里的 `state`
/// 仍是 `running`——UI 显示正常、用户连不上，`supervisor` 也只在配置变更时才重建。
///
/// 这里把「accept 循环」放在内层任务里，由外层观测它的退出原因：
/// - 取消（禁用/改端口/进程退出）：正常结束，不计数；
/// - panic 或「没被取消却自己退出」：按退避重建监听，并累加 `frl_tunnel_restarts_total`；
/// - 重建时 bind 失败（端口被抢）：按同一退避继续试，只记 `debug`，不算一次重建。
pub(super) fn spawn_accept(
    ctx: Arc<TunnelCtx>,
    listener: TcpListener,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // 第一次用 reconcile 里已经 bind 好的监听，之后的重建自己重新 bind
        let mut pending = Some(listener);
        let restarts = supervise(&cancel, ctx.tunnel_id, {
            let ctx = Arc::clone(&ctx);
            let cancel = cancel.clone();
            move || {
                let ctx = Arc::clone(&ctx);
                let cancel = cancel.clone();
                let bound = match pending.take() {
                    Some(listener) => Some(listener),
                    None => {
                        let bind = format!("0.0.0.0:{}", ctx.public_port);
                        match bind_listener(&bind) {
                            Ok(listener) => {
                                tracing::info!(
                                    tunnel_id = ctx.tunnel_id,
                                    %bind,
                                    "隧道监听已重建"
                                );
                                Some(listener)
                            }
                            Err(err) => {
                                tracing::debug!(
                                    tunnel_id = ctx.tunnel_id,
                                    %bind,
                                    error = %err,
                                    "重建隧道监听失败，退避后重试"
                                );
                                None
                            }
                        }
                    }
                };
                async move {
                    // 返回值表示「这次是否真的跑过 accept 循环」：bind 失败不算重建
                    match bound {
                        Some(listener) => {
                            accept_loop(ctx, listener, cancel).await;
                            true
                        }
                        None => false,
                    }
                }
            }
        })
        .await;
        if restarts > 0 {
            tracing::warn!(
                tunnel_id = ctx.tunnel_id,
                restarts,
                "隧道 accept 任务曾被重建（查看上方的 panic / 异常退出日志）"
            );
        }
    })
}

/// 反复执行 `once()`，直到取消为止；返回因异常退出而重建的次数
///
/// 抽成泛型是为了能单测「panic 之后确实重启了」——用真实 listener 造 panic 要么
/// 依赖平台行为，要么把测试写成压测。
async fn supervise<F, Fut>(cancel: &CancellationToken, tunnel_id: i64, mut once: F) -> u64
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool> + Send + 'static,
{
    let mut restarts = 0u64;
    let mut backoff = REBIND_BACKOFF_START;
    loop {
        let joined = tokio::spawn(once()).await;
        if cancel.is_cancelled() {
            break;
        }
        match joined {
            Ok(true) => {
                restarts += 1;
                crate::metrics::tunnel_restart_inc();
                tracing::warn!(
                    tunnel_id,
                    "隧道 accept 循环在没有取消的情况下退出，正在重建监听"
                );
            }
            Ok(false) => {}
            Err(err) if err.is_panic() => {
                restarts += 1;
                crate::metrics::tunnel_restart_inc();
                tracing::error!(tunnel_id, error = %err, "隧道 accept 任务 panic，正在重建监听");
            }
            Err(err) => {
                restarts += 1;
                crate::metrics::tunnel_restart_inc();
                tracing::warn!(tunnel_id, error = %err, "隧道 accept 任务被取消，正在重建监听");
            }
        }
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(REBIND_BACKOFF_MAX);
    }
    restarts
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
                let Some(slot) = admit(&ctx, peer) else {
                    continue;
                };
                if let Err(err) = socket.set_nodelay(true) {
                    tracing::debug!(error = %err, "设置 TCP_NODELAY 失败");
                }
                let ctx = Arc::clone(&ctx);
                tokio::spawn(async move {
                    if let Err(err) = forward(&ctx, socket, peer, slot).await {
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
    /// 带出「命中哪一条规则」：拒绝入表要写进日志，而 `gate()` 刚判过一次，
    /// 不该为了拿文案再进一次锁、再扫一遍规则表（照 Geo 的既有形状）
    Acl(crate::acl::AclVerdict),
    Geo(super::policy::CountryGate),
    TargetDown,
    /// 隧道级并发上限已满
    TunnelLimit,
    RateLimit,
}

impl Gate {
    pub(super) fn reason(self) -> DropReason {
        match self {
            Self::Acl(_) => DropReason::Acl,
            Self::Geo(_) => DropReason::Geo,
            Self::TargetDown => DropReason::TargetDown,
            Self::TunnelLimit => DropReason::TunnelLimit,
            Self::RateLimit => DropReason::RateLimit,
        }
    }
}

/// 接入决策：来源 ACL → 国家名单 → 目标健康 → 并发槽预占 → accept 限速
///
/// 四道必须放在同一个函数里，因为**监听不一定归单条隧道所有**：SNI 分流端口由路由表
/// 共享，连接在 `sni::handle` 里直接进入 `forward`，根本走不到 per-tunnel 的 accept
/// 循环。
///
/// 顺序理由：
/// 1. 纯策略判定（ACL / 国家 / 健康）放最前：被拒连接不占并发槽、不消耗 accept 令牌，
///    否则被拒洪水会在 ACL/健康拒绝前先把合法连接挤成 `tunnel_limit`（旧实现先预占槽）；
/// 2. 并发槽原子预占：失败同样不消耗 accept 令牌；
/// 3. accept 限速最后：只统计真正会进入转发的连接。
pub(super) fn admit(ctx: &TunnelCtx, peer: SocketAddr) -> Option<AdmitSlot> {
    let per_sec = ctx.security.current().settings.accept_rate_per_tunnel;
    let max = ctx.max_conns.load(Ordering::Relaxed);
    if let Some(gate) = policy_gate(&ctx.policy, &ctx.health, &ctx.geo, &ctx.security, peer) {
        reject_gate(ctx, peer, gate, max, per_sec);
        return None;
    }
    let Some(slot) = AdmitSlot::reserve(Arc::clone(&ctx.counters), max) else {
        reject_gate(ctx, peer, Gate::TunnelLimit, max, per_sec);
        return None;
    };
    if !ctx.rate.allow(per_sec) {
        // slot 随作用域丢弃归还预占的 active
        reject_gate(ctx, peer, Gate::RateLimit, max, per_sec);
        return None;
    }
    Some(slot)
}

/// 纯策略判定：ACL → 国家名单 → 目标健康（不占任何名额、不消耗限速令牌）
///
/// 顺序理由：被来源规则拒绝的连接不能消耗 accept 配额，否则持续扫描可以把合法访客
/// 挡在限速之外；目标已判死时同样不消耗配额。
fn policy_gate(
    policy: &SourcePolicy,
    health: &super::health::HealthCell,
    geo: &crate::geo::GeoStore,
    security: &Security,
    peer: SocketAddr,
) -> Option<Gate> {
    // 来源白/黑名单：不匹配就直接断开。判定结果带出「命中哪一条规则」，
    // 拒绝入表要用它写文案。
    if let Some(verdict) = policy.acl_verdict(peer.ip())
        && verdict != crate::acl::AclVerdict::Allow
    {
        // 直接丢弃即可：不写流头，客户端侧不会为此建流
        return Some(Gate::Acl(verdict));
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
    None
}

/// 被闸门拒绝的连接：计数、按原因打日志、按开关注入拒绝日志
fn reject_gate(ctx: &TunnelCtx, peer: SocketAddr, gate: Gate, max: usize, per_sec: u32) {
    ctx.counters.drop_inc(gate.reason());
    match gate {
        Gate::Acl(verdict) => {
            tracing::debug!(
                tunnel_id = ctx.tunnel_id,
                %peer,
                "来源地址不在隧道允许范围，已拒绝"
            );
            // 拒绝入表：默认关，开启时按「隧道 × 规则」60s 汇总（见 `tunnel/reject.rs`）
            if let Some(key) = super::reject::RejectKey::of_acl(verdict)
                && let Some(text) = ctx.reject_log.note(key, now_ms())
            {
                ctx.connlog.record(denied_entry(ctx, peer, text));
            }
        }
        // 国家拒绝的日志在 `note_country_denied` 里按 60s 窗口节流（含全局/隧道归属），
        // 这里不再逐连接打一行：扫描流量下那就是个日志放大器。
        // 记录与控制台日志**共用同一道窗口**，因此不会出现「日志说首次、库里说 36 次」。
        Gate::Geo(verdict) => {
            let note = ctx
                .policy
                .note_country_denied(ctx.tunnel_id, peer, &verdict);
            // 先看开关再拼文案：关闭时不分配任何字符串
            if ctx.reject_log.enabled()
                && let Some(note) = note
            {
                ctx.connlog.record(denied_entry(ctx, peer, note.text()));
            }
        }
        Gate::TargetDown => tracing::debug!(
            tunnel_id = ctx.tunnel_id,
            %peer,
            "目标不可用，已快速拒绝连接"
        ),
        // 超限是「容量问题」而不是「攻击信号」，逐连接 warn 会自己变成日志放大器；
        // 告警走 `frl_tunnel_dropped_reason_total{reason="tunnel_limit"}`
        Gate::TunnelLimit => tracing::debug!(
            tunnel_id = ctx.tunnel_id,
            %peer,
            max,
            active = ctx.counters.active.load(Ordering::Relaxed),
            "隧道并发连接已达上限，已拒绝连接"
        ),
        // 与 TargetDown / TunnelLimit 同档：accept 限速默认 200/秒（`Balanced` 预设），
        // ACL 未配置时一次端口扫描就能把它打满，逐连接 warn 是这套代码里最吵的一条路径。
        // 告警交给 `frl_tunnel_dropped_reason_total{reason="rate_limit"}`
        Gate::RateLimit => tracing::debug!(
            tunnel_id = ctx.tunnel_id,
            %peer,
            per_sec,
            "公网 accept 速率超限，已丢弃连接"
        ),
    }
}

/// 一条「被闸门拒绝」的连接日志
///
/// 与转发结束那条共用 `connection_logs`，用 `stage` 区分（见 [`ConnLogEntry::denied`]）。
pub(super) fn denied_entry(ctx: &TunnelCtx, peer: SocketAddr, text: String) -> ConnLogEntry {
    ConnLogEntry::denied(ctx.tunnel_id, ctx.client_id, peer, text)
}

/// 闸门测试输入（把生产里分成三步的「策略判定 → 并发槽 → 限速」串起来做单测）
///
/// 参数多且分两类（策略 vs 运行态），打包成结构体：散着传既触发 clippy 的
/// `too_many_arguments`，也看不出哪个值是配置、哪个是当场快照。
#[cfg(test)]
#[derive(Clone, Copy)]
pub(super) struct GateInput<'a> {
    pub per_sec: u32,
    pub rate: &'a AcceptRate,
    pub policy: &'a SourcePolicy,
    pub health: &'a super::health::HealthCell,
    pub geo: &'a crate::geo::GeoStore,
    pub security: &'a Security,
    pub peer: SocketAddr,
    /// 隧道级并发上限
    pub limit: ConnLimit,
}

/// 隧道级并发上限的当场快照
#[cfg(test)]
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ConnLimit {
    /// `0` = 不限（`tunnels.max_conns` 的默认值）
    pub max: usize,
    /// 当前在途连接数（TCP 连接 / UDP 会话）
    pub active: usize,
}

#[cfg(test)]
impl ConnLimit {
    fn exceeded(self) -> bool {
        self.max > 0 && self.active >= self.max
    }
}

/// 闸门判定；`None` 表示放行
///
/// 抽出来是为了让单测能钉住顺序：ACL/Geo/健康/连接上限拒绝后，accept 限速的令牌
/// 必须原样保留——否则扫描流量能把合法访客挡在限速之外。生产路径的等价顺序在
/// [`admit`] 里逐步执行（策略判定 → 并发槽预占 → 限速），这里按同一顺序串起来测。
#[cfg(test)]
fn gate(input: &GateInput<'_>) -> Option<Gate> {
    let GateInput {
        per_sec,
        rate,
        policy,
        health,
        geo,
        security,
        peer,
        limit,
    } = *input;
    if let Some(gate) = policy_gate(policy, health, geo, security, peer) {
        return Some(gate);
    }
    // 隧道级并发上限：单条热门隧道不能吃掉整个客户端的流配额（噪声邻居）。
    // 在 accept 限速之前判：超限的连接不该再消耗每秒新建配额
    if limit.exceeded() {
        return Some(Gate::TunnelLimit);
    }
    // 每隧道 accept 限速：只统计通过前面所有闸门的连接（挡扫描与放大）
    if !rate.allow(per_sec) {
        return Some(Gate::RateLimit);
    }
    None
}

/// 一条公网连接：开流 → 写流头 → 双向转发 → 结算统计与连接日志
///
/// 只有真正进入转发（开流成功 / 本机目标连上，`AdmitSlot::into_active` 之后）的连接
/// 才写 `connection_logs`；在闸门之后、转发之前就失败的（客户端离线、配额满、开流失败、
/// 本机目标连不上）只计入 `dropped_by_reason` / `failed`，不再各占一行日志——
/// 否则扫描与目标故障会把 200 万行上限刷满，把真正有用的连接记录挤掉。
pub(super) async fn forward(
    ctx: &TunnelCtx,
    public: TcpStream,
    peer: SocketAddr,
    slot: AdmitSlot,
) -> Result<()> {
    let started = Instant::now();
    let started_at = now_ms();
    let mut bytes_in = 0u64;
    let mut bytes_out = 0u64;
    let mut entered = false;

    let result = async {
        // 本机归属：没有客户端会话可开，服务端自己连目标（`tunnel/local.rs`）
        if ctx.local {
            let (copied_in, copied_out, local_entered, outcome) =
                super::local::forward(ctx, public, peer, slot).await;
            bytes_in = copied_in;
            bytes_out = copied_out;
            entered = local_entered;
            return outcome;
        }
        let tunnel_id = u32::try_from(ctx.tunnel_id).context("隧道 id 超出 u32 范围")?;
        // 真实来源地址随流头下发：客户端据此在连上内网目标后写一段 PROXY 前缀。
        // `local_addr` 是访客实际连到的地址（NAT 后也准确），失败时退回监听端口。
        let local = public
            .local_addr()
            .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], ctx.public_port)));
        let head = StreamHead::tcp(tunnel_id, ctx.policy.proxy_mode(), peer, local).encode();
        // 选路 + 配额 + 开流 + 写流头：失败会摘除坏会话并换另一条重试一次。
        // 此处失败都还没写出任何业务字节，因此能安全重试；对应原因计入 dropped。
        let (tunnel, _slot) = match open_tunnel_stream(&ctx.registry, ctx.client_id, &head).await {
            Ok(opened) => opened,
            Err(OpenError::Offline) => {
                ctx.counters.drop_inc(DropReason::Offline);
                bail!("客户端 {} 不在线", ctx.client_name)
            }
            Err(OpenError::Quota) => {
                ctx.counters.drop_inc(DropReason::Quota);
                bail!("客户端 {} 并发流已达上限", ctx.client_name)
            }
            Err(OpenError::OpenStream(err)) => {
                ctx.counters.drop_inc(DropReason::OpenStream);
                return Err(err.context(format!("客户端 {} 开流失败", ctx.client_name)));
            }
        };

        // 到这里才算「真的开了一条流」：`active`/`total` 从这一刻开始计。
        // 放在函数开头会把「客户端离线、配额用尽、开流失败」也当成连接，
        // 让「累计连接数」变成「尝试数」。active 已在准入时预占，这里接管并补计 total。
        let _active = slot.into_active();
        entered = true;

        // 双向转发交给 `relay`：语义与 `copy_bidirectional` 一致，另加「一侧
        // 半关闭后另一侧静默超时」的兜底。对端迟迟不回 FIN 时由我们主动收尾，
        // 否则连接会永久占着 active_streams（F6 现场）。
        // 限速在 relay 内部按方向生效：把「读到的」和「写出去的」各限一次会让
        // 实际吞吐只剩一半，所以只作用于搬运字节的那一侧。
        // 取消令牌负责「隧道停用 / 删除时立刻收尾在途连接」：只停监听的话，这条
        // 连接会一直传到对端关闭（用户看到「隧道已经关了，老连接还在传」）。
        let copied = frl_transport::relay_limited_with_cancel(
            tunnel,
            public,
            frl_transport::HALF_CLOSE_IDLE,
            ctx.policy.rate_bps(),
            ctx.cancel.clone(),
        )
        .await;
        // 失败也要结算：`RelayError` 里带着出错前已搬运的字节。RST / 会话中断
        // 打断的长连接往往已经传了几百 MB，按 0 记账等于让这部分流量凭空消失。
        match copied {
            Ok(report) => {
                bytes_in = report.b_to_a;
                bytes_out = report.a_to_b;
                if report.cancelled {
                    return Err(anyhow!("隧道已停用或删除，连接被强制关闭"));
                }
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
                Ok(())
            }
            Err(failure) => {
                bytes_in = failure.report.b_to_a;
                bytes_out = failure.report.a_to_b;
                // 裸 io 错误只有「远程主机强迫关闭了一个现有的连接 (os error 10054)」，
                // 既认不出主语也认不出是谁先断的；换成「访客侧读取失败：连接被对端重置」。
                Err(anyhow!(
                    "{}",
                    super::describe_relay_failure("客户端隧道", "访客侧", &failure)
                ))
            }
        }
    }
    .await;

    ctx.counters.add_in(bytes_in);
    ctx.counters.add_out(bytes_out);
    if result.is_err() {
        // 失败连接不抬高 total，但要单独计数：流量聚合的成功率曲线靠它
        ctx.counters.fail_inc();
    }
    // 只有进入转发的连接才写连接日志：未进入转发的失败只进指标（见函数文档）
    if entered {
        ctx.connlog.record(ConnLogEntry {
            tunnel_id: ctx.tunnel_id,
            client_id: ctx.client_id,
            remote: peer.to_string(),
            started_at,
            ended_at: now_ms(),
            bytes_in: bytes_in as i64,
            bytes_out: bytes_out as i64,
            error: result.as_ref().err().map(|err| err.to_string()),
            stage: crate::store::STAGE_CONN,
        });
    }
    // 每条连接一行，量大时开 debug 才可见
    tracing::debug!(
        tunnel_id = ctx.tunnel_id,
        %peer,
        secs = started.elapsed().as_secs(),
        bytes_in,
        bytes_out,
        entered,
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

    /// 旧签名（不含并发上限）的测试入口：上限默认不限，保持原有断言逐字有效
    #[allow(clippy::too_many_arguments)]
    fn check(
        per_sec: u32,
        rate: &AcceptRate,
        policy: &SourcePolicy,
        health: &HealthCell,
        geo: &GeoStore,
        security: &Security,
        peer: SocketAddr,
    ) -> Option<Gate> {
        gate(&GateInput {
            per_sec,
            rate,
            policy,
            health,
            geo,
            security,
            peer,
            limit: ConnLimit::default(),
        })
    }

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
            check(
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
            check(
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
            check(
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
            check(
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
            check(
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
            check(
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
            check(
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
            check(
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

        let denied = check(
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

    /// S6 回归：accept 任务 panic 之后必须被重建，而且只算一次重建
    ///
    /// 早先 `JoinHandle` 不持有、也没人观测：任务 panic 后端口静默死亡，DB 里仍是
    /// `running`。这里用「第一次 panic、第二次主动取消」的假任务钉住重建行为。
    #[tokio::test]
    async fn accept_task_is_rebuilt_after_panic() {
        use std::sync::Arc as StdArc;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        let cancel = CancellationToken::new();
        let attempts = StdArc::new(AtomicUsize::new(0));
        let before = crate::metrics::tunnel_restart_total();

        let restarts = {
            let attempts = StdArc::clone(&attempts);
            let cancel_for_task = cancel.clone();
            super::supervise(&cancel, 1, move || {
                let round = attempts.fetch_add(1, AtomicOrdering::Relaxed);
                let cancel = cancel_for_task.clone();
                async move {
                    if round == 0 {
                        panic!("模拟 accept 任务崩溃");
                    }
                    // 第二次：模拟「重建后正常运行，随后随取消停止」
                    cancel.cancel();
                    true
                }
            })
            .await
        };

        assert_eq!(attempts.load(AtomicOrdering::Relaxed), 2, "应重试一次");
        assert_eq!(restarts, 1, "panic 只算一次重建");
        assert!(
            crate::metrics::tunnel_restart_total() > before,
            "重建必须进指标（否则线上看不见端口死过）"
        );
    }

    /// 失败提示要答得出「哪一侧、读还是写」
    ///
    /// 现场那句 `远程主机强迫关闭了一个现有的连接。(os error 10054)` 既认不出主语，
    /// 也分不清是访客挂了还是客户端隧道断了——排查时只能靠猜。
    #[test]
    fn relay_failure_text_names_side_and_op() {
        use frl_transport::{Direction, Op, RelayError, RelayReport};

        let err = |direction, op| RelayError {
            report: RelayReport::default(),
            direction,
            op,
            source: std::io::Error::from_raw_os_error(10054),
        };

        // 远端路径：a = 客户端隧道流，b = 公网访客
        assert_eq!(
            crate::tunnel::describe_relay_failure(
                "客户端隧道",
                "访客侧",
                &err(Direction::BtoA, Op::Read)
            ),
            "访客侧读取失败：连接被对端重置（os error 10054）"
        );
        assert_eq!(
            crate::tunnel::describe_relay_failure(
                "客户端隧道",
                "访客侧",
                &err(Direction::BtoA, Op::Write)
            ),
            "向客户端隧道写入失败：连接被对端重置（os error 10054）"
        );
        // 本机路径：a = 公网访客，b = 本机目标，主语与远端路径相反
        assert_eq!(
            crate::tunnel::describe_relay_failure(
                "访客侧",
                "本机目标",
                &err(Direction::AtoB, Op::Write)
            ),
            "向本机目标写入失败：连接被对端重置（os error 10054）"
        );
        // 认不出的错误码保留系统原文，不能把信息吞掉
        let other = RelayError {
            report: RelayReport::default(),
            direction: Direction::AtoB,
            op: Op::Read,
            source: std::io::Error::from_raw_os_error(9_999),
        };
        assert!(
            crate::tunnel::describe_relay_failure("访客侧", "本机目标", &other).contains("9999"),
            "未知错误码要带上原文与错误码"
        );
    }

    /// 准入预占必须原子生效：超限直接拒绝，失败/未建流路径归还 active，只有建流才计 total
    #[test]
    fn admit_slot_reserves_active_atomically() {
        let counters = Arc::new(TunnelCounters::default());
        let first = AdmitSlot::reserve(Arc::clone(&counters), 2).expect("第一个槽应成功");
        let second = AdmitSlot::reserve(Arc::clone(&counters), 2).expect("第二个槽应成功");
        assert_eq!(counters.active.load(Ordering::Relaxed), 2);
        assert!(
            AdmitSlot::reserve(Arc::clone(&counters), 2).is_none(),
            "达到上限后必须直接拒绝（不再先查后加）"
        );
        drop(first);
        assert_eq!(
            counters.active.load(Ordering::Relaxed),
            1,
            "未建流归还 active"
        );
        assert_eq!(counters.total.load(Ordering::Relaxed), 0, "预占不计 total");
        let active = second.into_active();
        assert_eq!(
            counters.total.load(Ordering::Relaxed),
            1,
            "建流后补计 total"
        );
        drop(active);
        assert_eq!(counters.active.load(Ordering::Relaxed), 0);
        // 0 = 不限：再多也放行
        let unbounded = AdmitSlot::reserve(Arc::clone(&counters), 0).expect("不限应放行");
        drop(unbounded);
        assert_eq!(counters.active.load(Ordering::Relaxed), 0);
    }

    /// S3：隧道级并发上限满了就拒，且不消耗 accept 配额（与 ACL/Geo/健康同口径）
    #[test]
    fn conn_limit_rejects_without_consuming_accept_rate() {
        let rate = AcceptRate::new();
        let global = crate::security::GlobalGeo::open();
        let policy = SourcePolicy::new(&global, "", "", "", "", 0, "none");
        let health = healthy();
        let geo = empty_geo();
        let security = security();
        let with = |active: usize, max: usize, per_sec: u32| GateInput {
            per_sec,
            rate: &rate,
            policy: &policy,
            health: &health,
            geo: &geo,
            security: &security,
            peer: peer("203.0.113.9"),
            limit: ConnLimit { max, active },
        };

        assert_eq!(
            gate(&with(2, 2, 1)).map(Gate::reason),
            Some(DropReason::TunnelLimit)
        );
        // 被上限拒的那次没有吃掉每秒唯一的一个令牌
        assert_eq!(gate(&with(0, 2, 1)), None);
        assert_eq!(
            gate(&with(0, 2, 1)).map(Gate::reason),
            Some(DropReason::RateLimit)
        );
        // 0 = 不限：在途再多也放行（per_sec = 0 同时关掉 accept 限速，只看上限）
        assert_eq!(gate(&with(9_999, 0, 0)), None);
    }

    /// 绑定失败（返回 `false`）不消耗重建计数，但要继续重试
    #[tokio::test]
    async fn bind_failure_retries_without_counting_as_restart() {
        let cancel = CancellationToken::new();
        let rounds = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let restarts = {
            let rounds = std::sync::Arc::clone(&rounds);
            let cancel_for_task = cancel.clone();
            super::supervise(&cancel, 2, move || {
                let round = rounds.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let cancel = cancel_for_task.clone();
                async move {
                    if round == 2 {
                        cancel.cancel();
                    }
                    // 前两次都「绑定失败」：没有跑过 accept 循环
                    false
                }
            })
            .await
        };

        assert_eq!(rounds.load(std::sync::atomic::Ordering::Relaxed), 3);
        assert_eq!(restarts, 0, "bind 失败不算重建");
    }
}

//! 地址监督器：什么时候重连、什么时候换承载、什么时候放弃当前地址。
//!
//! 三层结构，逐层变宽：
//!
//! - [`run`]：所有服务器（每条接入码一台）各一个任务，Ctrl-C 一起停；
//! - [`run_server`]：一台服务器的**有序地址列表**，当前地址不可用才切下一个，不主动切回；
//! - [`run_address`]：一个地址上按传输族（tcp / udp）并行持有会话，族内按接入码顺序换承载；
//! - [`family_loop`]：单个（地址，族）的重连循环与退避。
//!
//! 判定集中在 [`AddressPolicy`]：它是纯状态机，只吃事件 + 时刻，因此可以脱离网络单测
//! （见文末用例）。这一层不碰网络，网络在 [`crate::session`]。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::cli::{AddressPlan, ServerPlan};
use crate::session::{self, Outcome, SessionConfig, Target};

/// 网络类重连退避上限
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// 鉴权失败退避起步
const UNAUTHORIZED_BACKOFF_START: Duration = Duration::from_secs(60);
/// 鉴权失败退避上限
const UNAUTHORIZED_BACKOFF_MAX: Duration = Duration::from_secs(30 * 60);
/// 会话持续超过该时长即视为稳定，重连退避回到最短
const STABLE_SESSION: Duration = Duration::from_secs(10 * 60);

/// 一个地址在这么长时间内没建立过任何会话，就判定不可用并切下一个
const CONNECT_GRACE: Duration = Duration::from_secs(8);
/// 统计「不稳定断开」的时间窗
const DISCONNECT_WINDOW: Duration = Duration::from_secs(60);
/// 时间窗内断开达到该次数就切换地址
const DISCONNECT_LIMIT: usize = 3;
/// 连续建连失败达到该次数就切换地址
const FAILURE_LIMIT: u32 = 3;
/// 策略轮询间隔（要小于 [`CONNECT_GRACE`]，否则切换会明显迟滞）
const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// 协议版本不兼容时的重连间隔
///
/// 这既不是网络抖动也不是凭据问题：同一份二进制重试一万次也不会成功。用 30s
/// 的常规退避会变成「每半分钟一条错误日志 + 一次服务端拒绝计数」，看起来像
/// 服务端在挨打。所以固定 5 分钟重试，只在二进制被换掉之后才会恢复。
const INCOMPATIBLE_BACKOFF: Duration = Duration::from_secs(5 * 60);

/// 启动所有服务器的监督任务
///
/// `service` 为 `Some` 时表示由 Windows 服务控制器拉起：退出信号来自 SCM，
/// 其余情况下等 Ctrl-C / SIGTERM。
pub(crate) async fn run(
    plans: Vec<ServerPlan>,
    mut service: Option<frl_service::ServiceContext>,
) -> Result<()> {
    // 客户端的「就绪」= 监督循环已启动，而不是「第一个会话已建立」：连接失败本来就要
    // 无限重试，若把 SCM 的启动窗口耗在等首连上，30s 后会被判「启动失败」直接杀掉。
    if let Some(ctx) = &service {
        ctx.report_ready()?;
    }

    let mut set = tokio::task::JoinSet::new();
    for plan in plans {
        set.spawn(run_server(plan));
    }

    // 退出信号只注册一次：每轮 select 重建会在「丢弃旧 future → 注册新 future」的间隙
    // 丢信号（SIGTERM 丢失后 systemd 只能等超时再 SIGKILL，优雅退出就没了）
    let shutdown = shutdown_signal(service.take());
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                tracing::info!("收到退出信号，停止重连");
                set.abort_all();
                return Ok(());
            }
            joined = set.join_next() => match joined {
                None => return Ok(()),
                Some(Ok(Ok(()))) => tracing::warn!("某个服务端的会话任务已退出"),
                Some(Ok(Err(err))) => tracing::warn!(error = %err, "某个服务端的会话任务失败"),
                Some(Err(err)) => tracing::warn!(error = %err, "某个服务端的会话任务异常终止"),
            },
        }
    }
}

/// 退出信号：服务模式等 SCM，前台运行等 Ctrl-C / SIGTERM（systemd stop 发的是 SIGTERM）
async fn shutdown_signal(service: Option<frl_service::ServiceContext>) {
    if let Some(ctx) = service {
        ctx.wait_shutdown().await;
        return;
    }
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

/// 一台服务器的地址监督器：按顺序使用地址，故障才切下一个
///
/// 当前地址稳定就一直用它；切到后面的地址后不主动切回。所有地址都失败才退避，
/// 然后从第一个重新开始——这对应「整台服务器暂时不可达」，而不是某一个地址坏了。
async fn run_server(plan: ServerPlan) -> Result<()> {
    let mut index = 0usize;
    let mut backoff = Duration::from_secs(1);
    loop {
        let address = &plan.addresses[index];
        tracing::info!(server = %plan.label, addr = %address.addr, "开始使用该地址");
        run_address(&plan.config, address, &plan.label).await;

        index += 1;
        if index >= plan.addresses.len() {
            index = 0;
            tracing::warn!(
                server = %plan.label,
                secs = backoff.as_secs(),
                "所有服务端地址均不可用，退避后从第一个地址重试"
            );
            sleep_with_jitter(backoff).await;
            backoff = (backoff * 2).min(MAX_BACKOFF);
        } else {
            tracing::warn!(
                server = %plan.label,
                next = %plan.addresses[index].addr,
                "当前地址不可用，切换到下一个地址"
            );
        }
    }
}

/// 在一个地址上并行持有各传输族，直到判定该地址不可用
async fn run_address(config: &SessionConfig, address: &AddressPlan, label: &str) {
    if address.families.is_empty() {
        return;
    }
    let (tx, mut rx) = mpsc::unbounded_channel::<Event>();
    let cancel = CancellationToken::new();
    let mut tasks = tokio::task::JoinSet::new();
    let mut family_cancels = Vec::with_capacity(address.families.len());
    for (family, targets) in address.families.iter().enumerate() {
        let config = config.clone();
        let targets = targets.clone();
        let label = label.to_string();
        let tx = tx.clone();
        let family_cancel = cancel.child_token();
        family_cancels.push(family_cancel.clone());
        tasks.spawn(async move {
            family_loop(config, targets, family, label, tx, family_cancel).await;
        });
    }
    // 只保留各族的发送端：全部退出时 rx 会关闭
    drop(tx);

    let mut policy = AddressPolicy::new(address.families.len(), Instant::now());
    let mut ticker = tokio::time::interval(POLL_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            event = rx.recv() => match event {
                Some(event) => {
                    if let Event::Carriers { carriers } = &event {
                        stop_unsupported_families(
                            address,
                            carriers.as_ref(),
                            &family_cancels,
                            label,
                        );
                    }
                    if policy.on_event(event, Instant::now()).is_switch() {
                        break;
                    }
                }
                None => break,
            },
            _ = ticker.tick() => {
                if policy.tick(Instant::now()).is_switch() {
                    break;
                }
            }
        }
    }

    cancel.cancel();
    let drain = async { while tasks.join_next().await.is_some() {} };
    if tokio::time::timeout(Duration::from_secs(2), drain)
        .await
        .is_err()
    {
        tasks.abort_all();
    }
    tracing::warn!(server = %label, addr = %address.addr, "该地址判定为不可用");
}

/// 单个（地址，传输族）的重连循环：族内换承载、连续失败换候选、鉴权失败长退避
async fn family_loop(
    config: SessionConfig,
    targets: Vec<Target>,
    family: usize,
    label: String,
    tx: mpsc::UnboundedSender<Event>,
    cancel: CancellationToken,
) {
    let mut index = 0usize;
    let mut failures = 0u32;
    // 一轮里「承载被拒」的计数：用来区分「换一种握手」与「网络故障」
    let mut rejected = 0u32;
    let mut backoff = Duration::from_secs(1);
    let mut unauthorized_backoff = UNAUTHORIZED_BACKOFF_START;

    loop {
        if cancel.is_cancelled() {
            return;
        }
        let target = &targets[index];
        tracing::info!(
            server = %label,
            carrier = %target.carrier,
            addr = %target.addr,
            "正在连接"
        );

        let started = Instant::now();
        let established = Arc::new(AtomicBool::new(false));
        let ready = tx.clone();
        let flag = Arc::clone(&established);
        let attempt = tokio::select! {
            _ = cancel.cancelled() => return,
            result = session::connect_once(&config, target, move |carriers| {
                flag.store(true, Ordering::Relaxed);
                let _ = ready.send(Event::Established { family });
                if !carriers.is_empty() {
                    let carriers: Arc<[String]> = Arc::from(carriers.to_vec());
                    let _ = ready.send(Event::Carriers { carriers });
                }
            }) => result,
        };
        if cancel.is_cancelled() {
            return;
        }
        // 握手成功后仍可能以 RetryLater / Err 结束（GoAway、控制流解析失败等）：
        // 这些路径不走下面的 `Disconnected` 分支，必须补一条断开事件，
        // 否则策略里的在线会话数会泄漏，导致该地址再也不切走。
        if established.load(Ordering::Relaxed)
            && !matches!(&attempt, Ok(Outcome::Disconnected { .. }))
        {
            let _ = tx.send(Event::Disconnected {
                uptime: started.elapsed(),
            });
        }

        match attempt {
            Ok(Outcome::Disconnected { uptime }) => {
                // 会话曾建立：这是网络抖动，不该累加失败次数
                failures = 0;
                rejected = 0;
                let _ = tx.send(Event::Disconnected { uptime });
                if uptime >= STABLE_SESSION {
                    // 稳定过一段时间，退避回到最短，避免服务端短暂重启后长时间空窗
                    backoff = Duration::from_secs(1);
                    tracing::info!(secs = uptime.as_secs(), "会话稳定后断开，按最短退避重连");
                } else {
                    tracing::info!(secs = uptime.as_secs(), "会话断开，准备重连");
                }
                sleep_cancellable(backoff, &cancel).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
            Ok(Outcome::Unauthorized { reason, message }) => {
                tracing::error!(
                    reason = reason.map(|r| r.as_str()).unwrap_or("-"),
                    "接入被拒绝: {message}"
                );
                let _ = tx.send(Event::Unauthorized);
                // 凭据类失败与网络无关：换承载、换接入点都不会成功，只做长退避等人工修
                tracing::warn!(
                    secs = unauthorized_backoff.as_secs(),
                    "鉴权失败将长退避，请先修正接入码或联系管理员"
                );
                sleep_cancellable(unauthorized_backoff, &cancel).await;
                unauthorized_backoff = (unauthorized_backoff * 2).min(UNAUTHORIZED_BACKOFF_MAX);
            }
            Ok(Outcome::RetryLater { after, reason }) => {
                tracing::warn!(secs = after.as_secs(), "服务端要求稍后重试: {reason}");
                sleep_cancellable(after, &cancel).await;
            }
            Ok(Outcome::Incompatible { message }) => {
                let _ = tx.send(Event::Incompatible);
                tracing::error!(
                    secs = INCOMPATIBLE_BACKOFF.as_secs(),
                    "协议版本与当前服务端不兼容，本机客户端需要升级: {message}"
                );
                tracing::error!(
                    "重试不会自愈（不是网络或凭据问题）；请把 frlc 换成与服务端同一大版本后重启"
                );
                sleep_cancellable(INCOMPATIBLE_BACKOFF, &cancel).await;
            }
            Err(err) => {
                // 同一地址上的承载「被拒」是确定性的（服务端没启用该承载 / ALPN 不匹配），
                // 换一种握手方式立刻重试即可，不必像网络故障那样等「连续 3 次」。
                // 但这不能变成死循环：一轮候选全被拒后仍按指数退避。
                if is_carrier_rejected(&err) {
                    let _ = tx.send(Event::CarrierRejected);
                    rejected += 1;
                    if (rejected as usize) < targets.len() {
                        index = (index + 1) % targets.len();
                        tracing::info!(
                            error = %err,
                            next = %targets[index].carrier,
                            "该承载被接入点拒绝，换下一个候选"
                        );
                        sleep_cancellable(Duration::from_millis(200), &cancel).await;
                    } else {
                        rejected = 0;
                        let _ = tx.send(Event::AllRejected { family });
                        tracing::warn!(
                            error = %err,
                            "本族全部候选握手均被拒绝（服务端未启用任何对应承载？），退避后重试"
                        );
                        sleep_cancellable(backoff, &cancel).await;
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                    }
                    continue;
                }
                failures += 1;
                let _ = tx.send(Event::NetworkFailure);
                tracing::warn!(error = %err, "连接失败（第 {failures} 次）");
                if failures >= FAILURE_LIMIT && targets.len() > 1 {
                    failures = 0;
                    index = (index + 1) % targets.len();
                    tracing::info!(next = %targets[index].carrier, "连续失败，换下一个候选");
                }
                sleep_cancellable(backoff, &cancel).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }
}

/// 判断一次失败是不是「接入点拒绝了这个承载」
///
/// 与网络故障的区别：这类失败在建连/握手阶段就确定，重试同一种承载一定还是同样结果。
/// 只有握手类错误算，连接被拒/超时仍按「连续 3 次」处理（那多半是网络问题，值得再试）。
fn is_carrier_rejected(err: &anyhow::Error) -> bool {
    let Some(transport) = err.downcast_ref::<frl_transport::Error>() else {
        return false;
    };
    // 握手阶段的失败一律算「这个承载在这条路上走不通」：接入点没启用它时，服务端不回应
    // 任何协议错误，客户端这边看到的就是 TLS/WS/HTTP 握手失败，无法再细分。
    // 真·网络故障（连接被拒、超时、读失败）不在此列，那些仍按「连续 3 次」重试。
    matches!(
        transport,
        frl_transport::Error::CarrierRejected(_)
            | frl_transport::Error::WebSocket(_)
            | frl_transport::Error::HttpUpgrade(_)
            | frl_transport::Error::TlsHandshake(_)
    )
}

/// 地址级决策：什么时候放弃当前地址、切到下一个
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decision {
    Keep,
    Switch,
}

impl Decision {
    fn is_switch(self) -> bool {
        matches!(self, Decision::Switch)
    }
}

/// 传输族上报的事件
#[derive(Debug, Clone, PartialEq, Eq)]
enum Event {
    /// 握手完成、会话进入 Ready（用于压住「地址无会话」的切换判定）
    Established {
        family: usize,
    },
    /// 接入点 `HelloAck` 承诺支持的方式集合（端点级事实，两个族共用）
    Carriers {
        carriers: Arc<[String]>,
    },
    Disconnected {
        uptime: Duration,
    },
    NetworkFailure,
    /// 单个承载被拒（只影响族内换候选，不影响地址）
    CarrierRejected,
    /// 某族一轮候选全部被拒
    AllRejected {
        family: usize,
    },
    Unauthorized,
    Incompatible,
}

/// 接入点已明确承诺支持的方式集合：本地址上没有任何候选被覆盖的传输族立即停止重连
///
/// 典型场景：服务端接入点取消了 QUIC，而旧接入码里仍写着 `quic`。TCP 族连上后
/// `HelloAck.carriers` 不再包含 `quic`，UDP 族随即退出，不再无限刷「QUIC 建连失败」。
/// 空集合视为「服务端没给信息」（旧版本），不做任何裁剪。
fn stop_unsupported_families(
    address: &AddressPlan,
    carriers: &[String],
    family_cancels: &[CancellationToken],
    label: &str,
) {
    if carriers.is_empty() {
        return;
    }
    for (family, targets) in address.families.iter().enumerate() {
        let supported = targets
            .iter()
            .any(|target| carriers.iter().any(|name| name == &target.carrier));
        if supported {
            continue;
        }
        let Some(cancel) = family_cancels.get(family) else {
            continue;
        };
        if cancel.is_cancelled() {
            continue;
        }
        let names: Vec<&str> = targets
            .iter()
            .map(|target| target.carrier.as_str())
            .collect();
        tracing::info!(
            server = %label,
            addr = %address.addr,
            family,
            candidates = ?names,
            supported = ?carriers,
            "接入点未启用该传输族的任何方式，停止该族重连"
        );
        cancel.cancel();
    }
}

/// 地址切换策略（纯状态机，便于单测）
#[derive(Debug)]
struct AddressPolicy {
    started: Instant,
    ever_established: bool,
    /// 当前在线（Ready）的会话数，按族各一条
    sessions_up: usize,
    consecutive_failures: u32,
    disconnects: Vec<Instant>,
    rejected_families: Vec<bool>,
    /// 凭据或协议层面的阻塞：换地址/换承载都不会自愈，压住超时切换
    blocked: bool,
}

impl AddressPolicy {
    fn new(families: usize, now: Instant) -> Self {
        Self {
            started: now,
            ever_established: false,
            sessions_up: 0,
            consecutive_failures: 0,
            disconnects: Vec::new(),
            rejected_families: vec![false; families],
            blocked: false,
        }
    }

    fn on_event(&mut self, event: Event, now: Instant) -> Decision {
        match event {
            Event::Established { family } => {
                self.ever_established = true;
                self.sessions_up += 1;
                self.consecutive_failures = 0;
                self.blocked = false;
                // 该族恢复了：清掉「全部被拒」标记，避免后来另一族被拒时误判整地址不可用
                if let Some(flag) = self.rejected_families.get_mut(family) {
                    *flag = false;
                }
                Decision::Keep
            }
            Event::Disconnected { uptime: _ } => {
                self.ever_established = true;
                self.sessions_up = self.sessions_up.saturating_sub(1);
                self.consecutive_failures = 0;
                self.disconnects.push(now);
                self.disconnects
                    .retain(|at| now.duration_since(*at) <= DISCONNECT_WINDOW);
                if self.disconnects.len() >= DISCONNECT_LIMIT {
                    Decision::Switch
                } else {
                    Decision::Keep
                }
            }
            Event::NetworkFailure => {
                // 凭据/协议问题换地址也不会好，别把错误刷到每个地址上
                if self.blocked {
                    return Decision::Keep;
                }
                // 只要这个地址上还有活着的会话，就别因为另一族的重连失败而切走：
                // 「UDP 被拦、wss 正常」不应该把正常的 wss 会话一起丢掉。
                if self.sessions_up == 0 {
                    self.consecutive_failures += 1;
                    if self.consecutive_failures >= FAILURE_LIMIT {
                        return Decision::Switch;
                    }
                } else {
                    self.consecutive_failures = 0;
                }
                Decision::Keep
            }
            Event::CarrierRejected => Decision::Keep,
            Event::Carriers { .. } => Decision::Keep,
            Event::AllRejected { family } => {
                if let Some(flag) = self.rejected_families.get_mut(family) {
                    *flag = true;
                }
                if self.rejected_families.iter().all(|flag| *flag) {
                    Decision::Switch
                } else {
                    Decision::Keep
                }
            }
            Event::Unauthorized => {
                self.blocked = true;
                Decision::Keep
            }
            Event::Incompatible => {
                self.blocked = true;
                Decision::Keep
            }
        }
    }

    fn tick(&mut self, now: Instant) -> Decision {
        // 鉴权/协议不兼容与地址无关：换地址只会把同一条错误再打一遍，等人工处理
        if self.blocked {
            return Decision::Keep;
        }
        if !self.ever_established && now.duration_since(self.started) >= CONNECT_GRACE {
            Decision::Switch
        } else {
            Decision::Keep
        }
    }
}

/// 带 ±20% 抖动的休眠，避免大量客户端同时重连
async fn sleep_with_jitter(base: Duration) {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0) as u64;
    let span = base.as_millis() as u64 * 40 / 100;
    let offset = if span == 0 { 0 } else { nanos % (span + 1) };
    let millis = (base.as_millis() as u64)
        .saturating_sub(span / 2)
        .saturating_add(offset);
    tokio::time::sleep(Duration::from_millis(millis)).await;
}

/// 可被取消的退避休眠：切地址时要立刻停掉旧地址上的重连循环
async fn sleep_cancellable(base: Duration, cancel: &CancellationToken) {
    tokio::select! {
        _ = cancel.cancelled() => {}
        _ = sleep_with_jitter(base) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy_with(families: usize, start: Instant) -> AddressPolicy {
        AddressPolicy::new(families, start)
    }

    #[test]
    fn switches_when_no_session_within_grace() {
        let start = Instant::now();
        let mut policy = policy_with(1, start);
        assert_eq!(policy.tick(start + Duration::from_secs(7)), Decision::Keep);
        assert_eq!(
            policy.tick(start + Duration::from_secs(8)),
            Decision::Switch
        );
    }

    #[test]
    fn established_session_suppresses_grace_timeout() {
        let start = Instant::now();
        let mut policy = policy_with(1, start);
        assert_eq!(
            policy.on_event(
                Event::Established { family: 0 },
                start + Duration::from_secs(1)
            ),
            Decision::Keep
        );
        assert_eq!(policy.tick(start + Duration::from_secs(60)), Decision::Keep);
    }

    #[test]
    fn three_disconnects_within_window_switch_address() {
        let start = Instant::now();
        let mut policy = policy_with(1, start);
        for seconds in [1, 10] {
            assert_eq!(
                policy.on_event(
                    Event::Disconnected {
                        uptime: Duration::from_secs(2)
                    },
                    start + Duration::from_secs(seconds)
                ),
                Decision::Keep
            );
        }
        assert_eq!(
            policy.on_event(
                Event::Disconnected {
                    uptime: Duration::from_secs(2)
                },
                start + Duration::from_secs(20)
            ),
            Decision::Switch
        );
    }

    #[test]
    fn disconnects_outside_window_do_not_accumulate() {
        let start = Instant::now();
        let mut policy = policy_with(1, start);
        for seconds in [1, 70, 140] {
            assert_eq!(
                policy.on_event(
                    Event::Disconnected {
                        uptime: Duration::from_secs(2)
                    },
                    start + Duration::from_secs(seconds)
                ),
                Decision::Keep,
                "相隔超过 60s 的断开不应累计"
            );
        }
    }

    #[test]
    fn three_consecutive_failures_switch_address() {
        let start = Instant::now();
        let mut policy = policy_with(1, start);
        assert_eq!(
            policy.on_event(Event::NetworkFailure, start),
            Decision::Keep
        );
        assert_eq!(
            policy.on_event(Event::NetworkFailure, start),
            Decision::Keep
        );
        // 建立过会话后失败计数清零；会话断开后重新从 1 开始累计
        assert_eq!(
            policy.on_event(Event::Established { family: 0 }, start),
            Decision::Keep
        );
        assert_eq!(
            policy.on_event(
                Event::Disconnected {
                    uptime: Duration::from_secs(2)
                },
                start + Duration::from_secs(1)
            ),
            Decision::Keep
        );
        assert_eq!(
            policy.on_event(Event::NetworkFailure, start + Duration::from_secs(1)),
            Decision::Keep
        );
        assert_eq!(
            policy.on_event(Event::NetworkFailure, start + Duration::from_secs(1)),
            Decision::Keep
        );
        assert_eq!(
            policy.on_event(Event::NetworkFailure, start + Duration::from_secs(1)),
            Decision::Switch
        );
    }

    #[test]
    fn failures_do_not_switch_while_another_family_is_online() {
        let start = Instant::now();
        let mut policy = policy_with(2, start);
        assert_eq!(
            policy.on_event(Event::Established { family: 0 }, start),
            Decision::Keep
        );
        for _ in 0..5 {
            assert_eq!(
                policy.on_event(Event::NetworkFailure, start + Duration::from_secs(1)),
                Decision::Keep,
                "还有会话在线时，另一族重连失败不应切地址"
            );
        }
    }

    #[test]
    fn unauthorized_never_switches_by_timeout() {
        let start = Instant::now();
        let mut policy = policy_with(1, start);
        assert_eq!(policy.on_event(Event::Unauthorized, start), Decision::Keep);
        assert_eq!(
            policy.tick(start + Duration::from_secs(600)),
            Decision::Keep
        );
    }

    #[test]
    fn all_families_rejected_switch_but_one_is_kept() {
        let start = Instant::now();
        let mut policy = policy_with(2, start);
        assert_eq!(
            policy.on_event(Event::AllRejected { family: 0 }, start),
            Decision::Keep,
            "还有另一个族可用时不应切地址"
        );
        assert_eq!(
            policy.on_event(Event::AllRejected { family: 1 }, start),
            Decision::Switch
        );
    }

    #[test]
    fn recovered_family_clears_its_rejected_flag() {
        let start = Instant::now();
        let mut policy = policy_with(2, start);
        assert_eq!(
            policy.on_event(Event::AllRejected { family: 0 }, start),
            Decision::Keep
        );
        // 该族后来恢复：清除自己的「全部被拒」标记
        assert_eq!(
            policy.on_event(Event::Established { family: 0 }, start),
            Decision::Keep
        );
        // 另一族现在被拒，不应因此切走（第一族已经恢复）
        assert_eq!(
            policy.on_event(Event::AllRejected { family: 1 }, start),
            Decision::Keep
        );
    }

    #[test]
    fn incompatible_never_switches_by_timeout_or_failures() {
        let start = Instant::now();
        let mut policy = policy_with(1, start);
        assert_eq!(policy.on_event(Event::Incompatible, start), Decision::Keep);
        assert_eq!(
            policy.tick(start + Duration::from_secs(600)),
            Decision::Keep,
            "协议不兼容换地址也不会好"
        );
        for _ in 0..5 {
            assert_eq!(
                policy.on_event(Event::NetworkFailure, start + Duration::from_secs(1)),
                Decision::Keep
            );
        }
    }

    fn address_plan(families: &[&[&str]]) -> AddressPlan {
        AddressPlan {
            addr: "127.0.0.1:8024".to_string(),
            families: families
                .iter()
                .map(|carriers| {
                    carriers
                        .iter()
                        .map(|carrier| Target {
                            carrier: carrier.to_string(),
                            addr: "127.0.0.1:8024".to_string(),
                            path: Some("/ws/test".to_string()),
                        })
                        .collect()
                })
                .collect(),
        }
    }

    /// 回归：服务端接入点取消 QUIC 后，旧接入码仍带 quic；TCP 族拿到新的
    /// `HelloAck.carriers`（不含 quic）后必须立刻停掉 UDP 族，而不是继续无限重试。
    #[test]
    fn hello_ack_stops_family_without_any_supported_carrier() {
        let address = address_plan(&[&["wss", "httpupgrade"], &["quic"]]);
        let cancels: Vec<CancellationToken> = (0..2).map(|_| CancellationToken::new()).collect();
        let supported = vec!["wss".to_string(), "httpupgrade".to_string()];
        stop_unsupported_families(&address, &supported, &cancels, "test");
        assert!(!cancels[0].is_cancelled(), "TCP 族仍有被支持的方式，不能停");
        assert!(
            cancels[1].is_cancelled(),
            "UDP 族没有任何被支持的方式，应停止"
        );
    }

    #[test]
    fn hello_ack_keeps_all_families_when_both_are_supported() {
        let address = address_plan(&[&["wss", "httpupgrade"], &["quic"]]);
        let cancels: Vec<CancellationToken> = (0..2).map(|_| CancellationToken::new()).collect();
        let supported = vec![
            "wss".to_string(),
            "httpupgrade".to_string(),
            "quic".to_string(),
        ];
        stop_unsupported_families(&address, &supported, &cancels, "test");
        assert!(cancels.iter().all(|cancel| !cancel.is_cancelled()));
    }

    /// 空名单（旧服务端没给信息）不能误伤任何族
    #[test]
    fn empty_hello_ack_carriers_keeps_families() {
        let address = address_plan(&[&["wss"], &["quic"]]);
        let cancels: Vec<CancellationToken> = (0..2).map(|_| CancellationToken::new()).collect();
        stop_unsupported_families(&address, &[], &cancels, "test");
        assert!(cancels.iter().all(|cancel| !cancel.is_cancelled()));
    }
}

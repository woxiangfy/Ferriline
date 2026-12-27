//! 地址监督器：什么时候重连、什么时候换承载、什么时候放弃当前地址。
//!
//! 四层结构，逐层变宽：
//!
//! - [`run`]：所有服务器（每条接入码一台）各一个任务，Ctrl-C 一起停；
//! - [`run_server`]：一台服务器的**有序地址列表**，当前地址不可用才切下一个，不主动切回；
//! - [`run_address`]：一个地址上按传输族（tcp / udp）并行持有会话，族内按接入码顺序换承载；
//! - [`family_supervisor`] / [`slot_loop`]：单个（地址，族）的监督与 `sessions` 个会话槽位
//!   （槽位 0 是主探测者，其余槽位等 `known_max` 与槽位 0 在线后错开放行）。
//!
//! 判定集中在 [`AddressPolicy`]：它是纯状态机，只吃事件 + 时刻，因此可以脱离网络单测
//! （见文末用例）。这一层不碰网络，网络在 [`crate::session`]。

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use frl_proto::msg::{HelloAck, MAX_SESSIONS_PER_FAMILY};
use tokio::sync::{mpsc, watch};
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
/// 槽位首次获准拨号的错开步长（槽位 `i` 延迟 `i × 该值`）
const SLOT_STAGGER: Duration = Duration::from_millis(500);
/// 探测槽位（`i == known_max`）两次拨号的最小间隔
const SLOT_PROBE_INTERVAL: Duration = Duration::from_secs(300);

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
        run_address(&plan.config, plan.sessions, address, &plan.label).await;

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
async fn run_address(config: &SessionConfig, sessions: u32, address: &AddressPlan, label: &str) {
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
            family_supervisor(config, targets, family, label, tx, family_cancel, sessions).await;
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

/// 单（地址，传输族）的多槽位监督：起 `min(sessions, 16)` 个槽位任务，共享族级状态
async fn family_supervisor(
    config: SessionConfig,
    targets: Vec<Target>,
    family: usize,
    label: String,
    tx: mpsc::UnboundedSender<Event>,
    cancel: CancellationToken,
    sessions: u32,
) {
    let desired = sessions.clamp(1, u32::from(MAX_SESSIONS_PER_FAMILY)) as usize;
    let state = Arc::new(FamilyState::new());
    let config = Arc::new(config);
    let targets = Arc::new(targets);
    let mut slots = tokio::task::JoinSet::new();
    for slot in 0..desired {
        slots.spawn(slot_loop(
            slot,
            desired,
            Arc::clone(&config),
            Arc::clone(&targets),
            family,
            label.clone(),
            tx.clone(),
            Arc::clone(&state),
            cancel.clone(),
        ));
    }
    while slots.join_next().await.is_some() {}
}

/// 鉴权失败 / 协议不兼容的两种阻塞态（全族收敛为槽位 0 长退避重试）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FatalKind {
    Unauthorized,
    Incompatible,
}

/// 槽位本轮可执行的动作（纯函数，便于单测）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotAction {
    /// 正常拨号（`i < known_max`，或槽位 0）
    Dial,
    /// 唯一探测槽位（`i == known_max` 且 `desired > known_max`），300s 至多拨号一次
    Probe,
    /// 纯等待（旧服务端 / 槽位 0 不在线 / 超出上限 / 阻塞态）
    Wait,
}

/// 槽位拨号门闩（22 册 §3.4）
///
/// - 槽位 0 恒可拨号（受族取消约束）；
/// - 槽位 `i > 0` 须 `known_max > i` 且槽位 0 在线；
/// - `i == known_max`（且上限 > 0、`desired > 上限`）是唯一探测槽位（额外受 300s 节流）；
/// - `known_max == 0` 专表旧服务端：除槽位 0 外都不拨号，避免对旧端发 `slot > 0` 互踢。
fn slot_action(
    slot: usize,
    desired: usize,
    known_max: u8,
    slot0_up: bool,
    fatal: Option<FatalKind>,
) -> SlotAction {
    if slot == 0 {
        return SlotAction::Dial;
    }
    if fatal.is_some() {
        return SlotAction::Wait;
    }
    let m = usize::from(known_max.min(MAX_SESSIONS_PER_FAMILY));
    if m == 0 || !slot0_up {
        return SlotAction::Wait;
    }
    if slot < m {
        SlotAction::Dial
    } else if slot == m && desired > m {
        SlotAction::Probe
    } else {
        SlotAction::Wait
    }
}

/// 族级共享状态：对服务端上限的认知、槽位 0 在线标记、候选承载下标、阻塞态与取消代次
struct FamilyState {
    /// 对服务端上限的认知：0 = 未知 / 旧服务端；1..=16 = 最近一次 `HelloAck` 精确值或降界
    known_max: watch::Sender<u8>,
    /// 槽位 0 是否有在线会话（`Established` 置真，任意结束置假）
    slot0_up: watch::Sender<bool>,
    /// 鉴权 / 协议阻塞：`Some` 时只有槽位 0 按长退避重试
    fatal: watch::Sender<Option<FatalKind>>,
    /// 族内候选承载下标：只由槽位 0 推进（换承载 / 连续失败）
    target_idx: AtomicUsize,
    /// 每次进入阻塞态取消全部在途尝试：取消旧令牌并换新令牌
    epoch: StdMutex<(CancellationToken, u64)>,
}

impl FamilyState {
    fn new() -> Self {
        Self {
            known_max: watch::channel(0).0,
            slot0_up: watch::channel(false).0,
            fatal: watch::channel(None).0,
            target_idx: AtomicUsize::new(0),
            epoch: StdMutex::new((CancellationToken::new(), 0)),
        }
    }

    /// 写入服务端上限精确值（`HelloAck.max_sessions`，钳到硬顶 16；0 = 旧服务端）
    fn set_known_max(&self, value: u8) {
        let next = value.min(MAX_SESSIONS_PER_FAMILY);
        if *self.known_max.borrow() != next {
            self.known_max.send_replace(next);
        }
    }

    /// 握手被拒 `LimitExceeded`：只降界 `min(当前认知, 槽位号)`，不依赖文案
    fn lower_known_max(&self, slot: u8) {
        let next = (*self.known_max.borrow()).min(slot);
        if *self.known_max.borrow() != next {
            self.known_max.send_replace(next);
        }
    }

    /// 进入阻塞态；只有第一个上报者返回 `true`（负责发策略事件与打错误日志）
    fn enter_fatal(&self, kind: FatalKind) -> bool {
        if self.fatal.borrow().is_some() {
            return false;
        }
        self.fatal.send_replace(Some(kind));
        self.abort_all();
        true
    }

    /// 任一会话握手成功即解除阻塞（凭据修复后恢复正常多槽位）
    fn clear_fatal(&self) {
        if self.fatal.borrow().is_some() {
            self.fatal.send_replace(None);
        }
    }

    /// 取消本族全部在途尝试（槽位重连换新代次令牌）
    fn abort_all(&self) {
        let mut guard = self.epoch.lock().unwrap_or_else(|err| err.into_inner());
        guard.0.cancel();
        let next = guard.1.wrapping_add(1);
        *guard = (CancellationToken::new(), next);
    }

    fn epoch_token(&self) -> CancellationToken {
        self.epoch
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .0
            .clone()
    }

    fn current_target(&self, len: usize) -> usize {
        self.target_idx.load(Ordering::Relaxed) % len.max(1)
    }

    fn advance_target(&self) {
        self.target_idx.fetch_add(1, Ordering::Relaxed);
    }
}

/// 槽位尝试的结果（被同族阻塞收敛取消 vs 正常结束）
enum Attempt {
    Done(Result<Outcome>),
    Aborted,
}

/// 单个槽位的「拨号 → 握手 → 维持 → 退避」循环
#[allow(clippy::too_many_arguments)]
async fn slot_loop(
    slot: usize,
    desired: usize,
    config: Arc<SessionConfig>,
    targets: Arc<Vec<Target>>,
    family: usize,
    label: String,
    tx: mpsc::UnboundedSender<Event>,
    state: Arc<FamilyState>,
    cancel: CancellationToken,
) {
    let mut known_rx = state.known_max.subscribe();
    let mut slot0_rx = state.slot0_up.subscribe();
    let mut fatal_rx = state.fatal.subscribe();
    let mut failures = 0u32;
    let mut rejected = 0u32;
    let mut backoff = Duration::from_secs(1);
    let mut unauthorized_backoff = UNAUTHORIZED_BACKOFF_START;
    let mut blocked_active = false;
    let mut first_stagger_done = slot == 0;
    let mut last_dial_at: Option<Instant> = None;
    let is_leader = slot == 0;
    let label = label.as_str();

    loop {
        if cancel.is_cancelled() {
            return;
        }

        // ---- 1. 门闩：是否允许本轮拨号 ----
        let mut blocked_dial = false;
        let mut probe_dial = false;
        let fatal = *state.fatal.borrow();
        if is_leader && fatal.is_some() {
            if !blocked_active {
                blocked_active = true;
                unauthorized_backoff = UNAUTHORIZED_BACKOFF_START;
                failures = 0;
                rejected = 0;
                backoff = Duration::from_secs(1);
            }
            let wait = match fatal {
                Some(FatalKind::Unauthorized) => unauthorized_backoff,
                _ => INCOMPATIBLE_BACKOFF,
            };
            tracing::debug!(
                server = %label,
                family,
                slot,
                secs = wait.as_secs(),
                "鉴权/协议阻塞，槽位 0 长退避后重试"
            );
            if sleep_cancellable(wait, &cancel).await {
                return;
            }
            if state.fatal.borrow().is_none() {
                blocked_active = false;
                continue;
            }
            blocked_dial = true;
        } else {
            if is_leader && blocked_active {
                blocked_active = false;
                unauthorized_backoff = UNAUTHORIZED_BACKOFF_START;
                failures = 0;
                rejected = 0;
                backoff = Duration::from_secs(1);
            }
            let mut permitted = false;
            while !permitted {
                if cancel.is_cancelled() {
                    return;
                }
                let fatal = *state.fatal.borrow();
                // 阻塞态置位：交回外层阻塞分支（只有槽位 0 继续长退避，其余等待）
                if is_leader && fatal.is_some() {
                    break;
                }
                let known_max = *state.known_max.borrow();
                let slot0_up = *state.slot0_up.borrow();
                let action = slot_action(slot, desired, known_max, slot0_up, fatal);
                match action {
                    SlotAction::Wait => {
                        tokio::select! {
                            _ = cancel.cancelled() => return,
                            _ = known_rx.changed() => {}
                            _ = slot0_rx.changed() => {}
                            _ = fatal_rx.changed() => {}
                        }
                    }
                    SlotAction::Dial | SlotAction::Probe => {
                        if !first_stagger_done {
                            let wait = SLOT_STAGGER * slot as u32;
                            if !wait.is_zero() {
                                tokio::select! {
                                    _ = cancel.cancelled() => return,
                                    _ = tokio::time::sleep(wait) => {
                                        first_stagger_done = true;
                                        continue;
                                    }
                                }
                            }
                            first_stagger_done = true;
                            continue;
                        }
                        if action == SlotAction::Probe
                            && let Some(at) = last_dial_at
                        {
                            let elapsed = at.elapsed();
                            if elapsed < SLOT_PROBE_INTERVAL {
                                let remaining = SLOT_PROBE_INTERVAL - elapsed;
                                tokio::select! {
                                    _ = cancel.cancelled() => return,
                                    _ = known_rx.changed() => {}
                                    _ = slot0_rx.changed() => {}
                                    _ = fatal_rx.changed() => {}
                                    _ = tokio::time::sleep(remaining) => {}
                                }
                                continue;
                            }
                        }
                        probe_dial = action == SlotAction::Probe;
                        permitted = true;
                    }
                }
            }
            if !permitted {
                continue;
            }
        }
        if cancel.is_cancelled() {
            return;
        }

        // ---- 2. 拨号并握手（每次从族级候选下标取当前承载） ----
        let target = targets[state.current_target(targets.len())].clone();
        if blocked_dial || probe_dial {
            tracing::debug!(
                server = %label,
                family,
                slot,
                carrier = %target.carrier,
                addr = %target.addr,
                "槽位探查连接"
            );
        } else {
            tracing::info!(
                server = %label,
                family,
                slot,
                carrier = %target.carrier,
                addr = %target.addr,
                "正在连接"
            );
        }
        last_dial_at = Some(Instant::now());
        let started = Instant::now();
        let established = Arc::new(AtomicBool::new(false));
        let epoch = state.epoch_token();
        let ready_tx = tx.clone();
        let ready_state = Arc::clone(&state);
        let flag = Arc::clone(&established);
        let on_ready_label = label;
        let on_ready = move |ack: &HelloAck| {
            // 精确值（可升可降）；0 = 旧服务端，槽位 >0 不再拨号
            if slot == 0 && desired > 1 && ack.max_sessions == 0 {
                tracing::info!(
                    server = %on_ready_label,
                    "服务端未通告会话上限（旧版本），仅使用单会话，槽位 >0 不拨号"
                );
            }
            ready_state.set_known_max(ack.max_sessions);
            ready_state.clear_fatal();
            if slot == 0 {
                ready_state.slot0_up.send_replace(true);
            }
            flag.store(true, Ordering::Relaxed);
            let _ = ready_tx.send(Event::Established { family, slot });
            if slot == 0 && !ack.carriers.is_empty() {
                let carriers: Arc<[String]> = Arc::from(ack.carriers.clone());
                let _ = ready_tx.send(Event::Carriers { carriers });
            }
        };
        let attempt = tokio::select! {
            _ = cancel.cancelled() => return,
            _ = epoch.cancelled() => Attempt::Aborted,
            result = session::connect_once(&config, &target, slot as u8, on_ready) => Attempt::Done(result),
        };
        if cancel.is_cancelled() {
            return;
        }
        let was_established = established.load(Ordering::Relaxed);
        if was_established && is_leader {
            state.slot0_up.send_replace(false);
        }

        // ---- 3. 结束结算 ----
        let result = match attempt {
            Attempt::Aborted => {
                // 被同族阻塞收敛取消：已建立的会话补一条断开事件，策略计数不泄漏；
                // 不发其它事件，下一轮门闩决定等待还是槽位 0 长退避
                if was_established {
                    let _ = tx.send(Event::Disconnected {
                        family,
                        slot,
                        uptime: started.elapsed(),
                    });
                }
                tracing::debug!(server = %label, family, slot, "槽位尝试被同族收敛取消");
                continue;
            }
            Attempt::Done(result) => result,
        };
        // 握手成功后仍可能以 RetryLater / Err 结束（GoAway、控制流解析失败等）：
        // 这些路径不走下面的 Disconnected 分支，必须补一条断开事件，否则在线会话数会泄漏
        if was_established && !matches!(&result, Ok(Outcome::Disconnected { .. })) {
            let _ = tx.send(Event::Disconnected {
                family,
                slot,
                uptime: started.elapsed(),
            });
        }

        match result {
            Ok(Outcome::Disconnected { uptime }) => {
                failures = 0;
                rejected = 0;
                let _ = tx.send(Event::Disconnected {
                    family,
                    slot,
                    uptime,
                });
                if uptime >= STABLE_SESSION {
                    backoff = Duration::from_secs(1);
                    tracing::info!(server = %label, family, slot, secs = uptime.as_secs(), "会话稳定后断开，按最短退避重连");
                } else {
                    tracing::info!(server = %label, family, slot, secs = uptime.as_secs(), "会话断开，准备重连");
                }
                if sleep_attempt(backoff, &cancel, &epoch).await {
                    return;
                }
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
            Ok(Outcome::Unauthorized { reason, message }) => {
                let first = state.enter_fatal(FatalKind::Unauthorized);
                if first {
                    tracing::error!(
                        server = %label,
                        family,
                        slot,
                        reason = reason.map(|r| r.as_str()).unwrap_or("-"),
                        "接入被拒绝: {message}"
                    );
                    let _ = tx.send(Event::Unauthorized);
                    tracing::warn!(
                        server = %label,
                        family,
                        secs = unauthorized_backoff.as_secs(),
                        "鉴权失败将长退避，请先修正接入码或联系管理员"
                    );
                } else {
                    tracing::debug!(server = %label, family, slot, "同族已上报鉴权失败，本槽位跟随收敛");
                }
                if is_leader && blocked_dial {
                    unauthorized_backoff = (unauthorized_backoff * 2).min(UNAUTHORIZED_BACKOFF_MAX);
                }
            }
            Ok(Outcome::Incompatible { message }) => {
                let first = state.enter_fatal(FatalKind::Incompatible);
                if first {
                    let _ = tx.send(Event::Incompatible);
                    tracing::error!(
                        server = %label,
                        family,
                        slot,
                        secs = INCOMPATIBLE_BACKOFF.as_secs(),
                        "协议版本与当前服务端不兼容，本机客户端需要升级: {message}"
                    );
                    tracing::error!(
                        "重试不会自愈（不是网络或凭据问题）；请把 frlc 换成与服务端同一大版本后重启"
                    );
                } else {
                    tracing::debug!(server = %label, family, slot, "同族已上报协议不兼容，本槽位跟随收敛");
                }
            }
            Ok(Outcome::RetryLater { after, reason }) => {
                tracing::warn!(server = %label, family, slot, secs = after.as_secs(), "服务端要求稍后重试: {reason}");
                if sleep_attempt(after, &cancel, &epoch).await {
                    return;
                }
            }
            Ok(Outcome::SlotLimited { message }) => {
                // 不解析文案：把认知降到 min(当前, 本槽位号)，不发策略事件、不换承载/地址
                state.lower_known_max(slot as u8);
                failures = 0;
                rejected = 0;
                backoff = Duration::from_secs(1);
                tracing::debug!(
                    server = %label,
                    family,
                    slot,
                    known_max = *state.known_max.borrow(),
                    "槽位超出服务端当前会话上限，等待慢探测: {message}"
                );
            }
            Err(err) => {
                // 同一地址上的承载「被拒」是确定性的（服务端没启用该承载 / ALPN 不匹配），
                // 换一种握手方式立刻重试即可，不必像网络故障那样等「连续 3 次」。
                // 但这不能变成死循环：一轮候选全被拒后仍按指数退避。
                if !is_leader {
                    // 非槽位 0 只做本地退避：不推进候选、不发策略事件（防 N 倍放大）
                    tracing::debug!(
                        server = %label,
                        family,
                        slot,
                        carrier = %target.carrier,
                        error = %err,
                        "槽位连接失败"
                    );
                    if sleep_attempt(backoff, &cancel, &epoch).await {
                        return;
                    }
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
                if is_carrier_rejected(&err) {
                    let _ = tx.send(Event::CarrierRejected);
                    rejected += 1;
                    if (rejected as usize) < targets.len() {
                        state.advance_target();
                        let next = state.current_target(targets.len());
                        tracing::info!(
                            server = %label,
                            family,
                            slot,
                            error = %err,
                            next = %targets[next].carrier,
                            "该承载被接入点拒绝，换下一个候选"
                        );
                        if sleep_attempt(Duration::from_millis(200), &cancel, &epoch).await {
                            return;
                        }
                    } else {
                        rejected = 0;
                        let _ = tx.send(Event::AllRejected { family });
                        tracing::warn!(
                            server = %label,
                            family,
                            slot,
                            error = %err,
                            "本族全部候选握手均被拒绝（服务端未启用任何对应承载？），退避后重试"
                        );
                        if sleep_attempt(backoff, &cancel, &epoch).await {
                            return;
                        }
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                    }
                    continue;
                }
                failures += 1;
                let _ = tx.send(Event::NetworkFailure);
                tracing::warn!(server = %label, family, slot, error = %err, "连接失败（第 {failures} 次）");
                if failures >= FAILURE_LIMIT && targets.len() > 1 {
                    failures = 0;
                    state.advance_target();
                    let next = state.current_target(targets.len());
                    tracing::info!(
                        server = %label,
                        family,
                        slot,
                        next = %targets[next].carrier,
                        "连续失败，换下一个候选"
                    );
                }
                if sleep_attempt(backoff, &cancel, &epoch).await {
                    return;
                }
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }
}

/// 可被停止或同族收敛取消的带抖动休眠；返回 `true` 表示应直接退出槽位任务
async fn sleep_attempt(
    base: Duration,
    cancel: &CancellationToken,
    epoch: &CancellationToken,
) -> bool {
    tokio::select! {
        _ = cancel.cancelled() => true,
        _ = epoch.cancelled() => false,
        _ = sleep_with_jitter(base) => false,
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
        slot: usize,
    },
    /// 接入点 `HelloAck` 承诺支持的方式集合（端点级事实，两个族共用，只由槽位 0 上报）
    Carriers {
        carriers: Arc<[String]>,
    },
    Disconnected {
        family: usize,
        slot: usize,
        uptime: Duration,
    },
    NetworkFailure,
    /// 单个承载被拒（只影响族内换候选，不影响地址，只由槽位 0 上报）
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
    /// 当前在线（Ready）的会话数：地址级，多会话（多族 × 多槽位）合计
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
            Event::Established { family, slot: _ } => {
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
            Event::Disconnected {
                family: _,
                slot: _,
                uptime: _,
            } => {
                self.ever_established = true;
                self.sessions_up = self.sessions_up.saturating_sub(1);
                self.consecutive_failures = 0;
                // 凭据/协议阻塞时换地址也不会好，断开事件不推进切换计数
                if self.blocked {
                    return Decision::Keep;
                }
                // N 倍放大防护：只有地址级在线会话全部断开才记一次；个别槽位抖动不算
                if self.sessions_up > 0 {
                    return Decision::Keep;
                }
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
                // 只要这个地址上还有活着的会话，就别因为重连失败而切走：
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
async fn sleep_cancellable(base: Duration, cancel: &CancellationToken) -> bool {
    tokio::select! {
        _ = cancel.cancelled() => true,
        _ = sleep_with_jitter(base) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn est(family: usize, slot: usize) -> Event {
        Event::Established { family, slot }
    }

    fn disc(family: usize, slot: usize) -> Event {
        Event::Disconnected {
            family,
            slot,
            uptime: Duration::from_secs(2),
        }
    }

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
            policy.on_event(est(0, 0), start + Duration::from_secs(1)),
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
                policy.on_event(disc(0, 0), start + Duration::from_secs(seconds)),
                Decision::Keep
            );
        }
        assert_eq!(
            policy.on_event(disc(0, 0), start + Duration::from_secs(20)),
            Decision::Switch
        );
    }

    #[test]
    fn disconnects_outside_window_do_not_accumulate() {
        let start = Instant::now();
        let mut policy = policy_with(1, start);
        for seconds in [1, 70, 140] {
            assert_eq!(
                policy.on_event(disc(0, 0), start + Duration::from_secs(seconds)),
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
        assert_eq!(policy.on_event(est(0, 0), start), Decision::Keep);
        assert_eq!(
            policy.on_event(disc(0, 0), start + Duration::from_secs(1)),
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
    fn failures_do_not_switch_while_another_session_is_online() {
        let start = Instant::now();
        let mut policy = policy_with(2, start);
        assert_eq!(policy.on_event(est(0, 0), start), Decision::Keep);
        for _ in 0..5 {
            assert_eq!(
                policy.on_event(Event::NetworkFailure, start + Duration::from_secs(1)),
                Decision::Keep,
                "还有会话在线时，重连失败不应切地址"
            );
        }
    }

    /// 阻塞态下即使多槽位断开也不累计切换计数（换地址治不了凭据/协议问题）
    #[test]
    fn blocked_disconnects_do_not_accumulate_switches() {
        let start = Instant::now();
        let mut policy = policy_with(1, start);
        assert_eq!(policy.on_event(est(0, 0), start), Decision::Keep);
        assert_eq!(policy.on_event(Event::Unauthorized, start), Decision::Keep);
        for second in [1u64, 2, 3, 4] {
            assert_eq!(
                policy.on_event(disc(0, 0), start + Duration::from_secs(second)),
                Decision::Keep
            );
        }
        assert!(policy.disconnects.is_empty(), "阻塞态不记断开");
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
        assert_eq!(policy.on_event(est(0, 0), start), Decision::Keep);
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

    /// 多会话下个别槽位断开不记地址级断开；地址级在线会话全部断开才记一次
    #[test]
    fn slot_churn_does_not_amplify_address_switching() {
        let start = Instant::now();
        let mut policy = policy_with(1, start);
        for slot in 0..4 {
            assert_eq!(policy.on_event(est(0, slot), start), Decision::Keep);
        }
        // 单槽位反复抖动 10 次：地址仍在线 3 条，一次都不该记
        for second in 0..10 {
            let now = start + Duration::from_secs(second);
            assert_eq!(policy.on_event(disc(0, 1), now), Decision::Keep);
            assert_eq!(policy.on_event(est(0, 1), now), Decision::Keep);
        }
        // 一次性所有槽位断开（服务端重启）：只有归零的那一条记一次，不触发 3 次切换
        let now = start + Duration::from_secs(30);
        for slot in 0..4 {
            assert_eq!(policy.on_event(disc(0, slot), now), Decision::Keep);
        }
        assert_eq!(policy.disconnects.len(), 1, "四条槽位同时断只记一次");
    }

    /// N 条会话同时断（服务端重启）每轮只记 1 次：第三轮才切地址，不会 4 条 × 3 次误切
    #[test]
    fn simultaneous_slot_disconnects_count_once_per_round() {
        let start = Instant::now();
        let mut policy = policy_with(2, start);
        for round in 0..2u64 {
            let at = start + Duration::from_secs(round * 20);
            for slot in 0..4 {
                let _ = policy.on_event(est(0, slot), at);
            }
            for slot in 0..4 {
                assert_eq!(
                    policy.on_event(disc(0, slot), at + Duration::from_secs(1)),
                    Decision::Keep
                );
            }
            assert_eq!(policy.disconnects.len(), round as usize + 1);
        }
        let at = start + Duration::from_secs(50);
        for slot in 0..4 {
            let _ = policy.on_event(est(0, slot), at);
        }
        let mut last = Decision::Keep;
        for slot in 0..4 {
            last = policy.on_event(disc(0, slot), at + Duration::from_secs(1));
        }
        assert_eq!(last, Decision::Switch, "第三轮全部断开才切地址");
    }

    #[test]
    fn slot_action_gate_matrix() {
        // 槽位 0 恒可拨号（旧服务端 / 未在线 / 阻塞态都不拦）
        for known in [0u8, 1, 2, 16] {
            for slot0_up in [false, true] {
                for fatal in [None, Some(FatalKind::Unauthorized)] {
                    assert_eq!(slot_action(0, 4, known, slot0_up, fatal), SlotAction::Dial);
                }
            }
        }
        // 旧服务端（known_max=0）：除槽位 0 外都不拨号
        for slot in 1..4 {
            assert_eq!(slot_action(slot, 4, 0, true, None), SlotAction::Wait);
        }
        // 槽位 0 未在线：其余等待，恢复后才放行
        assert_eq!(slot_action(1, 4, 4, false, None), SlotAction::Wait);
        assert_eq!(slot_action(1, 4, 4, true, None), SlotAction::Dial);
        // known_max=2, sessions=4：0/1 正常，2 唯一探测，3 纯等待
        assert_eq!(slot_action(1, 4, 2, true, None), SlotAction::Dial);
        assert_eq!(slot_action(2, 4, 2, true, None), SlotAction::Probe);
        assert_eq!(slot_action(3, 4, 2, true, None), SlotAction::Wait);
        // 已经到上限：没有探测槽位
        assert_eq!(slot_action(2, 2, 2, true, None), SlotAction::Wait);
        // 阻塞态：除槽位 0 外全部等待
        assert_eq!(
            slot_action(1, 4, 4, true, Some(FatalKind::Unauthorized)),
            SlotAction::Wait
        );
        assert_eq!(
            slot_action(4, 8, 4, true, None),
            SlotAction::Probe,
            "上限 4、desired 8 时槽位 4 是唯一探测槽位"
        );
        // 超过硬顶的 desired 按 16 算：slot 17 永远不拨
        assert_eq!(slot_action(17, 32, 16, true, None), SlotAction::Wait);
    }

    /// known_max：ack 置精确值（可升可降）、超限被拒只降界、硬顶钳到 16
    #[test]
    fn known_max_tracks_ack_and_lowers_on_rejection() {
        let state = FamilyState::new();
        assert_eq!(*state.known_max.borrow(), 0, "初始未知");

        state.set_known_max(2);
        assert_eq!(*state.known_max.borrow(), 2);
        // 调大：探测成功 ack=4，直接升到 4
        state.set_known_max(4);
        assert_eq!(*state.known_max.borrow(), 4);
        // 实为 2 时 slot 3、slot 2 依次被拒：只降界 4→3→2
        state.lower_known_max(3);
        assert_eq!(*state.known_max.borrow(), 3);
        state.lower_known_max(2);
        assert_eq!(*state.known_max.borrow(), 2);
        // 更大槽位的迟到拒绝不能把上界抬回去
        state.lower_known_max(3);
        assert_eq!(*state.known_max.borrow(), 2);
        // 降界后：slot 1 正常、slot 2 唯一探测、slot 3 不再拨号
        assert_eq!(slot_action(1, 4, 2, true, None), SlotAction::Dial);
        assert_eq!(slot_action(2, 4, 2, true, None), SlotAction::Probe);
        assert_eq!(slot_action(3, 4, 2, true, None), SlotAction::Wait);
        // 服务端下发的值超过硬顶时钳到 16；旧服务端 ack=0 也照实写入
        state.set_known_max(250);
        assert_eq!(*state.known_max.borrow(), 16);
        state.set_known_max(0);
        assert_eq!(*state.known_max.borrow(), 0);
    }

    /// 阻塞收敛：第一个上报者成功、其余不重复；取消全部在途尝试并换新令牌；成功握手清除
    #[test]
    fn fatal_converges_once_and_resets_epoch() {
        let state = FamilyState::new();
        let before = state.epoch_token();
        assert!(state.enter_fatal(FatalKind::Unauthorized), "首个上报者");
        assert!(
            before.is_cancelled(),
            "进入阻塞态必须取消同族全部在途尝试令牌"
        );
        assert!(!state.enter_fatal(FatalKind::Incompatible), "同族只报一次");
        assert_eq!(*state.fatal.borrow(), Some(FatalKind::Unauthorized));
        let next = state.epoch_token();
        assert!(!next.is_cancelled(), "后续槽位 0 重试用新令牌");
        assert_eq!(
            slot_action(1, 4, 4, true, *state.fatal.borrow()),
            SlotAction::Wait
        );

        state.clear_fatal();
        assert_eq!(*state.fatal.borrow(), None, "握手成功应清除阻塞");
        assert_eq!(slot_action(1, 4, 4, true, None), SlotAction::Dial);
        // 再次阻塞会取消新代次令牌
        assert!(state.enter_fatal(FatalKind::Incompatible));
        assert!(next.is_cancelled());
    }

    /// 候选承载下标由族共享，槽位 0 推进后其它槽位读到新候选
    #[test]
    fn target_cursor_is_shared_across_slots() {
        let state = FamilyState::new();
        assert_eq!(state.current_target(3), 0);
        state.advance_target();
        assert_eq!(state.current_target(3), 1);
        state.advance_target();
        state.advance_target();
        assert_eq!(state.current_target(3), 0, "循环回绕");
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

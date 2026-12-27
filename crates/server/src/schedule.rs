//! 隧道定时开关调度器（17 册）。
//!
//! 模型是「门闩 + 错过不补」：`now >= next_run_at` 才执行，执行后从当前时刻重算
//! 下一次；停机 / 全局暂停期间到期的规则**不执行**——启动与恢复时由 [`Store::skip_overdue`]
//! 把 `next_run_at` 重算到未来。执行只写 `tunnels.enabled`，之后复用既有启停链路
//! （`Supervisor::notify_as` → 监听启停 → 配置下发），不改 wire、不改客户端。
//!
//! 可靠性：调度器静默死亡的表现是「定时开关再也不生效」且没有报错，所以除了
//! 指标与日志，还有心跳看门狗——超过阈值没心跳就 `error!` 并重建调度任务
//! （与 accept 任务的崩溃自愈同一思路，计入 `frl_schedule_restarts_total`）。

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use anyhow::Result;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::metrics;
use crate::store::{self, FireOutcome, ScheduleAction, Store};

/// 全局暂停开关（设置项）：`0` 暂停（默认，升级后定时不跑）/ `1` 运行
///
/// 暂停只停调度器，不改任何隧道当前状态；暂停期间每轮把到期规则的 `next_run_at`
/// 滚动重算到未来（**不执行**），所以恢复时库里没有任何 overdue 规则——错过的
/// 执行天然不补（拍板 D3），也不需要额外的「恢复」过渡逻辑。
pub const PAUSE_SETTING_KEY: &str = "tunnel_schedule_enabled";

/// 兜底睡眠上限：规则 CRUD 来自其它进程（CLI 改库）时最迟这个时间被发现
const MAX_NAP_MS: i64 = 30_000;
/// 看门狗检查间隔
const WATCHDOG_INTERVAL: Duration = Duration::from_secs(60);
/// 心跳过期阈值：超过它视为调度任务死亡
const HEARTBEAT_STALE_MS: i64 = 120_000;

/// 调度器与 runner / 看门狗共享的状态
struct Shared {
    /// 管理面 / CLI 写完规则后唤醒，立即重排（不必等兜底睡眠）
    wake: Notify,
    /// runner 心跳（UTC 毫秒）；看门狗据此判定任务是否死亡
    heartbeat: AtomicI64,
}

impl Shared {
    fn beat(&self) {
        self.heartbeat.store(store::now_ms(), Ordering::Relaxed);
    }
}

/// 调度器句柄：交给管理面（`AdminState.schedule`），写规则后 `wake()` 立即重排
#[derive(Clone)]
pub struct Handle {
    shared: Arc<Shared>,
}

impl Handle {
    pub fn wake(&self) {
        self.shared.wake.notify_one();
    }

    /// 最近一次心跳（UTC 毫秒；观测接口尚未接线，目前没有生产消费方）
    ///
    /// 保留读口给后续的观测（如 `/v1/metrics` 导出）；是否导出属于指标契约变更，
    /// 待定，所以先单独挂 allow，不影响 `dead_code` 对其它代码挡门禁。
    #[allow(dead_code)]
    pub fn heartbeat_at(&self) -> i64 {
        self.shared.heartbeat.load(Ordering::Relaxed)
    }
}

/// 隧道定时开关调度器
pub struct Scheduler {
    store: Store,
    tunnels: Arc<crate::tunnel::Supervisor>,
    /// 进程级取消令牌：退出时停掉 runner 与看门狗
    cancel: CancellationToken,
    shared: Arc<Shared>,
}

impl Scheduler {
    /// 构造调度器；句柄要在管理面构造之前拿到（`AdminState.schedule`）
    pub fn new(
        store: Store,
        tunnels: Arc<crate::tunnel::Supervisor>,
        cancel: CancellationToken,
    ) -> (Self, Handle) {
        let shared = Arc::new(Shared {
            wake: Notify::new(),
            heartbeat: AtomicI64::new(store::now_ms()),
        });
        (
            Self {
                store,
                tunnels,
                cancel,
                shared: Arc::clone(&shared),
            },
            Handle { shared },
        )
    }

    /// 启动调度器：首轮「错过不补」，然后起 runner 与看门狗
    ///
    /// 必须在 `tunnels.start().await` 之后、`ready = true` 之前调用——首轮不产生
    /// 任何隧道状态变化（只重算 `next_run_at`），进程对外可服务时与重启前一致。
    pub async fn start(self) -> Result<()> {
        let skipped = self.store.skip_overdue(store::now_ms()).await?;
        if skipped > 0 {
            tracing::info!(
                skipped,
                "已跳过错过的到期定时规则（错过不补；next_run_at 已重算到未来）"
            );
        }
        tracing::info!(
            pause_key = PAUSE_SETTING_KEY,
            "定时调度器已启动（全局开关默认 0 = 暂停，设置页可开启）"
        );
        // runner 的生命周期整体交给看门狗：首次启动与心跳超时后的重建走同一条路径，
        // 避免两处各管一个 token 后漂移
        tokio::spawn(watchdog(
            self.store.clone(),
            self.tunnels.clone(),
            self.cancel.clone(),
            self.shared,
        ));
        Ok(())
    }
}

/// 起一个 runner 任务；看门狗重启时也用它（旧任务由 inner token 收停）
fn spawn_runner(
    store: Store,
    tunnels: Arc<crate::tunnel::Supervisor>,
    runner_cancel: CancellationToken,
    shared: Arc<Shared>,
) {
    tokio::spawn(run(store, tunnels, runner_cancel, shared));
}

/// 调度主循环：睡到下一次到期（上限 30s）或被唤醒，醒来跑一轮
async fn run(
    store: Store,
    tunnels: Arc<crate::tunnel::Supervisor>,
    runner_cancel: CancellationToken,
    shared: Arc<Shared>,
) {
    loop {
        // 睡眠时长按「下一次到期」算：精确触发误差 < 1s；没有已排期规则时兜底 30s
        let nap = match store.ms_until_next(store::now_ms()).await {
            Ok(Some(ms)) => Duration::from_millis(ms.clamp(0, MAX_NAP_MS) as u64),
            _ => Duration::from_millis(MAX_NAP_MS as u64),
        };
        tokio::select! {
            _ = runner_cancel.cancelled() => break,
            _ = shared.wake.notified() => {}
            _ = tokio::time::sleep(nap) => {}
        }
        shared.beat();

        match tick(&store, &tunnels).await {
            Ok(_) => {}
            Err(err) => {
                // DB 错误：规则保持到期，退避后重试；不做指数退避——隧道开关不是
                // 会持续失败的远端调用（17 册 §4.5）
                metrics::schedule_failed_inc();
                tracing::warn!(error = %format!("{err:#}"), "定时调度本轮失败，30s 后重试");
                tokio::select! {
                    _ = runner_cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                }
            }
        }
    }
}

/// 一轮调度：执行所有到期规则（同一轮按 `(next_run_at, id)` 顺序，后执行者胜出）
async fn tick(store: &Store, tunnels: &Arc<crate::tunnel::Supervisor>) -> anyhow::Result<()> {
    // 全局暂停（默认 0）：不执行任何动作；每轮把到期规则滚动重算到未来——恢复时
    // 库里没有 overdue 规则，「错过不补」（拍板 D3）不需要单独的恢复路径
    if store.setting_i64(PAUSE_SETTING_KEY, 0).await? == 0 {
        let skipped = store.skip_overdue(store::now_ms()).await?;
        if skipped > 0 {
            tracing::debug!(skipped, "全局暂停：到期规则已滚动重算（不执行）");
        }
        return Ok(());
    }
    loop {
        let now = store::now_ms();
        let Some(rule) = store.next_due_schedule(now).await? else {
            break;
        };
        let action = ScheduleAction::parse(&rule.action)?;
        let expected = rule.next_run_at.unwrap_or(now);
        match store.fire_schedule(rule.id).await? {
            FireOutcome::Applied { enabled } => {
                metrics::schedule_fired_inc();
                // 动作已生效：先下发配置（审计失败不得跳过），再补审计
                tunnels.notify_as(&format!("scheduler:{}", rule.id));
                if let Err(err) = store
                    .insert_audit(&store::AuditEntry {
                        at: now,
                        actor: format!("scheduler:{}", rule.id),
                        action: "tunnel.schedule".to_string(),
                        target: Some(format!("tunnel:{}", rule.tunnel_id)),
                        detail: Some(format!(
                            "rule={} cron={:?} action={} enabled={} scheduled_at={expected}",
                            rule.id, rule.cron, rule.action, enabled as i64
                        )),
                        ip: None,
                    })
                    .await
                {
                    // 动作与配置下发不受影响；指标已由 insert_audit 计入，不误记为调度失败，
                    // 也不退避，继续处理同一轮后续到期规则
                    tracing::warn!(
                        rule = rule.id,
                        action = action.as_str(),
                        error = %format!("{err:#}"),
                        "定时动作已生效，但审计写入失败"
                    );
                }
                tracing::info!(
                    rule = rule.id,
                    tunnel = rule.tunnel_id,
                    action = action.as_str(),
                    scheduled_at = expected,
                    enabled,
                    "定时规则已执行"
                );
            }
            FireOutcome::Skipped => {
                tracing::debug!(rule = rule.id, "规则运行态已被并发修改，本轮跳过");
            }
            FireOutcome::Errored => {
                // 规则本身坏了（动作非法 / 隧道行缺失，均属库被外部改坏的防御路径）：
                // store 已标 last_result='error' 并滚动 next_run_at，本次到期了结，
                // 不会重试；这里只补一条 warn 让运维能搜到
                metrics::schedule_failed_inc();
                tracing::warn!(
                    rule = rule.id,
                    tunnel = rule.tunnel_id,
                    "定时规则无法执行（已标记 error 并滚动 next_run_at），请检查规则与隧道数据"
                );
            }
        }
    }
    Ok(())
}

/// 心跳看门狗：调度任务静默死亡时重建（17 册 §5.4）
///
/// 「定时开关再也不生效」没有报错，不能只靠日志——心跳超时就 `error!`、计入
/// `frl_schedule_restarts_total` 并重建 runner。
async fn watchdog(
    store: Store,
    tunnels: Arc<crate::tunnel::Supervisor>,
    cancel: CancellationToken,
    shared: Arc<Shared>,
) {
    let mut runner_cancel = cancel.child_token();
    spawn_runner(
        store.clone(),
        Arc::clone(&tunnels),
        runner_cancel.clone(),
        Arc::clone(&shared),
    );
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                runner_cancel.cancel();
                break;
            }
            _ = tokio::time::sleep(WATCHDOG_INTERVAL) => {}
        }
        let last = shared.heartbeat.load(Ordering::Relaxed);
        if last <= 0 || store::now_ms() - last <= HEARTBEAT_STALE_MS {
            continue;
        }
        metrics::schedule_restarts_inc();
        tracing::error!(
            last_heartbeat = last,
            "定时调度任务心跳超时，正在重建（frl_schedule_restarts_total 已计数）"
        );
        runner_cancel.cancel();
        // 给旧任务一个退出窗口，避免新旧 runner 短暂双跑（CAS 保证同一次到期
        // 也只有一个能把规则推进，双跑不会重复执行动作）
        tokio::time::sleep(Duration::from_millis(100)).await;
        runner_cancel = cancel.child_token();
        spawn_runner(
            store.clone(),
            Arc::clone(&tunnels),
            runner_cancel.clone(),
            Arc::clone(&shared),
        );
        shared.beat();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{ScheduleSpec, now_ms};

    async fn temp_store() -> (Store, std::path::PathBuf) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("frl-schedule-test-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).await.expect("打开测试库");
        (store, dir)
    }

    async fn test_supervisor(
        store: &Store,
        dir: &std::path::Path,
    ) -> Arc<crate::tunnel::Supervisor> {
        let cancel = CancellationToken::new();
        let security = Arc::new(
            crate::security::Security::load(store, false, false)
                .await
                .expect("加载安全策略"),
        );
        Arc::new(crate::tunnel::Supervisor::new(
            store.clone(),
            crate::registry::Registry::new(),
            crate::connlog::ConnLogger::for_test(),
            security,
            Arc::new(crate::geo::GeoStore::new(dir.join("geoip"))),
            cancel,
        ))
    }

    /// 审计写失败不得中断 tick：动作已生效、不误计调度失败、同一轮后续规则继续执行
    #[tokio::test]
    async fn tick_continues_after_audit_write_failure() {
        let (store, dir) = temp_store().await;
        let (client, _) = store
            .add_client("sched-host", None, None, None)
            .await
            .unwrap();
        let tunnel = store
            .add_tunnel(client, "ssh", "tcp", 33_001, "127.0.0.1", 22)
            .await
            .unwrap();
        let first = store
            .add_schedule(
                ScheduleSpec {
                    tunnel_id: tunnel,
                    action: "on",
                    cron: "0 8 * * *",
                    enabled: true,
                    note: "",
                },
                "admin",
            )
            .await
            .unwrap();
        let second = store
            .add_schedule(
                ScheduleSpec {
                    tunnel_id: tunnel,
                    action: "off",
                    cron: "0 9 * * *",
                    enabled: true,
                    note: "",
                },
                "admin",
            )
            .await
            .unwrap();
        let now = now_ms();
        store
            .advance_schedule(
                first.id,
                first.next_run_at.unwrap(),
                now - 3_000,
                "ok",
                None,
            )
            .await
            .unwrap();
        store
            .advance_schedule(
                second.id,
                second.next_run_at.unwrap(),
                now - 2_000,
                "ok",
                None,
            )
            .await
            .unwrap();
        store.set_setting(PAUSE_SETTING_KEY, "1").await.unwrap();
        let supervisor = test_supervisor(&store, &dir).await;

        // 让审计写入失败：本轮两条规则的动作都必须生效
        store.exec_for_test("DROP TABLE audit_logs").await.unwrap();

        let _guard = crate::metrics::test_lock().lock().await;
        let fired_before = metrics::schedule_fired_total();
        let failed_before = metrics::schedule_failed_total();
        let audit_before = metrics::audit_write_failed_total();
        tick(&store, &supervisor).await.expect("审计失败不得上抛");
        assert_eq!(metrics::schedule_fired_total(), fired_before + 2);
        assert_eq!(metrics::schedule_failed_total(), failed_before);
        assert_eq!(metrics::audit_write_failed_total(), audit_before + 2);
        assert!(
            store.next_due_schedule(now_ms()).await.unwrap().is_none(),
            "同一轮后续到期规则也必须已执行"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}

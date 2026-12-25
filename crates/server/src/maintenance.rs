//! 后台维护任务（janitor）：流量聚合、连接日志 / 审计 / 配置快照清理与滥用状态回收。
//!
//! 单任务串行执行，整轮只在确实删除了行时做一次 `wal_checkpoint(TRUNCATE)`。
//! 与隧道定时调度器（`schedule`）无关：不读 `schedules` 表、不受全局暂停开关影响。
//! 流量采样、连接日志刷盘、每日备份、GeoIP 热重载的周期 / IO 形态 / 所有权不同，仍留在各自模块。
//!
//! 首轮延后 [`FIRST_DELAY`]，避免启动瞬间与每日备份首检（`t0+60s`）叠加；
//! 不做执行前负载阈值跳过（清理只与 SQLite 写者竞争，不与转发热路径竞争）。

use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::connlog;
use crate::security::Security;
use crate::store::Store;
use crate::traffic;

/// 首轮延迟：避开启动瞬间与每日备份首检（`t0+60s`）
const FIRST_DELAY: Duration = Duration::from_secs(180);
/// 维护周期
const PRUNE_INTERVAL: Duration = Duration::from_secs(600);

/// 启动后台维护任务（随 cancel 退出）
pub fn start(store: Store, security: Arc<Security>, cancel: CancellationToken) {
    tokio::spawn(async move {
        let mut ticker =
            tokio::time::interval_at(tokio::time::Instant::now() + FIRST_DELAY, PRUNE_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = ticker.tick() => {
                    run_once(&store, &security, &cancel).await;
                }
            }
        }
    });
}

/// 跑一轮维护；返回本轮是否有 DB 行被删除（供测试与未来观测）
///
/// 单个清理步骤内部各自处理错误（单类失败不影响其它类）；已取消时跳过剩余 DB 操作，
/// 纯内存的滥用状态回收照常执行。
pub(crate) async fn run_once(
    store: &Store,
    security: &Security,
    cancel: &CancellationToken,
) -> bool {
    let mut dirty = false;
    if !cancel.is_cancelled() {
        dirty |= traffic::prune_expired(store).await;
    }
    if !cancel.is_cancelled() {
        dirty |= connlog::prune_expired(store).await;
    }
    security.abuse().prune(&security.current().settings);
    if !cancel.is_cancelled()
        && dirty
        && let Err(err) = store.wal_checkpoint().await
    {
        tracing::debug!(error = %err, "WAL checkpoint 失败（不影响清理结果）");
    }
    dirty
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{ConnLogEntry, STAGE_CONN, TrafficDelta, now_ms};

    async fn temp_store() -> (Store, std::path::PathBuf) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "frl-maintenance-test-{}-{}",
            std::process::id(),
            seq
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).await.expect("打开测试库");
        (store, dir)
    }

    async fn ensure_tunnel(store: &Store) {
        store
            .insert_connection_logs(&[ConnLogEntry {
                tunnel_id: 1,
                client_id: 1,
                remote: "127.0.0.1:12345".parse().unwrap(),
                started_at: now_ms() - 10 * 86_400 * 1000,
                ended_at: now_ms() - 10 * 86_400 * 1000,
                bytes_in: 0,
                bytes_out: 0,
                error: None,
                stage: STAGE_CONN,
            }])
            .await
            .unwrap();
        store
            .add_traffic_sample(
                (now_ms() / 1000) - 10 * 86_400,
                1,
                1,
                TrafficDelta {
                    conns: 1,
                    failed: 0,
                    bytes_in: 1,
                    bytes_out: 1,
                },
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_once_prunes_expired_and_is_idempotent() {
        let (store, dir) = temp_store().await;
        let security = Security::load(&store, false, false).await.unwrap();
        let cancel = CancellationToken::new();
        ensure_tunnel(&store).await;

        assert!(
            run_once(&store, &security, &cancel).await,
            "首轮应删到过期行"
        );
        assert!(
            !run_once(&store, &security, &cancel).await,
            "再跑一轮应无事可做"
        );
        assert_eq!(
            store.connection_log_count().await.unwrap(),
            0,
            "过期连接日志应已清掉"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn run_once_without_expired_rows_returns_false() {
        let (store, dir) = temp_store().await;
        let security = Security::load(&store, false, false).await.unwrap();
        let cancel = CancellationToken::new();

        assert!(!run_once(&store, &security, &cancel).await);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn run_once_skips_db_prune_when_cancelled() {
        let (store, dir) = temp_store().await;
        let security = Security::load(&store, false, false).await.unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        ensure_tunnel(&store).await;

        assert!(!run_once(&store, &security, &cancel).await);
        assert_eq!(
            store.connection_log_count().await.unwrap(),
            1,
            "已取消时不应执行 DB 删除"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}

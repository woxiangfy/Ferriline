//! 连接日志批量落盘。
//!
//! 数据面每条连接结束都会产生一条记录；直接同步写库会把 SQLite 变成吞吐瓶颈，
//! 因此走「有界通道 + 批量提交」：每 200 条或每 500ms 落一次，满了就丢并计入
//! `frl_connlog_dropped_total`，绝不阻塞转发路径。存储边界由两道闸控制：
//! `log_retention_days`（默认 3 天）与 `log_max_rows`（默认 200 万行，0 为不限），
//! 分批删除后做一次 WAL checkpoint。

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::store::{ConnLogEntry, Store, now_ms};

/// 通道容量：突发流量下允许积压的条数
const QUEUE_CAPACITY: usize = 8192;
/// 单批最多写入条数
const BATCH_MAX: usize = 200;
/// 刷盘最长间隔
const FLUSH_INTERVAL: Duration = Duration::from_millis(500);
/// 保留期清理间隔
const PRUNE_INTERVAL: Duration = Duration::from_secs(600);
/// 队列满告警的最小间隔：高连接率下逐条 warn 会自己把日志打爆
const DROP_WARN_INTERVAL_MS: i64 = 10_000;
/// 上一次「队列满」告警的时间戳
static LAST_DROP_WARN_MS: AtomicI64 = AtomicI64::new(0);
/// 保留期默认天数
///
/// 连接日志是「每连接一行」，体积由连接速率决定而非天数；3 天足以覆盖排障窗口，
/// 更长的历史趋势应交给聚合表或 Prometheus，而不是堆原始明细。
const DEFAULT_RETENTION_DAYS: i64 = 3;
/// 行数上限默认值（0 表示不限制）
const DEFAULT_MAX_ROWS: i64 = 2_000_000;
/// 审计保留期（设计文档 8.8：180 天，不受连接日志保留期影响）
const AUDIT_RETENTION_DAYS: i64 = 180;

/// 连接日志写入句柄（克隆共享同一个通道）
#[derive(Clone)]
pub struct ConnLogger {
    tx: mpsc::Sender<ConnLogEntry>,
}

impl ConnLogger {
    /// 启动批量刷盘任务
    ///
    /// 清理单独一个任务：数百万行的分批删除 + checkpoint 可能持续数秒，
    /// 放在刷盘循环里会让 `rx.recv()` 长时间得不到轮询，队列一满就开始丢日志。
    pub fn start(store: Store, cancel: CancellationToken) -> Self {
        let (tx, rx) = mpsc::channel(QUEUE_CAPACITY);
        tokio::spawn(writer_loop(store.clone(), rx, cancel.clone()));
        tokio::spawn(prune_loop(store, cancel));
        Self { tx }
    }

    /// 记录一条连接日志；队列满时丢弃（计数 + 限频告警，不影响转发）
    pub fn record(&self, entry: ConnLogEntry) {
        if let Err(err) = self.tx.try_send(entry) {
            match err {
                mpsc::error::TrySendError::Full(_) => {
                    crate::metrics::connlog_dropped_inc();
                    warn_drop_rate_limited(crate::metrics::connlog_dropped_total());
                }
                mpsc::error::TrySendError::Closed(_) => {
                    tracing::debug!("连接日志任务已退出，本条记录已丢弃");
                }
            }
        }
    }
}

/// 每 [`DROP_WARN_INTERVAL_MS`] 最多告警一次，并带上累计丢弃数
///
/// 丢弃高峰时逐条 `warn!` 会把日志量和磁盘 IO 再放大一轮，反而加重拥塞。
fn warn_drop_rate_limited(dropped_total: u64) {
    let now = now_ms();
    let last = LAST_DROP_WARN_MS.load(Ordering::Relaxed);
    if now - last < DROP_WARN_INTERVAL_MS {
        return;
    }
    if LAST_DROP_WARN_MS
        .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
    {
        tracing::warn!(
            dropped_total,
            interval_secs = DROP_WARN_INTERVAL_MS / 1000,
            "连接日志队列已满，记录已丢弃（累计值见 frl_connlog_dropped_total）"
        );
    }
}

async fn writer_loop(
    store: Store,
    mut rx: mpsc::Receiver<ConnLogEntry>,
    cancel: CancellationToken,
) {
    let mut buffer: Vec<ConnLogEntry> = Vec::with_capacity(BATCH_MAX);
    let mut ticker = tokio::time::interval(FLUSH_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                // 退出前把剩下的写完，避免最后几条连接日志丢失
                drain(&mut rx, &mut buffer);
                flush(&store, &mut buffer).await;
                break;
            }
            _ = ticker.tick() => {
                flush(&store, &mut buffer).await;
            }
            entry = rx.recv() => {
                match entry {
                    Some(entry) => {
                        buffer.push(entry);
                        if buffer.len() >= BATCH_MAX {
                            flush(&store, &mut buffer).await;
                        }
                    }
                    None => {
                        flush(&store, &mut buffer).await;
                        break;
                    }
                }
            }
        }
    }
    tracing::debug!("连接日志刷盘任务已退出");
}

/// 把通道里剩余的条目搬进缓冲区（不阻塞）
fn drain(rx: &mut mpsc::Receiver<ConnLogEntry>, buffer: &mut Vec<ConnLogEntry>) {
    while let Ok(entry) = rx.try_recv() {
        buffer.push(entry);
    }
}

/// 定期清理（时间保留期 + 行数上限 + 审计 + 快照），与刷盘解耦
async fn prune_loop(store: Store, cancel: CancellationToken) {
    let mut ticker = tokio::time::interval(PRUNE_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = ticker.tick() => prune(&store).await,
        }
    }
}

/// 写一批；失败只记日志，丢弃本批（连接日志不应反过来拖垮数据面）
async fn flush(store: &Store, buffer: &mut Vec<ConnLogEntry>) {
    if buffer.is_empty() {
        return;
    }
    let entries = std::mem::take(buffer);
    if let Err(err) = store.insert_connection_logs(&entries).await {
        tracing::warn!(count = entries.len(), error = %err, "写入连接日志失败，本批已丢弃");
    }
}

async fn prune(store: &Store) {
    let days = match store
        .setting_i64("log_retention_days", DEFAULT_RETENTION_DAYS)
        .await
    {
        Ok(days) => days,
        Err(err) => {
            tracing::debug!(error = %err, "读取日志保留期失败，跳过清理");
            return;
        }
    };
    if days <= 0 {
        return;
    }
    let before = now_ms() - days * 86_400 * 1000;
    let mut pruned = false;
    match store.prune_connection_logs(before).await {
        Ok(0) => {}
        Ok(removed) => {
            pruned = true;
            tracing::info!(removed, days, "已清理过期的连接日志");
        }
        Err(err) => tracing::warn!(error = %err, "清理连接日志失败"),
    }

    // 行数上限：天数管不住体积，高频部署需要在时间之外再加一道硬边界
    let max_rows = match store.setting_i64("log_max_rows", DEFAULT_MAX_ROWS).await {
        Ok(rows) => rows,
        Err(err) => {
            tracing::debug!(error = %err, "读取连接日志行数上限失败，跳过削顶");
            DEFAULT_MAX_ROWS
        }
    };
    if max_rows > 0 {
        match store.trim_connection_logs(max_rows).await {
            Ok(0) => {}
            Ok(removed) => {
                pruned = true;
                tracing::info!(removed, max_rows, "连接日志超过行数上限，已按最旧优先削顶");
            }
            Err(err) => tracing::warn!(error = %err, "连接日志行数削顶失败"),
        }
    }

    // 审计单独按固定保留期清理，不受 `log_retention_days` 影响
    let audit_before = now_ms() - AUDIT_RETENTION_DAYS * 86_400 * 1000;
    match store.prune_audit(audit_before).await {
        Ok(0) => {}
        Ok(removed) => {
            pruned = true;
            tracing::info!(removed, days = AUDIT_RETENTION_DAYS, "已清理过期审计");
        }
        Err(err) => tracing::warn!(error = %err, "清理审计失败"),
    }

    // 配置快照：按「天数」和「份数」双限清理。份数必须留够，
    // 否则「改错三次就想退回去」会发现第一条已经被清掉了。
    let snapshots_before = now_ms() - crate::store::SNAPSHOT_RETENTION_DAYS * 86_400 * 1000;
    match store
        .prune_config_snapshots(crate::store::SNAPSHOT_KEEP, snapshots_before)
        .await
    {
        Ok(0) => {}
        Ok(removed) => {
            pruned = true;
            tracing::info!(
                removed,
                keep = crate::store::SNAPSHOT_KEEP,
                days = crate::store::SNAPSHOT_RETENTION_DAYS,
                "已清理过期配置快照"
            );
        }
        Err(err) => tracing::warn!(error = %err, "清理配置快照失败"),
    }

    // 发生过删除才做 checkpoint：WAL 只增不减会把磁盘吃满，而这里正是回收时机
    if pruned && let Err(err) = store.wal_checkpoint().await {
        tracing::debug!(error = %err, "WAL checkpoint 失败（不影响清理结果）");
    }
}

#[cfg(test)]
impl ConnLogger {
    /// 单测用空句柄：接收端已丢弃，`record` 走 Closed 分支（不落库、不阻塞）
    pub(crate) fn for_test() -> Self {
        let (tx, _rx) = mpsc::channel(1);
        Self { tx }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> ConnLogEntry {
        ConnLogEntry {
            tunnel_id: 1,
            client_id: 1,
            remote: "127.0.0.1:12345".parse().unwrap(),
            started_at: now_ms(),
            ended_at: now_ms(),
            bytes_in: 0,
            bytes_out: 0,
            error: None,
            stage: crate::store::STAGE_CONN,
        }
    }

    /// 回归：队列满必须计数
    ///
    /// 此前只有逐条 `warn!`，模块文档说的「记数」并不存在，线上答不出丢了
    /// 多少条连接审计。这里用容量 1 的通道把第二条必定顶成 Full。
    #[tokio::test]
    async fn queue_full_increments_dropped_counter() {
        let (tx, _rx) = mpsc::channel(1);
        let logger = ConnLogger { tx };
        let before = crate::metrics::connlog_dropped_total();
        logger.record(entry()); // 占满缓冲
        logger.record(entry()); // 队列满 → 丢弃并计数
        assert!(
            crate::metrics::connlog_dropped_total() > before,
            "队列满必须计入 frl_connlog_dropped_total"
        );
    }
}

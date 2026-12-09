//! 连接日志批量落盘。
//!
//! 数据面每条连接结束都会产生一条记录；直接同步写库会把 SQLite 变成吞吐瓶颈，
//! 因此走「有界通道 + 批量提交」：每 200 条或每 500ms 落一次，满了就丢并记数，
//! 绝不阻塞转发路径。保留期清理按设置项 `log_retention_days`（默认 7 天）。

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
/// 保留期默认天数
const DEFAULT_RETENTION_DAYS: i64 = 7;
/// 审计保留期（设计文档 8.8：180 天，不受连接日志保留期影响）
const AUDIT_RETENTION_DAYS: i64 = 180;

/// 连接日志写入句柄（克隆共享同一个通道）
#[derive(Clone)]
pub struct ConnLogger {
    tx: mpsc::Sender<ConnLogEntry>,
}

impl ConnLogger {
    /// 启动批量刷盘任务
    pub fn start(store: Store, cancel: CancellationToken) -> Self {
        let (tx, rx) = mpsc::channel(QUEUE_CAPACITY);
        tokio::spawn(writer_loop(store, rx, cancel));
        Self { tx }
    }

    /// 记录一条连接日志；队列满时丢弃（打印限频告警，不影响转发）
    pub fn record(&self, entry: ConnLogEntry) {
        if let Err(err) = self.tx.try_send(entry) {
            match err {
                mpsc::error::TrySendError::Full(_) => {
                    tracing::warn!("连接日志队列已满，本条记录已丢弃");
                }
                mpsc::error::TrySendError::Closed(_) => {
                    tracing::debug!("连接日志任务已退出，本条记录已丢弃");
                }
            }
        }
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
    let mut prune_ticker = tokio::time::interval(PRUNE_INTERVAL);
    prune_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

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
            _ = prune_ticker.tick() => {
                prune(&store).await;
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
    match store.prune_connection_logs(before).await {
        Ok(0) => {}
        Ok(removed) => tracing::info!(removed, days, "已清理过期的连接日志"),
        Err(err) => tracing::warn!(error = %err, "清理连接日志失败"),
    }

    // 审计单独按固定保留期清理，不受 `log_retention_days` 影响
    let audit_before = now_ms() - AUDIT_RETENTION_DAYS * 86_400 * 1000;
    match store.prune_audit(audit_before).await {
        Ok(0) => {}
        Ok(removed) => tracing::info!(removed, days = AUDIT_RETENTION_DAYS, "已清理过期审计"),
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
        Ok(removed) => tracing::info!(
            removed,
            keep = crate::store::SNAPSHOT_KEEP,
            days = crate::store::SNAPSHOT_RETENTION_DAYS,
            "已清理过期配置快照"
        ),
        Err(err) => tracing::warn!(error = %err, "清理配置快照失败"),
    }
}

//! 流量聚合采样器：每分钟读一次各隧道计数器，把差值写入分钟 / 小时 / 天三档。
//!
//! **为什么是采样而不是逐连接累加**：字节数与连接数是单调计数器，差值的累加就是
//! 精确总量；采样发生在独立任务里，不碰数据面热路径，也不受连接日志队列丢弃影响。
//! 计数器回退（隧道重建、端口变更、进程重启）按「本期值即当前值」处理，与
//! Prometheus 处理 counter reset 的口径一致。
//!
//! 三档在同一个事务里写入（见 `Store::add_traffic_sample`），因此层间天然一致。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::store::{Store, TrafficDelta, TrafficTier, now_ms};
use crate::tunnel::Supervisor;

/// 采样间隔（秒）
const SAMPLE_SECS: i64 = 60;
/// 保留期清理检查间隔
const PRUNE_INTERVAL: Duration = Duration::from_secs(600);
/// 分钟层默认保留天数
const MINUTE_RETENTION_DAYS: i64 = 3;
/// 小时层默认保留天数
const HOUR_RETENTION_DAYS: i64 = 60;
/// 日层默认保留天数
///
/// 日层是「一年趋势」的唯一来源，清太狠会让跨年对比失效；但不清就会无限增长——
/// 备份文件随之变大、恢复变慢。400 天（约 13 个月）既能做同比，又给了硬上限。
const DAY_RETENTION_DAYS: i64 = 400;
/// 待写增量缓冲上限：DB 持续不可写时避免把内存吃满
const PENDING_MAX: usize = 10_000;

/// 启动采样任务（随 cancel 退出）
pub fn start(store: Store, tunnels: Arc<Supervisor>, cancel: CancellationToken) {
    // 清理独立成任务：大表分批删除可能持续数秒，不能挤占整分采样
    tokio::spawn(prune_loop(store.clone(), cancel.clone()));
    tokio::spawn(async move {
        let mut sampler = Sampler {
            store,
            prev: HashMap::new(),
            pending: HashMap::new(),
        };
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    // 退出前尽量把失败重试队列写完
                    sampler.flush_pending().await;
                    break;
                }
                _ = sleep_to_next_minute() => sampler.sample_once(&tunnels).await,
            }
        }
    });
}

async fn prune_loop(store: Store, cancel: CancellationToken) {
    let mut ticker = tokio::time::interval(PRUNE_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = ticker.tick() => prune_once(&store).await,
        }
    }
}

struct Sampler {
    store: Store,
    /// 每个 (隧道, 客户端) 上一轮的计数值
    prev: HashMap<(i64, i64), Counters>,
    /// 写库失败的增量：按 (桶, 隧道, 客户端) 合并后重试，账目不丢
    pending: HashMap<(i64, i64, i64), TrafficDelta>,
}

#[derive(Debug, Clone, Copy, Default)]
struct Counters {
    conns: u64,
    failed: u64,
    bytes_in: u64,
    bytes_out: u64,
}

impl Sampler {
    async fn sample_once(&mut self, tunnels: &Supervisor) {
        // 采样对齐整分：这一轮差值属于刚刚走完的那一分钟
        // （定时器可能早触发几毫秒，先减 60s 再对齐桶边界，仍落在正确的那一分钟）
        let bucket = crate::store::traffic_floor(now_ms() / 1000 - SAMPLE_SECS, SAMPLE_SECS);
        let stats = tunnels.stats().await;
        let mut seen = HashSet::with_capacity(stats.len());
        for stat in stats {
            let key = (stat.tunnel_id, stat.client_id);
            seen.insert(key);
            let current = Counters {
                conns: stat.total_streams,
                failed: stat.failed,
                bytes_in: stat.bytes_in,
                bytes_out: stat.bytes_out,
            };
            let previous = self.prev.insert(key, current).unwrap_or_default();
            let delta = TrafficDelta {
                conns: counter_delta(current.conns, previous.conns),
                failed: counter_delta(current.failed, previous.failed),
                bytes_in: counter_delta(current.bytes_in, previous.bytes_in),
                bytes_out: counter_delta(current.bytes_out, previous.bytes_out),
            };
            if delta.is_zero() {
                continue;
            }
            if self.pending.len() >= PENDING_MAX {
                tracing::warn!("流量聚合待写缓冲已满，本次增量丢弃");
                continue;
            }
            let slot = self
                .pending
                .entry((bucket, stat.tunnel_id, stat.client_id))
                .or_default();
            slot.conns += delta.conns;
            slot.failed += delta.failed;
            slot.bytes_in += delta.bytes_in;
            slot.bytes_out += delta.bytes_out;
        }
        // 已停止监听（禁用/删除）的隧道不再参与后续差值计算
        self.prev.retain(|key, _| seen.contains(key));
        self.flush_pending().await;
    }

    async fn flush_pending(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let batch: Vec<((i64, i64, i64), TrafficDelta)> = self.pending.drain().collect();
        for ((bucket, tunnel_id, client_id), delta) in batch {
            if let Err(err) = self
                .store
                .add_traffic_sample(bucket, tunnel_id, client_id, delta)
                .await
            {
                if self.pending.len() < PENDING_MAX {
                    self.pending.insert((bucket, tunnel_id, client_id), delta);
                }
                tracing::warn!(
                    tunnel_id,
                    bucket,
                    error = %err,
                    "流量聚合写入失败，增量留待下轮重试"
                );
            }
        }
    }
}

async fn prune_once(store: &Store) {
    let minute_days = store
        .setting_i64("traffic_minute_days", MINUTE_RETENTION_DAYS)
        .await
        .unwrap_or(MINUTE_RETENTION_DAYS)
        .clamp(1, 3_650);
    let hour_days = store
        .setting_i64("traffic_hour_days", HOUR_RETENTION_DAYS)
        .await
        .unwrap_or(HOUR_RETENTION_DAYS)
        .clamp(1, 3_650);
    let day_days = store
        .setting_i64("traffic_day_days", DAY_RETENTION_DAYS)
        .await
        .unwrap_or(DAY_RETENTION_DAYS)
        .clamp(1, 3_650);
    let now = now_ms() / 1000;
    let mut pruned = false;
    for (tier, days) in [
        (TrafficTier::Minute, minute_days),
        (TrafficTier::Hour, hour_days),
        (TrafficTier::Day, day_days),
    ] {
        match store.prune_traffic_tier(tier, now - days * 86_400).await {
            Ok(0) => {}
            Ok(removed) => {
                pruned = true;
                tracing::info!(tier = tier.as_str(), removed, days, "已清理过期流量聚合");
            }
            Err(err) => tracing::warn!(
                tier = tier.as_str(),
                error = %err,
                "清理流量聚合失败"
            ),
        }
    }
    // 日层也进自动清理后，`frl stats purge` 退化为「立刻清一次」的手动入口：
    // 想在 janitor 周期（10 分钟）之前腾出空间时用
    if pruned && let Err(err) = store.wal_checkpoint().await {
        tracing::debug!(error = %err, "WAL checkpoint 失败（不影响清理结果）");
    }
}

/// 计数器差值：回退视为重置，本期值即当前值
fn counter_delta(current: u64, previous: u64) -> u64 {
    if current >= previous {
        current - previous
    } else {
        current
    }
}

/// 睡到下一个整分，保证每个差值正好对应一个分钟桶
async fn sleep_to_next_minute() {
    let now = now_ms();
    let wait = 60_000 - now.rem_euclid(60_000);
    tokio::time::sleep(Duration::from_millis(wait as u64)).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_delta_handles_reset() {
        assert_eq!(counter_delta(120, 100), 20);
        assert_eq!(counter_delta(100, 100), 0);
        // 隧道重建 / 进程重启后计数器回退：按新基线计
        assert_eq!(counter_delta(5, 100), 5);
    }

    #[test]
    fn bucket_alignment() {
        assert_eq!(crate::store::traffic_floor(3_661, 60), 3_660);
        assert_eq!(crate::store::traffic_floor(59, 3_600), 0);
        assert_eq!(crate::store::traffic_floor(86_399, 86_400), 0);
    }
}

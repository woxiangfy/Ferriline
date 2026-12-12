//! 客户端侧统计汇总（`StatsSync`）。
//!
//! 客户端每 30s 上报一次「每隧道开流数与字节数」，这里是服务端内存中的最新值，
//! 供管理面展示使用；会话结束时清除该会话的快照，避免把离线前的数据当成实时值。
//! 服务端自己的字节统计在 `tunnel.rs`，两者在 REST 里并列返回。
//!
//! **按会话归集，不按客户端**：ADR-014 后同一客户端可并行持有多条会话（典型是
//! tcp 族一条 + udp 族一条），客户端侧每条会话各有一份独立的隧道计数表。若像
//! 早先那样以 `client_id` 为键整表覆盖，两条会话的快照会每 30s 互相顶掉，
//! 数字反复跳变且只反映其中一条；任一承载重连后计数归零还会把另一条的健康值
//! 覆盖成 0。因此这里以 `(client_id, session_id)` 为键保存，查询时按隧道求和。

use std::collections::HashMap;
use std::sync::Arc;

use frl_proto::HEALTH_REPORT_STALE_MS as HEALTH_STALE_MS;
use frl_proto::msg::{StatsSync, TunnelStats, health};
use tokio::sync::RwLock;

use crate::store::now_ms;

/// 某客户端某条会话最近一次上报
#[derive(Debug, Clone, serde::Serialize)]
pub struct ClientStats {
    /// 客户端自报的时间（只用于展示，**不参与判定**）
    pub ts: i64,
    /// 服务端收到该上报的时刻：过期与新旧的判定都用它
    ///
    /// 不能用 `ts`：客户端时钟偏几小时就会让一份实时上报永远「过期」，健康直接
    /// 退化成 unknown；反过来时钟超前还会压住后续上报。
    #[serde(skip)]
    pub received_at: i64,
    pub tunnels: Vec<TunnelStats>,
}

/// 统计汇总
#[derive(Clone, Default)]
pub struct StatsHub {
    /// `(client_id, session_id)` → 该会话最近一次快照
    inner: Arc<RwLock<HashMap<(i64, u64), ClientStats>>>,
}

impl StatsHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录一次上报（载荷是该会话的全量快照，直接替换）
    pub async fn report(&self, client_id: i64, session_id: u64, sync: StatsSync) {
        self.report_at(client_id, session_id, sync, now_ms()).await;
    }

    /// 与 [`report`](Self::report) 相同，但显式给出「收到时刻」（测试用来构造过期快照）
    async fn report_at(&self, client_id: i64, session_id: u64, sync: StatsSync, received_at: i64) {
        self.inner.write().await.insert(
            (client_id, session_id),
            ClientStats {
                ts: sync.ts,
                received_at,
                tunnels: sync.per_tunnel,
            },
        );
    }

    /// 某客户端某隧道的实时值：跨该客户端所有在线会话求和
    ///
    /// 每条会话的计数只覆盖自己承载过的流（服务端开流时选路到哪条就记在哪条），
    /// 因此相加就是客户端全局视角；会话已结束时它的快照已被移除，不会重复累计。
    pub async fn for_tunnel(&self, client_id: i64, tunnel_id: i64) -> Option<TunnelStats> {
        let now = now_ms();
        let map = self.inner.read().await;
        let mut merged: Option<Merged> = None;
        for ((cid, sid), stats) in map.iter() {
            if *cid != client_id {
                continue;
            }
            let Some(found) = stats
                .tunnels
                .iter()
                .find(|stat| stat.tunnel_id == tunnel_id)
            else {
                continue;
            };
            match merged.as_mut() {
                Some(acc) => acc.merge(found, stats.received_at, *sid, now),
                None => merged = Some(Merged::new(found, stats.received_at, *sid, now)),
            }
        }
        merged.map(Merged::finish)
    }

    /// 一次性取出「全部客户端 × 全部隧道」的合并值，供列表页使用
    ///
    /// 列表页逐行调 `for_tunnel` 是「每隧道一次加锁 + 一次线性扫描」，
    /// 上千条隧道时会退化成 O(T²)；这里只取一次读锁、扫一遍。
    pub async fn snapshot_all(&self) -> HashMap<(i64, i64), TunnelStats> {
        let now = now_ms();
        let map = self.inner.read().await;
        let mut merged: HashMap<(i64, i64), Merged> = HashMap::new();
        for ((client_id, sid), stats) in map.iter() {
            for found in &stats.tunnels {
                match merged.get_mut(&(*client_id, found.tunnel_id)) {
                    Some(acc) => acc.merge(found, stats.received_at, *sid, now),
                    None => {
                        merged.insert(
                            (*client_id, found.tunnel_id),
                            Merged::new(found, stats.received_at, *sid, now),
                        );
                    }
                }
            }
        }
        merged
            .into_iter()
            .map(|(key, acc)| (key, acc.finish()))
            .collect()
    }

    /// 会话结束时清除它自己的快照（其它会话的统计不受影响）
    pub async fn remove_session(&self, client_id: i64, session_id: u64) {
        self.inner.write().await.remove(&(client_id, session_id));
    }
}

/// 跨会话合并的中间态
///
/// 计数相加，**健康不能相加**：它是「最新一份非过期证据」，所以单独记下胜出那份的
/// 时间戳。把先遍历到的那条当成结论，两条会话（tcp 族 + udp 族）会按哈希顺序随机
/// 给出不同答案。
struct Merged {
    stats: TunnelStats,
    /// 当前 `health` 来自哪一次上报（服务端接收时刻）；`i64::MIN` 表示还没有有效证据
    health_ts: i64,
    /// 同一毫秒到达时的决胜键（会话 id 大者胜），保证结果确定、不随遍历顺序变化
    health_session: u64,
}

impl Merged {
    fn new(found: &TunnelStats, received_at: i64, session_id: u64, now: i64) -> Self {
        let mut merged = Self {
            stats: TunnelStats {
                health: health::UNKNOWN,
                ..found.clone()
            },
            health_ts: i64::MIN,
            health_session: 0,
        };
        merged.take_health(found.health, received_at, session_id, now);
        merged
    }

    fn merge(&mut self, found: &TunnelStats, received_at: i64, session_id: u64, now: i64) {
        self.stats.open_streams = self.stats.open_streams.saturating_add(found.open_streams);
        self.stats.bytes_in = self.stats.bytes_in.saturating_add(found.bytes_in);
        self.stats.bytes_out = self.stats.bytes_out.saturating_add(found.bytes_out);
        self.take_health(found.health, received_at, session_id, now);
    }

    /// 采信一份健康值：只认未过期、且「收到时刻」不早于现有证据的那一份
    ///
    /// 同一毫秒内到达的两份上报（两条会话几乎同时发）用会话 id 定序：否则结果会
    /// 取决于 `HashMap` 的遍历顺序，同一次查询两次调用可能给出不同答案。
    ///
    /// `unknown` 不是证据，直接跳过：主备选路下备用会话永远分不到流、恒报 `unknown`，
    /// 若让它参与「最新一份」的竞争，会在展示口径上把主会话的 `up` / `down` 抹掉。
    /// 所有会话都没有 `up` / `down` 时，结果自然就是初始的 `unknown`。
    fn take_health(&mut self, state: u8, received_at: i64, session_id: u64, now: i64) {
        if now.saturating_sub(received_at) > HEALTH_STALE_MS {
            return;
        }
        if state == health::UNKNOWN {
            return;
        }
        if (received_at, session_id) >= (self.health_ts, self.health_session) {
            self.stats.health = state;
            self.health_ts = received_at;
            self.health_session = session_id;
        }
    }

    fn finish(self) -> TunnelStats {
        self.stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(ts: i64, tunnels: &[(i64, u32, u64, u64)]) -> StatsSync {
        StatsSync {
            ts,
            per_tunnel: tunnels
                .iter()
                .map(|(tunnel_id, open, bytes_in, bytes_out)| TunnelStats {
                    tunnel_id: *tunnel_id,
                    open_streams: *open,
                    bytes_in: *bytes_in,
                    bytes_out: *bytes_out,
                    health: health::UNKNOWN,
                })
                .collect(),
        }
    }

    fn report(ts: i64, tunnel_id: i64, value: u8) -> StatsSync {
        StatsSync {
            ts,
            per_tunnel: vec![TunnelStats {
                tunnel_id,
                open_streams: 0,
                bytes_in: 0,
                bytes_out: 0,
                health: value,
            }],
        }
    }

    #[tokio::test]
    async fn report_replaces_snapshot() {
        let hub = StatsHub::new();
        hub.report(1, 10, snapshot(10, &[(7, 2, 100, 200)])).await;
        let stat = hub.for_tunnel(1, 7).await.unwrap();
        assert_eq!(stat.open_streams, 2);
        assert_eq!(stat.bytes_out, 200);

        // 第二次上报是快照，旧的隧道条目不应残留
        hub.report(1, 10, snapshot(20, &[])).await;
        assert!(hub.for_tunnel(1, 7).await.is_none());

        hub.remove_session(1, 10).await;
        assert!(hub.for_tunnel(1, 7).await.is_none());
    }

    /// 回归：多会话必须求和，单条会话结束只移除自己那份
    ///
    /// 早先以 `client_id` 为键整表覆盖：tcp 族与 quic 族的快照每 30s 互相顶掉，
    /// 重连后归零的快照还会覆盖另一条会话的健康累计值。
    #[tokio::test]
    async fn sums_sessions_and_removes_them_individually() {
        let hub = StatsHub::new();
        hub.report(1, 10, snapshot(10, &[(7, 1, 100, 200)])).await;
        hub.report(1, 11, snapshot(11, &[(7, 2, 50, 60)])).await;

        let merged = hub.for_tunnel(1, 7).await.unwrap();
        assert_eq!(merged.open_streams, 3);
        assert_eq!(merged.bytes_in, 150);
        assert_eq!(merged.bytes_out, 260);

        // 一条会话结束：只减掉它的部分，另一条继续可见
        hub.remove_session(1, 10).await;
        let merged = hub.for_tunnel(1, 7).await.unwrap();
        assert_eq!(merged.open_streams, 2);
        assert_eq!(merged.bytes_in, 50);
        assert_eq!(merged.bytes_out, 60);

        hub.remove_session(1, 11).await;
        assert!(hub.for_tunnel(1, 7).await.is_none());
    }

    /// 一次性快照与逐条查询必须给出同样的合并结果
    #[tokio::test]
    async fn snapshot_all_matches_for_tunnel() {
        let hub = StatsHub::new();
        hub.report(1, 10, snapshot(10, &[(7, 1, 100, 200), (8, 0, 1, 2)]))
            .await;
        hub.report(1, 11, snapshot(11, &[(7, 2, 50, 60)])).await;
        hub.report(2, 10, snapshot(10, &[(7, 5, 500, 500)])).await;

        let all = hub.snapshot_all().await;
        assert_eq!(all.len(), 3, "每个 (客户端, 隧道) 只出现一条");
        for (client_id, tunnel_id) in [(1, 7), (1, 8), (2, 7)] {
            let single = hub.for_tunnel(client_id, tunnel_id).await.unwrap();
            let merged = all.get(&(client_id, tunnel_id)).unwrap();
            assert_eq!(merged.open_streams, single.open_streams);
            assert_eq!(merged.bytes_in, single.bytes_in);
            assert_eq!(merged.bytes_out, single.bytes_out);
        }
    }

    /// 不同客户端同 id 隧道不能互相串台
    #[tokio::test]
    async fn keeps_clients_isolated() {
        let hub = StatsHub::new();
        hub.report(1, 10, snapshot(10, &[(7, 1, 100, 200)])).await;
        hub.report(2, 10, snapshot(10, &[(7, 9, 900, 900)])).await;
        assert_eq!(hub.for_tunnel(1, 7).await.unwrap().bytes_in, 100);
        assert_eq!(hub.for_tunnel(2, 7).await.unwrap().bytes_in, 900);
    }

    /// 健康跨会话取「最新一份非过期证据」，不能相加、也不能按遍历顺序随机
    #[tokio::test]
    async fn health_picks_newest_fresh_report() {
        let hub = StatsHub::new();
        let now = now_ms();
        hub.report_at(1, 10, report(now, 7, health::DOWN), now - 5_000)
            .await;
        hub.report_at(1, 11, report(now, 7, health::UP), now).await;
        assert_eq!(hub.for_tunnel(1, 7).await.unwrap().health, health::UP);

        // 更新的那份说 down，就采信 down
        hub.report_at(1, 11, report(now, 7, health::DOWN), now + 1)
            .await;
        assert_eq!(hub.for_tunnel(1, 7).await.unwrap().health, health::DOWN);
    }

    /// 客户端的 `ts` 只做展示：判定必须用服务端收到时刻，否则时钟偏几小时就会
    /// 把一份实时上报当成过期（或永久压制后续上报）
    #[tokio::test]
    async fn client_clock_skew_does_not_affect_health() {
        let hub = StatsHub::new();
        let now = now_ms();
        // 客户端时钟慢了 6 小时，但上报是刚刚收到的
        hub.report(1, 10, report(now - 6 * 3_600_000, 7, health::DOWN))
            .await;
        assert_eq!(hub.for_tunnel(1, 7).await.unwrap().health, health::DOWN);
        // 客户端时钟快了 6 小时也不能把另一条会话的实时结论压住
        hub.report(1, 11, report(now + 6 * 3_600_000, 7, health::UP))
            .await;
        assert_eq!(hub.for_tunnel(1, 7).await.unwrap().health, health::UP);
    }

    /// 主备拓扑下备会话恒报 `unknown`，不能把主会话的结论挤掉（展示口径与闸门一致）
    #[tokio::test]
    async fn standby_unknown_does_not_hide_evidence() {
        let hub = StatsHub::new();
        let now = now_ms();
        hub.report_at(1, 10, report(now, 7, health::DOWN), now - 5_000)
            .await;
        // 备用会话的 unknown 更晚到达，也不能覆盖 down
        hub.report_at(1, 11, report(now, 7, health::UNKNOWN), now)
            .await;
        assert_eq!(hub.for_tunnel(1, 7).await.unwrap().health, health::DOWN);
        assert_eq!(
            hub.snapshot_all().await[&(1, 7)].health,
            health::DOWN,
            "列表页与单查口径必须一致"
        );

        // 全部会话都说 unknown 时，结论才是 unknown
        let only_unknown = StatsHub::new();
        only_unknown
            .report_at(1, 10, report(now, 7, health::UNKNOWN), now)
            .await;
        assert_eq!(
            only_unknown.for_tunnel(1, 7).await.unwrap().health,
            health::UNKNOWN
        );
    }

    /// 超过两个上报周期（60s）没更新的快照不能继续冒充实时健康值
    #[tokio::test]
    async fn expired_health_falls_back_to_unknown() {
        let hub = StatsHub::new();
        let now = now_ms();
        hub.report_at(
            1,
            10,
            report(now, 7, health::UP),
            now - HEALTH_STALE_MS - 1_000,
        )
        .await;
        let stat = hub.for_tunnel(1, 7).await.unwrap();
        assert_eq!(stat.health, health::UNKNOWN);
        // 计数仍然可用，只是健康不敢下结论
        assert_eq!(stat.open_streams, 0);
        assert_eq!(
            hub.snapshot_all().await[&(1, 7)].health,
            health::UNKNOWN,
            "列表页与单查口径必须一致"
        );
    }
}

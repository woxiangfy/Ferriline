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

use frl_proto::msg::{StatsSync, TunnelStats};
use tokio::sync::RwLock;

/// 某客户端某条会话最近一次上报
#[derive(Debug, Clone, serde::Serialize)]
pub struct ClientStats {
    pub ts: i64,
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
        self.inner.write().await.insert(
            (client_id, session_id),
            ClientStats {
                ts: sync.ts,
                tunnels: sync.per_tunnel,
            },
        );
    }

    /// 某客户端某隧道的实时值：跨该客户端所有在线会话求和
    ///
    /// 每条会话的计数只覆盖自己承载过的流（服务端开流时选路到哪条就记在哪条），
    /// 因此相加就是客户端全局视角；会话已结束时它的快照已被移除，不会重复累计。
    pub async fn for_tunnel(&self, client_id: i64, tunnel_id: i64) -> Option<TunnelStats> {
        let map = self.inner.read().await;
        let mut merged: Option<TunnelStats> = None;
        for ((cid, _), stats) in map.iter() {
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
                Some(acc) => merge_into(acc, found),
                None => merged = Some(found.clone()),
            }
        }
        merged
    }

    /// 一次性取出「全部客户端 × 全部隧道」的合并值，供列表页使用
    ///
    /// 列表页逐行调 `for_tunnel` 是「每隧道一次加锁 + 一次线性扫描」，
    /// 上千条隧道时会退化成 O(T²)；这里只取一次读锁、扫一遍。
    pub async fn snapshot_all(&self) -> HashMap<(i64, i64), TunnelStats> {
        let map = self.inner.read().await;
        let mut merged: HashMap<(i64, i64), TunnelStats> = HashMap::new();
        for ((client_id, _), stats) in map.iter() {
            for found in &stats.tunnels {
                match merged.get_mut(&(*client_id, found.tunnel_id)) {
                    Some(acc) => merge_into(acc, found),
                    None => {
                        merged.insert((*client_id, found.tunnel_id), found.clone());
                    }
                }
            }
        }
        merged
    }

    /// 会话结束时清除它自己的快照（其它会话的统计不受影响）
    pub async fn remove_session(&self, client_id: i64, session_id: u64) {
        self.inner.write().await.remove(&(client_id, session_id));
    }
}

/// 跨会话合并：开流数相加、双向字节相加
fn merge_into(acc: &mut TunnelStats, found: &TunnelStats) {
    acc.open_streams = acc.open_streams.saturating_add(found.open_streams);
    acc.bytes_in = acc.bytes_in.saturating_add(found.bytes_in);
    acc.bytes_out = acc.bytes_out.saturating_add(found.bytes_out);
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
                })
                .collect(),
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
}

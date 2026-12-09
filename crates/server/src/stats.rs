//! 客户端侧统计汇总（`StatsSync`）。
//!
//! 客户端每 30s 上报一次「每隧道开流数与字节数」，这里是服务端内存中的最新值，
//! 供管理面展示使用；会话结束时清除，避免把离线前的数据当成实时值。
//! 服务端自己的字节统计在 `tunnel.rs`，两者在 REST 里并列返回。

use std::collections::HashMap;
use std::sync::Arc;

use frl_proto::msg::{StatsSync, TunnelStats};
use tokio::sync::RwLock;

/// 某客户端最近一次上报
#[derive(Debug, Clone, serde::Serialize)]
pub struct ClientStats {
    pub ts: i64,
    pub tunnels: Vec<TunnelStats>,
}

/// 统计汇总
#[derive(Clone, Default)]
pub struct StatsHub {
    inner: Arc<RwLock<HashMap<i64, ClientStats>>>,
}

impl StatsHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录一次上报（载荷是客户端全量快照，直接替换）
    pub async fn report(&self, client_id: i64, sync: StatsSync) {
        self.inner.write().await.insert(
            client_id,
            ClientStats {
                ts: sync.ts,
                tunnels: sync.per_tunnel,
            },
        );
    }

    /// 某客户端某隧道的最近一次上报
    pub async fn for_tunnel(&self, client_id: i64, tunnel_id: i64) -> Option<TunnelStats> {
        self.inner
            .read()
            .await
            .get(&client_id)?
            .tunnels
            .iter()
            .find(|stat| stat.tunnel_id == tunnel_id)
            .cloned()
    }

    /// 会话结束时清除
    pub async fn remove_client(&self, client_id: i64) {
        self.inner.write().await.remove(&client_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn report_replaces_snapshot() {
        let hub = StatsHub::new();
        hub.report(
            1,
            StatsSync {
                ts: 10,
                per_tunnel: vec![TunnelStats {
                    tunnel_id: 7,
                    open_streams: 2,
                    bytes_in: 100,
                    bytes_out: 200,
                }],
            },
        )
        .await;
        let stat = hub.for_tunnel(1, 7).await.unwrap();
        assert_eq!(stat.open_streams, 2);
        assert_eq!(stat.bytes_out, 200);

        // 第二次上报是快照，旧的隧道条目不应残留
        hub.report(
            1,
            StatsSync {
                ts: 20,
                per_tunnel: Vec::new(),
            },
        )
        .await;
        assert!(hub.for_tunnel(1, 7).await.is_none());

        hub.remove_client(1).await;
        assert!(hub.for_tunnel(1, 7).await.is_none());
    }
}

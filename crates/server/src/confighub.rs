//! 配置快照与下发：隧道变更、策略变更都从这里走。
//!
//! 从 `Supervisor` 里拆出来，是因为「谁在被监听」与「谁需要收到新配置」是两件事：
//! 管理面改策略时只关心推送，不应依赖隧道监听器的内部状态。

use std::sync::Arc;

use anyhow::Result;
use frl_proto::msg::{ConfigSync, PolicyView};

use crate::client_policy::ClientPolicy;
use crate::registry::Registry;
use crate::security::Security;
use crate::store::Store;

/// 配置版本号 + 快照构造 + 推送
///
/// 本体无内存状态：版本号落库、快照每次现查现拼，clone 共享同一
/// store / registry / security，因此多处各自 `new` 等价。
/// 若将来引入缓存、订阅者等内态，必须改为 `main.rs` 构造单实例后注入两处。
#[derive(Clone)]
pub struct ConfigHub {
    store: Store,
    registry: Registry,
    security: Arc<Security>,
}

impl ConfigHub {
    pub fn new(store: Store, registry: Registry, security: Arc<Security>) -> Self {
        Self {
            store,
            registry,
            security,
        }
    }

    /// 单客户端策略变更：递增版本号并只给该客户端推送快照
    ///
    /// 与隧道变更不同，策略只影响一个客户端，广播给所有人既浪费又会制造无关的
    /// revision 抖动；但 revision 必须递增，否则 客户端日志无法对齐「策略已应用」。
    ///
    /// `actor` 进配置快照：出问题时「这条快照是谁改的」是最先被问到的信息。
    pub async fn push_client(&self, client_id: i64, actor: &str) -> Result<()> {
        let revision = self.store.record_config(actor, "client policy").await?;
        let sync = self.snapshot(client_id, revision).await?;
        if !self.registry.push_config(client_id, sync).await {
            tracing::debug!(client_id, "策略推送失败（会话已结束），下次接入生效");
        }
        tracing::info!(client_id, revision, "客户端策略已下发");
        Ok(())
    }

    /// 递增配置版本号并把全量快照推给每个在线客户端
    pub async fn broadcast(&self, actor: &str) -> Result<()> {
        let revision = self.store.record_config(actor, "tunnels").await?;
        for client_id in self.registry.client_ids().await {
            let sync = self.snapshot(client_id, revision).await?;
            if !self.registry.push_config(client_id, sync).await {
                tracing::debug!(
                    client_id,
                    "配置推送失败（会话已结束），下次接入会带来最新快照"
                );
            }
        }
        tracing::info!(revision, "配置已变更，版本号递增并推送给在线客户端");
        Ok(())
    }

    /// 构造某客户端的全量配置快照
    pub async fn snapshot(&self, client_id: i64, revision: i64) -> Result<ConfigSync> {
        let tunnels = self.store.tunnel_defs(client_id).await?;
        // 策略解析失败不应打断数据面：这里只用于展示与下发，准入已在握手中判过
        let policy = match self.store.client_by_id(client_id).await? {
            Some(client) => ClientPolicy::parse(&client.policy_json).unwrap_or_default(),
            None => ClientPolicy::default(),
        };
        let global_max = self.security.current().settings.max_streams_per_client;
        Ok(ConfigSync {
            revision,
            tunnels,
            policy: PolicyView {
                max_streams: policy.effective_max_streams(global_max),
                allowed_kinds: policy.allowed_kinds.clone(),
                target_allowlist: policy.target_allowlist,
            },
        })
    }
}

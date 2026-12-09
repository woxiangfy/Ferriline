//! 本地隧道表与计数（随 `ConfigSync` 全量替换，按 id 保留计数句柄）。

use super::*;

/// 单条隧道的本地计数（用于 `StatsSync` 上报）
#[derive(Debug, Default)]
pub(super) struct TunnelCounters {
    pub(super) open: AtomicUsize,
    pub(super) bytes_in: AtomicU64,
    pub(super) bytes_out: AtomicU64,
}

/// 本地隧道条目：定义 + 计数
#[derive(Clone)]
pub(super) struct TunnelEntry {
    pub(super) def: TunnelDef,
    pub(super) counters: Arc<TunnelCounters>,
}

/// 本地隧道表：`tunnel_id -> 条目`，随 `ConfigSync` 全量替换
///
/// 替换时按 id 保留计数句柄，避免每次配置推送都把累计字节清零。
#[derive(Clone, Default)]
pub(super) struct TunnelTable {
    pub(super) inner: Arc<RwLock<HashMap<u32, TunnelEntry>>>,
    /// 服务端下发的策略（目标白名单 / 允许的类型），数据面强制执行
    pub(super) policy: Arc<RwLock<PolicyView>>,
}

impl TunnelTable {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// 更新策略视图
    pub(super) async fn set_policy(&self, policy: &PolicyView) {
        *self.policy.write().await = policy.clone();
    }

    /// 目标是否被策略允许（空白名单 = 不限制）
    pub(super) async fn target_allowed(&self, host: &str, port: u16) -> bool {
        let policy = self.policy.read().await;
        match frl_proto::rule::target_allowed(&policy.target_allowlist, host, port) {
            Ok(allowed) => allowed,
            Err(err) => {
                // 规则非法时拒绝，不静默放行
                tracing::warn!(error = %err, "目标白名单规则非法，拒绝该目标");
                false
            }
        }
    }

    /// 隧道类型是否被策略允许
    pub(super) async fn kind_allowed(&self, kind: &str) -> bool {
        let policy = self.policy.read().await;
        policy.allowed_kinds.is_empty() || policy.allowed_kinds.iter().any(|item| item == kind)
    }

    /// 用服务端下发的全量快照替换本地表（已禁用的条目不进数据面）
    pub(super) async fn replace(&self, defs: &[TunnelDef]) {
        let mut current = self.inner.write().await;
        let mut next = HashMap::with_capacity(defs.len());
        for def in defs {
            if !def.enabled {
                continue;
            }
            match u32::try_from(def.id) {
                Ok(id) => {
                    let counters = current
                        .get(&id)
                        .map(|entry| Arc::clone(&entry.counters))
                        .unwrap_or_default();
                    next.insert(
                        id,
                        TunnelEntry {
                            def: def.clone(),
                            counters,
                        },
                    );
                }
                Err(_) => tracing::warn!(tunnel_id = def.id, "隧道 id 超出 u32 范围，已忽略"),
            }
        }
        tracing::info!(tunnels = next.len(), "本地隧道表已更新");
        *current = next;
    }

    pub(super) async fn get(&self, tunnel_id: u32) -> Option<TunnelEntry> {
        self.inner.read().await.get(&tunnel_id).cloned()
    }

    /// 当前统计快照（供 `StatsSync` 上报）
    pub(super) async fn snapshot(&self) -> Vec<TunnelStats> {
        self.inner
            .read()
            .await
            .iter()
            .map(|(id, entry)| TunnelStats {
                tunnel_id: *id as i64,
                open_streams: entry.counters.open.load(Ordering::Relaxed) as u32,
                bytes_in: entry.counters.bytes_in.load(Ordering::Relaxed),
                bytes_out: entry.counters.bytes_out.load(Ordering::Relaxed),
            })
            .collect()
    }
}

/// 在途流计数：随转发任务结束自动减一
pub(super) struct StreamGuard(Arc<TunnelCounters>);

impl StreamGuard {
    pub(super) fn new(counters: Arc<TunnelCounters>) -> Self {
        counters.open.fetch_add(1, Ordering::Relaxed);
        Self(counters)
    }
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::Relaxed);
    }
}

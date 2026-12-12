//! 本地隧道表与计数（随 `ConfigSync` 全量替换，按 id 保留计数句柄）。

use frl_proto::msg::health;

use super::*;

/// 连续多少次真实连接失败判定 `down`（中间成功一次即清零）
///
/// 与协议层同源：服务端本机转发（`server/tunnel/local.rs`）用的是同一个阈值。
const HEALTH_FAIL_THRESHOLD: u32 = frl_proto::HEALTH_FAIL_THRESHOLD;
/// `down` 之后多久没有新证据退回 `unknown`
///
/// 不许长期保持 `down`：`down` 期间服务端会快速拒绝新连接，而客户端的证据只来自
/// 真实连接——不放行就永远没有新证据，隧道会永久卡死。90s 后退回未知，让下一条
/// 真实连接重新判定；服务端在「最后一条 `down` 上报」之后 60s 过期，所以目标恢复
/// 到重新放行约 2 分钟（最坏 2.5 分钟）。
///
/// 不再设得更短：目标真死时，每个窗口都会有一条真实连接等满 `CONNECT_TIMEOUT`
/// （10s），窗口越短，用户撞上「慢失败」的概率越高，而恢复速度的提升很有限。
const HEALTH_STALE_MS: i64 = 90 * 1000;

/// 单条隧道的本地计数（用于 `StatsSync` 上报）
#[derive(Debug, Default)]
pub(super) struct TunnelCounters {
    pub(super) open: AtomicUsize,
    pub(super) bytes_in: AtomicU64,
    pub(super) bytes_out: AtomicU64,
    /// 目标健康状态（`frl_proto::msg::health::*`），只由真实数据连接驱动
    health: AtomicU8,
    /// 连续 `connect` 失败次数（成功一次清零）
    connect_failures: AtomicU32,
    /// 健康状态最近一次变化的时间（ms），用于 `down` 的惰性过期
    health_changed_at: AtomicI64,
}

impl TunnelCounters {
    /// 真实连接成功：这是最可靠的「目标可达」证据
    fn note_connect_ok(&self) -> bool {
        self.connect_failures.store(0, Ordering::Relaxed);
        self.set_health(health::UP)
    }

    /// 真实连接失败（只认拒绝 / 不可达 / 超时）：连续 [`HEALTH_FAIL_THRESHOLD`] 次判 `down`
    fn note_connect_fail(&self) -> bool {
        let failures = self.connect_failures.fetch_add(1, Ordering::Relaxed) + 1;
        if failures < HEALTH_FAIL_THRESHOLD {
            return false;
        }
        self.set_health(health::DOWN)
    }

    /// 写入状态，返回「是否真的变化」（调用方据此决定要不要立即补发一次上报）
    fn set_health(&self, next: u8) -> bool {
        if self.health.swap(next, Ordering::Relaxed) == next {
            return false;
        }
        self.health_changed_at.store(now_ms(), Ordering::Relaxed);
        true
    }

    /// 当前应上报的健康值
    ///
    /// `down` 超过 [`HEALTH_STALE_MS`] 没有新证据就退回 `unknown`。回退要真的落状态
    /// （而不是只在读取时假装），否则下一次失败会因「状态没变」而不再触发补发。
    /// 过期是在 [`TunnelTable::snapshot`] 拼快照时判定的，所以 `unknown` 会随这一次
    /// 上报直接发出去，不需要额外再补一条。
    fn health_now(&self) -> u8 {
        let state = self.health.load(Ordering::Relaxed);
        if state == health::DOWN
            && now_ms().saturating_sub(self.health_changed_at.load(Ordering::Relaxed))
                >= HEALTH_STALE_MS
        {
            self.set_health(health::UNKNOWN);
            return health::UNKNOWN;
        }
        state
    }

    /// 目标变了：旧目标的结论对新目标无效，退回 `unknown` 并清零失败计数
    fn reset_health(&self) {
        self.connect_failures.store(0, Ordering::Relaxed);
        self.set_health(health::UNKNOWN);
    }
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
#[derive(Clone)]
pub(super) struct TunnelTable {
    pub(super) inner: Arc<RwLock<HashMap<u32, TunnelEntry>>>,
    /// 服务端下发的策略（目标白名单 / 允许的类型），数据面强制执行
    pub(super) policy: Arc<RwLock<PolicyView>>,
    /// 健康状态变化信号：数据面发现状态变了就往这里丢一个标记，
    /// 控制面收到后立即补发一次 `StatsSync`（满则丢，30s 周期上报兜底）
    health_tx: mpsc::Sender<()>,
}

impl TunnelTable {
    /// 建表并返回健康信号接收端（交给控制面 `ready_loop`）
    pub(super) fn new() -> (Self, mpsc::Receiver<()>) {
        let (health_tx, health_rx) = mpsc::channel(1);
        let table = Self {
            inner: Arc::default(),
            policy: Arc::default(),
            health_tx,
        };
        (table, health_rx)
    }

    /// 数据面发现健康状态变化
    pub(super) fn notify_health_change(&self) {
        let _ = self.health_tx.try_send(());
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
        let mut health_reset = false;
        for def in defs {
            if !def.enabled {
                continue;
            }
            match u32::try_from(def.id) {
                Ok(id) => {
                    let (counters, target_moved) = match current.get(&id) {
                        Some(entry) => (
                            Arc::clone(&entry.counters),
                            entry.def.target_host != def.target_host
                                || entry.def.target_port != def.target_port,
                        ),
                        None => (Arc::default(), false),
                    };
                    // 目标换了，旧目标的健康结论对新目标无效：退回 unknown，让下一条
                    // 真实连接重判。不复位的话「旧目标已死 + 新目标可用」会卡在服务端
                    // 的快速拒绝里，最长要等 down 自然过期。
                    if target_moved {
                        counters.reset_health();
                        health_reset = true;
                        tracing::debug!(
                            tunnel_id = id,
                            target = %format!("{}:{}", def.target_host, def.target_port),
                            "隧道目标已变更，健康状态退回 unknown 重新判定"
                        );
                    }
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
        drop(current);
        if health_reset {
            // 让服务端尽快看到 unknown，别等它按旧结论继续快速拒绝
            self.notify_health_change();
        }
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
                health: entry.counters.health_now(),
            })
            .collect()
    }
}

/// 记录一次「连目标」的结果并通知控制面
///
/// 只有数据面才拿得到真实连接的成败，所以判定放在这里；`table` 负责把「状态变了」
/// 转成一次即时上报。
pub(super) fn note_connect_ok(entry: &TunnelEntry, table: &TunnelTable) {
    if entry.counters.note_connect_ok() {
        table.notify_health_change();
    }
}

/// 记录一次「连目标失败」；调用方保证传入的失败属于网络层证据
pub(super) fn note_connect_fail(entry: &TunnelEntry, table: &TunnelTable) {
    if entry.counters.note_connect_fail() {
        table.notify_health_change();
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

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> TunnelEntry {
        TunnelEntry {
            def: TunnelDef {
                id: 7,
                kind: "tcp".into(),
                target_host: "127.0.0.1".into(),
                target_port: 1,
                enabled: true,
                proxy_proto: "none".into(),
            },
            counters: Arc::default(),
        }
    }

    /// 从未连接 = unknown；一次成功 = up；连续两次失败 = down；再成功 = up
    #[tokio::test]
    async fn health_follows_real_connect_evidence() {
        let (table, _rx) = TunnelTable::new();
        let entry = entry();
        assert_eq!(entry.counters.health_now(), health::UNKNOWN);

        note_connect_ok(&entry, &table);
        assert_eq!(entry.counters.health_now(), health::UP);

        note_connect_fail(&entry, &table);
        assert_eq!(
            entry.counters.health_now(),
            health::UP,
            "单次失败不该立刻判死"
        );
        note_connect_fail(&entry, &table);
        assert_eq!(entry.counters.health_now(), health::DOWN);

        note_connect_ok(&entry, &table);
        assert_eq!(entry.counters.health_now(), health::UP);
    }

    /// 状态变化必须打扰控制面一次，且同状态重复上报不重复打扰
    #[tokio::test]
    async fn health_change_notifies_control_plane() {
        let (table, mut rx) = TunnelTable::new();
        let entry = entry();

        note_connect_ok(&entry, &table);
        assert!(rx.try_recv().is_ok(), "状态变化应触发一次补发");
        note_connect_ok(&entry, &table);
        assert!(rx.try_recv().is_err(), "状态没变不应重复补发");
    }

    /// down 长期没有新证据必须退回 unknown，否则隧道会被永久快速拒绝
    #[tokio::test]
    async fn down_expires_to_unknown() {
        let entry = entry();
        let counters = &entry.counters;
        counters.set_health(health::DOWN);
        counters
            .health_changed_at
            .store(now_ms() - HEALTH_STALE_MS - 1, Ordering::Relaxed);
        assert_eq!(counters.health_now(), health::UNKNOWN);
        // 回退是真实状态变更：后续失败可以再次触发 down 与补发
        assert!(!counters.note_connect_fail());
        assert!(counters.note_connect_fail());
        assert_eq!(counters.health_now(), health::DOWN);
    }

    /// 快照要带上健康值，否则服务端永远只能看到 unknown
    #[tokio::test]
    async fn snapshot_carries_health() {
        let (table, _rx) = TunnelTable::new();
        table.replace(&[entry().def.clone()]).await;
        let ids: Vec<i64> = table.snapshot().await.iter().map(|s| s.tunnel_id).collect();
        assert_eq!(ids, vec![7]);
        assert_eq!(table.snapshot().await[0].health, health::UNKNOWN);
    }

    /// 目标变更必须把健康退回 unknown 并立刻补发：否则服务端会按旧目标的结论
    /// 继续快速拒绝，而快速拒绝让客户端拿不到新证据，最长卡一个过期窗口
    #[tokio::test]
    async fn target_change_resets_health_and_notifies() {
        let (table, mut rx) = TunnelTable::new();
        let mut def = entry().def;
        table.replace(&[def.clone()]).await;
        let live = table.get(7).await.unwrap();
        note_connect_ok(&live, &table);
        assert_eq!(live.counters.health_now(), health::UP);
        assert!(rx.try_recv().is_ok(), "先消费掉 up 的那次通知");

        // 只改目标端口，也算「换了一个目标」
        def.target_port = 2;
        table.replace(&[def]).await;
        let live = table.get(7).await.unwrap();
        assert_eq!(live.counters.health_now(), health::UNKNOWN);
        assert!(rx.try_recv().is_ok(), "目标变更要立刻补发一次");
    }
}

//! 本地隧道表与计数（随 `ConfigSync` 全量替换，按 id 保留计数句柄）。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex as StdMutex;
use std::sync::RwLock as StdRwLock;
use std::time::{Duration, Instant};

use frl_proto::msg::health;
use frl_proto::rule::TargetRule;

use super::*;

/// DNS 解析缓存有效期
const DNS_TTL: Duration = Duration::from_secs(30);
/// DNS 缓存条目上限（超过时先清过期项，仍满则整体清空）
const DNS_CACHE_MAX: usize = 256;

/// 服务端下发的策略（预编译：目标白名单在配置到达时解析一次）
pub(super) struct CompiledPolicy {
    allowed_kinds: Vec<String>,
    /// 目标白名单：`Ok(空)` = 不限；`Ok(规则)` = 任一命中；`Err` = 规则非法（全部拒绝）
    target_rules: Result<Vec<TargetRule>, String>,
}

impl CompiledPolicy {
    fn compile(policy: &PolicyView) -> Self {
        let target_rules = if policy.target_allowlist.is_empty() {
            Ok(Vec::new())
        } else {
            let parsed: Result<Vec<TargetRule>, String> = policy
                .target_allowlist
                .iter()
                .map(|rule| TargetRule::parse(rule))
                .collect();
            if let Err(err) = &parsed {
                // 只在配置到达时告警一次：早先逐流解析 + 逐流 warn，异常配置下就是
                // 日志放大器，每条新连接都重复打一行
                tracing::warn!(error = %err, "目标白名单规则非法，客户端将拒绝全部目标");
            }
            parsed
        };
        Self {
            allowed_kinds: policy.allowed_kinds.clone(),
            target_rules,
        }
    }

    pub(super) fn target_allowed(&self, host: &str, port: u16) -> bool {
        match &self.target_rules {
            Ok(rules) if rules.is_empty() => true,
            Ok(rules) => rules.iter().any(|rule| rule.matches(host, port)),
            // 规则非法时拒绝，不静默放行
            Err(_) => false,
        }
    }

    pub(super) fn kind_allowed(&self, kind: &str) -> bool {
        self.allowed_kinds.is_empty() || self.allowed_kinds.iter().any(|item| item == kind)
    }
}

/// 目标地址解析缓存（`host:port → SocketAddr 列表`，带 TTL）
///
/// 早先每条新数据流都 `TcpStream::connect("host:port")`，等于逐连接查一次系统
/// 解析器：首包延迟随 DNS 抖动，还会给解析器制造额外压力。缓存解析结果后同目标
/// 的连接直接复用 `SocketAddr`；解析失败不缓存，下次连接会重试。
struct DnsCache {
    entries: StdMutex<HashMap<(String, u16), DnsEntry>>,
}

struct DnsEntry {
    addrs: Arc<[SocketAddr]>,
    expires_at: Instant,
}

impl DnsCache {
    fn new() -> Self {
        Self {
            entries: StdMutex::new(HashMap::new()),
        }
    }

    async fn resolve(&self, host: &str, port: u16) -> std::io::Result<Arc<[SocketAddr]>> {
        let key = (host.to_ascii_lowercase(), port);
        {
            let map = self.entries.lock().unwrap_or_else(|err| err.into_inner());
            if let Some(entry) = map.get(&key)
                && Instant::now() < entry.expires_at
            {
                return Ok(Arc::clone(&entry.addrs));
            }
        }
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port)).await?.collect();
        if addrs.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("目标 {host}:{port} 没有可用地址"),
            ));
        }
        let addrs: Arc<[SocketAddr]> = addrs.into();
        {
            let mut map = self.entries.lock().unwrap_or_else(|err| err.into_inner());
            if map.len() >= DNS_CACHE_MAX {
                let now = Instant::now();
                map.retain(|_, entry| entry.expires_at > now);
                if map.len() >= DNS_CACHE_MAX {
                    map.clear();
                }
            }
            map.insert(
                key,
                DnsEntry {
                    addrs: Arc::clone(&addrs),
                    expires_at: Instant::now() + DNS_TTL,
                },
            );
        }
        Ok(addrs)
    }
}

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
    /// 条目以 `Arc` 持有：逐流 `get` 只加一次引用计数，不逐个克隆 `TunnelDef` 的字符串
    pub(super) inner: Arc<StdRwLock<HashMap<u32, Arc<TunnelEntry>>>>,
    /// 服务端下发的策略（目标白名单 / 允许的类型），数据面强制执行；
    /// 以编译后的 `Arc` 快照供数据面热路径读取（单次读锁 + 指针克隆）
    policy: Arc<StdRwLock<Arc<CompiledPolicy>>>,
    /// 目标 DNS 解析缓存
    dns: Arc<DnsCache>,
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
            policy: Arc::new(StdRwLock::new(Arc::new(CompiledPolicy {
                allowed_kinds: Vec::new(),
                target_rules: Ok(Vec::new()),
            }))),
            dns: Arc::new(DnsCache::new()),
            health_tx,
        };
        (table, health_rx)
    }

    /// 数据面发现健康状态变化
    pub(super) fn notify_health_change(&self) {
        let _ = self.health_tx.try_send(());
    }

    /// 更新策略视图（在控制面任务里预编译，数据面不再逐流解析规则）
    pub(super) async fn set_policy(&self, policy: &PolicyView) {
        let compiled = Arc::new(CompiledPolicy::compile(policy));
        *self.policy.write().unwrap_or_else(|err| err.into_inner()) = compiled;
    }

    /// 当前策略快照（一次指针克隆，数据面随后在同一快照上核对类型与目标白名单）
    pub(super) fn policy_snapshot(&self) -> Arc<CompiledPolicy> {
        Arc::clone(&self.policy.read().unwrap_or_else(|err| err.into_inner()))
    }

    /// 解析目标地址（带 TTL 缓存）
    pub(super) async fn resolve_target(
        &self,
        host: &str,
        port: u16,
    ) -> std::io::Result<Arc<[SocketAddr]>> {
        self.dns.resolve(host, port).await
    }

    /// 用服务端下发的全量快照替换本地表（已禁用的条目不进数据面）
    pub(super) async fn replace(&self, defs: &[TunnelDef]) {
        let mut current = self.inner.write().unwrap_or_else(|err| err.into_inner());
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
                        Arc::new(TunnelEntry {
                            def: def.clone(),
                            counters,
                        }),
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

    pub(super) async fn get(&self, tunnel_id: u32) -> Option<Arc<TunnelEntry>> {
        self.inner
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .get(&tunnel_id)
            .cloned()
    }

    /// 当前统计快照（供 `StatsSync` 上报）
    pub(super) async fn snapshot(&self) -> Vec<TunnelStats> {
        self.inner
            .read()
            .unwrap_or_else(|err| err.into_inner())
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

    /// 目标白名单在配置到达时预编译：命中/端口不符/非法规则三种结论都要正确
    #[test]
    fn compiled_policy_enforces_target_allowlist() {
        let view = PolicyView {
            target_allowlist: vec!["10.0.0.0/8:22".into()],
            max_streams: 0,
            allowed_kinds: vec![],
        };
        let compiled = CompiledPolicy::compile(&view);
        assert!(compiled.target_allowed("10.1.2.3", 22));
        assert!(!compiled.target_allowed("10.1.2.3", 23), "端口不符应拒绝");
        assert!(
            !compiled.target_allowed("192.168.1.1", 22),
            "网段不符应拒绝"
        );
        assert!(compiled.kind_allowed("tcp"), "空类型列表表示不限");

        let unrestricted = CompiledPolicy::compile(&PolicyView::default());
        assert!(unrestricted.target_allowed("example.com", 80));

        // 非法规则：整份白名单按拒绝处理（不静默放行）
        let invalid = CompiledPolicy::compile(&PolicyView {
            target_allowlist: vec!["10.0.0.0/99".into()],
            ..view
        });
        assert!(!invalid.target_allowed("10.1.2.3", 22));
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

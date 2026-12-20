//! 隧道来源策略：来源 CIDR、来源国家、每方向限速与 PROXY protocol 注入模式。
//!
//! 与 [`crate::client_policy`]（客户端准入策略）不是一回事：那份管「哪个客户端能接入、
//! 能用什么承载与隧道类型」，这份管「一条隧道放不放行某个来源地址、限多少速率」。
//!
//! 刻意做成「可原地更新」而不是随监听重建：改一条 CIDR 就断掉在途连接没有任何
//! 道理，而重建监听还要冒一次 bind 失败的风险。
//!
//! 国家名单是**两级**的：全局（安全策略）是下限，隧道只能收窄。合成结果按全局规则的
//! 代际缓存，热路径只有两次原子读 + 一次查库 + 一到两次位测试，见
//! `docs/implementation-plan/13-global-geo-acl.md`。

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::RwLock as StdRwLock;
use std::sync::atomic::{AtomicI64, AtomicU8, AtomicU64, Ordering};

use crate::geo::{Class, CompiledRule, GeoStore};
use crate::security::GlobalGeo;

/// 拒绝日志的汇总窗口：同一隧道一个窗口最多 1 条 warn + 1 条汇总
///
/// 一条被拒连接打一行日志，等于给扫描者一个日志放大器（几十万行把有用的记录冲掉，
/// 还会拖慢日志落盘）。首条立刻可见，之后按窗口汇总，既答得出「谁在被拒」，
/// 也答得出「一共拒了多少」。
const DENY_LOG_WINDOW_MS: i64 = 60_000;

/// 拒绝是哪一级规则做的（日志与指标归因）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DenyScope {
    Global,
    Tunnel,
}

impl DenyScope {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Tunnel => "tunnel",
        }
    }
}

/// 国家判定的结论
///
/// 带出 `scope` 与 `class` 是为了让拒绝路径能记日志、记指标，而不必再算一遍规则：
/// 只返回 `bool` 的话，「谁拦的」和「什么国家」都丢了。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CountryGate {
    Allow,
    Deny { scope: DenyScope, class: Class },
}

/// 拒绝日志的节流状态：无锁快路径，只有真正要输出时才动一次 CAS
#[derive(Default)]
struct DenyLog {
    /// 上次输出之后又累计了多少次（下一个窗口的汇总数）
    pending: AtomicU64,
    /// 下次允许输出的时刻（ms），0 = 还没输出过（首次）
    next_at: AtomicI64,
}

/// 这一次拒绝要不要打日志
enum DenyEvent {
    /// 窗口内，只累计
    Skip,
    /// 首次（或上一个窗口早已结束后的第一条）：完整 warn
    First,
    /// 窗口汇总：另有 `suppressed` 条被合并进来
    Summary { suppressed: u64 },
}

/// 一次国家拒绝的归因，交给调用方决定要不要落一行连接日志
///
/// 与 [`DenyEvent`] 分开：那个是「这行控制台日志要不要打」，这个是「这条记录该写什么」。
/// `suppressed` 与被合并掉的控制台日志是同一个数——**同一事件只有一套口径**。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DenyNote {
    pub(crate) scope: DenyScope,
    pub(crate) class: Class,
    /// 上一个窗口被合并掉的条数（0 = 不写这一段）
    pub(crate) suppressed: u64,
}

impl DenyNote {
    /// 写进 `connection_logs.error` 的文案
    pub(crate) fn text(&self) -> String {
        let scope = match self.scope {
            DenyScope::Global => "全局",
            DenyScope::Tunnel => "隧道",
        };
        let mut text = format!("来源国家被拒绝（{scope}名单 · {}）", self.class.label());
        if self.suppressed > 0 {
            text.push_str(&format!("：上一窗口另有 {} 次", self.suppressed));
        }
        text
    }
}

impl DenyLog {
    fn note(&self, now: i64) -> DenyEvent {
        let _pending = self.pending.fetch_add(1, Ordering::Relaxed);
        let next = self.next_at.load(Ordering::Relaxed);
        if next != 0 && now < next {
            return DenyEvent::Skip;
        }
        // CAS 抢占输出权：并发下只有一个线程打日志，其余照常累计
        if self
            .next_at
            .compare_exchange(
                next,
                now.saturating_add(DENY_LOG_WINDOW_MS),
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_err()
        {
            return DenyEvent::Skip;
        }
        // 本次这一条单独算，不重复计入「被合并」的数
        let suppressed = self.pending.swap(0, Ordering::Relaxed).saturating_sub(1);
        if next == 0 {
            DenyEvent::First
        } else {
            DenyEvent::Summary { suppressed }
        }
    }
}

/// 来源判定的单份快照（ACL 与合成后的国家规则）
///
/// 早先 ACL 在独立 `Mutex` 里、国家规则在 `RwLock` 里，每次判定要取两次锁；
/// 合成成一份只读快照后热路径只读一次 `RwLock`（克隆 `Arc`），写侧只有策略更新时
/// 整块替换。`gate_open` 与 `effective` 必须在同一份快照里，避免「规则换了但
/// open 还是旧值」的撕裂。
#[derive(Clone)]
struct PolicySnapshot {
    acl: Option<crate::acl::Acl>,
    effective: Arc<CompiledRule>,
    gate_open: bool,
}

/// 隧道级运行期策略：来源过滤、国家名单与限速
pub(crate) struct SourcePolicy {
    raw: StdMutex<(String, String)>,
    /// 隧道自身国家规则（`apply` 时整体替换）
    own: StdRwLock<Arc<CompiledRule>>,
    /// 不可变判定快照（ACL + 「全局 ∧ 隧道」合成结果）
    snapshot: StdRwLock<Arc<PolicySnapshot>>,
    /// 合成时用的全局代际；0 = 待重算
    stamp: AtomicU64,
    /// 来源相关策略修订号（ACL 或国家名单变化时 +1；UDP 会话判定缓存据此失效）
    revision: AtomicU64,
    raw_countries: StdMutex<(String, String)>,
    deny_log: DenyLog,
    /// 每方向限速（字节/秒），0 = 不限
    rate_bps: AtomicU64,
    /// PROXY protocol 注入模式（`ProxyMode` 的 u8 值）
    proxy: AtomicU8,
}

impl SourcePolicy {
    pub(crate) fn new(
        global: &GlobalGeo,
        allow: &str,
        deny: &str,
        allow_countries: &str,
        deny_countries: &str,
        rate_kbps: i64,
        proxy_proto: &str,
    ) -> Self {
        let own = Arc::new(parse_countries_or_deny(allow_countries, deny_countries));
        let (effective, stamp) = compose(global, &own);
        let snapshot = Arc::new(PolicySnapshot {
            acl: Some(parse_acl_or_deny(allow, deny)),
            gate_open: effective.is_open(),
            effective,
        });
        Self {
            raw: StdMutex::new((allow.to_string(), deny.to_string())),
            own: StdRwLock::new(own),
            snapshot: StdRwLock::new(snapshot),
            stamp: AtomicU64::new(stamp),
            revision: AtomicU64::new(1),
            raw_countries: StdMutex::new((allow_countries.to_string(), deny_countries.to_string())),
            deny_log: DenyLog::default(),
            rate_bps: AtomicU64::new(rate_bps_of(rate_kbps).unwrap_or(0)),
            proxy: AtomicU8::new(parse_proxy_mode(proxy_proto).as_u8()),
        }
    }

    /// 当前判定快照（热路径只克隆一次 `Arc`，不深拷贝规则）
    fn snapshot(&self) -> Arc<PolicySnapshot> {
        Arc::clone(&self.snapshot.read().unwrap_or_else(|err| err.into_inner()))
    }

    /// 来源策略修订号：ACL 或国家名单变化即递增（UDP 会话缓存以它为键之一）
    pub(crate) fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// 来源规则判定；`None` 表示这条隧道没有配来源规则（放行一切）
    ///
    /// TCP / UDP 数据面共用这一个入口：调用方刚判过一次就拿到了「命中哪一条」，
    /// 不该为了文案再进一次锁、再扫一遍规则表。放行判断用
    /// `matches!(verdict, None | Some(AclVerdict::Allow))`。
    pub(crate) fn acl_verdict(&self, ip: IpAddr) -> Option<crate::acl::AclVerdict> {
        let snapshot = self.snapshot();
        snapshot.acl.as_ref().map(|acl| acl.check(ip))
    }

    /// 国家判定：全局 ∧ 隧道，一次查库
    ///
    /// 顺序是硬约束：**先比代际、再读快照里的 `gate_open`**。反过来写的话，
    /// 「两级原本都空（open = true）→ 管理员配了全局名单」之后快路径会永远先返回
    /// 放行，配置看着生效、实际一条都不拦（v1 的原样错误）。
    pub(crate) fn country_gate(
        &self,
        ip: IpAddr,
        geo: &GeoStore,
        global: &GlobalGeo,
    ) -> CountryGate {
        if self.stamp.load(Ordering::Acquire) != global.generation() {
            self.rebuild(global);
        }
        let snapshot = self.snapshot();
        decide_country(&snapshot, ip, geo, global)
    }

    /// 一次快照同时给出 ACL 与国家级判定（TCP 每连接准入只取一次读锁）
    ///
    /// 顺序与分两次调用完全一致：ACL 先判，被 ACL 拒绝时不再查国家规则（此时返回
    /// 的 `CountryGate` 恒为 `Allow`，调用方按 ACL 结论处理）；ACL 放行或未配置时
    /// 再按代际/快照判国家。返回值里的 `acl` 与 [`acl_verdict`](Self::acl_verdict)
    /// 同义（`None` = 没配来源规则），保留 `Some(Allow)` 以便调用方区分。
    pub(crate) fn gate_verdict(
        &self,
        ip: IpAddr,
        geo: &GeoStore,
        global: &GlobalGeo,
    ) -> (Option<crate::acl::AclVerdict>, CountryGate) {
        if self.stamp.load(Ordering::Acquire) != global.generation() {
            self.rebuild(global);
        }
        let snapshot = self.snapshot();
        let acl = snapshot.acl.as_ref().map(|acl| acl.check(ip));
        if let Some(verdict) = acl
            && verdict != crate::acl::AclVerdict::Allow
        {
            return (Some(verdict), CountryGate::Allow);
        }
        (acl, decide_country(&snapshot, ip, geo, global))
    }

    /// 记一次国家拒绝：指标 + 节流日志（TCP 与 UDP 共用，口径一致）
    ///
    /// 返回 `Some` 表示「本窗口该落一行连接日志」，文案由调用方交给 `connlog`。
    /// 控制台那行与库里那行因此**严格同源**——若让拒绝入表另起一套节流窗口，
    /// 同一事件就会出现「日志说首次、库里说上一窗口 36 次」两种口径。
    #[must_use = "拿到 Some 表示这一窗口要落一行拒绝记录"]
    pub(crate) fn note_country_denied(
        &self,
        tunnel_id: i64,
        peer: SocketAddr,
        gate: &CountryGate,
    ) -> Option<DenyNote> {
        crate::metrics::geo_denied_inc();
        let CountryGate::Deny { scope, class } = *gate else {
            return None;
        };
        if scope == DenyScope::Global {
            crate::metrics::geo_global_denied_inc();
        }
        let cause = self.snapshot().effective.deny_cause(class);
        let now = crate::store::now_ms();
        match self.deny_log.note(now) {
            DenyEvent::Skip => None,
            DenyEvent::First => {
                tracing::warn!(
                    tunnel_id,
                    %peer,
                    country = %class.label(),
                    scope = %scope.as_str(),
                    cause = %cause,
                    "来源国家被拒绝（首次；同一隧道每 60s 汇总一次）"
                );
                Some(DenyNote {
                    scope,
                    class,
                    suppressed: 0,
                })
            }
            DenyEvent::Summary { suppressed } => {
                tracing::info!(
                    tunnel_id,
                    country = %class.label(),
                    scope = %scope.as_str(),
                    cause = %cause,
                    suppressed,
                    %peer,
                    "来源国家拒绝汇总（上一窗口）"
                );
                Some(DenyNote {
                    scope,
                    class,
                    suppressed,
                })
            }
        }
    }

    /// 按全局代际重编译合成规则
    ///
    /// 读序固定「先代际、后规则」：反过来会把**旧规则钉在新代际上**，此后代际一致、
    /// 永不纠正。写序固定「先换快照、最后写 `stamp`」：`stamp` 是读者判断
    /// 「能不能用这份快照」的唯一依据，读者先看到新代际前必须已经能读到新快照。
    ///
    /// 整个「重算 + 替换」在 `snapshot` 写锁内完成，避免并发 `rebuild` / `apply`
    /// 互相用旧值覆盖新值；写锁内只短暂读 `own`（`apply` 不会持有 `own` 锁再去拿
    /// `snapshot` 锁，锁序不会成环）。
    fn rebuild(&self, global: &GlobalGeo) {
        let generation = global.generation();
        let mut snapshot = self.snapshot.write().unwrap_or_else(|err| err.into_inner());
        // 拿到写锁后复核：别的线程可能已经重算到同一代际，避免重复工作覆盖
        if self.stamp.load(Ordering::Acquire) == generation {
            return;
        }
        let global_rule = global.rule();
        let effective = {
            let own = self.own.read().unwrap_or_else(|err| err.into_inner());
            Arc::new(CompiledRule::compose(&global_rule, &own))
        };
        *snapshot = Arc::new(PolicySnapshot {
            acl: snapshot.acl.clone(),
            gate_open: effective.is_open(),
            effective,
        });
        // `stamp` 必须在仍持有 `snapshot` 写锁时落：若先放锁再写，并发 `apply`
        // 可能在这中间写下 `stamp = 0`，随后被这里覆盖成新代际，于是旧快照被
        // 钉死在新代际上，新国家名单永不生效。
        self.stamp.store(generation, Ordering::Release);
    }

    pub(crate) fn rate_bps(&self) -> Option<u64> {
        match self.rate_bps.load(Ordering::Relaxed) {
            0 => None,
            value => Some(value),
        }
    }

    /// 当前 PROXY protocol 注入模式（数据面每次建流读一次，纯原子读）
    pub(crate) fn proxy_mode(&self) -> frl_proto::stream::ProxyMode {
        frl_proto::stream::ProxyMode::from_u8(self.proxy.load(Ordering::Relaxed))
            .unwrap_or_default()
    }

    /// 热更新；返回策略是否真的变了（来源规则 / 国家名单 / 限速 / PROXY 模式）
    ///
    /// 调用方用这个返回值决定要不要落配置快照：只改国家名单或限速同样是配置变更，
    /// 不回快照的话「回滚到上一版」会悄悄丢掉这些字段。
    pub(crate) fn apply(
        &self,
        allow: &str,
        deny: &str,
        allow_countries: &str,
        deny_countries: &str,
        rate_kbps: i64,
        proxy_proto: &str,
    ) -> bool {
        let new_rate = rate_bps_of(rate_kbps).unwrap_or(0);
        let rate_changed = self.rate_bps.swap(new_rate, Ordering::Relaxed) != new_rate;
        // 模式变了必须触发广播：客户端要拿到新的 TunnelDef 才会通过注入前的核对
        let new_proxy = parse_proxy_mode(proxy_proto).as_u8();
        let proxy_changed = self.proxy.swap(new_proxy, Ordering::Relaxed) != new_proxy;

        let new_acl = {
            let mut raw = self.raw.lock().unwrap_or_else(|err| err.into_inner());
            if raw.0 == allow && raw.1 == deny {
                None
            } else {
                *raw = (allow.to_string(), deny.to_string());
                Some(parse_acl_or_deny(allow, deny))
            }
        };
        let acl_changed = new_acl.is_some();
        if let Some(acl) = new_acl {
            let mut snapshot = self.snapshot.write().unwrap_or_else(|err| err.into_inner());
            *snapshot = Arc::new(PolicySnapshot {
                acl: Some(acl),
                gate_open: snapshot.gate_open,
                effective: Arc::clone(&snapshot.effective),
            });
            self.revision.fetch_add(1, Ordering::AcqRel);
        }

        let geo_changed = {
            let mut raw = self
                .raw_countries
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            if raw.0 == allow_countries && raw.1 == deny_countries {
                false
            } else {
                *raw = (allow_countries.to_string(), deny_countries.to_string());
                // 先放 raw 锁再改 own：避免与 rebuild 的锁序成环
                drop(raw);
                let own = Arc::new(parse_countries_or_deny(allow_countries, deny_countries));
                *self.own.write().unwrap_or_else(|err| err.into_inner()) = own;
                // 自身规则变了：把代际标记成「待重算」，下一次判定时合成。
                // 必须与 rebuild 用同一把 `snapshot` 写锁串行：否则可能落在
                // rebuild 刚算完旧规则之后，`stamp = 0` 被对方覆盖成当前代际，
                // 旧合成结果永久生效。
                {
                    let _snapshot = self.snapshot.write().unwrap_or_else(|err| err.into_inner());
                    self.stamp.store(0, Ordering::Release);
                }
                self.revision.fetch_add(1, Ordering::AcqRel);
                true
            }
        };

        rate_changed || acl_changed || geo_changed || proxy_changed
    }
}

/// 在给定快照上判国家名单（调用方负责代际检查与取快照）
fn decide_country(
    snapshot: &PolicySnapshot,
    ip: IpAddr,
    geo: &GeoStore,
    global: &GlobalGeo,
) -> CountryGate {
    if snapshot.gate_open {
        return CountryGate::Allow;
    }
    let class = geo.classify(ip);
    if snapshot.effective.decide(class) {
        return CountryGate::Allow;
    }
    // 归属只在拒绝路径上再求一次全局规则：位测试纳秒级，拒绝洪水也不成瓶颈
    let scope = if global.rule().decide(class) {
        DenyScope::Tunnel
    } else {
        DenyScope::Global
    };
    CountryGate::Deny { scope, class }
}

/// 先读全局代际、再读全局规则，合成出隧道生效规则
fn compose(global: &GlobalGeo, own: &Arc<CompiledRule>) -> (Arc<CompiledRule>, u64) {
    let generation = global.generation();
    let global_rule = global.rule();
    (
        Arc::new(CompiledRule::compose(&global_rule, own)),
        generation,
    )
}

/// 解析来源规则；解析失败一律退化成「全部拒绝」并打错误日志
///
/// 写库前已校验过（`store::add_tunnel_full` / `set_tunnel_net_policy`），这里仍是
/// 必要的第二道：手工改库、降级回旧版本留下的数据都可能带非法规则，而「静默放行」
/// 恰恰是安全策略最不能接受的失效方式。
fn parse_acl_or_deny(allow: &str, deny: &str) -> crate::acl::Acl {
    match crate::acl::Acl::parse(allow, deny) {
        Ok(acl) => acl,
        Err(err) => {
            tracing::error!(allow, deny, %err, "来源规则无法解析，已按「拒绝所有来源」处理");
            crate::acl::Acl::deny_all()
        }
    }
}

/// 国家规则的兜底与 CIDR 一致：解析失败按「拒绝一切」处理
fn parse_countries_or_deny(allow: &str, deny: &str) -> CompiledRule {
    match CompiledRule::parse(allow, deny) {
        Ok(rule) => rule,
        Err(err) => {
            tracing::error!(
                allow_countries = allow,
                deny_countries = deny,
                %err,
                "来源国家规则无法解析，已按「拒绝所有来源」处理"
            );
            CompiledRule::deny_all()
        }
    }
}

fn rate_bps_of(rate_kbps: i64) -> Option<u64> {
    frl_transport::kbps_to_bps(rate_kbps)
}

/// 解析 PROXY 模式；非法值退化为 `none`（写库前已校验，这里防手工改库）
fn parse_proxy_mode(value: &str) -> frl_proto::stream::ProxyMode {
    match frl_proto::stream::ProxyMode::parse(value) {
        Some(mode) => mode,
        None => {
            tracing::error!(proxy_proto = value, "PROXY 模式非法，已按「不注入」处理");
            frl_proto::stream::ProxyMode::None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::AtomicU64;

    use super::*;

    fn temp_geo(tag: &str, rows: &str) -> (GeoStore, PathBuf) {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "frl-geo-policy-{}-{}-{}",
            std::process::id(),
            tag,
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("创建测试目录");
        std::fs::write(dir.join("country-v4.csv"), rows).expect("写测试库");
        let geo = GeoStore::new(dir.clone());
        geo.load().expect("加载测试库");
        (geo, dir)
    }

    /// R1 回归：两级原本都空（open=true）→ 写入全局 deny → 首个连接必须被拒
    #[test]
    fn open_shortcut_must_not_skip_generation() {
        let (geo, dir) = temp_geo("open", "203.0.113.0,203.0.113.255,XK\n");
        let global = GlobalGeo::configured("", "");
        let policy = SourcePolicy::new(&global, "", "", "", "", 0, "none");
        let peer: IpAddr = "203.0.113.9".parse().unwrap();
        assert_eq!(policy.country_gate(peer, &geo, &global), CountryGate::Allow);

        // 管理员写入全局 deny：代际 +1，快路径必须失效
        global.replace(CompiledRule::parse("", "XK").unwrap());
        match policy.country_gate(peer, &geo, &global) {
            CountryGate::Deny { scope, class } => {
                assert_eq!(scope, DenyScope::Global, "必须归因到全局规则");
                assert_eq!(class.label(), "XK");
            }
            other => panic!("全局 deny 未生效: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 隧道自身规则变化也要立即生效（`apply` 把代际标记成待重算）
    #[test]
    fn tunnel_rule_change_takes_effect() {
        let (geo, dir) = temp_geo("apply", "203.0.113.0,203.0.113.255,XK\n");
        let global = GlobalGeo::configured("", "");
        let policy = SourcePolicy::new(&global, "", "", "", "", 0, "none");
        let peer: IpAddr = "203.0.113.9".parse().unwrap();
        assert_eq!(policy.country_gate(peer, &geo, &global), CountryGate::Allow);

        assert!(policy.apply("", "", "", "XK", 0, "none"));
        match policy.country_gate(peer, &geo, &global) {
            CountryGate::Deny { scope, .. } => assert_eq!(scope, DenyScope::Tunnel),
            other => panic!("隧道 deny 未生效: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 全局 allow 与隧道 allow 交集为空 → 全拒，不能退化成「不限」
    #[test]
    fn empty_allow_intersection_rejects_everything() {
        let (geo, dir) = temp_geo(
            "intersect",
            "203.0.113.0,203.0.113.255,CN\n198.51.100.0,198.51.100.255,US\n",
        );
        let global = GlobalGeo::configured("CN", "");
        let policy = SourcePolicy::new(&global, "", "", "US", "", 0, "none");
        // 全局放行的 CN 也被隧道收窄掉了；归属记为隧道——全局单独判定是放行的，
        // 是隧道这条 allow 把交集收成了空集
        assert!(matches!(
            policy.country_gate("203.0.113.9".parse().unwrap(), &geo, &global),
            CountryGate::Deny {
                scope: DenyScope::Tunnel,
                ..
            }
        ));
        // 私网仍放行：本地访问不被误伤
        assert_eq!(
            policy.country_gate("192.168.1.9".parse().unwrap(), &geo, &global),
            CountryGate::Allow
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 合并判定与分两次调用等价：ACL 拒绝优先且不再查国家规则，ACL 放行时带出国家结论
    #[test]
    fn gate_verdict_checks_acl_before_country() {
        let (geo, dir) = temp_geo("merged", "203.0.113.0,203.0.113.255,XK\n");
        let global = GlobalGeo::configured("", "");
        let policy = SourcePolicy::new(&global, "203.0.113.0/24", "", "", "XK", 0, "none");

        // ACL 放行 → 继续按隧道国家名单判拒
        let (acl, country) = policy.gate_verdict("203.0.113.9".parse().unwrap(), &geo, &global);
        assert_eq!(acl, Some(crate::acl::AclVerdict::Allow));
        assert!(matches!(
            country,
            CountryGate::Deny {
                scope: DenyScope::Tunnel,
                ..
            }
        ));

        // 不在白名单 → ACL 拒绝，国家结论不参与（恒 Allow）
        let (acl, country) = policy.gate_verdict("198.51.100.1".parse().unwrap(), &geo, &global);
        assert!(matches!(acl, Some(crate::acl::AclVerdict::NotAllowed)));
        assert_eq!(country, CountryGate::Allow);
        // 与分两次调用的结论一致
        assert_eq!(
            policy.country_gate("203.0.113.9".parse().unwrap(), &geo, &global),
            policy
                .gate_verdict("203.0.113.9".parse().unwrap(), &geo, &global)
                .1
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 修订号只随来源判定相关配置（ACL / 国家名单）变化：限速或 PROXY 模式变化
    /// 不应让 UDP 会话的来源判定缓存失效
    #[test]
    fn revision_tracks_source_policy_changes_only() {
        let global = GlobalGeo::configured("", "");
        let policy = SourcePolicy::new(&global, "", "", "", "", 0, "none");
        let start = policy.revision();

        assert!(
            policy.apply("", "", "", "", 128, "none"),
            "只改限速也要上报"
        );
        assert_eq!(policy.revision(), start, "限速不影响来源判定缓存");

        assert!(policy.apply("10.0.0.0/8", "", "", "", 128, "none"));
        assert_eq!(policy.revision(), start + 1, "ACL 变化必须让缓存失效");

        assert!(policy.apply("10.0.0.0/8", "", "", "XK", 128, "none"));
        assert_eq!(policy.revision(), start + 2, "国家名单变化必须让缓存失效");

        // 同值重复 apply 不改修订号
        assert!(!policy.apply("10.0.0.0/8", "", "", "XK", 128, "none"));
        assert_eq!(policy.revision(), start + 2);
    }

    /// 日志节流：首条 warn，其后按窗口汇总，窗口内不重复刷
    #[test]
    fn deny_log_emits_first_then_summarizes() {
        let log = DenyLog::default();
        assert!(matches!(log.note(1_000), DenyEvent::First));
        for _ in 0..3 {
            assert!(matches!(log.note(1_100), DenyEvent::Skip));
        }
        match log.note(70_000) {
            DenyEvent::Summary { suppressed } => assert_eq!(suppressed, 3),
            _ => panic!("窗口到点必须输出汇总"),
        }
        assert!(matches!(log.note(70_001), DenyEvent::Skip));
    }

    /// 同一时刻多个线程同时到点：只有一个能拿到输出权（不刷屏）
    #[test]
    fn deny_log_cas_allows_one_output_per_window() {
        let log = DenyLog::default();
        assert!(matches!(log.note(1_000), DenyEvent::First));
        let a = log.note(61_000);
        let b = log.note(61_000);
        assert!(matches!(a, DenyEvent::Summary { .. }));
        assert!(matches!(b, DenyEvent::Skip));
    }

    /// 拒绝记录的文案：次数说的是**上一个窗口**，没有合并过就不写这一段
    #[test]
    fn deny_note_text_reports_previous_window_only() {
        let class = Class::Country(crate::geo::Country::parse("XK").unwrap());
        let note = DenyNote {
            scope: DenyScope::Tunnel,
            class,
            suppressed: 0,
        };
        assert_eq!(note.text(), "来源国家被拒绝（隧道名单 · XK）");

        let note = DenyNote {
            suppressed: 36,
            ..note
        };
        assert_eq!(
            note.text(),
            "来源国家被拒绝（隧道名单 · XK）：上一窗口另有 36 次"
        );
        assert!(
            DenyNote {
                scope: DenyScope::Global,
                ..note
            }
            .text()
            .contains("全局名单"),
            "全局与隧道两级要在文案里分得开"
        );
    }
}

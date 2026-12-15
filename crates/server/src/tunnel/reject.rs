//! 被闸门拒绝的连接要不要落一行连接日志（默认关，按「隧道 × 规则」60s 汇总）。
//!
//! 逐条入表在扫描流量下分钟级就能打满 `log_max_rows`，随后按最旧优先削顶会把正常
//! 连接记录一起删掉——这正是当初故意不记录的原因（15 册 §1.2）。所以这里是
//! **每一（隧道, 规则）每 [`WINDOW_MS`] 最多一行**：
//!
//! - 窗口第一条**立即**落库（排查现场要的是「现在就被拒了」，不能等窗口结束）；
//! - 行内写的次数是「上一个窗口被合并掉多少条」——`connection_logs` 只有批量 INSERT、
//!   没有 UPDATE 路径，写完无法回填，所以只能滞后一个窗口；
//! - `next_at` 是「上次写行 + 60s」，因此**零星拒绝不会被合并**，只有持续洪水才汇总。
//!
//! 窗口取 60s 而不是 10s：与 [`crate::tunnel::policy`] 的国家拒绝窗口同值，全产品只有
//! 一个「拒绝汇总窗口」概念；百条隧道各被一类规则扫也只有 6,000 行/小时，3 天保留期
//! 稳态 43 万行，离 200 万行上限很远。
//!
//! 国家拒绝**不走这里**：它复用 `note_country_denied` 既有的无锁窗口，控制台那行与
//! 库里那行因此同源（15 册 §3.4）。
//!
//! UDP 的 ACL 拒绝**不走 [`RejectLog::note`]**：拒绝率能到万级 pps，Mutex + HashMap
//! 在热路径上不可接受（15 册 §12.3）。[`UdpSlot`] 用固定槽位 + 原子计数替代
//! （[`RejectLog::note_udp`]），落库语义与 TCP 完全一致——首条立即写，行内次数是
//! 上一窗口合并数——只是把「锁」换成了「CAS 抢本窗口的写行权」。

use std::collections::HashMap;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{
    AtomicBool, AtomicI8, AtomicI64, AtomicU16, AtomicU64, AtomicUsize, Ordering,
};

use crate::acl::{AclVerdict, Net};

/// 汇总窗口（毫秒），与 `policy::DENY_LOG_WINDOW_MS` 同值
const WINDOW_MS: i64 = 60_000;

/// 允许单独归因的规则数上限，超出后一律并入 [`RejectKey::Other`]
///
/// 只管 ACL 之后 key 空间本来就只有 4 种形态，一条连接也只命中一条 deny 规则；
/// 一个窗口内要攒够 8 种不同规则，意味着至少 8 个不同来源各撞一条——那时「具体是
/// 哪条」已经不是主要矛盾了。
const MAX_KEYS: usize = 8;

/// 节流键：按语义值派生 `Hash`，`note()` 全程零分配
///
/// 不用 `(String, String)`：那会在**每个被拒连接上 `format!` 一次**（被扫时万级次/秒），
/// 而且 `HashMap::get` 还得先把 key 构造出来才能查。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum RejectKey {
    /// 命中隧道 `deny` 列表里的这一条
    AclDeny(Net),
    /// `allow` 非空但没覆盖该来源
    AclNotAllowed,
    /// 规则解析失败，按「拒绝一切」处理
    AclDenyAll,
    /// 域名命中但该隧道不接受此协议（TLS / HTTP 与 protocol 不符）
    Protocol,
    /// 规则数超出归因上限，或将来新增的闸门
    Other,
}

impl RejectKey {
    /// 来源判定的结论 → 节流键；放行的判定不该走到这里（返回 `None`）
    pub(crate) fn of_acl(verdict: AclVerdict) -> Option<Self> {
        match verdict {
            AclVerdict::Allow => None,
            AclVerdict::Deny { hit } => Some(Self::AclDeny(hit)),
            AclVerdict::NotAllowed => Some(Self::AclNotAllowed),
            AclVerdict::DenyAll => Some(Self::AclDenyAll),
        }
    }

    /// 写进 `connection_logs.error` 的文案
    ///
    /// 文案只在这里拼，热路径（`note` 返回 `None` 的分支）不碰字符串。
    fn text(self, suppressed: u64, overflow_noted: bool) -> String {
        let mut text = match self {
            Self::AclDeny(net) => format!("被来源规则拒绝（隧道 deny 命中 {net}）"),
            Self::AclNotAllowed => "被来源规则拒绝（来源不在 allow 列表内）".to_string(),
            Self::AclDenyAll => "被来源规则拒绝（规则无法解析，已按拒绝一切处理）".to_string(),
            Self::Protocol => "被协议限制拒绝（该域名只接受 HTTPS / HTTP）".to_string(),
            Self::Other if overflow_noted => {
                "被来源规则拒绝（命中规则过多，其余规则不再单独归因）".to_string()
            }
            Self::Other => "被来源规则拒绝".to_string(),
        };
        if suppressed > 0 {
            text.push_str(&format!("：上一窗口另有 {suppressed} 次"));
        }
        text
    }
}

/// 一个键的窗口状态：只维护一个时刻、一个计数，不存地址
///
/// 「窗口内最近来源」这种说法写不出准确次数，还要在锁里多存一个 `String`，
/// 所以记录里的 `remote` 一律是**触发本行**的那个来源。
#[derive(Debug, Default)]
struct Window {
    /// 下次允许写行的时刻（ms），0 = 还没写过
    next_at: i64,
    /// 本窗口内已合并掉的条数（不含已写出的那条）
    suppressed: u64,
}

/// 拒绝入表的开关与节流状态（每条隧道一份，`Arc` 共享给数据面与 supervisor）
pub(crate) struct RejectLog {
    /// 库里的 -1/0/1 原值：reconcile 用它判断「DB 字段变了没」
    ///
    /// 不能用合成后的 `enabled` 代替：全局开关一改，所有隧道的 `enabled` 都会变，
    /// 但它不是「隧道配置变更」，不该每轮都触发快照与广播。
    setting: AtomicI8,
    /// 与全局合成后的生效值：热路径只读它
    enabled: AtomicBool,
    /// TCP（与本地归属）的窗口表；UDP ACL 走 [`Self::udp_slots`]，不进这把锁
    windows: StdMutex<HashMap<RejectKey, Window>>,
    /// 「其余规则不再单独归因」这句提示只出一次
    other_noted: AtomicBool,
    /// UDP ACL 拒绝的无锁槽位（阶段 3）
    udp_slots: [UdpSlot; UDP_SLOTS],
    /// 已占用的槽位数；CAS 赢家把 len 扩大后才写键，读者短暂看到「键为 0」的槽
    /// 属预期（不命中、重新分配即可）
    udp_len: AtomicUsize,
}

/// 隧道三态归一化：越界值按「跟随全局」处理（store 已校验，这里防手工改库）
fn normalize(value: i64) -> i8 {
    if value < 0 {
        -1
    } else if value > 0 {
        1
    } else {
        0
    }
}

/// 三态与全局开关的合成：`-1` 跟随全局，`0` 强制关，`1` 强制开
fn effective(setting: i8, global_on: bool) -> bool {
    match setting {
        -1 => global_on,
        1 => true,
        _ => false,
    }
}

impl RejectLog {
    pub(crate) fn new(value: i64, global_on: bool) -> Self {
        let setting = normalize(value);
        Self {
            setting: AtomicI8::new(setting),
            enabled: AtomicBool::new(effective(setting, global_on)),
            windows: StdMutex::new(HashMap::new()),
            other_noted: AtomicBool::new(false),
            udp_slots: std::array::from_fn(|_| UdpSlot::new()),
            udp_len: AtomicUsize::new(0),
        }
    }

    /// 关闭时热路径只花这一次 relaxed load
    pub(crate) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// 与 DB 对齐；返回「隧道字段真的变了」
    ///
    /// 只有它该驱动配置快照与广播。三处调用点都要对齐：`reconcile` 的「已在监听」
    /// 分支、新建监听的构造处、`reconcile_sni` 的「已存在」分支（漏掉第三处，
    /// SNI 隧道的开关要等它被重建才生效）。
    pub(crate) fn align(&self, value: i64, global_on: bool) -> bool {
        let setting = normalize(value);
        let changed = self.setting.swap(setting, Ordering::Relaxed) != setting;
        self.enabled
            .store(effective(setting, global_on), Ordering::Relaxed);
        changed
    }

    /// 这一次拒绝要不要落一行；`Some(文案)` 表示要，`remote` 由调用方填
    ///
    /// `now` 由调用方传入而不是内部取时钟：用例才能不 sleep 地跨窗口。
    pub(crate) fn note(&self, key: RejectKey, now: i64) -> Option<String> {
        if !self.enabled() {
            return None;
        }
        let mut windows = self.windows.lock().unwrap_or_else(|err| err.into_inner());
        // 基数上限：map 满了以后新增的键统一并到 `Other`；协议拒绝保留自己的文案，
        // 否则会被归成「被来源规则拒绝」误导排障
        let key = if matches!(key, RejectKey::Protocol)
            || windows.contains_key(&key)
            || windows.len() < MAX_KEYS
        {
            key
        } else {
            RejectKey::Other
        };
        let window = windows.entry(key).or_default();
        if window.next_at != 0 && now < window.next_at {
            window.suppressed = window.suppressed.saturating_add(1);
            return None;
        }
        let suppressed = window.suppressed;
        window.suppressed = 0;
        window.next_at = now.saturating_add(WINDOW_MS);
        let overflow_noted =
            matches!(key, RejectKey::Other) && !self.other_noted.swap(true, Ordering::Relaxed);
        Some(key.text(suppressed, overflow_noted))
    }

    /// UDP ACL 拒绝要不要落一行；语义与 [`Self::note`] 相同，热路径无锁（15 册阶段 3）
    ///
    /// `now` 由调用方传入（与 `note` 同一约定）。落库文案共用 [`RejectKey::text`]，
    /// 所以 TCP / UDP 两侧的记录在 UI 上无法区分——本来也不需要区分。
    pub(crate) fn note_udp(&self, key: RejectKey, now: i64) -> Option<String> {
        if !self.enabled() {
            return None;
        }
        let (slot, key) = match self.find_udp(key) {
            Some(slot) => (slot, key),
            None => self.acquire_udp(key)?,
        };
        let end = slot.end.load(Ordering::Relaxed);
        if now < end {
            // 窗口内：只累计，不落库
            slot.pending.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        // 窗口过期（或未开窗）：CAS 抢本窗口的写行权；输家并入新窗口
        if slot
            .end
            .compare_exchange(
                end,
                now.saturating_add(WINDOW_MS),
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_err()
        {
            slot.pending.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        // 赢家取走的计数理论上属于「上一个窗口」；窗口边界处并发到达的包可能被
        // 计进这一份（计数提前一个窗口上报），与 TCP 的口径差只有这一个包
        let suppressed = slot.pending.swap(0, Ordering::Relaxed);
        let overflow_noted =
            matches!(key, RejectKey::Other) && !self.other_noted.swap(true, Ordering::Relaxed);
        Some(key.text(suppressed, overflow_noted))
    }

    /// 找 key 已占用的槽（热路径；`udp_len` Acquire 保证槽键已写全）
    fn find_udp(&self, key: RejectKey) -> Option<&UdpSlot> {
        let (tag, lo, hi) = encode_key(key);
        let len = self.udp_len.load(Ordering::Acquire);
        self.udp_slots[..len]
            .iter()
            .find(|slot| slot.matches(tag, lo, hi))
    }

    /// 新键的槽位：空位直占；普通键用满后并入 [`RejectKey::Other`]，Other 也没有就放弃
    ///
    /// 返回 `(槽位, 生效键)`——溢出时生效键是 Other，文案也按 Other 拼（与 TCP 的
    /// 基数上限同一形态）。放弃意味着「这条拒绝不入表」，宁可少记一行也不让计数
    /// 落到错误的规则上。
    ///
    /// 先 CAS 后写键的代价：同一键并发首拒时双方可能都看不到对方的槽（键还没写），
    /// 各占一个——同键双槽只会多记一行首条，键与计数永远不串，有界且无害。
    fn acquire_udp(&self, key: RejectKey) -> Option<(&UdpSlot, RejectKey)> {
        // 并发下可能刚好有人插入了同一个键：回头再查一遍
        if let Some(slot) = self.find_udp(key) {
            return Some((slot, key));
        }
        let mut key = key;
        loop {
            let (tag, lo, hi) = encode_key(key);
            let len = self.udp_len.load(Ordering::Acquire);
            // 末位槽保留给 Other：普通键永远占不满全部槽位
            let cap = if key == RejectKey::Other {
                UDP_SLOTS
            } else {
                UDP_SLOTS - 1
            };
            if len < cap {
                let slot = &self.udp_slots[len];
                // **先 CAS 后写键**（与直觉相反）：CAS 是槽位归属的唯一裁决，输家根本
                // 不碰这个槽。反过来「先写键再 CAS」的话，两个并发新键会算出同一个
                // 下标、都先写键——输家会把赢家刚占的槽的键覆盖掉，同一规则一个窗口
                // 里落两行还白占一个槽。读者在 len 扩大后可能短暂看到键还是 0 的槽，
                // `matches` 不命中、走重新分配即可，天然安全（每个槽终身只写一次键）。
                if self
                    .udp_len
                    .compare_exchange(len, len + 1, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    slot.store_key(tag, lo, hi);
                    return Some((slot, key));
                }
                continue;
            }
            if key != RejectKey::Other {
                // 普通槽满：并入 Other（专用末位槽），文案也按 Other 拼
                if let Some(slot) = self.find_udp(RejectKey::Other) {
                    return Some((slot, RejectKey::Other));
                }
                key = RejectKey::Other;
                continue;
            }
            return None;
        }
    }
}

/// UDP ACL 拒绝用的槽位数：普通键最多 [`MAX_KEYS`] 个，末位槽专留给 [`RejectKey::Other`]
///
/// 不做「偷槽 / 淘汰」：偷一个活跃窗口的槽会继承它的窗口边界，把别的规则的计数
/// 挪进错误的键里。9 个槽是固定内存（每槽约 40 字节），放弃优于记错。
const UDP_SLOTS: usize = MAX_KEYS + 1;

/// 一条「隧道 × ACL 规则」的无锁窗口（15 册阶段 3）
///
/// 键与窗口状态全部放进原子量：
///
/// - 命中已有槽且窗口未过期：`pending.fetch_add`，全程无锁；
/// - 窗口过期后的**第一个**包用 CAS 抢到本窗口的写行权（`end` 是唯一裁决字），
///   落库语义与 TCP 完全一致；
/// - 没有巡检任务：窗口推进由被拒包自己驱动；拒绝停止后最后一个窗口的计数留在
///   内存里，与 TCP 相同的口径（15 册 §9）。
struct UdpSlot {
    /// 键标签：0 = 空槽；高 8 位是键形态，低 8 位是 `AclDeny` 的前缀长度
    tag: AtomicU16,
    /// `AclDeny` 键的地址字节（v4 占低 4 字节；其余形态恒 0，tag 已区分）
    addr_lo: AtomicU64,
    addr_hi: AtomicU64,
    /// 本窗口已合并的条数（不含已写出的那条）
    pending: AtomicU64,
    /// 本窗口结束时刻（ms）；0 = 未开窗
    end: AtomicI64,
}

/// [`RejectKey`] 的原子编码：`(tag, addr_lo, addr_hi)`，`tag >> 8` 恒非 0
fn encode_key(key: RejectKey) -> (u16, u64, u64) {
    const ACL_DENY: u16 = 1;
    const NOT_ALLOWED: u16 = 2;
    const DENY_ALL: u16 = 3;
    const PROTOCOL: u16 = 4;
    const OTHER: u16 = 5;
    match key {
        RejectKey::AclDeny(net) => {
            let (bytes, prefix) = net.octets_and_prefix();
            let mut lo = [0u8; 8];
            let mut hi = [0u8; 8];
            lo.copy_from_slice(&bytes[..8]);
            hi.copy_from_slice(&bytes[8..]);
            (
                (ACL_DENY << 8) | u16::from(prefix),
                u64::from_le_bytes(lo),
                u64::from_le_bytes(hi),
            )
        }
        RejectKey::AclNotAllowed => (NOT_ALLOWED << 8, 0, 0),
        RejectKey::AclDenyAll => (DENY_ALL << 8, 0, 0),
        RejectKey::Protocol => (PROTOCOL << 8, 0, 0),
        RejectKey::Other => (OTHER << 8, 0, 0),
    }
}

impl UdpSlot {
    const fn new() -> Self {
        Self {
            tag: AtomicU16::new(0),
            addr_lo: AtomicU64::new(0),
            addr_hi: AtomicU64::new(0),
            pending: AtomicU64::new(0),
            end: AtomicI64::new(0),
        }
    }

    /// 键是否落在这一槽（只读，热路径）
    ///
    /// tag 用 Acquire 与 `store_key` 的 Release 配对：tag 可见时地址字节一定已写全。
    /// tag == 0（键还没写）不可能与任何键相等（键形态编码都在高 8 位，恒非 0）。
    fn matches(&self, tag: u16, lo: u64, hi: u64) -> bool {
        self.tag.load(Ordering::Acquire) == tag
            && ((tag >> 8) != 1
                || (self.addr_lo.load(Ordering::Relaxed) == lo
                    && self.addr_hi.load(Ordering::Relaxed) == hi))
    }

    /// 写入键（先地址后标签；标签非 0 即「槽已占用」）
    fn store_key(&self, tag: u16, lo: u64, hi: u64) {
        self.addr_lo.store(lo, Ordering::Relaxed);
        self.addr_hi.store(hi, Ordering::Relaxed);
        self.tag.store(tag, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(text: &str) -> Net {
        Net::parse(text).expect("测试规则")
    }

    fn enabled_log() -> RejectLog {
        RejectLog::new(1, false)
    }

    /// 默认关：一次 `note` 都不写（这是「升级后行为不变」的全部依据）
    #[test]
    fn disabled_log_writes_nothing() {
        let log = RejectLog::new(-1, false);
        assert!(!log.enabled());
        assert!(log.note(RejectKey::AclNotAllowed, 1_000).is_none());
        // 全局开启后跟随模式要立刻生效，且不算「隧道字段变了」
        assert!(!log.align(-1, true));
        assert!(log.enabled());
        assert!(log.note(RejectKey::AclNotAllowed, 1_000).is_some());
    }

    /// 首条立即写；60s 内只返回 `None`；跨窗口那条带的是**上一个窗口**的次数
    #[test]
    fn first_line_is_written_immediately_then_summarized() {
        let log = enabled_log();
        let key = RejectKey::AclDeny(net("10.9.0.0/16"));
        assert_eq!(
            log.note(key, 1_000).as_deref(),
            Some("被来源规则拒绝（隧道 deny 命中 10.9.0.0/16）"),
            "首条必须立即落库，且不带次数"
        );
        for _ in 0..3 {
            assert!(log.note(key, 1_100).is_none(), "窗口内只累计，不落库");
        }
        assert_eq!(
            log.note(key, 61_000).as_deref(),
            Some("被来源规则拒绝（隧道 deny 命中 10.9.0.0/16）：上一窗口另有 3 次"),
            "跨窗口那条要报上一个窗口合并掉的条数"
        );
        // 上一个窗口没合并过就不写这一段
        assert_eq!(
            log.note(key, 121_000).as_deref(),
            Some("被来源规则拒绝（隧道 deny 命中 10.9.0.0/16）")
        );
    }

    /// 稀疏拒绝一条都不会被合并：一小时被拒一次，每次都立即落库
    #[test]
    fn sparse_denials_are_never_merged() {
        let log = enabled_log();
        let key = RejectKey::AclNotAllowed;
        for minute in 0..5 {
            let text = log
                .note(key, minute * 61_000)
                .expect("稀疏拒绝必须每次都记");
            assert!(!text.contains("上一窗口另有"), "{text}");
        }
    }

    /// 不同规则各有各的窗口，互不影响
    #[test]
    fn distinct_keys_do_not_share_windows() {
        let log = enabled_log();
        let a = RejectKey::AclDeny(net("10.0.0.0/8"));
        let b = RejectKey::AclDeny(net("192.168.0.0/16"));
        assert!(log.note(a, 1_000).is_some());
        assert!(
            log.note(b, 1_000).is_some(),
            "另一条规则在它自己的窗口里是首条"
        );
        assert!(log.note(a, 1_100).is_none());
        assert!(log.note(b, 1_100).is_none());
    }

    /// 基数上限：第 9 种规则并入 `Other`，且「不再单独归因」的提示只出一次
    #[test]
    fn key_overflow_collapses_into_other() {
        let log = enabled_log();
        for i in 0..MAX_KEYS {
            let key = RejectKey::AclDeny(net(&format!("10.{i}.0.0/16")));
            assert!(log.note(key, 1_000).is_some(), "前 8 种各自成行");
        }
        let overflow = RejectKey::AclDeny(net("172.16.0.0/12"));
        let first = log.note(overflow, 1_000).expect("第 9 种要归到 Other");
        assert!(first.contains("其余规则不再单独归因"), "{first}");
        let again = log
            .note(RejectKey::AclDeny(net("172.17.0.0/16")), 61_000)
            .expect("Other 的窗口到点仍要输出");
        assert!(
            !again.contains("其余规则不再单独归因"),
            "提示只出现一次: {again}"
        );
    }

    /// `align` 只在 DB 字段变化时返回 `true`：否则每轮 reconcile 都会记快照
    #[test]
    fn align_reports_only_field_changes() {
        let log = RejectLog::new(-1, false);
        assert!(!log.align(-1, false), "值没变不该上报");
        assert!(log.align(1, false), "0 → 1 要上报");
        assert!(!log.align(1, true), "全局翻转不是隧道字段变化");
        assert!(log.enabled(), "`1` 强制记录，不受全局影响");
        assert!(log.align(-1, true), "1 → -1 要上报");
        assert!(log.enabled(), "跟随全局时全局开着就该记录");
        assert!(log.align(0, true), "-1 → 0 要上报");
        assert!(!log.align(0, true), "同一个值不重复上报");
        assert!(!log.enabled(), "`0` 强制不记");
        // 越界值按「跟随全局」处理，不能变成「强制开」
        assert!(log.align(-7, false));
        assert!(!log.enabled());
    }

    // ------------------------------------------------------------ note_udp（阶段 3）

    /// UDP 关闭时零写入；打开后跟随（与 TCP 的 `disabled_log_writes_nothing` 同型）
    #[test]
    fn udp_disabled_log_writes_nothing() {
        let log = RejectLog::new(-1, false);
        assert!(
            log.note_udp(RejectKey::AclNotAllowed, 1_000).is_none(),
            "默认关：UDP 一条也不写"
        );
        assert!(!log.align(-1, true));
        assert_eq!(
            log.note_udp(RejectKey::AclNotAllowed, 1_000).as_deref(),
            Some("被来源规则拒绝（来源不在 allow 列表内）"),
            "全局开启后立刻生效，文案与 TCP 完全一致"
        );
    }

    /// 首条立即写；窗口内只累计；跨窗口那条带**上一个窗口**的次数
    #[test]
    fn udp_first_line_is_written_immediately_then_summarized() {
        let log = enabled_log();
        let key = RejectKey::AclDeny(net("10.9.0.0/16"));
        assert_eq!(
            log.note_udp(key, 1_000).as_deref(),
            Some("被来源规则拒绝（隧道 deny 命中 10.9.0.0/16）"),
            "首条必须立即落库，且不带次数"
        );
        for _ in 0..3 {
            assert!(log.note_udp(key, 1_100).is_none(), "窗口内只累计，不落库");
        }
        assert_eq!(
            log.note_udp(key, 61_000).as_deref(),
            Some("被来源规则拒绝（隧道 deny 命中 10.9.0.0/16）：上一窗口另有 3 次"),
            "跨窗口那条要报上一个窗口合并掉的条数"
        );
        assert_eq!(
            log.note_udp(key, 121_000).as_deref(),
            Some("被来源规则拒绝（隧道 deny 命中 10.9.0.0/16）")
        );
    }

    /// UDP 的稀疏拒绝同样一条都不合并
    #[test]
    fn udp_sparse_denials_are_never_merged() {
        let log = enabled_log();
        let key = RejectKey::AclDeny(net("192.168.0.0/16"));
        for minute in 0..5 {
            let text = log
                .note_udp(key, minute * 61_000)
                .expect("稀疏拒绝必须每次都记");
            assert!(!text.contains("上一窗口另有"), "{text}");
        }
    }

    /// 不同规则各占各的槽，互不影响；TCP 与 UDP 的窗口也是两份状态
    #[test]
    fn udp_distinct_keys_do_not_share_slots() {
        let log = enabled_log();
        let a = RejectKey::AclDeny(net("10.0.0.0/8"));
        let b = RejectKey::AclDeny(net("2001:db8::/32"));
        assert!(log.note_udp(a, 1_000).is_some());
        assert!(
            log.note_udp(b, 1_000).is_some(),
            "另一条规则在它自己的槽里是首条"
        );
        assert!(log.note_udp(a, 1_100).is_none());
        assert!(log.note_udp(b, 1_100).is_none());
        // TCP 侧的窗口与 UDP 侧互不串账
        assert!(
            log.note(a, 1_100).is_some(),
            "TCP 的窗口不该被 UDP 已占用影响"
        );
    }

    /// 槽位上限：第 9 种规则并入 `Other`（专用末位槽），提示只出一次
    #[test]
    fn udp_key_overflow_collapses_into_other() {
        let log = enabled_log();
        for i in 0..MAX_KEYS {
            let key = RejectKey::AclDeny(net(&format!("10.{i}.0.0/16")));
            assert!(log.note_udp(key, 1_000).is_some(), "前 8 种各自成槽");
        }
        let first = log
            .note_udp(RejectKey::AclDeny(net("172.16.0.0/12")), 1_000)
            .expect("第 9 种要归到 Other");
        assert!(first.contains("其余规则不再单独归因"), "{first}");
        let again = log
            .note_udp(RejectKey::AclDeny(net("172.17.0.0/16")), 61_000)
            .expect("Other 的窗口到点仍要输出");
        assert!(
            !again.contains("其余规则不再单独归因"),
            "提示只出现一次: {again}"
        );
    }

    /// 同一条规则的等价写法必须落在同一个槽：`Net` 规范化（主机位清零）的结果
    #[test]
    fn udp_equivalent_spellings_share_a_slot() {
        let log = enabled_log();
        assert!(
            log.note_udp(RejectKey::AclDeny(net("10.9.1.2/16")), 1_000)
                .is_some(),
            "首条落库"
        );
        // 同一条规则的第二种写法在窗口内被合并，而不是另开一个槽
        assert!(
            log.note_udp(RejectKey::AclDeny(net("10.9.0.0/16")), 1_100)
                .is_none(),
            "等价写法不能各占一个 60s 窗口"
        );
    }
}

//! 进程级计数器：只放「没法从现成结构里读出来」的量。
//!
//! 这些数一旦只写进日志，线上就再也回答不了「到底发生过几次」——日志会被轮转、
//! 会被 grep 漏掉，也不会进 Prometheus。凡是需要用来报警的量都放这里，
//! 由 `admin/health.rs` 的 `/v1/metrics` 输出。
//!
//! # 测试约定
//!
//! 全局计数在并行测试间共享，`test_lock()` 只对主动取锁的测试生效，覆盖不到未取锁的
//! 用例，也拦不住后台任务（连接日志写任务关停、调度器、Supervisor 重建）。写用例时：
//!
//! 1. 断言「本次精确增量 / 保持不变」的用例必须持 `test_lock()`，且锁内只留
//!    「读 `before` → 触发 → 断言」最小段，建库 / 准备数据 / 长等待放锁外；
//! 2. 只验「有增长 / 单调不降」的用例用 `>`、`>=` 或前后差值断言，不必持锁；
//! 3. 同步 `#[test]` 不能 `.await` 取锁，应改写成 `#[tokio::test]` 后取锁，
//!    或改为第 2 条的相对断言。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

/// 连接日志条目的类别（按条目派生，与三通道一一对应）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnLogClass {
    Denied,
    Failed,
    Ok,
}

impl ConnLogClass {
    pub const ALL: [Self; 3] = [Self::Denied, Self::Failed, Self::Ok];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Denied => "denied",
            Self::Failed => "failed",
            Self::Ok => "ok",
        }
    }

    pub(crate) fn index(self) -> usize {
        self as usize
    }
}

/// 连接日志未入库的原因（固定三值，标签基数有界）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnLogDropReason {
    QueueFull,
    WriterClosed,
    WriteFailed,
}

impl ConnLogDropReason {
    pub const ALL: [Self; 3] = [Self::QueueFull, Self::WriterClosed, Self::WriteFailed];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::QueueFull => "queue_full",
            Self::WriterClosed => "writer_closed",
            Self::WriteFailed => "write_failed",
        }
    }

    pub(crate) fn index(self) -> usize {
        self as usize
    }
}

/// 连接日志丢弃计数的两个轴（维度随 `ALL.len()` 自动伸缩）
const CONNLOG_CLASSES: usize = ConnLogClass::ALL.len();
const CONNLOG_REASONS: usize = ConnLogDropReason::ALL.len();

// 判别值必须与 `ALL` 顺序一致：`index()` 靠 `as usize`，顺序错了计数会写到别的槽
const _: () = {
    let classes = ConnLogClass::ALL;
    let mut i = 0;
    while i < classes.len() {
        assert!(
            classes[i] as usize == i,
            "ConnLogClass::ALL 顺序必须与判别值一致"
        );
        i += 1;
    }
    let reasons = ConnLogDropReason::ALL;
    let mut i = 0;
    while i < reasons.len() {
        assert!(
            reasons[i] as usize == i,
            "ConnLogDropReason::ALL 顺序必须与判别值一致"
        );
        i += 1;
    }
};

/// 进程级计数器集合
///
/// 全部字段用 `const` 初始化，`static METRICS` 没有运行时初始化成本；进程内单实例，
/// 由下方各 `*_inc` / `*_total` 门面读写，调用点无需感知存储形态。将来若进程内要并存
/// 多个服务端实例，再把 `METRICS` 换成注入的 `Arc<Metrics>`。
struct Metrics {
    proto_reject: AtomicU64,
    proto_legacy: AtomicU64,
    admin_miss: AtomicU64,
    bytes_in: AtomicU64,
    bytes_out: AtomicU64,
    /// 连接日志未入库计数：`[class][reason]` 二维表
    ///
    /// 用二维数组而不是展平下标（`class * 3 + reason`）：新增枚举变体时维度随
    /// `ALL.len()` 自动增长，越界会 panic，不会静默串写到相邻类别的槽位。
    connlog_dropped: [[AtomicU64; CONNLOG_REASONS]; CONNLOG_CLASSES],
    audit_write_failed: AtomicU64,
    geo_denied: AtomicU64,
    geo_global_denied: AtomicU64,
    geo_load_errors: AtomicU64,
    tunnel_restarts: AtomicU64,
    schedule_fired: AtomicU64,
    schedule_failed: AtomicU64,
    schedule_restarts: AtomicU64,
    /// 按「接入方式 + 失败原因」的握手失败计数
    ///
    /// 一个接入点在同端口上协商五种方式，失败原因此前只进 `debug!` 日志：线上出问题时
    /// 既答不出「哪个方式在失败」，也答不出「是路径不匹配还是 UDP 被挡」。标签基数受控——
    /// `carrier` 取已实现的方式名或 `unknown`，`reason` 取
    /// [`frl_transport::endpoint::FailureReason`] 的固定分类，都来自代码常量，不会有自由文本。
    handshake_failed: LazyLock<Mutex<BTreeMap<(&'static str, &'static str), u64>>>,
}

impl Metrics {
    const fn new() -> Self {
        Self {
            proto_reject: AtomicU64::new(0),
            proto_legacy: AtomicU64::new(0),
            admin_miss: AtomicU64::new(0),
            bytes_in: AtomicU64::new(0),
            bytes_out: AtomicU64::new(0),
            connlog_dropped: [const { [const { AtomicU64::new(0) }; CONNLOG_REASONS] };
                CONNLOG_CLASSES],
            audit_write_failed: AtomicU64::new(0),
            geo_denied: AtomicU64::new(0),
            geo_global_denied: AtomicU64::new(0),
            geo_load_errors: AtomicU64::new(0),
            tunnel_restarts: AtomicU64::new(0),
            schedule_fired: AtomicU64::new(0),
            schedule_failed: AtomicU64::new(0),
            schedule_restarts: AtomicU64::new(0),
            handshake_failed: LazyLock::new(|| Mutex::new(BTreeMap::new())),
        }
    }
}

static METRICS: Metrics = Metrics::new();

/// 数据面累计流量（进程级，只会递增）
///
/// 逐隧道计数挂在监听运行态上，隧道禁用 / 改端口 / 重建监听都会连同计数器一起
/// 销毁，求和结果会**回落**；`frl_bytes_*_total` 声明为 counter、overview 写着
/// 「自本次启动累计」，都必须单调。因此「累计」只能读这里，逐隧道的数只用于
/// 「这条隧道自监听起」的展示。
pub fn add_bytes(bytes_in: u64, bytes_out: u64) {
    if bytes_in > 0 {
        METRICS.bytes_in.fetch_add(bytes_in, Ordering::Relaxed);
    }
    if bytes_out > 0 {
        METRICS.bytes_out.fetch_add(bytes_out, Ordering::Relaxed);
    }
}

pub fn bytes_in_total() -> u64 {
    METRICS.bytes_in.load(Ordering::Relaxed)
}

pub fn bytes_out_total() -> u64 {
    METRICS.bytes_out.load(Ordering::Relaxed)
}

/// 管理面未命中的请求数（前缀之外被断连 + 前缀之内 404，这是「有人在扫」的唯一信号）
pub fn admin_miss_inc() {
    METRICS.admin_miss.fetch_add(1, Ordering::Relaxed);
}

pub fn admin_miss_total() -> u64 {
    METRICS.admin_miss.load(Ordering::Relaxed)
}

/// 记录一条未入库的连接日志（队列满 / 写任务已退出 / 写库失败）
///
/// 丢弃意味着这段时间的连接审计有缺口，必须能被 Prometheus 看到；总量不单独记账，
/// 由 3×3 明细快照求和，保证两个指标始终一致。
pub fn connlog_dropped_inc(class: ConnLogClass, reason: ConnLogDropReason) {
    METRICS.connlog_dropped[class.index()][reason.index()].fetch_add(1, Ordering::Relaxed);
}

/// 3×3 明细快照：`[class][reason]`；一次快照供总量与带标签输出共用
pub fn connlog_dropped_snapshot() -> [[u64; CONNLOG_REASONS]; CONNLOG_CLASSES] {
    std::array::from_fn(|class| {
        std::array::from_fn(|reason| METRICS.connlog_dropped[class][reason].load(Ordering::Relaxed))
    })
}

/// 全部未入库路径之和（原 `frl_connlog_dropped_total` 语义扩展）
pub fn connlog_dropped_total() -> u64 {
    connlog_dropped_snapshot().into_iter().flatten().sum()
}

/// 服务端进程内审计日志写库失败次数
pub fn audit_write_failed_inc() {
    METRICS.audit_write_failed.fetch_add(1, Ordering::Relaxed);
}

pub fn audit_write_failed_total() -> u64 {
    METRICS.audit_write_failed.load(Ordering::Relaxed)
}

/// 数据面因来源国家被拒绝的连接/包数
pub fn geo_denied_inc() {
    METRICS.geo_denied.fetch_add(1, Ordering::Relaxed);
}

pub fn geo_denied_total() -> u64 {
    METRICS.geo_denied.load(Ordering::Relaxed)
}

/// 被**全局**名单拒绝的次数（与总量之差即隧道名单拦下的）
///
/// 只留单一丢弃原因 `geo` 的话，线上分不清「全局合规下限在起作用」还是「某条隧道
/// 收得太紧」——前者要去调策略、后者要去调那条隧道，处置完全不同。
pub fn geo_global_denied_inc() {
    METRICS.geo_global_denied.fetch_add(1, Ordering::Relaxed);
}

pub fn geo_global_denied_total() -> u64 {
    METRICS.geo_global_denied.load(Ordering::Relaxed)
}

/// GeoIP 库加载/重载失败次数（失败时保留上一份快照，但要能被告警看到）
pub fn geo_load_error_inc() {
    METRICS.geo_load_errors.fetch_add(1, Ordering::Relaxed);
}

pub fn geo_load_errors_total() -> u64 {
    METRICS.geo_load_errors.load(Ordering::Relaxed)
}

/// 协议版本不兼容而被拒绝的接入次数
pub fn proto_reject_inc() {
    METRICS.proto_reject.fetch_add(1, Ordering::Relaxed);
}
pub fn proto_reject_total() -> u64 {
    METRICS.proto_reject.load(Ordering::Relaxed)
}

/// 隧道 accept 任务异常退出后被重建的次数
///
/// 这条计数是「端口其实已经死了但 UI 还显示 running」的唯一外部证据：正常重建
/// （改配置、禁用）不计，只有任务 panic 引起的重建才计。
pub fn tunnel_restart_inc() {
    METRICS.tunnel_restarts.fetch_add(1, Ordering::Relaxed);
}

pub fn tunnel_restart_total() -> u64 {
    METRICS.tunnel_restarts.load(Ordering::Relaxed)
}

/// 定时规则到点执行的次数（17 册；暂停期间不执行，不计入）
pub fn schedule_fired_inc() {
    METRICS.schedule_fired.fetch_add(1, Ordering::Relaxed);
}

pub fn schedule_fired_total() -> u64 {
    METRICS.schedule_fired.load(Ordering::Relaxed)
}

/// 定时调度本轮失败的次数（DB 错误等；规则保持到期、退避重试）
pub fn schedule_failed_inc() {
    METRICS.schedule_failed.fetch_add(1, Ordering::Relaxed);
}

pub fn schedule_failed_total() -> u64 {
    METRICS.schedule_failed.load(Ordering::Relaxed)
}

/// 定时调度任务心跳超时后被重建的次数（大于 0 表示调度器曾经静默死亡）
pub fn schedule_restarts_inc() {
    METRICS.schedule_restarts.fetch_add(1, Ordering::Relaxed);
}

pub fn schedule_restarts_total() -> u64 {
    METRICS.schedule_restarts.load(Ordering::Relaxed)
}

/// 以兼容窗口内旧协议版本成功接入的次数（该升级了）
pub fn proto_legacy_inc() {
    METRICS.proto_legacy.fetch_add(1, Ordering::Relaxed);
}

pub fn proto_legacy_total() -> u64 {
    METRICS.proto_legacy.load(Ordering::Relaxed)
}

/// 记录一次握手失败（`carrier` / `reason` 必须是常量，否则标签基数会失控）
pub fn handshake_failed_inc(carrier: &'static str, reason: &'static str) {
    let mut map = METRICS
        .handshake_failed
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    *map.entry((carrier, reason)).or_insert(0) += 1;
}

/// 快照：按 `(carrier, reason)` 排序，保证输出稳定可比对
pub fn handshake_failed_snapshot() -> Vec<(&'static str, &'static str, u64)> {
    let map = METRICS
        .handshake_failed
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    map.iter()
        .map(|((carrier, reason), n)| (*carrier, *reason, *n))
        .collect()
}

/// 全局计数在并行测试间共享：涉「精确增量 / 保持不变」断言的异步用例取此锁串行
///
/// 只对主动取锁的测试生效：未取锁的用例与后台任务（写任务关停、调度器、Supervisor
/// 重建）仍可能写全局计数，规格见模块文档「测试约定」。锁内只留「读 `before` →
/// 触发 → 断言」最小段，建库 / 准备数据 / 长等待放锁外。
#[cfg(test)]
pub(crate) fn test_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));
    &LOCK
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handshake_count(
        snapshot: &[(&'static str, &'static str, u64)],
        carrier: &str,
        reason: &str,
    ) -> u64 {
        snapshot
            .iter()
            .find(|(c, r, _)| *c == carrier && *r == reason)
            .map_or(0, |(_, _, n)| *n)
    }

    /// 同一 `(carrier, reason)` 必须累加到同一格而不是各记一条
    ///
    /// 断言只比对前后差值：不要求整表清空，其他测试并行写别的标签不会串扰。
    #[test]
    fn handshake_failures_accumulate_per_label() {
        let before = handshake_failed_snapshot();
        handshake_failed_inc("wss", "rejected");
        handshake_failed_inc("wss", "rejected");
        handshake_failed_inc("quic", "timeout");
        let after = handshake_failed_snapshot();

        let delta = |carrier: &str, reason: &str| {
            handshake_count(&after, carrier, reason) - handshake_count(&before, carrier, reason)
        };
        assert_eq!(delta("wss", "rejected"), 2, "同一标签应累加");
        assert_eq!(delta("quic", "timeout"), 1);
        assert_eq!(delta("wss", "timeout"), 0, "不得写到别的标签");
        let keys: Vec<_> = after.iter().map(|(c, r, _)| (*c, *r)).collect();
        let mut sorted = keys.clone();
        sorted.sort_unstable();
        assert_eq!(keys, sorted, "输出按 (carrier, reason) 排序");
    }

    /// 类别 / 原因的判别值必须与 `ALL` 顺序一致（二维计数表按 `index()` 寻址）
    #[test]
    fn connlog_drop_axes_are_dense_and_ordered() {
        for (i, class) in ConnLogClass::ALL.into_iter().enumerate() {
            assert_eq!(class.index(), i, "ConnLogClass::ALL 顺序与 index 不一致");
        }
        for (i, reason) in ConnLogDropReason::ALL.into_iter().enumerate() {
            assert_eq!(
                reason.index(),
                i,
                "ConnLogDropReason::ALL 顺序与 index 不一致"
            );
        }
        // 标签值必须唯一，避免 /metrics 两条序列同名
        let class_labels: std::collections::BTreeSet<_> =
            ConnLogClass::ALL.iter().map(|c| c.as_str()).collect();
        let reason_labels: std::collections::BTreeSet<_> =
            ConnLogDropReason::ALL.iter().map(|r| r.as_str()).collect();
        assert_eq!(class_labels.len(), ConnLogClass::ALL.len());
        assert_eq!(reason_labels.len(), ConnLogDropReason::ALL.len());
        let snapshot = connlog_dropped_snapshot();
        assert_eq!(snapshot.len(), ConnLogClass::ALL.len());
        assert_eq!(snapshot[0].len(), ConnLogDropReason::ALL.len());
    }
}

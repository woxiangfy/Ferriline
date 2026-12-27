//! 进程级计数器：只放「没法从现成结构里读出来」的量。
//!
//! 这些数一旦只写进日志，线上就再也回答不了「到底发生过几次」——日志会被轮转、
//! 会被 grep 漏掉，也不会进 Prometheus。凡是需要用来报警的量都放这里，
//! 由 `admin/health.rs` 的 `/v1/metrics` 输出。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

static PROTO_REJECT: AtomicU64 = AtomicU64::new(0);
static ADMIN_MISS: AtomicU64 = AtomicU64::new(0);
static PROTO_LEGACY: AtomicU64 = AtomicU64::new(0);
static BYTES_IN: AtomicU64 = AtomicU64::new(0);
static BYTES_OUT: AtomicU64 = AtomicU64::new(0);
static CONNLOG_DROPPED: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
static AUDIT_WRITE_FAILED: AtomicU64 = AtomicU64::new(0);
static GEO_DENIED: AtomicU64 = AtomicU64::new(0);
static GEO_GLOBAL_DENIED: AtomicU64 = AtomicU64::new(0);
static GEO_LOAD_ERRORS: AtomicU64 = AtomicU64::new(0);
static TUNNEL_RESTARTS: AtomicU64 = AtomicU64::new(0);
static SCHEDULE_FIRED: AtomicU64 = AtomicU64::new(0);
static SCHEDULE_FAILED: AtomicU64 = AtomicU64::new(0);
static SCHEDULE_RESTARTS: AtomicU64 = AtomicU64::new(0);

/// 数据面累计流量（进程级，只会递增）
///
/// 逐隧道计数挂在监听运行态上，隧道禁用 / 改端口 / 重建监听都会连同计数器一起
/// 销毁，求和结果会**回落**；`frl_bytes_*_total` 声明为 counter、overview 写着
/// 「自本次启动累计」，都必须单调。因此「累计」只能读这里，逐隧道的数只用于
/// 「这条隧道自监听起」的展示。
pub fn add_bytes(bytes_in: u64, bytes_out: u64) {
    if bytes_in > 0 {
        BYTES_IN.fetch_add(bytes_in, Ordering::Relaxed);
    }
    if bytes_out > 0 {
        BYTES_OUT.fetch_add(bytes_out, Ordering::Relaxed);
    }
}

pub fn bytes_in_total() -> u64 {
    BYTES_IN.load(Ordering::Relaxed)
}

pub fn bytes_out_total() -> u64 {
    BYTES_OUT.load(Ordering::Relaxed)
}

/// 管理面未命中的请求数（前缀之外被断连 + 前缀之内 404，这是「有人在扫」的唯一信号）
pub fn admin_miss_inc() {
    ADMIN_MISS.fetch_add(1, Ordering::Relaxed);
}

pub fn admin_miss_total() -> u64 {
    ADMIN_MISS.load(Ordering::Relaxed)
}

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

/// 记录一条未入库的连接日志（队列满 / 写任务已退出 / 写库失败）
///
/// 丢弃意味着这段时间的连接审计有缺口，必须能被 Prometheus 看到；总量不单独记账，
/// 由 3×3 明细快照求和，保证两个指标始终一致。
pub fn connlog_dropped_inc(class: ConnLogClass, reason: ConnLogDropReason) {
    let slot = class.index() * 3 + reason.index();
    CONNLOG_DROPPED[slot].fetch_add(1, Ordering::Relaxed);
}

/// 3×3 明细快照：`[class][reason]`；一次快照供总量与带标签输出共用
pub fn connlog_dropped_snapshot() -> [[u64; 3]; 3] {
    std::array::from_fn(|class| {
        std::array::from_fn(|reason| CONNLOG_DROPPED[class * 3 + reason].load(Ordering::Relaxed))
    })
}

/// 全部未入库路径之和（原 `frl_connlog_dropped_total` 语义扩展）
pub fn connlog_dropped_total() -> u64 {
    connlog_dropped_snapshot().into_iter().flatten().sum()
}

/// 服务端进程内审计日志写库失败次数
pub fn audit_write_failed_inc() {
    AUDIT_WRITE_FAILED.fetch_add(1, Ordering::Relaxed);
}

pub fn audit_write_failed_total() -> u64 {
    AUDIT_WRITE_FAILED.load(Ordering::Relaxed)
}

/// 数据面因来源国家被拒绝的连接/包数
pub fn geo_denied_inc() {
    GEO_DENIED.fetch_add(1, Ordering::Relaxed);
}

pub fn geo_denied_total() -> u64 {
    GEO_DENIED.load(Ordering::Relaxed)
}

/// 被**全局**名单拒绝的次数（与总量之差即隧道名单拦下的）
///
/// 只留单一丢弃原因 `geo` 的话，线上分不清「全局合规下限在起作用」还是「某条隧道
/// 收得太紧」——前者要去调策略、后者要去调那条隧道，处置完全不同。
pub fn geo_global_denied_inc() {
    GEO_GLOBAL_DENIED.fetch_add(1, Ordering::Relaxed);
}

pub fn geo_global_denied_total() -> u64 {
    GEO_GLOBAL_DENIED.load(Ordering::Relaxed)
}

/// GeoIP 库加载/重载失败次数（失败时保留上一份快照，但要能被告警看到）
pub fn geo_load_error_inc() {
    GEO_LOAD_ERRORS.fetch_add(1, Ordering::Relaxed);
}

pub fn geo_load_errors_total() -> u64 {
    GEO_LOAD_ERRORS.load(Ordering::Relaxed)
}

/// 协议版本不兼容而被拒绝的接入次数
pub fn proto_reject_inc() {
    PROTO_REJECT.fetch_add(1, Ordering::Relaxed);
}
pub fn proto_reject_total() -> u64 {
    PROTO_REJECT.load(Ordering::Relaxed)
}

/// 隧道 accept 任务异常退出后被重建的次数
///
/// 这条计数是「端口其实已经死了但 UI 还显示 running」的唯一外部证据：正常重建
/// （改配置、禁用）不计，只有任务 panic 引起的重建才计。
pub fn tunnel_restart_inc() {
    TUNNEL_RESTARTS.fetch_add(1, Ordering::Relaxed);
}

pub fn tunnel_restart_total() -> u64 {
    TUNNEL_RESTARTS.load(Ordering::Relaxed)
}

/// 定时规则到点执行的次数（17 册；暂停期间不执行，不计入）
pub fn schedule_fired_inc() {
    SCHEDULE_FIRED.fetch_add(1, Ordering::Relaxed);
}

pub fn schedule_fired_total() -> u64 {
    SCHEDULE_FIRED.load(Ordering::Relaxed)
}

/// 定时调度本轮失败的次数（DB 错误等；规则保持到期、退避重试）
pub fn schedule_failed_inc() {
    SCHEDULE_FAILED.fetch_add(1, Ordering::Relaxed);
}

pub fn schedule_failed_total() -> u64 {
    SCHEDULE_FAILED.load(Ordering::Relaxed)
}

/// 定时调度任务心跳超时后被重建的次数（大于 0 表示调度器曾经静默死亡）
pub fn schedule_restarts_inc() {
    SCHEDULE_RESTARTS.fetch_add(1, Ordering::Relaxed);
}

pub fn schedule_restarts_total() -> u64 {
    SCHEDULE_RESTARTS.load(Ordering::Relaxed)
}

/// 以兼容窗口内旧协议版本成功接入的次数（该升级了）
pub fn proto_legacy_inc() {
    PROTO_LEGACY.fetch_add(1, Ordering::Relaxed);
}

pub fn proto_legacy_total() -> u64 {
    PROTO_LEGACY.load(Ordering::Relaxed)
}

/// 按「接入方式 + 失败原因」的握手失败计数
///
/// 一个接入点在同端口上协商五种方式，失败原因此前只进 `debug!` 日志：线上出问题时
/// 既答不出「哪个方式在失败」，也答不出「是路径不匹配还是 UDP 被挡」。标签基数受控——
/// `carrier` 取已实现的方式名或 `unknown`，`reason` 取 [`frl_transport::endpoint::FailureReason`]
/// 的固定分类，都来自代码常量，不会有自由文本。
static HANDSHAKE_FAILED: LazyLock<Mutex<BTreeMap<(&'static str, &'static str), u64>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// 记录一次握手失败（`carrier` / `reason` 必须是常量，否则标签基数会失控）
pub fn handshake_failed_inc(carrier: &'static str, reason: &'static str) {
    let mut map = HANDSHAKE_FAILED
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    *map.entry((carrier, reason)).or_insert(0) += 1;
}

/// 快照：按 `(carrier, reason)` 排序，保证输出稳定可比对
pub fn handshake_failed_snapshot() -> Vec<(&'static str, &'static str, u64)> {
    let map = HANDSHAKE_FAILED
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    map.iter()
        .map(|((carrier, reason), n)| (*carrier, *reason, *n))
        .collect()
}

#[cfg(test)]
pub fn handshake_failed_reset() {
    HANDSHAKE_FAILED
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .clear();
}

/// 全局计数在并行测试间共享：涉计数断言的异步用例取此锁串行
#[cfg(test)]
pub(crate) fn test_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));
    &LOCK
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 标签必须是固定分类、且同一 `(carrier, reason)` 累加而不是各记一条
    #[test]
    fn handshake_failures_accumulate_per_label() {
        handshake_failed_reset();
        handshake_failed_inc("wss", "rejected");
        handshake_failed_inc("wss", "rejected");
        handshake_failed_inc("quic", "timeout");

        let snapshot = handshake_failed_snapshot();
        assert_eq!(
            snapshot,
            vec![("quic", "timeout", 1), ("wss", "rejected", 2)],
            "同一标签应累加，输出按 (carrier, reason) 排序"
        );
        handshake_failed_reset();
    }
}

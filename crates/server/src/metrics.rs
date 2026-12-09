//! 进程级计数器：只放「没法从现成结构里读出来」的量。
//!
//! 这些数一旦只写进日志，线上就再也回答不了「到底发生过几次」——日志会被轮转、
//! 会被 grep 漏掉，也不会进 Prometheus。凡是需要用来报警的量都放这里，
//! 由 `admin/health.rs` 的 `/metrics` 输出。

use std::sync::atomic::{AtomicU64, Ordering};

static PROTO_REJECT: AtomicU64 = AtomicU64::new(0);
static ADMIN_MISS: AtomicU64 = AtomicU64::new(0);
static PROTO_LEGACY: AtomicU64 = AtomicU64::new(0);

/// 管理面入口前缀之外的请求数（这是「有人在扫」的唯一信号）
pub fn admin_miss_inc() {
    ADMIN_MISS.fetch_add(1, Ordering::Relaxed);
}

pub fn admin_miss_total() -> u64 {
    ADMIN_MISS.load(Ordering::Relaxed)
}

/// 协议版本不兼容而被拒绝的接入次数
pub fn proto_reject_inc() {
    PROTO_REJECT.fetch_add(1, Ordering::Relaxed);
}

pub fn proto_reject_total() -> u64 {
    PROTO_REJECT.load(Ordering::Relaxed)
}

/// 以兼容窗口内旧协议版本成功接入的次数（该升级了）
pub fn proto_legacy_inc() {
    PROTO_LEGACY.fetch_add(1, Ordering::Relaxed);
}

pub fn proto_legacy_total() -> u64 {
    PROTO_LEGACY.load(Ordering::Relaxed)
}

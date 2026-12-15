//! 隧道数据面的计数与 accept 限速。
//!
//! 计数器是「每条隧道一份」的原子聚合：TCP 看在途连接、UDP 看在途会话，字节
//! 统一经 [`TunnelCounters::add_in`] / [`TunnelCounters::add_out`] 结算，同时进逐隧道
//! 与进程级累计（见 `crate::metrics`）。丢弃按 [`DropReason`] 分原因计数，避免
//! 「被扫描」「被 ACL 拒」「目标挂了」「表满」在指标上长得一样。

use std::collections::BTreeMap;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// 丢弃原因
///
/// 早先所有丢弃共用一个 `dropped` 计数，于是「被扫描」「被 ACL 拒」「目标挂了」
/// 「会话表满」「发送队列满」在指标上长得一模一样：既没法据此告警，也没法判断
/// 该调 ACL、调容量还是查目标。按原因拆开后，`dropped`（总数）仍保留，便于旧
/// 报表继续工作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DropReason {
    /// 每隧道 accept 速率超限
    RateLimit,
    /// 来源白/黑名单不匹配
    Acl,
    /// 来源国家不在允许范围
    Geo,
    /// 目标健康检查判定不可用，快速拒绝
    TargetDown,
    /// UDP 会话表已满
    TableFull,
    /// UDP 会话发送队列已满
    QueueFull,
    /// 客户端离线 / 没有可用会话
    Offline,
    /// 并发流配额用尽
    Quota,
    /// UDP 包超过单包上限
    Oversize,
    /// 开流或写流头失败
    OpenStream,
    /// 隧道级并发连接上限（`tunnels.max_conns`）已满
    TunnelLimit,
    /// 域名已命中但该隧道不接受此协议（TLS / HTTP 与 protocol 不符）
    Protocol,
}

impl DropReason {
    const COUNT: usize = 12;

    const ALL: [Self; Self::COUNT] = [
        Self::RateLimit,
        Self::Acl,
        Self::Geo,
        Self::TargetDown,
        Self::TableFull,
        Self::QueueFull,
        Self::Offline,
        Self::Quota,
        Self::Oversize,
        Self::OpenStream,
        Self::TunnelLimit,
        Self::Protocol,
    ];

    /// 指标标签值（`frl_tunnel_dropped_reason_total{reason=...}`）
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::RateLimit => "rate_limit",
            Self::Acl => "acl",
            Self::Geo => "geo",
            Self::TargetDown => "target_down",
            Self::TableFull => "table_full",
            Self::QueueFull => "queue_full",
            Self::Offline => "offline",
            Self::Quota => "quota",
            Self::Oversize => "oversize",
            Self::OpenStream => "open_stream",
            Self::TunnelLimit => "tunnel_limit",
            Self::Protocol => "protocol",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// 单条隧道的并发与字节计数
#[derive(Debug, Default)]
pub(crate) struct TunnelCounters {
    /// TCP：在途连接数；UDP：在途会话数
    pub(crate) active: AtomicUsize,
    pub(crate) total: AtomicU64,
    /// 未正常完成的连接（开流失败、转发中断等）
    pub(crate) failed: AtomicU64,
    pub(crate) bytes_in: AtomicU64,
    pub(crate) bytes_out: AtomicU64,
    /// 按 [`DropReason`] 下标计数
    dropped: [AtomicU64; DropReason::COUNT],
}

impl TunnelCounters {
    /// 结算「公网 → 隧道」字节：同时累加进程级累计（overview / Prometheus 用）
    pub(crate) fn add_in(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        self.bytes_in.fetch_add(bytes, Ordering::Relaxed);
        crate::metrics::add_bytes(bytes, 0);
    }

    /// 结算「隧道 → 公网」字节
    pub(crate) fn add_out(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        self.bytes_out.fetch_add(bytes, Ordering::Relaxed);
        crate::metrics::add_bytes(0, bytes);
    }

    pub(crate) fn drop_inc(&self, reason: DropReason) {
        self.dropped[reason.index()].fetch_add(1, Ordering::Relaxed);
    }

    /// 记一次失败连接（只在错误分支调用）
    pub(crate) fn fail_inc(&self) {
        self.failed.fetch_add(1, Ordering::Relaxed);
    }

    /// 丢弃总数（等于各原因之和）
    pub(crate) fn dropped_total(&self) -> u64 {
        self.dropped
            .iter()
            .map(|counter| counter.load(Ordering::Relaxed))
            .sum()
    }

    /// 按原因拆分（只带非零项，避免 JSON 与指标里塞满 0）
    pub(crate) fn dropped_by_reason(&self) -> BTreeMap<&'static str, u64> {
        DropReason::ALL
            .iter()
            .filter_map(|reason| {
                let count = self.dropped[reason.index()].load(Ordering::Relaxed);
                (count > 0).then(|| (reason.as_str(), count))
            })
            .collect()
    }
}

/// 每秒 accept 计数器（简单的固定窗口限速）
#[derive(Debug)]
pub(crate) struct AcceptRate {
    window: StdMutex<(Instant, u32)>,
}

impl AcceptRate {
    pub(crate) fn new() -> Self {
        Self {
            window: StdMutex::new((Instant::now(), 0)),
        }
    }

    /// `per_sec == 0` 表示不限
    pub(crate) fn allow(&self, per_sec: u32) -> bool {
        if per_sec == 0 {
            return true;
        }
        let mut guard = self.window.lock().unwrap_or_else(|err| err.into_inner());
        let (start, count) = &mut *guard;
        if start.elapsed() >= Duration::from_secs(1) {
            *start = Instant::now();
            *count = 0;
        }
        if *count >= per_sec {
            return false;
        }
        *count += 1;
        true
    }
}

/// 隧道统计（管理面展示与验收用）
#[derive(Debug, Clone, serde::Serialize)]
pub struct TunnelStat {
    pub tunnel_id: i64,
    pub client_id: i64,
    pub client_name: String,
    pub kind: String,
    pub public_port: u16,
    /// TCP：在途公网连接数；UDP：在途会话数；全部断开后必须归零
    pub active_streams: usize,
    pub total_streams: u64,
    /// 未正常完成的连接数
    pub failed: u64,
    /// 公网 → 隧道（用户上传）的字节数
    pub bytes_in: u64,
    /// 隧道 → 公网（回给用户）的字节数
    pub bytes_out: u64,
    /// 丢弃总数（`dropped_by_reason` 之和）
    pub dropped: u64,
    /// 按原因拆分的丢弃数（只含非零项，原因见 `DropReason::as_str`）
    pub dropped_by_reason: BTreeMap<&'static str, u64>,
    /// 目标健康状态：up / down / unknown（探测未出结果或客户端离线）
    pub health: &'static str,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 回归：字节结算必须同时进「逐隧道」与「进程级累计」
    ///
    /// UDP 早先只写会话级计数、从不调用这里，导致 UDP 隧道流量在管理面与指标里
    /// 恒为 0；本用例锁住这条统一的结算入口。
    #[test]
    fn counters_account_bytes_and_drop_reasons() {
        let counters = TunnelCounters::default();
        let before_in = crate::metrics::bytes_in_total();
        let before_out = crate::metrics::bytes_out_total();

        counters.add_in(1024);
        counters.add_out(2048);
        assert_eq!(counters.bytes_in.load(Ordering::Relaxed), 1024);
        assert_eq!(counters.bytes_out.load(Ordering::Relaxed), 2048);
        assert!(
            crate::metrics::bytes_in_total() >= before_in + 1024,
            "进程级累计必须同步增长"
        );
        assert!(crate::metrics::bytes_out_total() >= before_out + 2048);

        counters.drop_inc(DropReason::TableFull);
        counters.drop_inc(DropReason::TableFull);
        counters.drop_inc(DropReason::Acl);
        assert_eq!(counters.dropped_total(), 3);
        let reasons = counters.dropped_by_reason();
        assert_eq!(reasons.get("table_full"), Some(&2));
        assert_eq!(reasons.get("acl"), Some(&1));
        assert!(!reasons.contains_key("queue_full"), "只带非零项");
    }
}

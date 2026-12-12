//! 目标健康状态（被动上报）。
//!
//! 服务端**看不到** `target_host:target_port`——那是客户端内网的地址，服务端能碰到
//! 的只有客户端那条隧道。所以健康也只能由客户端判定，但它不再「合成探测」：
//! 每条真实 TCP 数据流在客户端连目标那一步的成败就是证据，结论随 `StatsSync`
//! （`TunnelStats.health`）上报，服务端只做采信、过期与展示。
//!
//! 为什么删掉 5s 一次的 `Probe` 流：探测对目标产生的是周期性空连接（PROXY
//! protocol 目标上留下一串 400/ERR），结论却与真实流量没有区别；零流量隧道报
//! `unknown` 比报一个「探测出来的 up」更诚实。
//!
//! 这里只放状态常量、单元与字符串转换；判定在客户端（`client/session/table.rs`），
//! 展示汇总在 `stats.rs`。

use std::sync::atomic::{AtomicI64, AtomicU8, Ordering};

pub(crate) use frl_proto::msg::health::{
    DOWN as HEALTH_DOWN, UNKNOWN as HEALTH_UNKNOWN, UP as HEALTH_UP,
};

/// 上报过期阈值：两个 `StatsSync` 周期没有更新就视为 `unknown`
///
/// 由协议层的上报周期推导（`frl_proto::HEALTH_REPORT_STALE_MS`），不在这里写
/// 字面量：两端各写一份 30s / 60s 时，改一端不会报错，只会让过期判定悄悄失真。
/// 客户端掉线到会话被回收之间（QUIC 最长 20s）上报会断流，不能把离线前的
/// `up` 当成实时值一直挂着。
pub(crate) const HEALTH_STALE_MS: i64 = frl_proto::HEALTH_REPORT_STALE_MS;

pub(crate) fn health_str(value: u8) -> &'static str {
    frl_proto::msg::health::as_str(value)
}

/// 一条隧道的健康状态：值 + 最近一次证据的时间
///
/// 热路径（accept 闸门）只做两次原子读，不加锁；写侧是控制流的 `StatsSync` 与
/// 客户端重连时的复位。`apply` / `reset` 的调用点都在 `Supervisor` 的
/// `running` / `sni` 锁内，写者本身是串行的——两条会话不会交错写同一个单元。
/// 时间戳有两个用处：
/// 1. 同一客户端可能并行持有多条会话，取「后到」的 `up` / `down`，避免旧结论
///    覆盖新结论；
/// 2. 上报断流超过 [`HEALTH_STALE_MS`] 后退回 `unknown`，不拿旧值做快速拒绝。
#[derive(Debug, Default)]
pub(crate) struct HealthCell {
    state: AtomicU8,
    ts: AtomicI64,
    /// 连续连接失败次数（成功一次清零）：本机归属由服务端自己连目标，这是它的证据
    connect_failures: std::sync::atomic::AtomicU32,
}

impl HealthCell {
    /// 当前状态（过期按 `unknown` 处理）
    pub(crate) fn state(&self) -> u8 {
        if crate::store::now_ms() - self.ts.load(Ordering::Relaxed) > HEALTH_STALE_MS {
            return HEALTH_UNKNOWN;
        }
        self.state.load(Ordering::Relaxed)
    }

    /// 是否已被判死（accept 闸门用）
    pub(crate) fn is_down(&self) -> bool {
        self.state() == HEALTH_DOWN
    }

    /// 采信一条上报；返回状态是否发生变化
    ///
    /// 时间戳用**服务端收到上报的时刻**，不用客户端时钟：两端时钟偏一点不该让
    /// 一条隧道的健康值永远「过期」。非法取值直接丢弃。
    ///
    /// **`unknown` 不采信**：它表示「这条会话没有证据」，不是一条结论。主备选路下
    /// 备用会话永远分不到流，会每 30s 把所有隧道报成 `unknown`；照单全收的话，
    /// 备用会话会周期性抹掉主会话刚报的 `down` / `up`，快速拒绝就时灵时不灵。
    /// `down` 的退场不需要客户端显式报 `unknown`——它停止复述 `down` 之后，由
    /// [`HEALTH_STALE_MS`] 自动过期放行。
    pub(crate) fn apply(&self, state: u8) -> bool {
        if !frl_proto::msg::health::is_valid(state) || state == HEALTH_UNKNOWN {
            return false;
        }
        // 用「生效值」判断变化：`down` 过期之后再报一次 `down`，也算一次重新判定，
        // 否则日志里会漏掉「恢复失败」的时刻。
        let before = self.state();
        self.ts.store(crate::store::now_ms(), Ordering::Relaxed);
        self.state.store(state, Ordering::Relaxed);
        before != state
    }

    /// 退回 `unknown`（客户端重新接入、隧道目标变更时用）
    ///
    /// 掉线期间的结论只对「离线前的网络」成立；不复位的话，客户端刚回来就会撞上
    /// 「目标不可用、快速拒绝」，而它自己的新连接正是重新判定的唯一证据。
    /// 这里不推时间戳：`unknown` 的判定与时间无关，推进去也拦不住在途的旧上报
    /// （`apply` 按调用顺序覆盖，不比较时间戳）；旧上报若真带着 `down`，说明另一条
    /// 仍在线会话刚观测到它，本来就应该采信。
    pub(crate) fn reset(&self) -> bool {
        self.connect_failures.store(0, Ordering::Relaxed);
        self.state.swap(HEALTH_UNKNOWN, Ordering::Relaxed) != HEALTH_UNKNOWN
    }

    /// 本机归属：目标连上了，这是最可靠的「可达」证据
    pub(crate) fn note_connect_ok(&self) -> bool {
        self.connect_failures.store(0, Ordering::Relaxed);
        self.apply(HEALTH_UP)
    }

    /// 本机归属：目标连接失败（只认网络层原因），连续
    /// [`frl_proto::HEALTH_FAIL_THRESHOLD`] 次才判 `down`
    ///
    /// 阈值与客户端侧同源：一次失败可能只是目标在重启，不该立刻把整条隧道掐掉。
    pub(crate) fn note_connect_fail(&self) -> bool {
        let failures = self.connect_failures.fetch_add(1, Ordering::Relaxed) + 1;
        if failures < frl_proto::HEALTH_FAIL_THRESHOLD {
            return false;
        }
        self.apply(HEALTH_DOWN)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_unknown_and_follows_reports() {
        let cell = HealthCell::default();
        assert_eq!(cell.state(), HEALTH_UNKNOWN);
        assert!(!cell.is_down());

        assert!(cell.apply(HEALTH_UP), "首次上报应视为状态变化");
        assert_eq!(cell.state(), HEALTH_UP);
        assert!(!cell.apply(HEALTH_UP), "同值不重复上报");
        assert!(cell.apply(HEALTH_DOWN));
        assert!(cell.is_down());
    }

    /// 客户端离线时 `down` 不该被永远沿用：会话回收后没有新上报，自动退回 unknown
    #[test]
    fn stale_report_decays_to_unknown() {
        let cell = HealthCell::default();
        cell.apply(HEALTH_DOWN);
        cell.ts.store(
            crate::store::now_ms() - HEALTH_STALE_MS - 1,
            Ordering::Relaxed,
        );
        assert_eq!(cell.state(), HEALTH_UNKNOWN);
        assert!(!cell.is_down());
    }

    /// 非法取值不能被采信，否则管理面会出现「非 up 非 down 非 unknown」的第四种状态
    #[test]
    fn rejects_unknown_shape() {
        let cell = HealthCell::default();
        assert!(!cell.apply(9));
        assert_eq!(cell.state(), HEALTH_UNKNOWN);
    }

    /// 主备选路下备会话永远分不到流，会一直报 unknown；它不能抹掉主会话的结论
    #[test]
    fn unknown_report_does_not_erase_fresh_evidence() {
        let cell = HealthCell::default();
        assert!(cell.apply(HEALTH_DOWN));
        assert!(
            !cell.apply(HEALTH_UNKNOWN),
            "unknown 不是证据，不算状态变化"
        );
        assert_eq!(cell.state(), HEALTH_DOWN);
        assert!(cell.is_down());

        assert!(cell.apply(HEALTH_UP));
        assert!(!cell.apply(HEALTH_UNKNOWN));
        assert_eq!(cell.state(), HEALTH_UP);
    }

    /// `down` 过期后再报 `down` 是一次真实的重新判定，日志不能漏
    #[test]
    fn expiring_down_then_reporting_again_counts_as_change() {
        let cell = HealthCell::default();
        cell.apply(HEALTH_DOWN);
        cell.ts.store(
            crate::store::now_ms() - HEALTH_STALE_MS - 1,
            Ordering::Relaxed,
        );
        assert_eq!(cell.state(), HEALTH_UNKNOWN);
        assert!(cell.apply(HEALTH_DOWN));
    }

    #[test]
    fn reset_returns_to_unknown() {
        let cell = HealthCell::default();
        cell.apply(HEALTH_DOWN);
        assert!(cell.reset());
        assert_eq!(cell.state(), HEALTH_UNKNOWN);
        assert!(!cell.reset(), "已经是 unknown 时不算变化");
    }

    /// 本机归属（服务端自己连目标）的证据必须与客户端侧同口径：
    /// 第一次失败不判死，连续第二次才 `down`，成功一次即清零
    #[test]
    fn local_connect_evidence_uses_shared_threshold() {
        let cell = HealthCell::default();
        assert!(!cell.note_connect_fail(), "第一次失败不该立刻判死");
        assert_eq!(cell.state(), HEALTH_UNKNOWN);
        assert!(cell.note_connect_fail(), "连续第二次失败应判 down");
        assert!(cell.is_down());

        assert!(cell.note_connect_ok(), "一次成功就应恢复 up");
        assert_eq!(cell.state(), HEALTH_UP);
        // 成功会清零失败计数：之后的单次失败不能再判死
        assert!(!cell.note_connect_fail());
        assert_eq!(cell.state(), HEALTH_UP);
    }

    /// 改目标时失败计数也要清掉：否则新目标的第一次失败会继承旧目标的欠账
    #[test]
    fn reset_clears_failure_streak() {
        let cell = HealthCell::default();
        cell.note_connect_fail();
        // 状态本来就是 unknown，复位不产生状态变化；这里只关心失败计数被清零
        cell.reset();
        assert!(!cell.note_connect_fail(), "复位后应重新计数");
        assert_eq!(cell.state(), HEALTH_UNKNOWN);
    }
}

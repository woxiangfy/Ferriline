//! ferriline 协议层：控制帧、控制消息、流头、接入码。
//!
//! 本 crate 不依赖 tokio，也不做任何 I/O，便于单元测试与跨语言对照。

#![forbid(unsafe_code)]

pub mod carrier;
pub mod frame;
pub mod hex;
pub mod http;
pub mod invite;
pub mod msg;
pub mod rule;
pub mod sni;
pub mod stream;
pub mod target;

/// 协议主版本（ADR-008）
///
/// 服务端接受 [`PROTO_VER_MIN`]..=[`PROTO_VER`] 的客户端。
///
/// 2：流头由 5 字节扩到「6 字节 + 可选 PROXY 地址块」。这是**不兼容**变更——
/// 旧客户端只会读 5 字节，多出来的字节会被当成业务数据。
/// 3：删除健康探测流（`StreamKind` 只留 tcp/udp），健康状态改由客户端用真实
/// 数据连接被动判定，随 `StatsSync` 的 `TunnelStats.health` 上报。
///
/// 两版都是不兼容变更，因此窗口收紧为严格相等，滚动升级必须两端同次发布
/// （见 AGENTS.md 4.1）。
pub const PROTO_VER: u16 = 3;

/// 可接受的最低协议版本
///
/// 流头长度变了，跨版本互连一定损坏数据面，所以不保留 N-1 窗口。将来若再次
/// 出现「扩展段可协商」的变更，可以在会话里按 `proto_ver` 决定是否写扩展段，
/// 那时再把这里改回 `PROTO_VER - 1`。
pub const PROTO_VER_MIN: u16 = PROTO_VER;

/// 该协议版本能否被当前二进制接受
pub fn proto_compatible(ver: u16) -> bool {
    (PROTO_VER_MIN..=PROTO_VER).contains(&ver)
}

/// 兼容窗口内的旧版本：能连上，但应当提示升级
pub fn proto_deprecated(ver: u16) -> bool {
    proto_compatible(ver) && ver < PROTO_VER
}

/// 控制流心跳间隔（秒）
pub const HEARTBEAT_SECS: u64 = 15;

/// `StatsSync` 上报周期（秒）
///
/// 客户端按这个周期上报统计与健康；服务端用两份周期的长度判断「上报是否断流」。
/// 定义在协议层是因为它是**两端共用的时间契约**：只改一端会让健康过期判定失真
/// （客户端变慢 → 服务端把实时结论当过期；客户端变快 → 过期判定永远不触发）。
pub const STATS_INTERVAL_SECS: u64 = 30;

/// 健康上报的过期阈值（毫秒）：两个 `StatsSync` 周期
///
/// 会话回收（QUIC 最长 20s）期间上报会断流，一周期不够；超过两周期还收不到，
/// 只能承认「没有证据」，退回 `unknown` 而不是沿用离线前的 `up` / `down`。
pub const HEALTH_REPORT_STALE_MS: i64 = STATS_INTERVAL_SECS as i64 * 2 * 1000;

/// 连续多少次连接失败才把目标判成 `down`
///
/// 一次失败可能只是目标正在重启；连续两次才当作稳定结论。客户端（连内网目标）与
/// 服务端本机转发（连本机目标）共用这个阈值，否则同一套展示在不同部署形态下
/// 会给出不同的健康结论。
pub const HEALTH_FAIL_THRESHOLD: u32 = 2;

/// 会话判死时间（秒）：超过该时间未收到任何帧即断开
pub const DEAD_AFTER_SECS: u64 = 90;

/// 单次承载建连超时（秒）
pub const CONNECT_TIMEOUT_SECS: u64 = 10;

/// `Hello` 超时（秒）
pub const HELLO_TIMEOUT_SECS: u64 = 5;

/// 当前 客户端 / server 版本（编译期取自 Cargo）
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod compat_tests {
    use super::*;

    /// 窗口两端闭合：恰好被接受的边界最容易写错
    #[test]
    fn window_is_closed_at_both_ends() {
        assert!(proto_compatible(PROTO_VER));
        assert!(proto_compatible(PROTO_VER_MIN));
        assert!(!proto_compatible(PROTO_VER + 1), "高于服务端版本必须拒绝");
        if PROTO_VER_MIN > 1 {
            assert!(!proto_compatible(PROTO_VER_MIN - 1), "低于窗口下限必须拒绝");
        }
    }

    /// 过时标记只在兼容窗口内成立，窗口外不算「过时」而是「不兼容」
    #[test]
    fn deprecation_only_applies_inside_the_window() {
        assert!(!proto_deprecated(PROTO_VER));
        assert!(!proto_deprecated(PROTO_VER + 1));
        // 窗口收紧为严格相等时没有「旧版本」可标记，只有留了 N-1 才应命中
        if PROTO_VER_MIN < PROTO_VER {
            assert!(proto_deprecated(PROTO_VER_MIN));
        }
    }

    /// 健康过期阈值必须由上报周期推导：两处各写一个字面量时，改一端不会报错，
    /// 只会让「过期」判定悄悄失真
    #[test]
    fn health_staleness_follows_report_interval() {
        assert_eq!(
            HEALTH_REPORT_STALE_MS,
            STATS_INTERVAL_SECS as i64 * 2 * 1000,
            "过期阈值是两个上报周期"
        );
        assert!(
            HEALTH_REPORT_STALE_MS > STATS_INTERVAL_SECS as i64 * 1000,
            "低于一个周期会把正常上报判成过期"
        );
    }
}

/// 测试用确定性伪随机源（固定种子、纯 `u64` 运算，跨平台逐位一致）
///
/// 供解码器随机覆盖用例使用：不引入 dev-dependency，也不读取时间或熵源，
/// 失败时用固定种子 + 轮次即可原地复现并固化成回归向量。
#[cfg(test)]
pub(crate) mod test_rng {
    /// SplitMix64
    pub(crate) struct SplitMix64(u64);

    impl SplitMix64 {
        pub(crate) const fn new(seed: u64) -> Self {
            Self(seed)
        }

        pub(crate) fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        /// `[0, bound)` 内的值；测试用途不追求消除模偏
        pub(crate) fn below(&mut self, bound: usize) -> usize {
            (self.next_u64() % bound as u64) as usize
        }

        pub(crate) fn fill_bytes(&mut self, buf: &mut [u8]) {
            for byte in buf {
                *byte = (self.next_u64() >> 56) as u8;
            }
        }
    }
}

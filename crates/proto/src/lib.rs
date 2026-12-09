//! ferriline 协议层：控制帧、控制消息、流头、接入码。
//!
//! 本 crate 不依赖 tokio，也不做任何 I/O，便于单元测试与跨语言对照。

#![forbid(unsafe_code)]

pub mod carrier;
pub mod frame;
pub mod invite;
pub mod msg;
pub mod rule;
pub mod sni;
pub mod stream;

/// 协议主版本（ADR-008）
///
/// 服务端接受 [`PROTO_VER_MIN`]..=[`PROTO_VER`] 的客户端，兼容窗口为 N-1 一个版本。
/// 这样「服务端先升、客户端后升」的滚动升级不会造成全量断连。
pub const PROTO_VER: u16 = 1;

/// 可接受的最低协议版本：滚动升级窗口（N-1，最低到 1）
///
/// 版本 1 时窗口退化为严格相等；升到 2 开始自动兼容 1。要收窄窗口（例如确认
/// 旧客户端已全部升级）只需把这个表达式改成 `PROTO_VER`。
pub const PROTO_VER_MIN: u16 = if PROTO_VER > 1 { PROTO_VER - 1 } else { 1 };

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
        if PROTO_VER > 1 {
            assert!(proto_deprecated(PROTO_VER_MIN));
        }
    }
}

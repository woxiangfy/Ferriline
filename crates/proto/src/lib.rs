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
/// 服务端接受 [`PROTO_VER_MIN`]..=[`PROTO_VER`] 的客户端。
///
/// 2：流头由 5 字节扩到「6 字节 + 可选 PROXY 地址块」。这是**不兼容**变更——
/// 旧客户端只会读 5 字节，多出来的字节会被当成业务数据。因此本版窗口收紧为
/// 严格相等，滚动升级必须两端同次发布（见 AGENTS.md 4.1）。
pub const PROTO_VER: u16 = 2;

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
}

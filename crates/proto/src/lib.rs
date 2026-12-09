//! ferriline 协议层：控制帧、控制消息、流头、接入码。
//!
//! 本 crate 不依赖 tokio，也不做任何 I/O，便于单元测试与跨语言对照。

#![forbid(unsafe_code)]

pub mod carrier;
pub mod frame;
pub mod invite;
pub mod msg;
pub mod rule;
pub mod stream;

/// 协议主版本；不匹配直接拒绝（ADR-008）
pub const PROTO_VER: u16 = 1;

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

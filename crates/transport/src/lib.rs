//! 承载适配层：拨号/监听 + 一个双向通道（或在通道上跑 yamux）。
//!
//! 承载矩阵：`tcp` / `tls` / `ws` / `wss` / `httpupgrade`（yamux）+ `quic`（原生多流）。
//! 本 crate 不关心控制帧语义，只提供字节通道、握手与统一的 [`Session`] 抽象。

#![forbid(unsafe_code)]

pub mod endpoint;
pub mod frameio;
mod http;
pub mod httpupgrade;
pub mod quic;
pub mod relay;
pub mod session;
pub mod tls;
pub mod ws;
pub mod yamux_session;

use std::io;

pub use relay::{HALF_CLOSE_IDLE, RelayReport, kbps_to_bps, relay, relay_limited, stalled_total};
pub use session::{AsyncStream, BoxStream, Session};
pub use tokio_rustls::TlsAcceptor;
pub use yamux::Mode;
pub use yamux_session::{Stream, YamuxSession};

/// 承载名：`tcp`
pub const CARRIER_TCP: &str = "tcp";
/// 承载名：`tls`
pub const CARRIER_TLS: &str = "tls";
/// 承载名：`ws`
pub const CARRIER_WS: &str = "ws";
/// 承载名：`wss`
pub const CARRIER_WSS: &str = "wss";
/// 承载名：`httpupgrade`
pub const CARRIER_HTTPUPGRADE: &str = "httpupgrade";
/// 承载名：`quic`
pub const CARRIER_QUIC: &str = "quic";

/// 未通过鉴权 / 路径不匹配时的伪装响应（设计文档 8.7）
///
/// 只作用于 `ws` / `wss` / `httpupgrade` 的应用层握手阶段：
/// 普通 HTTP 探测看到的是「一台 nginx」，看不到产品名与版本。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decoy {
    /// 直接断开，不回任何字节
    Close,
    /// 假的 nginx 404 页面
    NotFound,
    /// 401 Unauthorized
    Unauthorized,
}

impl Decoy {
    /// HTTP 响应字节（`Close` 返回 None）
    pub fn http_response(self) -> Option<String> {
        match self {
            Self::Close => None,
            Self::NotFound => {
                let body = "<html>\r\n<head><title>404 Not Found</title></head>\r\n<body>\r\n<center><h1>404 Not Found</h1></center>\r\n<hr><center>nginx</center>\r\n</body>\r\n</html>\r\n";
                Some(format!(
                    "HTTP/1.1 404 Not Found\r\nServer: nginx\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                ))
            }
            Self::Unauthorized => Some(
                "HTTP/1.1 401 Unauthorized\r\nServer: nginx\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string(),
            ),
        }
    }
}

/// 承载层错误
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("网络 I/O 错误: {0}")]
    Io(#[from] io::Error),
    #[error("TLS 错误: {0}")]
    Tls(#[from] rustls::Error),
    #[error("TLS 握手失败: {0}")]
    TlsHandshake(String),
    #[error("yamux 连接错误: {0}")]
    Yamux(#[from] yamux::ConnectionError),
    #[error("控制帧错误: {0}")]
    Frame(#[from] frl_proto::frame::FrameError),
    #[error("消息序列化失败: {0}")]
    Json(#[from] serde_json::Error),
    #[error("证书文件缺少 PRIVATE KEY")]
    MissingPrivateKey,
    #[error("证书文件解析失败")]
    BadCertificate,
    #[error("会话已关闭")]
    Closed,
    #[error("建连超时")]
    Timeout,
    #[error("WebSocket 错误: {0}")]
    WebSocket(String),
    #[error("HTTP Upgrade 握手失败: {0}")]
    HttpUpgrade(String),
    #[error("QUIC 错误: {0}")]
    Quic(String),
    /// 接入点明确拒绝某种承载（未启用 / 路径不匹配 / 缺 TLS）
    ///
    /// 与网络错误分开是有意的：这类失败是确定性的，重试同一种承载不会有别的结果，
    /// 客户端据此立刻换下一种握手方式，而不是当成抖动重试。
    #[error("接入点拒绝该承载: {0}")]
    CarrierRejected(String),
}

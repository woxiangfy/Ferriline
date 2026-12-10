//! 接入点内的承载协商（ADR-014）。
//!
//! 一个 TCP 接入点只监听一个端口，却要在上面同时服务 `tls` / `wss` / `httpupgrade` / `ws` / `tcp`。
//! 判定只看连接自身的内容，不改协议、不看端口：
//!
//! 1. 首字节 `0x16` → TLS ClientHello：协商 `frl/1` 的是裸 `tls`，`http/1.1` 的是 HTTP 族；
//! 2. 首字节 `G` → 明文 HTTP 请求，同样进 HTTP 族（明文下是 `ws`）；
//! 3. 其余 → 直接当 yamux 字节流，即 `tcp` 承载（yamux 首字节是 version=0）。
//!
//! HTTP 族里再按 `Sec-WebSocket-Key` 区分：有这个头的是 WebSocket（`ws` / `wss`，交给
//! tungstenite），没有的是 `httpupgrade`（回 101 后走裸字节）。这是真实的协议差异而非猜测——
//! `ws` 缺这个头根本无法完成握手。
//!
//! 本模块只做「认出是哪种 + 把已读字节原样交回去」，不实现任何协议：握手仍由 `ws` /
//! `httpupgrade` 自己的 `server_from_head` 完成。

use std::io;
use std::time::Duration;

use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::Error;

/// 该接入点上允许的承载（承载名 + 升级路径）
#[derive(Debug, Clone)]
pub struct Allowed {
    pub carrier: String,
    pub path: String,
}

impl Allowed {
    pub fn new(carrier: impl Into<String>, path: impl Into<String>) -> Self {
        Self {
            carrier: carrier.into(),
            path: path.into(),
        }
    }
}

/// 协商结果：承载名 + 已就绪的字节通道
pub struct Negotiated {
    pub carrier: String,
    pub io: crate::BoxStream,
}

/// 在接入点上判定承载并完成该承载的握手
///
/// `acceptor` 为 `None` 表示该接入点没有任何加密承载（此时 TLS ClientHello 直接拒绝）。
pub async fn negotiate(
    socket: TcpStream,
    acceptor: Option<&crate::TlsAcceptor>,
    allowed: &[Allowed],
    decoy: crate::Decoy,
    handshake_timeout: Duration,
) -> Result<Negotiated, Error> {
    let mut first = [0u8; 1];
    let peeked = timeout(handshake_timeout, socket.peek(&mut first))
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(Error::Io)?;
    if peeked == 0 {
        return Err(Error::Io(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "接入点在握手前收到 EOF",
        )));
    }

    if first[0] == 0x16 {
        let acceptor = acceptor.ok_or_else(|| {
            Error::CarrierRejected("该接入点未启用 TLS，但收到 TLS ClientHello".to_string())
        })?;
        let stream = timeout(handshake_timeout, acceptor.accept(socket))
            .await
            .map_err(|_| Error::Timeout)?
            .map_err(|err| Error::TlsHandshake(err.to_string()))?;
        let alpn = stream.get_ref().1.alpn_protocol().map(<[u8]>::to_vec);
        return match alpn.as_deref() {
            Some(crate::tls::ALPN) => {
                let carrier = pick(allowed, "tls")?;
                Ok(Negotiated {
                    carrier,
                    io: Box::new(stream),
                })
            }
            Some(crate::tls::ALPN_HTTP) => {
                http_family(Box::new(stream), true, allowed, decoy).await
            }
            _ => Err(Error::TlsHandshake(
                "未协商出可用的 ALPN（需要 frl/1 或 http/1.1）".to_string(),
            )),
        };
    }

    if first[0].eq_ignore_ascii_case(&b'G') {
        return http_family(Box::new(socket), false, allowed, decoy).await;
    }

    let carrier = pick(allowed, "tcp")?;
    Ok(Negotiated {
        carrier,
        io: Box::new(socket),
    })
}

/// HTTP 族的二级判定：读请求头，按 `Sec-WebSocket-Key` 决定 ws 还是 httpupgrade
async fn http_family(
    io: crate::BoxStream,
    secure: bool,
    allowed: &[Allowed],
    decoy: crate::Decoy,
) -> Result<Negotiated, Error> {
    let (head, mut io) = match crate::http::read_head(io).await {
        Ok(ok) => ok,
        Err(err) => return Err(head_error(err)),
    };
    let is_ws = head_has_websocket_key(&head);
    let name = match (secure, is_ws) {
        (true, true) => "wss",
        (true, false) => "httpupgrade",
        (false, true) => "ws",
        (false, false) => "httpupgrade",
    };
    let path = head_request_path(&head);

    // 承载与路径都必须与配置一致；不一致按伪装策略回应，避免把扫描流量当承载
    let Some(item) = allowed
        .iter()
        .find(|item| item.carrier == name && item.path == path)
    else {
        crate::http::write_decoy(&mut io, decoy).await;
        return Err(Error::CarrierRejected(format!(
            "承载 {name} 未在该接入点启用，或升级路径不匹配: {path}"
        )));
    };
    let matched_path = item.path.clone();
    let carrier = item.carrier.clone();

    if is_ws {
        let stream = crate::ws::server_from_head(head, io, &matched_path, decoy).await?;
        Ok(Negotiated {
            carrier,
            io: Box::new(stream),
        })
    } else {
        let stream = crate::httpupgrade::server_from_head(head, io, &matched_path, decoy).await?;
        Ok(Negotiated {
            carrier,
            io: Box::new(stream),
        })
    }
}

/// 承载必须在接入点允许名单里，否则明确报错（不静默降级成别的承载）
fn pick(allowed: &[Allowed], name: &str) -> Result<String, Error> {
    if allowed.iter().any(|item| item.carrier == name) {
        Ok(name.to_string())
    } else {
        Err(Error::CarrierRejected(format!(
            "承载 {name} 未在该接入点启用"
        )))
    }
}

/// 请求头里是否有 `Sec-WebSocket-Key`（`ws` 与 `httpupgrade` 的唯一确定性差异）
fn head_has_websocket_key(head: &[u8]) -> bool {
    let text = String::from_utf8_lossy(head);
    text.split("\r\n").any(|line| {
        line.split_once(':')
            .map(|(name, _)| name.trim().eq_ignore_ascii_case("sec-websocket-key"))
            .unwrap_or(false)
    })
}

/// 请求行里的路径（`GET /__frl/bridge HTTP/1.1`）
fn head_request_path(head: &[u8]) -> String {
    let text = String::from_utf8_lossy(head);
    let request_line = text.split("\r\n").next().unwrap_or_default();
    request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_string()
}

/// 读头失败映射成承载层错误（与 `ws` 的原口径一致）
fn head_error(err: crate::http::HeadError) -> Error {
    match err {
        crate::http::HeadError::Timeout => Error::Timeout,
        crate::http::HeadError::Eof => Error::HttpUpgrade("握手前连接已关闭".to_string()),
        crate::http::HeadError::TooLarge => Error::HttpUpgrade("HTTP 请求头过长".to_string()),
        crate::http::HeadError::Io(err) => Error::Io(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn websocket_key_detection() {
        let ws = b"GET /__frl/bridge HTTP/1.1\r\nHost: a\r\nUpgrade: websocket\r\nSec-WebSocket-Key: x\r\n\r\n";
        let up = b"GET /__frl/bridge HTTP/1.1\r\nHost: a\r\nUpgrade: websocket\r\n\r\n";
        assert!(head_has_websocket_key(ws));
        assert!(!head_has_websocket_key(up));
        assert_eq!(head_request_path(ws), "/__frl/bridge");
        assert_eq!(head_request_path(up), "/__frl/bridge");
    }

    #[test]
    fn pick_rejects_disallowed_carrier() {
        let allowed = vec![Allowed::new("wss", "/__frl/bridge")];
        assert!(pick(&allowed, "wss").is_ok());
        assert!(pick(&allowed, "tcp").is_err());
    }

    #[test]
    fn head_parsing_tolerates_short_input() {
        assert!(!head_has_websocket_key(b""));
        assert_eq!(head_request_path(b"GET"), "");
    }
}

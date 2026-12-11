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
//! `httpupgrade` 自己的 `server_from_head` 完成。协商结果额外带一个 `secure` 标记
//! （TLS 握手是否真的完成），供服务端鉴权判定明文/strict 使用——明文 HTTP Upgrade 与
//! 加密 `httpupgrade` 同名，按名字判断会把明文当成加密承载。

use std::io;
use std::time::Duration;

use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::Error;

/// 握手失败的原因分类
///
/// 固定集合：它会被当作 Prometheus 标签，自由文本会把标签基数打爆。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureReason {
    /// 首字节 / 握手阶段超时
    Timeout,
    /// TLS 记录层失败（含 ALPN 未协商出可用值、证书 pin 不匹配）
    Tls,
    /// 读 HTTP 请求头失败（超长 / 提前 EOF）
    Http,
    /// WebSocket 握手失败
    WebSocket,
    /// HTTP Upgrade 握手失败
    HttpUpgrade,
    /// 承载未在该接入点启用，或升级路径不匹配
    Rejected,
    /// 其它 I/O（含握手前 EOF）
    Io,
}

impl FailureReason {
    /// 指标标签用的字符串（稳定值：改动即破坏既有看板）
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Tls => "tls",
            Self::Http => "http",
            Self::WebSocket => "ws",
            Self::HttpUpgrade => "http_upgrade",
            Self::Rejected => "rejected",
            Self::Io => "io",
        }
    }
}

/// 协商失败：带上「已经认出是哪种方式」与失败分类
///
/// 一个接入点在同端口上协商五种方式，失败原因若只进日志，线上答不出「哪个方式在失败」。
/// 判定到哪一步就把承载名带出来；连 `0x16` / `G` 都没认出来时为 `None`，
/// 由服务端统一记成 `carrier="unknown"`。
#[derive(Debug)]
pub struct NegotiateError {
    /// 失败时已知的承载名
    pub carrier: Option<&'static str>,
    /// 失败分类（指标标签）
    pub reason: FailureReason,
    /// 原始承载层错误（日志文案沿用改造前口径）
    pub source: Error,
}

impl NegotiateError {
    fn new(carrier: Option<&'static str>, reason: FailureReason, source: Error) -> Self {
        Self {
            carrier,
            reason,
            source,
        }
    }
}

impl std::fmt::Display for NegotiateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.source, f)
    }
}

impl std::error::Error for NegotiateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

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
    /// 这条通道是否**真的**经过加密（TLS 握手完成）
    ///
    /// 不能按承载名推断：明文 HTTP Upgrade 与加密 `httpupgrade` 同名，
    /// 服务端鉴权必须以握手事实为准，否则明文连接会被当成加密承载。
    pub secure: bool,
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
) -> Result<Negotiated, NegotiateError> {
    let mut first = [0u8; 1];
    let peeked = timeout(handshake_timeout, socket.peek(&mut first))
        .await
        .map_err(|_| NegotiateError::new(None, FailureReason::Timeout, Error::Timeout))?
        .map_err(|err| NegotiateError::new(None, FailureReason::Io, Error::Io(err)))?;
    if peeked == 0 {
        return Err(NegotiateError::new(
            None,
            FailureReason::Io,
            Error::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "接入点在握手前收到 EOF",
            )),
        ));
    }

    if first[0] == 0x16 {
        let acceptor = acceptor.ok_or_else(|| {
            NegotiateError::new(
                None,
                FailureReason::Rejected,
                Error::CarrierRejected("该接入点未启用 TLS，但收到 TLS ClientHello".to_string()),
            )
        })?;
        let stream = timeout(handshake_timeout, acceptor.accept(socket))
            .await
            .map_err(|_| NegotiateError::new(None, FailureReason::Timeout, Error::Timeout))?
            .map_err(|err| {
                NegotiateError::new(
                    None,
                    FailureReason::Tls,
                    Error::TlsHandshake(err.to_string()),
                )
            })?;
        let alpn = stream.get_ref().1.alpn_protocol().map(<[u8]>::to_vec);
        return match alpn.as_deref() {
            Some(crate::tls::ALPN) => {
                let carrier = pick(allowed, "tls").map_err(|err| {
                    NegotiateError::new(Some("tls"), FailureReason::Rejected, err)
                })?;
                Ok(Negotiated {
                    carrier,
                    secure: true,
                    io: Box::new(stream),
                })
            }
            Some(crate::tls::ALPN_HTTP) => {
                http_family(Box::new(stream), true, allowed, decoy).await
            }
            _ => Err(NegotiateError::new(
                None,
                FailureReason::Tls,
                Error::TlsHandshake("未协商出可用的 ALPN（需要 frl/1 或 http/1.1）".to_string()),
            )),
        };
    }

    if first[0].eq_ignore_ascii_case(&b'G') {
        return http_family(Box::new(socket), false, allowed, decoy).await;
    }

    let carrier = pick(allowed, "tcp")
        .map_err(|err| NegotiateError::new(Some("tcp"), FailureReason::Rejected, err))?;
    Ok(Negotiated {
        carrier,
        secure: false,
        io: Box::new(socket),
    })
}

/// HTTP 族的二级判定：读请求头，按 `Sec-WebSocket-Key` 决定 ws 还是 httpupgrade
async fn http_family(
    io: crate::BoxStream,
    secure: bool,
    allowed: &[Allowed],
    decoy: crate::Decoy,
) -> Result<Negotiated, NegotiateError> {
    let (head, mut io) = match crate::http::read_head(io).await {
        Ok(ok) => ok,
        Err(err) => {
            let reason = match err {
                crate::http::HeadError::Timeout => FailureReason::Timeout,
                crate::http::HeadError::Io(_) => FailureReason::Io,
                crate::http::HeadError::Eof | crate::http::HeadError::TooLarge => {
                    FailureReason::Http
                }
            };
            return Err(NegotiateError::new(None, reason, head_error(err)));
        }
    };
    let is_ws = head_has_websocket_key(&head);
    // 走到这里方式已确定，后续任何失败都能带上它（明文 Upgrade 也归在 httpupgrade 名下）
    let name: &'static str = match (secure, is_ws) {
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
        return Err(NegotiateError::new(
            Some(name),
            FailureReason::Rejected,
            Error::CarrierRejected(format!(
                "承载 {name} 未在该接入点启用，或升级路径不匹配: {path}"
            )),
        ));
    };
    let matched_path = item.path.clone();

    if is_ws {
        let stream = crate::ws::server_from_head(head, io, &matched_path, decoy)
            .await
            .map_err(|err| NegotiateError::new(Some(name), FailureReason::WebSocket, err))?;
        Ok(Negotiated {
            carrier: name.to_string(),
            secure,
            io: Box::new(stream),
        })
    } else {
        let stream = crate::httpupgrade::server_from_head(head, io, &matched_path, decoy)
            .await
            .map_err(|err| NegotiateError::new(Some(name), FailureReason::HttpUpgrade, err))?;
        Ok(Negotiated {
            carrier: name.to_string(),
            secure,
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

    /// 回归：明文 HTTP Upgrade 与加密 `httpupgrade` 同名，协商结果必须靠 `secure`
    /// 区分，否则服务端会把它当成加密承载（绕过明文 token 拦截与 strict 预设）。
    #[tokio::test]
    async fn plaintext_httpupgrade_is_not_secure() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            negotiate(
                socket,
                None,
                &[Allowed::new("httpupgrade", "/ws/abc")],
                crate::Decoy::Close,
                Duration::from_secs(5),
            )
            .await
            .unwrap()
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(
                b"GET /ws/abc HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
            )
            .await
            .unwrap();
        let mut head = [0u8; 128];
        let read = tokio::time::timeout(Duration::from_secs(5), client.read(&mut head))
            .await
            .unwrap()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&head[..read]).starts_with("HTTP/1.1 101"),
            "明文 HTTP Upgrade 应完成 101 握手"
        );

        let negotiated = server.await.unwrap();
        assert_eq!(negotiated.carrier, "httpupgrade");
        assert!(!negotiated.secure, "明文 HTTP Upgrade 不能标记为加密");
    }

    /// TLS 通道必须标记为加密：`secure` 只看握手事实，不看 ALPN 协商出的方式名
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tls_transport_is_marked_secure() {
        crate::tls::install_crypto_provider();
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert_pem = cert.cert.pem();
        let key_pem = cert.signing_key.serialize_pem();
        let pin = crate::tls::spki_sha256_from_pem(&cert_pem).unwrap();
        let acceptor = crate::tls::acceptor_from_pem_alpn(
            &cert_pem,
            &key_pem,
            &[crate::tls::ALPN, crate::tls::ALPN_HTTP],
        )
        .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            negotiate(
                socket,
                Some(&acceptor),
                &[Allowed::new("tls", "/ws/abc")],
                crate::Decoy::Close,
                Duration::from_secs(5),
            )
            .await
            .unwrap()
        });

        let _client = crate::tls::dial_with_alpn(
            &addr.to_string(),
            "localhost",
            pin,
            crate::tls::ALPN,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        let negotiated = server.await.unwrap();
        assert_eq!(negotiated.carrier, "tls");
        assert!(negotiated.secure, "TLS 握手完成的通道必须标记为加密");
    }

    /// 失败必须带得上承载名与分类：否则服务端只能记一条笼统的「握手失败」，
    /// 回答不了「同端口的五种方式里哪一种在失败」。
    #[tokio::test]
    async fn failure_carries_carrier_and_reason() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::{TcpListener, TcpStream};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            negotiate(
                socket,
                None,
                &[Allowed::new("wss", "/ws/abc")],
                crate::Decoy::Close,
                Duration::from_secs(5),
            )
            .await
        });

        // 首字节既不是 0x16 也不是 G：按 `tcp` 承载处理，而接入点没勾它
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(&[0x00]).await.unwrap();
        let err = server.await.unwrap().err().expect("应当被拒绝");
        assert_eq!(err.carrier, Some("tcp"));
        assert_eq!(err.reason, FailureReason::Rejected);
        assert_eq!(err.reason.as_str(), "rejected");
    }

    /// HTTP 族：判定出方式后失败（此处是路径不匹配），承载名仍要能带出来
    #[tokio::test]
    async fn path_mismatch_reports_known_carrier() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::{TcpListener, TcpStream};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            negotiate(
                socket,
                None,
                &[Allowed::new("httpupgrade", "/ws/good")],
                crate::Decoy::Close,
                Duration::from_secs(5),
            )
            .await
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET /ws/bad HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n")
            .await
            .unwrap();
        let err = server.await.unwrap().err().expect("路径不匹配应被拒绝");
        assert_eq!(err.carrier, Some("httpupgrade"));
        assert_eq!(err.reason, FailureReason::Rejected);
        assert!(
            format!("{err}").contains("升级路径不匹配"),
            "原始错误文案要保留，排障手册里的关键字不变"
        );
    }
}

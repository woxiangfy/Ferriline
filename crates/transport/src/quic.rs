//! QUIC 承载（quinn）：原生双向流，不再套 yamux。
//!
//! 一条 QUIC 连接就是一条会话：控制流与每条业务流各占一个 bidi stream，
//! 与 yamux 的语义一一对应，因此上层无需区分（见 [`crate::Session`]）。
//! 证书校验与 TLS 承载共用 SPKI pin 校验器（ADR-013）。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::compat::{Compat, FuturesAsyncReadCompatExt, FuturesAsyncWriteCompatExt};

use crate::Error;
use crate::session::{BoxStream, Session};
use crate::tls::{ALPN, certs_from_pem, client_config_with_pin, key_from_pem};

/// 复用 quinn 的类型，调用方无需直接依赖 quinn
pub use quinn::{Connection, Endpoint};

/// 空闲超时：对端静默超过这个时长即判定连接已死
///
/// QUIC 没有 TCP 的 FIN/RST 握手：客户端被强杀（`kill -9`、断电、拔网线）时对端不会
/// 发任何东西，只能靠「多久没收到包」判定。quinn 默认 30s（RFC 9308 建议值）对
/// 服务端回收会话偏慢——一个死会话会一直占着注册表、并在主备选路里被优先选中。
/// 这里收到 20s：客户端每 15s 有一次控制面心跳、每 8s 有一次 keep-alive，
/// 存活链路不可能静默 20s，而丢 3~4 个包仍不会误判。
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(20);

/// keep-alive 间隔：让 NAT 映射不因「没流量」被中间设备提前回收
///
/// 存活时另有控制面心跳，这里主要是给空闲连接兜底；两端都开，往返都有包可计数。
pub const KEEP_ALIVE: Duration = Duration::from_secs(8);

/// 单条流允许对端积压未读的字节上限
///
/// quinn 默认按「100 Mbps × 100ms RTT」估算，给出约 1.19 MiB/流；代理场景一条
/// 流不需要那么大的窗口，而这块内存是**每流**一份：100 条并发流就会放大到 119 MiB。
const STREAM_RECEIVE_WINDOW: u32 = 256 * 1024;

/// 单条连接允许积压未读的字节总上限
///
/// quinn 默认是 `VarInt::MAX`（等于不设限），异常客户端开满流再不读就能把内存
/// 钉向上百 MB。这里给一个明确的上界：8 MiB 足以支撑常规并发流的流水线。
const RECEIVE_WINDOW: u32 = 8 * 1024 * 1024;

/// 单条连接允许「已交给传输层但尚未被对端确认」的字节上限
///
/// quinn 默认 10 MB（8 × 流窗口）。代理的上行都是即读即写，2 MiB 足够，
/// 同时把每条连接的发送侧内存上界压到默认值的五分之一。
const SEND_WINDOW: u64 = 2 * 1024 * 1024;

/// 单条 QUIC 会话允许的并发双向流上限
///
/// quinn 默认 100：第 101 条流会在 `open_bi().await` 里静默等待直到有流释放，
/// 公网连接与任务会被无限期占用。按单连接高并发目标放宽到 4096（单流窗口 256 KiB，
/// 最坏受连接级 `receive_window` 兜底）。
const MAX_CONCURRENT_BIDI_STREAMS: u32 = 4096;

/// 统一的传输参数：空闲超时 + keep-alive + 显式流控窗口
///
/// 必须两端都设：QUIC 的真空闲超时取双方通告值的**较小者**，只设一端等于没设。
/// 流控窗口同样是本端「愿意为对端缓冲多少」的声明，两端各自独立生效。
fn transport_config() -> Result<quinn::TransportConfig, Error> {
    let mut transport = quinn::TransportConfig::default();
    let idle = quinn::IdleTimeout::try_from(IDLE_TIMEOUT)
        .map_err(|_| Error::Quic("QUIC 空闲超时取值非法".to_string()))?;
    transport.max_idle_timeout(Some(idle));
    transport.keep_alive_interval(Some(KEEP_ALIVE));
    // 最坏内存 = max_concurrent_bidi_streams × stream_receive_window，且整体受
    // receive_window 兜底；不显式设置就等于沿用量级大得多的库默认值。
    transport.stream_receive_window(STREAM_RECEIVE_WINDOW.into());
    transport.receive_window(RECEIVE_WINDOW.into());
    transport.send_window(SEND_WINDOW);
    transport.max_concurrent_bidi_streams(quinn::VarInt::from_u32(MAX_CONCURRENT_BIDI_STREAMS));
    Ok(transport)
}

/// 服务端 QUIC 端点（监听 UDP）
pub fn server_endpoint(
    bind: SocketAddr,
    cert_pem: &str,
    key_pem: &str,
) -> Result<quinn::Endpoint, Error> {
    let certs = certs_from_pem(cert_pem)?;
    let key = key_from_pem(key_pem)?;
    let mut tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let crypto = QuicServerConfig::try_from(tls)
        .map_err(|err| Error::Quic(format!("QUIC 服务端 TLS 配置失败: {err}")))?;
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    config.transport = Arc::new(transport_config()?);
    quinn::Endpoint::server(config, bind).map_err(|err| Error::Quic(err.to_string()))
}

/// 客户端端点（绑定随机本地 UDP 端口，IPv4）
pub fn client_endpoint(pin: [u8; 32]) -> Result<quinn::Endpoint, Error> {
    client_endpoint_for(pin, false)
}

/// 客户端端点：按目标地址族绑定本地 UDP 端口（IPv6 目标必须用 IPv6 socket）
pub fn client_endpoint_for(pin: [u8; 32], ipv6: bool) -> Result<quinn::Endpoint, Error> {
    let crypto = QuicClientConfig::try_from(client_config_with_pin(pin))
        .map_err(|err| Error::Quic(format!("QUIC 客户端 TLS 配置失败: {err}")))?;
    let bind: SocketAddr = if ipv6 {
        "[::]:0".parse().expect("固定 IPv6 绑定地址")
    } else {
        "0.0.0.0:0".parse().expect("固定 IPv4 绑定地址")
    };
    let mut endpoint = quinn::Endpoint::client(bind).map_err(|err| Error::Quic(err.to_string()))?;
    let mut config = quinn::ClientConfig::new(Arc::new(crypto));
    config.transport_config(Arc::new(transport_config()?));
    endpoint.set_default_client_config(config);
    Ok(endpoint)
}

/// 拨号并完成 QUIC 握手（含 UDP 不可达时的快速失败）
pub async fn connect(
    endpoint: &quinn::Endpoint,
    addr: &str,
    server_name: &str,
    timeout: Duration,
) -> Result<quinn::Connection, Error> {
    let socket = resolve_first(addr, timeout).await?;
    connect_resolved(endpoint, socket, server_name, timeout).await
}

/// 解析目标地址并取第一个（地址族由调用方决定绑哪种本地 socket）
async fn resolve_first(addr: &str, timeout: Duration) -> Result<SocketAddr, Error> {
    let socket = tokio::time::timeout(timeout, tokio::net::lookup_host(addr))
        .await
        .map_err(|_| Error::Timeout)??
        .next()
        .ok_or_else(|| Error::Quic(format!("无法解析地址: {addr}")))?;
    Ok(socket)
}

async fn connect_resolved(
    endpoint: &quinn::Endpoint,
    socket: SocketAddr,
    server_name: &str,
    timeout: Duration,
) -> Result<quinn::Connection, Error> {
    let connecting = endpoint
        .connect(socket, server_name)
        .map_err(|err| Error::Quic(err.to_string()))?;
    tokio::time::timeout(timeout, connecting)
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(|err| Error::Quic(err.to_string()))
}

/// QUIC 客户端会话：连同端点一起持有，端点被 drop 会断开连接
pub struct QuicClientSession {
    _endpoint: Endpoint,
    session: QuicSession,
}

impl std::fmt::Debug for QuicClientSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuicClientSession").finish_non_exhaustive()
    }
}

#[async_trait]
impl Session for QuicClientSession {
    async fn open_stream(&self) -> Result<BoxStream, Error> {
        self.session.open_stream().await
    }

    async fn accept_stream(&self) -> Result<BoxStream, Error> {
        self.session.accept_stream().await
    }

    async fn close(&self) {
        self.session.close().await;
    }
}

/// 客户端完整拨号：解析目标 → 按目标地址族建端点 → 握手
pub async fn dial(
    pin: [u8; 32],
    addr: &str,
    server_name: &str,
    timeout: Duration,
) -> Result<QuicClientSession, Error> {
    let socket = resolve_first(addr, timeout).await?;
    let endpoint = client_endpoint_for(pin, socket.is_ipv6())?;
    let conn = connect_resolved(&endpoint, socket, server_name, timeout).await?;
    Ok(QuicClientSession {
        _endpoint: endpoint,
        session: QuicSession::new(conn),
    })
}

/// 一条 QUIC 双向流
pub struct QuicStream {
    send: Compat<quinn::SendStream>,
    recv: Compat<quinn::RecvStream>,
}

impl AsyncRead for QuicStream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().recv).poll_read(cx, buf)
    }
}

impl AsyncWrite for QuicStream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.get_mut().send).poll_write(cx, buf)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().send).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().send).poll_shutdown(cx)
    }
}

/// QUIC 会话：一条连接即一条会话
pub struct QuicSession {
    conn: quinn::Connection,
}

impl QuicSession {
    pub fn new(conn: quinn::Connection) -> Self {
        Self { conn }
    }

    /// 对端地址（审计与日志用）
    pub fn remote_address(&self) -> SocketAddr {
        self.conn.remote_address()
    }
}

impl std::fmt::Debug for QuicSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuicSession").finish_non_exhaustive()
    }
}

#[async_trait]
impl Session for QuicSession {
    async fn open_stream(&self) -> Result<BoxStream, Error> {
        let (send, recv) = self
            .conn
            .open_bi()
            .await
            .map_err(|err| Error::Quic(err.to_string()))?;
        Ok(Box::new(QuicStream {
            send: FuturesAsyncWriteCompatExt::compat_write(send),
            recv: FuturesAsyncReadCompatExt::compat(recv),
        }))
    }

    async fn accept_stream(&self) -> Result<BoxStream, Error> {
        let (send, recv) = self
            .conn
            .accept_bi()
            .await
            .map_err(|err| Error::Quic(err.to_string()))?;
        Ok(Box::new(QuicStream {
            send: FuturesAsyncWriteCompatExt::compat_write(send),
            recv: FuturesAsyncReadCompatExt::compat(recv),
        }))
    }

    async fn close(&self) {
        self.conn.close(0u32.into(), b"ferriline closed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn self_signed() -> (String, String, [u8; 32]) {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert_pem = cert.cert.pem();
        let pin = crate::tls::spki_sha256_from_pem(&cert_pem).unwrap();
        (cert_pem, cert.signing_key.serialize_pem(), pin)
    }

    /// 传输参数必须有明确的窗口上界：默认值（1.19 MiB/流、连接级不设限、10 MB 发送）
    /// 会让异常客户端把单连接内存钉到上百 MB
    #[test]
    fn transport_config_bounds_buffers() {
        assert!(transport_config().is_ok(), "显式流控参数必须能被接受");
        // 编译期断言：这些常量被调大时直接编不过，而不是悄悄放大内存上界
        const {
            assert!(
                STREAM_RECEIVE_WINDOW <= 512 * 1024,
                "单流窗口应保持在代理够用的量级"
            )
        };
        const {
            assert!(
                RECEIVE_WINDOW <= 16 * 1024 * 1024,
                "连接级接收窗口必须有明确上界"
            )
        };
        const {
            assert!(
                SEND_WINDOW <= 8 * 1024 * 1024,
                "发送窗口不应沿用量级更大的默认值"
            )
        };
        // 连接级窗口至少要容得下两条满窗流，否则并发流会互相卡住
        assert!(RECEIVE_WINDOW as u64 >= 2 * STREAM_RECEIVE_WINDOW as u64);
        const {
            assert!(
                MAX_CONCURRENT_BIDI_STREAMS >= 1024,
                "并发流上限不应退回 quinn 默认的 100"
            )
        };
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn quic_session_carries_bytes() {
        crate::tls::install_crypto_provider();
        let (cert_pem, key_pem, pin) = self_signed();
        let endpoint =
            server_endpoint("127.0.0.1:0".parse().unwrap(), &cert_pem, &key_pem).unwrap();
        let addr = endpoint.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let incoming = endpoint.accept().await.unwrap();
            let conn = incoming.await.unwrap();
            let session = QuicSession::new(conn);
            let mut stream = session.accept_stream().await.unwrap();
            let mut buf = [0u8; 4];
            stream.read_exact(&mut buf).await.unwrap();
            stream.write_all(&buf).await.unwrap();
            stream.shutdown().await.unwrap();
            // 保持会话存活到客户端读回数据
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        let client = client_endpoint(pin).unwrap();
        let conn = connect(
            &client,
            &addr.to_string(),
            "localhost",
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        let session = QuicSession::new(conn);
        let mut stream = session.open_stream().await.unwrap();
        stream.write_all(b"ping").await.unwrap();
        stream.flush().await.unwrap();
        let mut buf = [0u8; 4];
        tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf, b"ping");
        server.await.unwrap();
    }

    /// IPv6 服务器地址：`dial` 必须按目标地址族绑本地 UDP socket（不能写死 IPv4）
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn quic_dial_over_ipv6_loopback() {
        crate::tls::install_crypto_provider();
        let (cert_pem, key_pem, pin) = self_signed();
        let Ok(endpoint) = server_endpoint("[::1]:0".parse().unwrap(), &cert_pem, &key_pem) else {
            return; // 运行环境未启用 IPv6：跳过
        };
        let addr = endpoint.local_addr().unwrap();
        assert!(addr.is_ipv6());
        let server = tokio::spawn(async move {
            let incoming = endpoint.accept().await.unwrap();
            let conn = incoming.await.unwrap();
            let session = QuicSession::new(conn);
            let mut stream = session.accept_stream().await.unwrap();
            let mut buf = [0u8; 4];
            stream.read_exact(&mut buf).await.unwrap();
            stream.write_all(&buf).await.unwrap();
            stream.shutdown().await.unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
        });
        let session = dial(pin, &addr.to_string(), "localhost", Duration::from_secs(5))
            .await
            .unwrap();
        let mut stream = session.open_stream().await.unwrap();
        stream.write_all(b"ping").await.unwrap();
        stream.flush().await.unwrap();
        let mut buf = [0u8; 4];
        tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf, b"ping");
        server.await.unwrap();
    }
}

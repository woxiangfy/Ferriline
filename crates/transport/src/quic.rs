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

/// 统一的传输参数：空闲超时 + keep-alive
///
/// 必须两端都设：QUIC 的真空闲超时取双方通告值的**较小者**，只设一端等于没设。
fn transport_config() -> Result<quinn::TransportConfig, Error> {
    let mut transport = quinn::TransportConfig::default();
    let idle = quinn::IdleTimeout::try_from(IDLE_TIMEOUT)
        .map_err(|_| Error::Quic("QUIC 空闲超时取值非法".to_string()))?;
    transport.max_idle_timeout(Some(idle));
    transport.keep_alive_interval(Some(KEEP_ALIVE));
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

/// 客户端端点（绑定随机本地 UDP 端口）
pub fn client_endpoint(pin: [u8; 32]) -> Result<quinn::Endpoint, Error> {
    let crypto = QuicClientConfig::try_from(client_config_with_pin(pin))
        .map_err(|err| Error::Quic(format!("QUIC 客户端 TLS 配置失败: {err}")))?;
    let mut endpoint = quinn::Endpoint::client(
        "0.0.0.0:0"
            .parse()
            .map_err(|_| Error::Quic("本地 UDP 绑定地址非法".to_string()))?,
    )
    .map_err(|err| Error::Quic(err.to_string()))?;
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
    let socket = tokio::time::timeout(timeout, tokio::net::lookup_host(addr))
        .await
        .map_err(|_| Error::Timeout)??
        .next()
        .ok_or_else(|| Error::Quic(format!("无法解析地址: {addr}")))?;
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

/// 客户端完整拨号：建端点 + 握手
pub async fn dial(
    pin: [u8; 32],
    addr: &str,
    server_name: &str,
    timeout: Duration,
) -> Result<QuicClientSession, Error> {
    let endpoint = client_endpoint(pin)?;
    let conn = connect(&endpoint, addr, server_name, timeout).await?;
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
}

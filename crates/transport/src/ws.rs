//! WebSocket 承载（`ws` / `wss`）。
//!
//! `tokio-tungstenite` 只提供 `Stream`/`Sink<Message>`，这里加一层薄适配，
//! 把它变成 tokio 的字节流交给 yamux：读按 binary 消息取，写一律发 binary 帧
//! （单帧上限 64 KiB，满足一致性契约）。控制帧（Ping/Pong/Close）由库自己处理。

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use futures_util::{Sink, Stream};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Bytes;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use crate::Error;

/// 单帧/单消息上限（5.10 契约：WS 用 binary 帧，单帧 ≤ 64 KiB）
pub(crate) const MAX_FRAME: usize = 64 * 1024;

fn ws_config() -> WebSocketConfig {
    // 0.30 起 `WebSocketConfig` 为 `#[non_exhaustive]`，只能走 builder
    WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME))
        .max_frame_size(Some(MAX_FRAME))
}

fn ws_error(err: tokio_tungstenite::tungstenite::Error) -> io::Error {
    match err {
        tokio_tungstenite::tungstenite::Error::Io(err) => err,
        other => io::Error::other(other.to_string()),
    }
}

/// 把 WebSocket 消息流适配成 tokio 双向字节流
pub struct WsStream<S> {
    inner: WebSocketStream<S>,
    /// 已收到但还没被读走的消息载荷（直接持有 `Bytes`，不再逐消息拷成 `Vec`）
    buffer: Bytes,
    offset: usize,
}

impl<S> WsStream<S> {
    fn new(inner: WebSocketStream<S>) -> Self {
        Self {
            inner,
            buffer: Bytes::new(),
            offset: 0,
        }
    }
}

impl<S> AsyncRead for WsStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if this.offset < this.buffer.len() {
                let take = (this.buffer.len() - this.offset).min(buf.remaining());
                buf.put_slice(&this.buffer[this.offset..this.offset + take]);
                this.offset += take;
                return Poll::Ready(Ok(()));
            }
            this.buffer = Bytes::new();
            this.offset = 0;
            match Pin::new(&mut this.inner).poll_next(cx) {
                Poll::Ready(Some(Ok(Message::Binary(data)))) => {
                    // 0.30 起 binary 载荷是 `Bytes`，直接按引用零拷贝切片消费
                    this.buffer = data;
                }
                // 协议只走 binary；文本帧视为噪声跳过，控制帧由库处理
                Poll::Ready(Some(Ok(Message::Text(_))))
                | Poll::Ready(Some(Ok(Message::Ping(_))))
                | Poll::Ready(Some(Ok(Message::Pong(_))))
                | Poll::Ready(Some(Ok(Message::Frame(_)))) => {}
                Poll::Ready(Some(Ok(Message::Close(_)))) | Poll::Ready(None) => {
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Some(Err(err))) => return Poll::Ready(Err(ws_error(err))),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl<S> AsyncWrite for WsStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let mut inner = Pin::new(&mut this.inner);
        match inner.as_mut().poll_ready(cx) {
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(err)) => return Poll::Ready(Err(ws_error(err))),
            Poll::Pending => return Poll::Pending,
        }
        if let Err(err) = inner.as_mut().start_send(Message::binary(data.to_vec())) {
            return Poll::Ready(Err(ws_error(err)));
        }
        // 数据已进入 sink 队列；flush 未完成不算错误，下次 poll_ready/flush 会继续推进
        if let Poll::Ready(Err(err)) = inner.as_mut().poll_flush(cx) {
            return Poll::Ready(Err(ws_error(err)));
        }
        Poll::Ready(Ok(data.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_flush(cx) {
            Poll::Ready(Ok(())) => Poll::Ready(Ok(())),
            Poll::Ready(Err(err)) => Poll::Ready(Err(ws_error(err))),
            Poll::Pending => Poll::Pending,
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_close(cx) {
            Poll::Ready(Ok(())) => Poll::Ready(Ok(())),
            Poll::Ready(Err(err)) => Poll::Ready(Err(ws_error(err))),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// 客户端握手；`io` 是已建立的 TCP（ws）或 TLS（wss）通道
pub async fn client<S>(io: S, host: &str, path: &str) -> Result<WsStream<S>, Error>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let url = format!("ws://{}{path}", crate::http::authority(host));
    let request = url
        .into_client_request()
        .map_err(|err| Error::WebSocket(err.to_string()))?;
    let (stream, _) = tokio_tungstenite::client_async_with_config(request, io, Some(ws_config()))
        .await
        .map_err(|err| Error::WebSocket(err.to_string()))?;
    Ok(WsStream::new(stream))
}

/// 服务端握手；校验请求路径，避免把无关 HTTP 流量当承载
pub async fn server<S>(io: S, expected_path: &str) -> Result<WsStream<Prefixed<S>>, Error>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    server_with(io, expected_path, crate::Decoy::Close).await
}

/// 服务端握手（带伪装响应）
///
/// 先自己读一遍 HTTP 请求头：`tokio-tungstenite` 在缺少 `Sec-WebSocket-Key` 等头时
/// 会直接回 400 且**不调用**我们的路径回调，普通探测就能看到库特征。所以路径校验与
/// 伪装响应必须发生在交棒之前，读到的字节再用 [`Prefixed`] 原样喂回去。
pub async fn server_with<S>(
    io: S,
    expected_path: &str,
    decoy: crate::Decoy,
) -> Result<WsStream<Prefixed<S>>, Error>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let (head, io) = crate::http::read_head(io).await.map_err(head_error)?;
    server_from_head(head, io, expected_path, decoy).await
}

/// 用「已经读到的握手头」继续完成服务端握手
///
/// 接入点分流器（[`crate::endpoint`]）必须先读一遍头才能判断这条连接是 `ws` 还是
/// `httpupgrade`，因此把头原样带进来，避免再读一次（对端不会重发）。
pub async fn server_from_head<S>(
    head: Vec<u8>,
    mut io: S,
    expected_path: &str,
    decoy: crate::Decoy,
) -> Result<WsStream<Prefixed<S>>, Error>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let head_text = String::from_utf8_lossy(&head);
    let request_line = head_text
        .split("\r\n")
        .next()
        .unwrap_or_default()
        .to_string();
    let path = request_line.split_whitespace().nth(1).unwrap_or_default();
    if path != expected_path {
        crate::http::write_decoy(&mut io, decoy).await;
        return Err(Error::WebSocket(format!("路径不匹配: {request_line}")));
    }

    let io = Prefixed::new(head, io);
    let expected = expected_path.to_string();
    let callback = move |req: &Request, resp: Response| {
        if req.uri().path() == expected {
            return Ok(resp);
        }
        // 诊断信息只进日志，不回给对端：伪装响应要像一台普通 nginx，不能带产品痕迹
        tracing::debug!(path = %req.uri().path(), "ws 握手路径不匹配");
        match decoy {
            crate::Decoy::Close => Err(ErrorResponse::new(None)),
            crate::Decoy::NotFound => Err(fake_response(404, "Not Found")),
            crate::Decoy::Unauthorized => Err(fake_response(401, "Unauthorized")),
        }
    };
    let stream = tokio_tungstenite::accept_hdr_async_with_config(io, callback, Some(ws_config()))
        .await
        .map_err(|err| Error::WebSocket(err.to_string()))?;
    Ok(WsStream::new(stream))
}

/// 把共享的握手头错误映射成承载层错误（文案保持与改动前一致）
fn head_error(err: crate::http::HeadError) -> Error {
    match err {
        crate::http::HeadError::Timeout => Error::Timeout,
        crate::http::HeadError::Eof => Error::WebSocket("握手前连接已关闭".to_string()),
        crate::http::HeadError::TooLarge => Error::WebSocket("HTTP 请求头过长".to_string()),
        crate::http::HeadError::Io(err) => Error::Io(err),
    }
}

/// 先吐出 `prefix`、再透传底层流的适配器（把探测读掉的字节还回去）
pub struct Prefixed<S> {
    prefix: Vec<u8>,
    offset: usize,
    inner: S,
}

impl<S> Prefixed<S> {
    fn new(prefix: Vec<u8>, inner: S) -> Self {
        Self {
            prefix,
            offset: 0,
            inner,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Prefixed<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.offset < self.prefix.len() {
            let remaining = &self.prefix[self.offset..];
            let take = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..take]);
            self.offset += take;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Prefixed<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// 构造带 `Server: nginx` 的假响应
///
/// 响应体只放状态行：任何中文诊断都会被对端读到，等于自报家门（F10）。
fn fake_response(status: u16, reason: &str) -> ErrorResponse {
    use tokio_tungstenite::tungstenite::http::{StatusCode, header, response::Builder};
    let payload = format!("{status} {reason}\n");
    Builder::new()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST))
        .header(header::SERVER, "nginx")
        .header(header::CONNECTION, "close")
        .body(Some(payload))
        .unwrap_or_else(|_| Builder::new().body(None).expect("空响应总能构造"))
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    use super::*;

    #[tokio::test]
    async fn ws_carries_bytes_both_ways() {
        let (client_io, server_io) = duplex(64 * 1024);
        let server = tokio::spawn(async move {
            let mut io = server(server_io, "/__frl/bridge").await.unwrap();
            let mut buf = vec![0u8; 4];
            io.read_exact(&mut buf).await.unwrap();
            io.write_all(&buf).await.unwrap();
            io.flush().await.unwrap();
            io.shutdown().await.unwrap();
        });

        let mut io = client(client_io, "localhost", "/__frl/bridge")
            .await
            .unwrap();
        io.write_all(b"ping").await.unwrap();
        io.flush().await.unwrap();
        let mut buf = [0u8; 4];
        io.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
        server.await.unwrap();
    }

    /// IPv6 主机（`host_of("[::1]:8024")` 得裸 `::1`）必须装进带括号的 URL 才能握手
    #[tokio::test]
    async fn ws_client_brackets_ipv6_host() {
        let (client_io, server_io) = duplex(64 * 1024);
        let server = tokio::spawn(async move {
            let io = server(server_io, "/ws/v6").await.unwrap();
            drop(io);
        });
        let io = client(client_io, "::1", "/ws/v6")
            .await
            .expect("IPv6 字面量主机应能构造合法 ws URL 并完成握手");
        drop(io);
        server.await.unwrap();
    }
}

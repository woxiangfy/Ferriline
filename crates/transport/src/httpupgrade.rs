//! `httpupgrade` 承载：一次 HTTP/1.1 Upgrade，之后是裸字节通道。
//!
//! 相比 WebSocket 少了掩码与 ping/close 帧，Nginx 侧配置几乎一致（都是 `Upgrade` 头）。
//! 握手只发生一次，因此逐字节读请求头（≤ 8 KiB）不会影响吞吐。

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

use crate::Error;
use crate::http::HEAD_TIMEOUT;

/// 把共享的握手头错误映射成承载层错误（文案保持与改动前一致）
fn head_error(err: crate::http::HeadError) -> Error {
    match err {
        crate::http::HeadError::Timeout => Error::Timeout,
        crate::http::HeadError::Eof => Error::HttpUpgrade("对端在握手阶段关闭连接".to_string()),
        crate::http::HeadError::TooLarge => Error::HttpUpgrade("握手头超过 8 KiB".to_string()),
        crate::http::HeadError::Io(err) => Error::Io(err),
    }
}

/// 读握手头并解码为字符串
async fn read_head<S>(io: S) -> Result<(String, S), Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (head, io) = crate::http::read_head(io).await.map_err(head_error)?;
    let text = String::from_utf8(head)
        .map_err(|_| Error::HttpUpgrade("握手头不是合法 UTF-8".to_string()))?;
    Ok((text, io))
}

/// 客户端握手：发 Upgrade 请求并校验 101
pub async fn client<S>(io: S, host: &str, path: &str) -> Result<S, Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut io = io;
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n"
    );
    tokio::time::timeout(HEAD_TIMEOUT, async {
        io.write_all(request.as_bytes()).await?;
        io.flush().await
    })
    .await
    .map_err(|_| Error::Timeout)??;

    let (head, io) = read_head(io).await?;
    if !head.to_ascii_lowercase().starts_with("http/1.1 101") {
        let first_line = head.lines().next().unwrap_or("-").to_string();
        return Err(Error::HttpUpgrade(format!("服务端未升级: {first_line}")));
    }
    Ok(io)
}

/// 服务端握手：校验请求行与 Upgrade 头，回 101
pub async fn server<S>(io: S, expected_path: &str) -> Result<S, Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    server_with(io, expected_path, crate::Decoy::Close).await
}

/// 服务端握手（带伪装响应）：请求不匹配时按 `decoy` 回假页面再断开
pub async fn server_with<S>(io: S, expected_path: &str, decoy: crate::Decoy) -> Result<S, Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (head, io) = crate::http::read_head(io).await.map_err(head_error)?;
    server_from_head(head, io, expected_path, decoy).await
}

/// 用「已经读到的握手头」继续完成 101 握手（接入点分流后调用，避免重复读头）
pub async fn server_from_head<S>(
    head: Vec<u8>,
    mut io: S,
    expected_path: &str,
    decoy: crate::Decoy,
) -> Result<S, Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let text = String::from_utf8(head)
        .map_err(|_| Error::HttpUpgrade("握手头不是合法 UTF-8".to_string()))?;
    let mut lines = text.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let path = parts.next().unwrap_or_default();
    if !method.eq_ignore_ascii_case("GET") || path != expected_path {
        reject(&mut io, decoy).await;
        return Err(Error::HttpUpgrade(format!("请求不匹配: {request_line}")));
    }
    let upgraded = lines.clone().any(|line| {
        line.split_once(':')
            .map(|(name, value)| {
                name.trim().eq_ignore_ascii_case("upgrade")
                    && value.trim().eq_ignore_ascii_case("websocket")
            })
            .unwrap_or(false)
    });
    if !upgraded {
        reject(&mut io, decoy).await;
        return Err(Error::HttpUpgrade("缺少 Upgrade 头".to_string()));
    }

    tokio::time::timeout(HEAD_TIMEOUT, async {
        io.write_all(
            b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
        )
        .await?;
        io.flush().await
    })
    .await
    .map_err(|_| Error::Timeout)??;
    Ok(io)
}

/// 请求不合法时按伪装策略回应（`Close` 什么都不写）
async fn reject<S>(io: &mut S, decoy: crate::Decoy)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if let Some(response) = decoy.http_response() {
        let _ = io.write_all(response.as_bytes()).await;
        let _ = io.flush().await;
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    use super::*;

    #[tokio::test]
    async fn handshake_then_raw_bytes() {
        let (client_io, server_io) = duplex(4096);
        let server = tokio::spawn(async move {
            let mut io = server(server_io, "/__frl/bridge").await.unwrap();
            let mut buf = [0u8; 4];
            io.read_exact(&mut buf).await.unwrap();
            io.write_all(b"pong").await.unwrap();
            io.flush().await.unwrap();
        });

        let mut io = client(client_io, "ferriline.example.com", "/__frl/bridge")
            .await
            .unwrap();
        io.write_all(b"ping").await.unwrap();
        io.flush().await.unwrap();
        let mut buf = [0u8; 4];
        io.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"pong");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_wrong_path() {
        let (client_io, server_io) = duplex(4096);
        let server = tokio::spawn(async move { server(server_io, "/right").await.err() });
        let err = client(client_io, "host", "/wrong").await.err();
        assert!(server.await.unwrap().is_some(), "服务端应拒绝错误路径");
        assert!(err.is_some(), "客户端应因对端关闭而失败");
    }
}

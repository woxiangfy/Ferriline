//! HTTP/1.1 握手头读取（`ws` / `wss` / `httpupgrade` 共用）。
//!
//! 逐字节读到 `\r\n\r\n`：既避免 `BufReader` 预读吞掉升级后的数据，也让「读了多少字节」
//! 与「还给底层流多少字节」严格一致（见 `ws::Prefixed`）。

use std::borrow::Cow;
use std::io;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// 把主机名/地址装进 URL 或 `Host` 头：IPv6 字面量必须带方括号（`[::1]`）。
///
/// 客户端用 `tls::host_of` 从 `[::1]:8024` 拆出的主机是裸 `::1`；直接拼 `ws://::1/...`
/// 会因不是合法 URL 而握手失败，`Host: ::1` 也不合 HTTP 语法。仅对含冒号且未带括号
/// 的输入加括号（域名 / IPv4 原样返回）。
pub(crate) fn authority(host: &str) -> Cow<'_, str> {
    if host.contains(':') && !host.starts_with('[') {
        Cow::Owned(format!("[{host}]"))
    } else {
        Cow::Borrowed(host)
    }
}

/// 握手头上限
pub(crate) const MAX_HEAD: usize = 8 * 1024;
/// 握手头整体读取超时（整段读不完即失败，见 [`read_head`]）
pub(crate) const HEAD_TIMEOUT: Duration = Duration::from_secs(10);

/// 读握手头失败的原因；各承载自行映射成自己的错误文案
#[derive(Debug)]
pub(crate) enum HeadError {
    /// 对端在握手阶段关闭连接
    Eof,
    /// 请求头超过 [`MAX_HEAD`]
    TooLarge,
    /// 单次读取超时
    Timeout,
    /// 底层 I/O 错误
    Io(io::Error),
}

/// 一直读到空行为止，返回（含结尾空行的请求头，底层流）
///
/// 超时是**整体** 10s 而不是「每次 read 各 10s」：后者允许对端每 9s 发一个字节，
/// 8 KiB 头能吊住连接十几个小时（slowloris）。服务端另有建连超时兜底，
/// 但承载被单独使用时不该依赖调用方。
pub(crate) async fn read_head<S>(mut io: S) -> Result<(Vec<u8>, S), HeadError>
where
    S: AsyncRead + Unpin,
{
    tokio::time::timeout(HEAD_TIMEOUT, async move {
        let mut head = Vec::with_capacity(512);
        let mut byte = [0u8; 1];
        loop {
            let read = io.read(&mut byte).await.map_err(HeadError::Io)?;
            if read == 0 {
                return Err(HeadError::Eof);
            }
            head.push(byte[0]);
            if head.len() > MAX_HEAD {
                return Err(HeadError::TooLarge);
            }
            if head.ends_with(b"\r\n\r\n") {
                return Ok((head, io));
            }
        }
    })
    .await
    .map_err(|_| HeadError::Timeout)?
}

/// 按伪装策略写一段回应（`Close` 什么都不写）
pub(crate) async fn write_decoy<S>(io: &mut S, decoy: crate::Decoy)
where
    S: AsyncWrite + Unpin,
{
    if let Some(response) = decoy.http_response() {
        let _ = io.write_all(response.as_bytes()).await;
        let _ = io.flush().await;
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncWriteExt, duplex};

    use super::*;

    #[tokio::test]
    async fn reads_until_blank_line() {
        let (mut client, server) = duplex(4096);
        let reader = tokio::spawn(async move {
            let (head, _io) = read_head(server).await.unwrap();
            String::from_utf8(head).unwrap()
        });
        client
            .write_all(b"GET /x HTTP/1.1\r\nHost: a\r\n\r\nbody")
            .await
            .unwrap();
        let head = reader.await.unwrap();
        assert_eq!(head, "GET /x HTTP/1.1\r\nHost: a\r\n\r\n");
    }

    #[test]
    fn authority_brackets_ipv6_literals_only() {
        assert_eq!(authority("::1"), "[::1]");
        assert_eq!(authority("[::1]"), "[::1]");
        assert_eq!(authority("2001:db8::1"), "[2001:db8::1]");
        assert_eq!(authority("example.com"), "example.com");
        assert_eq!(authority("127.0.0.1"), "127.0.0.1");
    }

    #[tokio::test]
    async fn rejects_eof_before_head() {
        let (client, server) = duplex(64);
        drop(client);
        assert!(matches!(read_head(server).await, Err(HeadError::Eof)));
    }
}

//! 写合并适配器：给 yamux 的「12B 帧头 + 帧体」两次 `poll_write` 合并成一次底层写
//!
//! 机制：
//! - 底层支持 vectored（`TcpStream`、`tokio-rustls` 的 `TlsStream`、补上转发后的
//!   `Prefixed`）：无待发时把 ≤12B 的小写入暂存进内联数组（帧头）；下一笔写入到达时
//!   用 `poll_write_vectored([pending, buf])` 一次提交，不拼接、不多拷帧体。
//! - 底层不支持 vectored（`WsStream`）：全部透传，由 `WsStream` 自己合并（避免双重缓冲）。
//!
//! `poll_flush` / `poll_shutdown` 都会先排空 pending 再交给底层——yamux 的 `poll_close`
//! 只调 `poll_ready` + `poll_close`，不经过 `poll_flush`，不排空会丢控制帧。

use std::io::{self, IoSlice};
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// 可暂存的最多字节数：yamux 帧头固定 12B
const PENDING_CAP: usize = 12;

/// 把「小写入 + 随后的大写入」合并成一次 vectored 写出的适配器
pub(crate) struct WriteCoalesce<T> {
    inner: T,
    /// 构造时探测：底层是否真的支持 vectored 写
    vectored: bool,
    pending: [u8; PENDING_CAP],
    pending_len: usize,
}

impl<T> WriteCoalesce<T> {
    pub(crate) fn new(inner: T) -> Self
    where
        T: AsyncWrite,
    {
        let vectored = inner.is_write_vectored();
        Self {
            inner,
            vectored,
            pending: [0u8; PENDING_CAP],
            pending_len: 0,
        }
    }
}

fn write_zero() -> io::Error {
    io::Error::new(io::ErrorKind::WriteZero, "写合并失败：底层返回 0 字节")
}

impl<T: AsyncRead + Unpin> AsyncRead for WriteCoalesce<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for WriteCoalesce<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if !this.vectored {
            return Pin::new(&mut this.inner).poll_write(cx, buf);
        }
        if this.pending_len == 0 {
            // 无待发：≤12B 先暂存（典型为帧头），大块直接单切片写
            if buf.len() <= PENDING_CAP {
                this.pending[..buf.len()].copy_from_slice(buf);
                this.pending_len = buf.len();
                return Poll::Ready(Ok(buf.len()));
            }
            return Pin::new(&mut this.inner).poll_write(cx, buf);
        }

        // 有待发帧头：header + body 用 vectored 一次提交；只把 body 的推进量作为返回值，
        // 帧头的推进留在内部（调用方重试的是完整 body，不能重复消费）
        loop {
            let head_len = this.pending_len;
            let bufs = [IoSlice::new(&this.pending[..head_len]), IoSlice::new(buf)];
            match Pin::new(&mut this.inner).poll_write_vectored(cx, &bufs) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Ready(Ok(0)) => return Poll::Ready(Err(write_zero())),
                Poll::Ready(Ok(n)) if n < head_len => {
                    // 只推进了部分帧头：左移剩余帧头，立即重试（每次至少推进 1 字节，至多 12 轮）
                    this.pending.copy_within(n..head_len, 0);
                    this.pending_len = head_len - n;
                }
                Poll::Ready(Ok(n)) if n == head_len => {
                    // 帧头刚好写完、body 尚未动：清空 pending 后单独写 body
                    this.pending_len = 0;
                    return Pin::new(&mut this.inner).poll_write(cx, buf);
                }
                Poll::Ready(Ok(n)) => {
                    this.pending_len = 0;
                    return Poll::Ready(Ok(n - head_len));
                }
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.pending_len > 0 {
            loop {
                let head_len = this.pending_len;
                match Pin::new(&mut this.inner).poll_write(cx, &this.pending[..head_len]) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                    Poll::Ready(Ok(0)) => return Poll::Ready(Err(write_zero())),
                    Poll::Ready(Ok(n)) if n < head_len => {
                        this.pending.copy_within(n..head_len, 0);
                        this.pending_len = head_len - n;
                    }
                    Poll::Ready(Ok(_)) => {
                        this.pending_len = 0;
                        break;
                    }
                }
            }
        }
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        // yamux 的 `Io::poll_close` 只调 `poll_ready` 再 `poll_close`，不走 `poll_flush`
        if this.pending_len > 0 {
            loop {
                let head_len = this.pending_len;
                match Pin::new(&mut this.inner).poll_write(cx, &this.pending[..head_len]) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                    Poll::Ready(Ok(0)) => return Poll::Ready(Err(write_zero())),
                    Poll::Ready(Ok(n)) if n < head_len => {
                        this.pending.copy_within(n..head_len, 0);
                        this.pending_len = head_len - n;
                    }
                    Poll::Ready(Ok(_)) => {
                        this.pending_len = 0;
                        break;
                    }
                }
            }
        }
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::task::Waker;

    use super::*;

    /// 可脚本化的底层写端：支持 vectored 开关、每次最多写 `chunk` 字节、可注入一次 Pending
    struct MockWrite {
        vectored: bool,
        chunk: usize,
        out: Vec<u8>,
        vectored_calls: Vec<Vec<usize>>,
        flush_calls: usize,
        shutdown_calls: usize,
        closed: bool,
        script: VecDeque<Poll<io::Result<usize>>>,
    }

    impl MockWrite {
        fn new(vectored: bool, chunk: usize) -> Self {
            Self {
                vectored,
                chunk,
                out: Vec::new(),
                vectored_calls: Vec::new(),
                flush_calls: 0,
                shutdown_calls: 0,
                closed: false,
                script: VecDeque::new(),
            }
        }

        fn read_buf(&mut self, buf: &[u8]) -> Poll<io::Result<usize>> {
            if let Some(scripted) = self.script.pop_front() {
                if let Poll::Ready(Ok(n)) = scripted {
                    self.out.extend_from_slice(&buf[..n]);
                    return Poll::Ready(Ok(n));
                }
                return scripted;
            }
            if self.chunk == 0 {
                return Poll::Pending;
            }
            let n = buf.len().min(self.chunk);
            if n == 0 {
                return Poll::Ready(Err(write_zero()));
            }
            self.out.extend_from_slice(&buf[..n]);
            Poll::Ready(Ok(n))
        }
    }

    impl AsyncRead for MockWrite {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Pending
        }
    }

    impl AsyncWrite for MockWrite {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.read_buf(buf)
        }

        fn poll_write_vectored(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            bufs: &[IoSlice<'_>],
        ) -> Poll<io::Result<usize>> {
            self.vectored_calls
                .push(bufs.iter().map(|b| b.len()).collect());
            let total: usize = bufs.iter().map(|b| b.len()).sum();
            let mut joined = Vec::with_capacity(total);
            for b in bufs {
                joined.extend_from_slice(b);
            }
            self.read_buf(&joined)
        }

        fn is_write_vectored(&self) -> bool {
            self.vectored
        }

        fn poll_flush(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.flush_calls += 1;
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.shutdown_calls += 1;
            self.closed = true;
            Poll::Ready(Ok(()))
        }
    }

    fn poll_write_via<T: AsyncWrite + Unpin>(
        wc: &mut WriteCoalesce<T>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mut cx = Context::from_waker(Waker::noop());
        Pin::new(wc).poll_write(&mut cx, buf)
    }

    fn poll_flush_via<T: AsyncWrite + Unpin>(wc: &mut WriteCoalesce<T>) -> Poll<io::Result<()>> {
        let mut cx = Context::from_waker(Waker::noop());
        Pin::new(wc).poll_flush(&mut cx)
    }

    fn poll_shutdown_via<T: AsyncWrite + Unpin>(wc: &mut WriteCoalesce<T>) -> Poll<io::Result<()>> {
        let mut cx = Context::from_waker(Waker::noop());
        Pin::new(wc).poll_shutdown(&mut cx)
    }

    #[test]
    fn vectored_write_coalesces_header_and_body() {
        let mut wc = WriteCoalesce::new(MockWrite::new(true, usize::MAX));
        let header = [0x11u8; 12];
        let body: Vec<u8> = (0..32 * 1024).map(|i| (i % 251) as u8).collect();

        assert!(matches!(
            poll_write_via(&mut wc, &header),
            Poll::Ready(Ok(12))
        ));
        assert!(wc.inner.out.is_empty(), "帧头应暂存，不单独写出");
        assert!(wc.inner.vectored_calls.is_empty());

        assert!(matches!(
            poll_write_via(&mut wc, &body),
            Poll::Ready(Ok(n)) if n == body.len()
        ));
        assert_eq!(wc.inner.vectored_calls, vec![vec![12, body.len()]]);
        let mut expected = header.to_vec();
        expected.extend_from_slice(&body);
        assert_eq!(wc.inner.out, expected);

        assert!(matches!(poll_flush_via(&mut wc), Poll::Ready(Ok(()))));
        assert_eq!(wc.inner.flush_calls, 1);
        assert_eq!(wc.inner.out, expected);
    }

    #[test]
    fn partial_writes_keep_order_and_never_lose_bytes() {
        for chunk in [1usize, 3, 5, 7, 11, 13, 100] {
            let mut wc = WriteCoalesce::new(MockWrite::new(true, chunk));
            let header = [0x22u8; 12];
            let body: Vec<u8> = (0..100u32).map(|i| (i % 251) as u8).collect();

            assert!(matches!(
                poll_write_via(&mut wc, &header),
                Poll::Ready(Ok(12))
            ));
            let mut accepted = 0;
            while accepted < body.len() {
                match poll_write_via(&mut wc, &body[accepted..]) {
                    Poll::Ready(Ok(0)) => panic!("chunk={chunk}: 不得返回 Ok(0)"),
                    Poll::Ready(Ok(n)) => accepted += n,
                    Poll::Pending => continue,
                    Poll::Ready(Err(err)) => panic!("chunk={chunk}: {err}"),
                }
            }
            assert!(matches!(poll_flush_via(&mut wc), Poll::Ready(Ok(()))));

            let mut expected = header.to_vec();
            expected.extend_from_slice(&body);
            assert_eq!(wc.inner.out, expected, "chunk={chunk}");
        }
    }

    #[test]
    fn pending_header_survives_then_combines_after_pending_poll() {
        let mut inner = MockWrite::new(true, usize::MAX);
        // 第一笔 body 写入先返回一次 Pending（保留帧头）
        inner.script.push_back(Poll::Pending);
        let mut wc = WriteCoalesce::new(inner);
        let header = [0x33u8; 12];
        let body = vec![0x44u8; 64];

        assert!(matches!(
            poll_write_via(&mut wc, &header),
            Poll::Ready(Ok(12))
        ));
        assert!(matches!(poll_write_via(&mut wc, &body), Poll::Pending));
        assert_eq!(wc.pending_len, 12, "Pending 时帧头不能丢");
        assert!(wc.inner.out.is_empty());

        assert!(matches!(
            poll_write_via(&mut wc, &body),
            Poll::Ready(Ok(n)) if n == body.len()
        ));
        let mut expected = header.to_vec();
        expected.extend_from_slice(&body);
        assert_eq!(wc.inner.out, expected);
        assert_eq!(wc.inner.vectored_calls, vec![vec![12, 64], vec![12, 64]]);
    }

    #[test]
    fn flush_and_shutdown_drain_pending_header() {
        let mut wc = WriteCoalesce::new(MockWrite::new(true, usize::MAX));
        let header = [0x55u8; 12];
        assert!(matches!(
            poll_write_via(&mut wc, &header),
            Poll::Ready(Ok(12))
        ));
        assert!(wc.inner.out.is_empty());
        assert!(matches!(poll_flush_via(&mut wc), Poll::Ready(Ok(()))));
        assert_eq!(wc.inner.out, header);

        let mut wc = WriteCoalesce::new(MockWrite::new(true, 4));
        assert!(matches!(
            poll_write_via(&mut wc, &header),
            Poll::Ready(Ok(12))
        ));
        assert!(matches!(poll_shutdown_via(&mut wc), Poll::Ready(Ok(()))));
        assert_eq!(wc.inner.out, header, "shutdown 必须排空 pending");
        assert!(wc.inner.closed);
        assert_eq!(wc.inner.shutdown_calls, 1);
    }

    #[test]
    fn non_vectored_passes_writes_through() {
        let mut wc = WriteCoalesce::new(MockWrite::new(false, usize::MAX));
        let small = [0x66u8; 5];
        assert!(matches!(
            poll_write_via(&mut wc, &small),
            Poll::Ready(Ok(5))
        ));
        assert_eq!(wc.inner.out, small, "非 vectored 不应在本地暂存");
        assert_eq!(wc.inner.vectored_calls.len(), 0);

        let body = vec![0x77u8; 32 * 1024];
        assert!(matches!(
            poll_write_via(&mut wc, &body),
            Poll::Ready(Ok(n)) if n == body.len()
        ));
        assert_eq!(wc.pending_len, 0);
        assert_eq!(wc.inner.out.len(), 5 + body.len());
        assert!(matches!(poll_flush_via(&mut wc), Poll::Ready(Ok(()))));
        assert!(matches!(poll_shutdown_via(&mut wc), Poll::Ready(Ok(()))));
        assert_eq!(wc.inner.flush_calls, 1);
        assert!(wc.inner.closed);
    }
}

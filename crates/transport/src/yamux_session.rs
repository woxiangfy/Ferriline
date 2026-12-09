//! 在字节通道上跑 yamux，暴露 `open_stream` / `accept_stream`。
//!
//! yamux 0.14 的 `Connection` 需要单点驱动（同时只能有一个 `&mut`），
//! 因此由一个 driver 任务独占：外部通过命令通道开流、通过入站通道收流。
//!
//! 关键不变量：**driver 任何时刻都不能长时间阻塞在「建流」上**。一旦 ack backlog 打满，
//! `poll_new_outbound` 会返回 `Pending`，而解除 `Pending` 依赖读入站 ACK；若此时不再
//! poll 入站就会死锁。所以建流请求以「挂起状态」保存，每轮先推进入站、再尝试建流。

use std::future::poll_fn;
use std::task::{Context, Poll};

use futures_io::{AsyncRead as FuturesRead, AsyncWrite as FuturesWrite};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::compat::{Compat, FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt};
use yamux::{Config, Connection, Mode};

use crate::Error;

/// 一条多路复用流（已适配为 tokio 的读写接口）
pub type Stream = Compat<yamux::Stream>;

enum Command {
    Open(oneshot::Sender<Result<Stream, Error>>),
    Close,
}

enum Event {
    /// 对端新开的流
    Inbound(yamux::Stream),
    /// 会话应关闭
    Close,
}

struct Driver<T> {
    conn: Connection<T>,
    commands: mpsc::Receiver<Command>,
    inbound: mpsc::Sender<yamux::Stream>,
    /// 已收到但尚未完成的建流请求
    pending_open: Option<oneshot::Sender<Result<Stream, Error>>>,
}

impl<T: FuturesRead + FuturesWrite + Unpin> Driver<T> {
    /// 在同一次 poll 内反复推进，直到某一轮完全没有进展才返回 `Pending`。
    ///
    /// 不能「poll 一次就返回 Pending」：yamux 的 `Active::poll` 把帧写出去需要多轮推进
    /// （`poll_ready` → `flush` → 下一轮才 `start_send`），只轮询一次会让新流的 SYN
    /// 一直留在缓冲区里，直到别的事件把任务唤醒。
    fn poll_event(&mut self, cx: &mut Context<'_>) -> Poll<Option<Event>> {
        let mut progressed = false;
        loop {
            // 1. 推进连接本体：入站帧与所有流的数据都靠它流动
            match self.conn.poll_next_inbound(cx) {
                Poll::Ready(Some(Ok(stream))) => {
                    return Poll::Ready(Some(Event::Inbound(stream)));
                }
                Poll::Ready(Some(Err(err))) => {
                    tracing::debug!(error = %err, "yamux 连接异常关闭");
                    return Poll::Ready(None);
                }
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Pending => {}
            }

            // 2. 尝试完成挂起的建流请求；Pending 时保留状态
            if let Some(reply) = self.pending_open.take() {
                match self.conn.poll_new_outbound(cx) {
                    Poll::Ready(Ok(stream)) => {
                        let _ = reply.send(Ok(stream.compat()));
                        progressed = true;
                        continue;
                    }
                    Poll::Ready(Err(err)) => {
                        let _ = reply.send(Err(Error::Yamux(err)));
                        progressed = true;
                        continue;
                    }
                    Poll::Pending => self.pending_open = Some(reply),
                }
            }

            // 3. 取新命令；有挂起建流时先不取，避免覆盖（通道本身是队列）
            if self.pending_open.is_none()
                && let Poll::Ready(command) = self.commands.poll_recv(cx)
            {
                match command {
                    Some(Command::Open(reply)) => {
                        self.pending_open = Some(reply);
                        progressed = true;
                        continue;
                    }
                    Some(Command::Close) | None => return Poll::Ready(Some(Event::Close)),
                }
            }

            if !progressed {
                return Poll::Pending;
            }
            // 本轮有过推进，再给连接一次机会把帧真正写出去
            progressed = false;
        }
    }
}

async fn drive<T: FuturesRead + FuturesWrite + Unpin>(mut driver: Driver<T>) {
    loop {
        let event = poll_fn(|cx| driver.poll_event(cx)).await;
        match event {
            Some(Event::Inbound(stream)) => {
                if driver.inbound.send(stream).await.is_err() {
                    break;
                }
            }
            Some(Event::Close) | None => {
                let _ = poll_fn(|cx| driver.conn.poll_close(cx)).await;
                break;
            }
        }
    }
}

/// 会话句柄：命令通道可共享，入站流由 `accept_stream` 串行取用
pub struct YamuxSession {
    commands: mpsc::Sender<Command>,
    inbound: Mutex<mpsc::Receiver<yamux::Stream>>,
    driver: JoinHandle<()>,
}

impl YamuxSession {
    /// 在已建立的字节通道上创建会话；driver 任务由内部 spawn
    pub fn new<T>(io: T, mode: Mode, config: Config) -> Self
    where
        T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
    {
        let conn = Connection::new(io.compat(), config, mode);
        let (command_tx, command_rx) = mpsc::channel(64);
        let (inbound_tx, inbound_rx) = mpsc::channel(64);
        let driver = tokio::spawn(async move {
            drive(Driver {
                conn,
                commands: command_rx,
                inbound: inbound_tx,
                pending_open: None,
            })
            .await;
        });
        Self {
            commands: command_tx,
            inbound: Mutex::new(inbound_rx),
            driver,
        }
    }

    /// 开一条新流
    ///
    /// 注意 yamux 的**惰性建流**语义：`open_stream` 只在本地登记，SYN 帧随第一条数据一起发出。
    /// 因此调用方拿到流后必须立刻写入（本项目的协议是写 `StreamHead`），
    /// 否则对端永远不会 `accept_stream` 到它。
    pub async fn open_stream(&self) -> Result<Stream, Error> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.commands
            .send(Command::Open(reply_tx))
            .await
            .map_err(|_| Error::Closed)?;
        reply_rx.await.map_err(|_| Error::Closed)?
    }

    /// 接收对端新开的流
    pub async fn accept_stream(&self) -> Result<Stream, Error> {
        let mut inbound = self.inbound.lock().await;
        inbound
            .recv()
            .await
            .map(|stream| stream.compat())
            .ok_or(Error::Closed)
    }

    /// 主动关闭会话（发送 FIN，等待 driver 收尾）
    pub async fn close(&self) {
        let _ = self.commands.send(Command::Close).await;
    }
}

impl Drop for YamuxSession {
    fn drop(&mut self) {
        // 异常路径（Hello 超时、鉴权失败、读错误）不会走 close()，
        // 必须在这里停掉 driver，否则底层 socket 与任务会一直存活到对端断开。
        self.driver.abort();
    }
}

impl std::fmt::Debug for YamuxSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("YamuxSession").finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl crate::session::Session for YamuxSession {
    async fn open_stream(&self) -> Result<crate::session::BoxStream, Error> {
        Ok(Box::new(YamuxSession::open_stream(self).await?))
    }

    async fn accept_stream(&self) -> Result<crate::session::BoxStream, Error> {
        Ok(Box::new(YamuxSession::accept_stream(self).await?))
    }

    async fn close(&self) {
        YamuxSession::close(self).await;
    }
}

/// 默认 yamux 配置：会话并发流上限 16384，连接级接收窗口上限 4 GiB
///
/// 一条公网连接 = 一条 yamux 流，所以这个值直接决定「单 客户端能同时承载多少连接」。
/// 512（库默认）在万级并发下会被拒流，表现为公网连接被立即关闭；这里按设计目标
///（单机万级并发）放宽到 16384。
///
/// 注意顺序：窗口必须先放宽，否则 `set_max_num_streams` 的断言会 panic。
pub fn default_config() -> Config {
    let mut config = Config::default();
    config.set_max_connection_receive_window(Some(16_384 * 256 * 1024));
    config.set_max_num_streams(16_384);
    config
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    /// 窗口与流上限的组合必须通过 yamux 内部断言
    #[test]
    fn default_config_is_valid() {
        let config = super::default_config();
        let _ = format!("{config:?}");
    }

    /// 生产形态的高并发回显：两侧都用 `copy_bidirectional`，对端是内存管道
    ///
    /// 与 `stress_iso_echo_6000_streams` 的区别只在「应用侧怎么写数据」：
    /// 这里完全复刻隧道路径（开流 → 写流头 → `copy_bidirectional`），
    /// 但不占端口，可以秒级复现「偶发连接永久停在 copy 里」的问题。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "压测用例，按需手动运行"]
    async fn stress_iso_copy_bidirectional_6000() {
        const COUNT: usize = 6000;
        const PAYLOAD: usize = 1024;
        const HEAD: usize = 5;

        let (client_io, server_io) = tcp_pair().await;
        let client =
            std::sync::Arc::new(YamuxSession::new(client_io, Mode::Client, default_config()));
        let server =
            std::sync::Arc::new(YamuxSession::new(server_io, Mode::Server, default_config()));

        // 服务端侧：读流头 → 连「目标」（内存管道）→ 双向转发
        let server_session = std::sync::Arc::clone(&server);
        let server_task = tokio::spawn(async move {
            let mut tasks = Vec::with_capacity(COUNT);
            for _ in 0..COUNT {
                let session = std::sync::Arc::clone(&server_session);
                tasks.push(tokio::spawn(async move {
                    let mut stream = session.accept_stream().await.expect("accept 失败");
                    let mut head = [0u8; HEAD];
                    stream.read_exact(&mut head).await.expect("读流头失败");
                    let (mut upstream, upstream_peer) = tokio::io::duplex(64 * 1024);
                    // 「目标」：读满一包原样写回，然后半关闭
                    tokio::spawn(async move {
                        let (mut reader, mut writer) = tokio::io::split(upstream_peer);
                        let mut buf = [0u8; PAYLOAD];
                        reader.read_exact(&mut buf).await.expect("目标读失败");
                        writer.write_all(&buf).await.expect("目标写失败");
                        writer.shutdown().await.expect("目标半关闭失败");
                    });
                    tokio::io::copy_bidirectional(&mut stream, &mut upstream)
                        .await
                        .expect("服务端转发失败");
                }));
            }
            for task in tasks {
                task.await.expect("服务端任务异常");
            }
        });

        // 公网侧：连接 → 写 1 KiB → 半关闭 → 读回 1 KiB
        let mut tasks = Vec::with_capacity(COUNT);
        for _ in 0..COUNT {
            let client = std::sync::Arc::clone(&client);
            tasks.push(tokio::spawn(async move {
                let mut stream = client.open_stream().await.expect("建流失败");
                stream.write_all(&[0u8; HEAD]).await.expect("写流头失败");
                stream.flush().await.expect("flush 失败");
                let (mut public, bench) = tokio::io::duplex(64 * 1024);
                tokio::spawn(async move {
                    let (mut reader, mut writer) = tokio::io::split(bench);
                    writer.write_all(&[7u8; PAYLOAD]).await.expect("写失败");
                    writer.shutdown().await.expect("半关闭失败");
                    let mut got = Vec::with_capacity(PAYLOAD);
                    reader.read_to_end(&mut got).await.expect("读回失败");
                    assert_eq!(got.len(), PAYLOAD, "回显长度不符");
                });
                let (from_public, _to_public) =
                    tokio::io::copy_bidirectional(&mut stream, &mut public)
                        .await
                        .expect("公网侧转发失败");
                assert_eq!(from_public, PAYLOAD as u64, "公网 → 隧道字节数不符");
            }));
        }

        let started = std::time::Instant::now();
        let joined = tokio::time::timeout(Duration::from_secs(60), async {
            for task in tasks {
                task.await.expect("公网侧任务异常");
            }
        })
        .await;
        assert!(
            joined.is_ok(),
            "6000 条流未在 60s 内完成：连接永久停在 copy_bidirectional"
        );
        server_task.await.expect("服务端侧异常");
        println!(
            "copy_bidirectional 6000 条流完成，耗时 {:.2}s",
            started.elapsed().as_secs_f64()
        );
    }

    /// 一对真实 TCP 连接（比 duplex 更贴近生产路径）
    async fn tcp_pair() -> (tokio::net::TcpStream, tokio::net::TcpStream) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client =
            tokio::spawn(async move { tokio::net::TcpStream::connect(addr).await.unwrap() });
        let (server, _) = listener.accept().await.unwrap();
        (client.await.unwrap(), server)
    }

    /// 回归测试：只建流不写数据时，对端不应收到任何东西（SYN 随首帧发出）
    #[tokio::test]
    async fn open_without_write_does_not_notify_peer() {
        let (client_io, server_io) = tcp_pair().await;
        let client = YamuxSession::new(client_io, Mode::Client, default_config());
        let server = YamuxSession::new(server_io, Mode::Server, default_config());

        let mut stream = client.open_stream().await.expect("建流失败");

        assert!(
            tokio::time::timeout(Duration::from_millis(200), server.accept_stream())
                .await
                .is_err(),
            "未写数据就通知了对端：与 yamux 惰性建流语义不符"
        );

        // 首次写入后 SYN 才会发出
        stream.write_all(b"x").await.unwrap();
        stream.flush().await.unwrap();
        let accepted = tokio::time::timeout(Duration::from_secs(3), server.accept_stream()).await;
        assert!(accepted.expect("首次写入后仍未建流").is_ok(), "accept 失败");
    }

    /// 最小链路：开一条流并写入，对端必须能 accept 到
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn open_and_accept_one_stream() {
        let (client_io, server_io) = tcp_pair().await;
        let client = YamuxSession::new(client_io, Mode::Client, default_config());
        let server = YamuxSession::new(server_io, Mode::Server, default_config());

        let waiting = tokio::spawn(async move { server.accept_stream().await.map(|_| ()) });
        let mut stream = tokio::time::timeout(Duration::from_secs(3), client.open_stream())
            .await
            .expect("建流超时")
            .expect("建流失败");
        stream.write_all(b"h").await.unwrap();
        stream.flush().await.unwrap();

        let accepted = tokio::time::timeout(Duration::from_secs(3), waiting).await;
        let accepted = accepted
            .expect("accept 超时：NewStream 帧没有被送达")
            .unwrap();
        accepted.expect("accept 返回错误：driver 可能已退出");
    }

    /// 建流数超过 yamux ack backlog（256）时不得死锁
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn open_many_streams_does_not_deadlock() {
        let (client_io, server_io) = tcp_pair().await;
        let client = YamuxSession::new(client_io, Mode::Client, default_config());
        let server = YamuxSession::new(server_io, Mode::Server, default_config());

        const COUNT: usize = 600;
        let accepted_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&accepted_count);
        let accepted = tokio::spawn(async move {
            // 保留流不 drop：drop 会发 RST，干扰客户端写入
            let mut keep = Vec::new();
            while let Ok(stream) = server.accept_stream().await {
                keep.push(stream);
                if counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1 == COUNT {
                    // 等服务端把剩余数据读完再退出
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    break;
                }
            }
        });

        let opened = tokio::time::timeout(Duration::from_secs(20), async {
            for _ in 0..COUNT {
                let mut stream = client.open_stream().await.expect("建流不应失败");
                // 必须写才能把 SYN 发出去，对端也才会回 ACK 释放 backlog
                stream.write_all(b"h").await.expect("写失败");
                stream.flush().await.expect("flush 失败");
            }
            COUNT
        })
        .await
        .expect("建流超时说明 driver 被阻塞");
        assert_eq!(opened, COUNT);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while accepted_count.load(std::sync::atomic::Ordering::Relaxed) < COUNT {
            if tokio::time::Instant::now() >= deadline {
                panic!(
                    "建流 {COUNT} 条但只收到 {} 条：入站流未被及时取出",
                    accepted_count.load(std::sync::atomic::Ordering::Relaxed)
                );
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        accepted.await.unwrap();
    }

    /// 高并发回显：6000 条流各自「写入 1 KiB → 半关闭 → 读回 1 KiB → 读到 EOF」
    ///
    /// 这是隧道数据面在 yamux 层的最小等价形态，用来复现「整条会话在高并发下停滞」。
    /// 默认不跑（耗时且吃端口），需要时用
    /// `cargo test -p frl-transport --release stress_iso_echo -- --ignored --nocapture`。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "压测用例，按需手动运行"]
    async fn stress_iso_echo_6000_streams() {
        const COUNT: usize = 6000;
        const PAYLOAD: usize = 1024;

        let (client_io, server_io) = tcp_pair().await;
        let client =
            std::sync::Arc::new(YamuxSession::new(client_io, Mode::Client, default_config()));
        let server =
            std::sync::Arc::new(YamuxSession::new(server_io, Mode::Server, default_config()));

        // 服务端：每条流读满 1 KiB 原样写回，再半关闭写端
        let echo_session = std::sync::Arc::clone(&server);
        let echo = tokio::spawn(async move {
            let mut tasks = Vec::with_capacity(COUNT);
            for _ in 0..COUNT {
                let mut stream = echo_session.accept_stream().await.expect("accept 失败");
                tasks.push(tokio::spawn(async move {
                    let mut buf = vec![0u8; PAYLOAD];
                    stream.read_exact(&mut buf).await.expect("读请求失败");
                    stream.write_all(&buf).await.expect("写回失败");
                    stream.flush().await.expect("flush 失败");
                    stream.shutdown().await.expect("半关闭失败");
                }));
            }
            for task in tasks {
                task.await.expect("回显任务失败");
            }
        });

        let started = std::time::Instant::now();
        let mut tasks = Vec::with_capacity(COUNT);
        for _ in 0..COUNT {
            let client = std::sync::Arc::clone(&client);
            tasks.push(tokio::spawn(async move {
                let mut stream = client.open_stream().await.expect("建流失败");
                stream.write_all(&vec![7u8; PAYLOAD]).await.expect("写失败");
                stream.flush().await.expect("flush 失败");
                stream.shutdown().await.expect("半关闭失败");
                let mut got = Vec::with_capacity(PAYLOAD);
                stream.read_to_end(&mut got).await.expect("读回失败");
                assert_eq!(got.len(), PAYLOAD, "回显长度不符");
            }));
        }

        let joined = tokio::time::timeout(Duration::from_secs(120), async {
            for task in tasks {
                task.await.expect("服务端任务异常");
            }
        })
        .await;
        assert!(joined.is_ok(), "6000 条流未在 120s 内完成：会话停滞");
        echo.await.expect("回显侧异常");
        println!(
            "6000 条流回显完成，耗时 {:.2}s",
            started.elapsed().as_secs_f64()
        );
    }

    /// 建好的流上可以正常双向传输
    ///
    /// 会话必须活到断言之后：`YamuxSession::drop` 会 abort driver 并断开连接，
    /// 连接断开时 yamux 会清空流缓冲，客户端读端只会拿到 EOF。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_carries_bytes_both_ways() {
        let (client_io, server_io) = tcp_pair().await;
        let client =
            std::sync::Arc::new(YamuxSession::new(client_io, Mode::Client, default_config()));
        let server =
            std::sync::Arc::new(YamuxSession::new(server_io, Mode::Server, default_config()));

        let echo_session = std::sync::Arc::clone(&server);
        let echo = tokio::spawn(async move {
            let mut stream = echo_session.accept_stream().await.unwrap();
            let mut buf = [0u8; 4];
            stream.read_exact(&mut buf).await.unwrap();
            stream.write_all(&buf).await.unwrap();
            stream.flush().await.unwrap();
            // 显式半关闭写端：直接 drop 会让 yamux 发 RST，丢已排队的数据
            stream.shutdown().await.unwrap();
        });

        let mut stream = client.open_stream().await.unwrap();
        stream.write_all(b"ping").await.unwrap();
        stream.flush().await.unwrap();
        stream.shutdown().await.unwrap();
        let mut buf = [0u8; 4];
        tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut buf))
            .await
            .expect("回显超时")
            .unwrap();
        assert_eq!(&buf, b"ping");
        echo.await.unwrap();
        drop((client, server));
    }
}

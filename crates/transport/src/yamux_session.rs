//! 在字节通道上跑 yamux，暴露 `open_stream` / `accept_stream`。
//!
//! yamux 0.14 的 `Connection` 需要单点驱动（同时只能有一个 `&mut`），
//! 因此由一个 driver 任务独占：外部通过命令通道开流、通过入站通道收流。
//!
//! 关键不变量：**driver 任何时刻都不能阻塞**。`Connection::poll*` 是全连接唯一的推进点，
//! 一旦 driver 停下，这条连接上所有已建立的流的数据、窗口更新与 FIN 全部停摆。
//! 因此入站流交接必须是非阻塞的（`UnboundedSender::send`），不能对「消费端快不快」
//! 施加任何反向压力；真正的背压交给 yamux 的流控窗口去表达（流不收，接收窗口自然不涨）。
//!
//! 同一个道理决定了建流路径：`poll_new_outbound` 在 ack backlog 打满时返回 `Pending`，
//! 解除它依赖读入站 ACK，所以建流以「挂起状态」保存，每轮先推进入站、再尝试建流。

use std::future::poll_fn;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_io::{AsyncRead as FuturesRead, AsyncWrite as FuturesWrite};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tokio_util::compat::{Compat, FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt};
use yamux::{Config, Connection, Mode};

use crate::Error;

/// 一条多路复用流（已适配为 tokio 的读写接口）
pub type Stream = Compat<yamux::Stream>;

/// 入站流队列深度的告警阈值
///
/// 交接本身不阻塞，深度只用于观测：持续超过这个值说明消费端（`accept_stream` 的调用方）
/// 跟不上建流速度，此时背压由 yamux 的接收窗口承担，而不是把 driver 停掉。
const INBOUND_DEPTH_WARN: usize = 1024;

/// 连接看门狗：定期踢 driver 让 yamux 发 ping，并按「读侧静默」判定连接已死
///
/// 为什么需要：yamux 的 `next_ping` 不注册定时 waker（见其源码注释），完全空闲的连接上
/// 一个帧都不会有。一旦连接进入「双方都不再读 socket」的状态，内核缓冲区里既没有新数据
/// 也没有错误，driver 与所有流就会永久静默，且外层看不出异常。
///
/// 判据必须是「对端连 pong 都不回」，不能是「没有业务数据」：真·空闲连接（长连 TCP
/// 隧道几十秒没流量很常见）在踢完之后会收到对端 pong，读侧不会静默，因此不会被误杀。
#[derive(Debug, Clone, Copy)]
pub struct Watchdog {
    /// 踢 driver 的间隔（也决定 ping 的最长间隔）
    pub ping: Duration,
    /// 读侧静默超过这个时长即判定连接已死；`ZERO` 表示关闭看门狗
    pub dead: Duration,
}

impl Default for Watchdog {
    fn default() -> Self {
        // 与 yamux 内部的 `PING_INTERVAL`（10s）对齐：踢一次刚好能让它把 ping 发出去
        Self {
            ping: Duration::from_secs(10),
            dead: Duration::from_secs(45),
        }
    }
}

impl Watchdog {
    /// 关闭看门狗
    pub const fn disabled() -> Self {
        Self {
            ping: Duration::from_secs(10),
            dead: Duration::ZERO,
        }
    }
}

/// 单调时钟毫秒数；只用于比较间隔，不参与任何对外时间语义
fn mono_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64
}

/// 记录「最后一次从对端读到字节」的时刻
///
/// 只看读侧：写侧静默可能只是没业务；读侧静默意味着对端一个字节都没过来
/// （连 pong 都没有），这才是死亡的可靠信号。
struct Activity<T> {
    inner: T,
    last_read: Arc<AtomicU64>,
}

impl<T: AsyncRead + Unpin> AsyncRead for Activity<T> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = poll
            && buf.filled().len() > before
        {
            self.last_read.store(mono_ms(), Ordering::Relaxed);
        }
        poll
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Activity<T> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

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
    /// 无界队列：`send` 绝不让 driver 停摆（见模块注释的不变量）
    inbound: mpsc::UnboundedSender<yamux::Stream>,
    /// 已收到但尚未完成的建流请求
    pending_open: Option<oneshot::Sender<Result<Stream, Error>>>,
    /// 入站流队列当前深度，仅用于观测
    depth: Arc<AtomicUsize>,
    depth_warned: bool,
    /// driver 被轮询的次数，用于区分「驱动被卡住」与「流状态机没处理」
    polls: Arc<AtomicU64>,
}

impl<T: FuturesRead + FuturesWrite + Unpin> Driver<T> {
    /// 在同一次 poll 内反复推进，直到某一轮完全没有进展才返回 `Pending`。
    ///
    /// 不能「poll 一次就返回 Pending」：yamux 的 `Active::poll` 把帧写出去需要多轮推进
    /// （`poll_ready` → `flush` → 下一轮才 `start_send`），只轮询一次会让新流的 SYN
    /// 一直留在缓冲区里，直到别的事件把任务唤醒。
    fn poll_event(&mut self, cx: &mut Context<'_>) -> Poll<Option<Event>> {
        self.polls.fetch_add(1, Ordering::Relaxed);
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

async fn drive<T: FuturesRead + FuturesWrite + Unpin>(
    mut driver: Driver<T>,
    activity: Arc<AtomicU64>,
    watchdog: Watchdog,
) {
    let ping = if watchdog.ping.is_zero() {
        Duration::from_secs(10)
    } else {
        watchdog.ping
    };
    let mut ticker = tokio::time::interval(ping);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // 第一次 tick 立即返回，丢掉，避免刚建连就开始计静默
    ticker.tick().await;

    loop {
        let event = tokio::select! {
            event = poll_fn(|cx| driver.poll_event(cx)) => event,
            _ = ticker.tick() => {
                // 踢一次让 yamux 有机会把 ping 发出去（它自己不会注册定时 waker）。
                // 对端连 pong 都不回，说明这条连接已经没有任何读侧进展，直接收掉：
                // 否则它会一直挂在内存里，页面显示「在线」但什么都转发不了。
                if watchdog.dead.is_zero() {
                    continue;
                }
                let silent = mono_ms().saturating_sub(activity.load(Ordering::Relaxed));
                if silent < watchdog.dead.as_millis() as u64 {
                    continue;
                }
                tracing::warn!(
                    silent_ms = silent,
                    "yamux 会话读侧静默超时，判定连接已死并主动关闭"
                );
                break;
            }
        };
        match event {
            Some(Event::Inbound(stream)) => {
                // 同步入队，绝不让 driver 停在交接上：driver 一停，整条连接的
                // 数据、窗口更新与 FIN 全部停摆（这正是 F6 的成因）
                if driver.inbound.send(stream).is_err() {
                    break;
                }
                let depth = driver.depth.fetch_add(1, Ordering::Relaxed) + 1;
                if depth >= INBOUND_DEPTH_WARN && !driver.depth_warned {
                    driver.depth_warned = true;
                    tracing::warn!(
                        depth,
                        "入站流队列积压：消费端（accept_stream）跟不上建流速度"
                    );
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
    inbound: Mutex<mpsc::UnboundedReceiver<yamux::Stream>>,
    depth: Arc<AtomicUsize>,
    polls: Arc<AtomicU64>,
    driver: JoinHandle<()>,
}

impl YamuxSession {
    /// 在已建立的字节通道上创建会话（默认看门狗）
    pub fn new<T>(io: T, mode: Mode, config: Config) -> Self
    where
        T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
    {
        Self::new_with_watchdog(io, mode, config, Watchdog::default())
    }

    /// 同上，可指定看门狗参数（`Watchdog::disabled()` 关闭）
    pub fn new_with_watchdog<T>(io: T, mode: Mode, config: Config, watchdog: Watchdog) -> Self
    where
        T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
    {
        let activity = Arc::new(AtomicU64::new(mono_ms()));
        let conn = Connection::new(
            Activity {
                inner: io,
                last_read: Arc::clone(&activity),
            }
            .compat(),
            config,
            mode,
        );
        let (command_tx, command_rx) = mpsc::channel(64);
        let (inbound_tx, inbound_rx) = mpsc::unbounded_channel();
        let depth = Arc::new(AtomicUsize::new(0));
        let polls = Arc::new(AtomicU64::new(0));
        let driver_depth = Arc::clone(&depth);
        let driver_polls = Arc::clone(&polls);
        let driver = tokio::spawn(async move {
            drive(
                Driver {
                    conn,
                    commands: command_rx,
                    inbound: inbound_tx,
                    pending_open: None,
                    depth: driver_depth,
                    depth_warned: false,
                    polls: driver_polls,
                },
                activity,
                watchdog,
            )
            .await;
        });
        Self {
            commands: command_tx,
            inbound: Mutex::new(inbound_rx),
            depth,
            polls,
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
            .map(|stream| {
                self.depth.fetch_sub(1, Ordering::Relaxed);
                stream.compat()
            })
            .ok_or(Error::Closed)
    }

    /// 入站队列当前深度（观测用：持续偏高说明消费端跟不上）
    pub fn inbound_depth(&self) -> usize {
        self.depth.load(Ordering::Relaxed)
    }

    /// driver 累计被轮询次数（观测用：停滞时两次采样相同即「驱动睡死」）
    pub fn poll_count(&self) -> u64 {
        self.polls.load(Ordering::Relaxed)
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

    /// 极简 `log` 桥：`FRL_STRESS_TRACE=1` 时把 yamux 内部轨迹打到 stderr
    ///
    /// 只在定位停滞时打开（每帧一行，千并发量级约 1~2 万行/轮）。
    struct TraceLogger;

    impl log::Log for TraceLogger {
        fn enabled(&self, metadata: &log::Metadata) -> bool {
            metadata.level() <= log::Level::Trace && metadata.target().starts_with("yamux")
        }

        fn log(&self, record: &log::Record) {
            if self.enabled(record.metadata()) {
                eprintln!("[{}] {}", record.level(), record.args());
            }
        }

        fn flush(&self) {}
    }

    fn init_trace() {
        if std::env::var("FRL_STRESS_TRACE").is_ok() {
            let _ = log::set_logger(&TraceLogger);
            log::set_max_level(log::LevelFilter::Trace);
        }
    }

    /// 字节级嗅探：记录经过 TCP 的原始字节，停滞时离线按 yamux 帧解析
    ///
    /// 只关心一件事：某个流的 FIN 到底有没有被写进内核缓冲区。
    struct Tap {
        inner: tokio::net::TcpStream,
        /// 对端 → 本端（客户端上行）
        read_log: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        /// 本端 → 对端（下行）
        write_log: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    }

    impl tokio::io::AsyncRead for Tap {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let before = buf.filled().len();
            let poll = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
            if matches!(poll, std::task::Poll::Ready(Ok(()))) {
                let filled = buf.filled();
                if filled.len() > before {
                    self.read_log
                        .lock()
                        .unwrap()
                        .extend_from_slice(&filled[before..]);
                }
            }
            poll
        }
    }

    impl tokio::io::AsyncWrite for Tap {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let poll = std::pin::Pin::new(&mut self.inner).poll_write(cx, buf);
            if let std::task::Poll::Ready(Ok(written)) = poll {
                self.write_log
                    .lock()
                    .unwrap()
                    .extend_from_slice(&buf[..written]);
            }
            poll
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    /// 从原始字节里挑出某个流的全部帧（yamux 帧头 12 字节：ver/tag/flags/id/len）
    fn frames_of(bytes: &[u8], stream_id: u32) -> String {
        let mut out = String::new();
        let mut offset = 0usize;
        while offset + 12 <= bytes.len() {
            let tag = bytes[offset + 1];
            let flags = u16::from_be_bytes([bytes[offset + 2], bytes[offset + 3]]);
            let id = u32::from_be_bytes([
                bytes[offset + 4],
                bytes[offset + 5],
                bytes[offset + 6],
                bytes[offset + 7],
            ]);
            let len = u32::from_be_bytes([
                bytes[offset + 8],
                bytes[offset + 9],
                bytes[offset + 10],
                bytes[offset + 11],
            ]) as usize;
            if offset + 12 + len > bytes.len() {
                out.push_str(&format!(
                    "    （尾部不完整：offset={offset} len={len} 剩余={}）\n",
                    bytes.len() - offset
                ));
                break;
            }
            if id == stream_id {
                let mut names = String::new();
                for (bit, name) in [(1u16, "SYN"), (2, "ACK"), (4, "FIN"), (8, "RST")] {
                    if flags & bit != 0 {
                        names.push_str(name);
                        names.push(' ');
                    }
                }
                out.push_str(&format!(
                    "    tag={tag} flags={flags:#06x} [{names}] len={len}\n"
                ));
            }
            offset += 12 + len;
        }
        if out.is_empty() {
            out.push_str("    （该流的帧一条都没有）\n");
        }
        out
    }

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

    /// 长稳复现：真实 socket（不是内存管道）+ 短连接 + 多轮，逼近生产路径
    ///
    /// 与 `stress_iso_copy_bidirectional_6000` 的差别正是 F6 的定性所在：
    /// 那条用例的目标端是 `tokio::io::duplex`，没有内核缓冲区、没有 TCP 半关闭的真实时序，
    /// 所以永远复现不了「停在双向转发里」。这里目标端是真实 TCP echo、公网侧也是真实 TCP，
    /// 转发用生产同款的 `copy_bidirectional`（不拆分流）。
    ///
    /// 回归意义：把 driver 的入站流交接改回「有界通道 + 阻塞 send」，本用例 2 次尝试即命中
    /// 一条永久停滞；当前形态 8 次尝试（≈11.5 万条连接）未命中，但**仍会低频命中**
    /// （剩余缺陷在 yamux 上游，见 `docs/full-review.md` §9.1）。因此本用例目前的定位是
    /// **复现与定位工具**，不当作全绿门禁；跑绿一次不代表 F6 已关闭。
    ///
    /// 参数可覆盖：`FRL_STRESS_CONNS`（默认 1200）、`FRL_STRESS_ROUNDS`（默认 8）、
    /// `FRL_STRESS_PAYLOAD`（默认 1024）。打开 `FRL_STRESS_TRACE=1` 可同时输出 yamux 轨迹。
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    #[ignore = "长稳压测用例，按需手动运行"]
    async fn stress_soak_short_lived_real_sockets() {
        init_trace();
        let conns = env_usize("FRL_STRESS_CONNS", 1200);
        let rounds = env_usize("FRL_STRESS_ROUNDS", 8);
        let payload = env_usize("FRL_STRESS_PAYLOAD", 1024);

        let echo_addr = spawn_echo_server().await;

        // 字节级嗅探：服务端侧 socket 的读就是客户端上行、写就是下行，两个方向全覆盖
        let up_log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let down_log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (client_io, server_io) = tcp_pair().await;
        let client =
            std::sync::Arc::new(YamuxSession::new(client_io, Mode::Client, default_config()));
        let server = std::sync::Arc::new(YamuxSession::new(
            Tap {
                inner: server_io,
                read_log: std::sync::Arc::clone(&up_log),
                write_log: std::sync::Arc::clone(&down_log),
            },
            Mode::Server,
            default_config(),
        ));

        for round in 0..rounds {
            up_log.lock().unwrap().clear();
            down_log.lock().unwrap().clear();
            let started = std::time::Instant::now();
            // accept 顺序与 open 顺序并不一致，两侧各一套探针，按流 id 关联
            let acceptor_probes: std::sync::Arc<Vec<std::sync::Arc<Probe>>> = std::sync::Arc::new(
                (0..conns)
                    .map(|_| std::sync::Arc::new(Probe::default()))
                    .collect(),
            );
            let public_probes: std::sync::Arc<Vec<std::sync::Arc<Probe>>> = std::sync::Arc::new(
                (0..conns)
                    .map(|_| std::sync::Arc::new(Probe::default()))
                    .collect(),
            );

            // 「客户端」（生产形态里的 frl-client）：接流 → 读流头 → 连真实目标 → 双向转发
            let acceptor = {
                let session = std::sync::Arc::clone(&server);
                let probes = std::sync::Arc::clone(&acceptor_probes);
                tokio::spawn(async move {
                    let mut tasks = Vec::with_capacity(conns);
                    for probe in probes.iter() {
                        let mut stream = session.accept_stream().await.expect("accept 失败");
                        let probe = std::sync::Arc::clone(probe);
                        tasks.push(tokio::spawn(async move {
                            probe.stage.store(STAGE_READING, Ordering::Relaxed);
                            probe
                                .id
                                .store(stream.get_ref().id().val(), Ordering::Relaxed);
                            let mut head = [0u8; 5];
                            stream.read_exact(&mut head).await.expect("读流头失败");
                            probe.stage.store(STAGE_FORWARDING, Ordering::Relaxed);
                            let mut upstream = tokio::net::TcpStream::connect(echo_addr)
                                .await
                                .expect("连接目标失败");
                            upstream.set_nodelay(true).ok();
                            tokio::io::copy_bidirectional(&mut stream, &mut upstream)
                                .await
                                .expect("转发失败");
                            let _ = stream.shutdown().await;
                            let _ = upstream.shutdown().await;
                            probe.stage.store(STAGE_DONE, Ordering::Relaxed);
                        }));
                    }
                    for task in tasks {
                        task.await.expect("转发任务异常");
                    }
                })
            };

            // 「公网侧」：短连接写 payload → 半关闭 → 读回同样多字节 → EOF
            let mut public = Vec::with_capacity(conns);
            for probe in public_probes.iter() {
                let session = std::sync::Arc::clone(&client);
                let probe = std::sync::Arc::clone(probe);
                public.push(tokio::spawn(async move {
                    let mut stream = session.open_stream().await.expect("建流失败");
                    probe
                        .id
                        .store(stream.get_ref().id().val(), Ordering::Relaxed);
                    let mut body = vec![7u8; payload];
                    body[..5].copy_from_slice(&[1, 2, 3, 4, 5]);
                    probe.stage.store(STAGE_WRITING, Ordering::Relaxed);
                    stream.write_all(&body).await.expect("写请求失败");
                    stream.flush().await.expect("flush 失败");
                    stream.shutdown().await.expect("半关闭失败");
                    probe.stage.store(STAGE_READING, Ordering::Relaxed);
                    let mut got = Vec::with_capacity(payload);
                    stream.read_to_end(&mut got).await.expect("读回失败");
                    // 前 5 字节是流头，由接受侧消费，不会回到公网侧
                    assert_eq!(got.len(), payload - 5, "回显长度不符");
                    probe.stage.store(STAGE_DONE, Ordering::Relaxed);
                }));
            }

            let joined = tokio::time::timeout(Duration::from_secs(120), async {
                for task in public {
                    task.await.expect("公网侧任务异常");
                }
                acceptor.await.expect("接受侧异常");
            })
            .await;

            if joined.is_err() {
                let driver_polls = sample_driver_polls(&client, &server).await;
                panic!(
                    "第 {round} 轮（{conns} 连接 × {payload} B）停滞：\n{}\n入站队列深度 {}；\
                     400ms 内驱动轮询增量：客户端 +{}、服务端 +{}",
                    dump_stuck(&acceptor_probes, &public_probes, &up_log, &down_log),
                    server.inbound_depth(),
                    driver_polls.0,
                    driver_polls.1,
                );
            }
            assert_eq!(
                server.inbound_depth(),
                0,
                "第 {round} 轮结束后入站队列仍有积压"
            );
            println!(
                "第 {round} 轮：{conns} 连接 × {payload} B，耗时 {:.2}s",
                started.elapsed().as_secs_f64()
            );
        }
    }

    fn env_usize(key: &str, fallback: usize) -> usize {
        std::env::var(key)
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(fallback)
    }

    /// 停滞后 400ms 内两侧驱动的轮询增量：均为 0 说明连接已彻底静止
    async fn sample_driver_polls(client: &YamuxSession, server: &YamuxSession) -> (u64, u64) {
        let (c0, s0) = (client.poll_count(), server.poll_count());
        tokio::time::sleep(Duration::from_millis(400)).await;
        (client.poll_count() - c0, server.poll_count() - s0)
    }

    /// 单连接进度探针（零成本：一个 Relaxed 原子写）
    #[derive(Default)]
    struct Probe {
        /// 两端共用的 yamux 流 id，用来把停滞连接和线上帧对上
        id: std::sync::atomic::AtomicU32,
        stage: std::sync::atomic::AtomicU8,
    }

    const STAGE_IDLE: u8 = 0;
    const STAGE_READING: u8 = 1;
    const STAGE_WRITING: u8 = 2;
    const STAGE_FORWARDING: u8 = 3;
    const STAGE_DONE: u8 = 4;

    fn stage_name(stage: u8) -> &'static str {
        match stage {
            STAGE_IDLE => "未开始",
            STAGE_READING => "读",
            STAGE_WRITING => "写",
            STAGE_FORWARDING => "转发中",
            STAGE_DONE => "完成",
            _ => "未知",
        }
    }

    fn stuck_count(probes: &[std::sync::Arc<Probe>]) -> usize {
        probes
            .iter()
            .filter(|probe| probe.stage.load(Ordering::Relaxed) != STAGE_DONE)
            .count()
    }

    /// 挑出两侧未完成的连接，连同该流的线上帧一起打印（停滞定位的全部依据）
    fn dump_stuck(
        acceptor_probes: &[std::sync::Arc<Probe>],
        public_probes: &[std::sync::Arc<Probe>],
        up_log: &std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        down_log: &std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    ) -> String {
        let up = up_log.lock().unwrap();
        let down = down_log.lock().unwrap();
        let mut out = format!(
            "未完成：接受侧 {} 条、公网侧 {} 条\n",
            stuck_count(acceptor_probes),
            stuck_count(public_probes)
        );
        for (side, probes) in [("接受侧", acceptor_probes), ("公网侧", public_probes)] {
            for probe in probes.iter() {
                if probe.stage.load(Ordering::Relaxed) == STAGE_DONE {
                    continue;
                }
                let id = probe.id.load(Ordering::Relaxed);
                out.push_str(&format!(
                    "  {side} 未完成：流 {id} 阶段={}\n",
                    stage_name(probe.stage.load(Ordering::Relaxed)),
                ));
                out.push_str("    上行帧（客户端 → 服务端）:\n");
                out.push_str(&frames_of(&up, id));
                out.push_str("    下行帧（服务端 → 客户端）:\n");
                out.push_str(&frames_of(&down, id));
            }
        }
        out
    }

    /// 看门狗：对端一个字节都不回时，会话必须在 `dead` 之后被收掉
    ///
    /// 这就是「静默死连接」的兜底：与其让它一直挂在内存里（管理面显示在线、
    /// 实际什么都转发不了），不如秒级断开，让客户端重连。
    #[tokio::test]
    async fn watchdog_closes_a_peer_that_never_answers() {
        let (mine, mut theirs) = tokio::io::duplex(4096);
        // 对端只读不回：模拟「连接已死但 TCP 还没报错」
        tokio::spawn(async move {
            let mut buf = [0u8; 256];
            while let Ok(n) = theirs.read(&mut buf).await {
                if n == 0 {
                    break;
                }
            }
        });

        let session = YamuxSession::new_with_watchdog(
            mine,
            Mode::Client,
            default_config(),
            Watchdog {
                ping: Duration::from_millis(20),
                dead: Duration::from_millis(150),
            },
        );
        // 先建一条流，确保连接确实有内容需要转发
        let _ = session.open_stream().await.expect("建流应当成功");

        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(
            session.open_stream().await.is_err(),
            "对端不回任何字节时，会话应被看门狗关闭"
        );
    }

    /// 真·空闲连接不应被误杀：yamux 自己每 10s 发一次 ping，对端会回 pong
    ///
    /// 耗时约 13s，默认不跑。它钉住的是一条不变量：`Watchdog::dead` 必须大于
    /// yamux 的 10s ping 间隔。把 dead 设为 12s 仍然存活，说明「踢 driver」确实
    /// 换来了对端应答；哪天 yamux 不再发 ping，这条用例会失败。
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "耗时约 13s，手动运行"]
    async fn watchdog_spares_a_truly_idle_connection() {
        let (client_io, server_io) = tcp_pair().await;
        let client = YamuxSession::new_with_watchdog(
            client_io,
            Mode::Client,
            default_config(),
            Watchdog {
                ping: Duration::from_secs(1),
                dead: Duration::from_secs(12),
            },
        );
        let server = YamuxSession::new_with_watchdog(
            server_io,
            Mode::Server,
            default_config(),
            Watchdog::disabled(),
        );
        let acceptor = tokio::spawn(async move {
            let mut stream = server.accept_stream().await.expect("accept 失败");
            let mut head = [0u8; 5];
            stream.read_exact(&mut head).await.unwrap();
            stream.write_all(b"pong!").await.unwrap();
            stream.shutdown().await.unwrap();
            // 保持会话存活到用例结束
            server
        });

        // 空转 13s：期间唯一的流量就是 yamux 的 ping/pong
        tokio::time::sleep(Duration::from_secs(13)).await;

        let mut stream = client
            .open_stream()
            .await
            .expect("空闲连接不应被看门狗关闭");
        stream.write_all(&[7u8; 5]).await.unwrap();
        let mut back = [0u8; 5];
        stream.read_exact(&mut back).await.unwrap();
        assert_eq!(&back, b"pong!");
        let _ = acceptor.await;
    }

    /// 极简 TCP echo：读到的原样写回，读到 EOF 后半关闭
    async fn spawn_echo_server() -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                socket.set_nodelay(true).ok();
                tokio::spawn(async move {
                    let (mut reader, mut writer) = socket.split();
                    let _ = tokio::io::copy(&mut reader, &mut writer).await;
                    let _ = writer.shutdown().await;
                });
            }
        });
        addr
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

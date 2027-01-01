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
struct Watchdog {
    /// 踢 driver 的间隔（也决定 ping 的最长间隔）
    ping: Duration,
    /// 读侧静默超过这个时长即判定连接已死；`ZERO` 表示关闭看门狗
    dead: Duration,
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
    /// 关闭看门狗（仅单测用：生产固定走 [`Watchdog::default`]）
    #[cfg(test)]
    const fn disabled() -> Self {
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
    /// driver 被轮询的次数，用于区分「驱动被卡住」与「流状态机没处理」（仅测试观测）
    #[cfg(test)]
    polls: Arc<AtomicU64>,
}

impl<T: FuturesRead + FuturesWrite + Unpin> Driver<T> {
    /// 在同一次 poll 内反复推进，直到某一轮完全没有进展才返回 `Pending`。
    ///
    /// 不能「poll 一次就返回 Pending」：yamux 的 `Active::poll` 把帧写出去需要多轮推进
    /// （`poll_ready` → `flush` → 下一轮才 `start_send`），只轮询一次会让新流的 SYN
    /// 一直留在缓冲区里，直到别的事件把任务唤醒。
    fn poll_event(&mut self, cx: &mut Context<'_>) -> Poll<Option<Event>> {
        #[cfg(test)]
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
                // 计数必须先加再交接：消费端收到流就 `fetch_sub`，若先 send 后 add，
                // 高并发下 sub 会先于 add 落到 0 上，usize 回绕成 MAX 后 +1 直接 panic。
                let depth = driver.depth.fetch_add(1, Ordering::Relaxed) + 1;
                // 同步入队，绝不让 driver 停在交接上：driver 一停，整条连接的
                // 数据、窗口更新与 FIN 全部停摆（这正是 F6 的成因）
                if driver.inbound.send(stream).is_err() {
                    break;
                }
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
    #[cfg(test)]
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

    /// 同上，可指定看门狗参数（`Watchdog::disabled()` 关闭，仅单测）；模块私有，不对外暴露
    fn new_with_watchdog<T>(io: T, mode: Mode, config: Config, watchdog: Watchdog) -> Self
    where
        T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
    {
        let activity = Arc::new(AtomicU64::new(mono_ms()));
        let conn = Connection::new(
            Activity {
                // 写合并：yamux 每写一帧把 header(12B) 与 body 拆成两次 `poll_write`，
                // 且每帧末尾都会调 `poll_flush`。底层支持 vectored（tcp / tls / httpupgrade）
                // 时暂存 12B 头、与帧体合并成一次 `poll_write_vectored`（不拷贝帧体）；
                // 不支持时（ws/wss）透传，由 `WsStream` 自己合并。
                // 控制帧（ping/pong/窗口更新/FIN）与关闭路径在同一轮 flush / shutdown 排空。
                inner: crate::write_coalesce::WriteCoalesce::new(io),
                last_read: Arc::clone(&activity),
            }
            .compat(),
            config,
            mode,
        );
        let (command_tx, command_rx) = mpsc::channel(64);
        let (inbound_tx, inbound_rx) = mpsc::unbounded_channel();
        let depth = Arc::new(AtomicUsize::new(0));
        #[cfg(test)]
        let polls = Arc::new(AtomicU64::new(0));
        let driver_depth = Arc::clone(&depth);
        #[cfg(test)]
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
                    #[cfg(test)]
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
            #[cfg(test)]
            polls,
            driver,
        }
    }

    /// 开一条新流
    ///
    /// 注意 yamux 的**惰性建流**语义：`open_stream` 只在本地登记，SYN 帧随第一条数据一起发出。
    /// 因此调用方拿到流后必须立刻写入（本项目的协议是写 `StreamHead`），
    /// 否则对端永远不会 `accept_stream` 到它。
    ///
    /// 开流 / 收流 / 关闭三个固有方法只给 crate 内的 trait 实现与测试用：对外一律走
    /// [`crate::Session`]，免得同一条会话既有固有方法又有 trait 方法两套入口。下面的
    /// 观测计数只在单测里使用，随 `#[cfg(test)]` 关在测试构建内。
    pub(crate) async fn open_stream(&self) -> Result<Stream, Error> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.commands
            .send(Command::Open(reply_tx))
            .await
            .map_err(|_| Error::Closed)?;
        reply_rx.await.map_err(|_| Error::Closed)?
    }

    /// 接收对端新开的流
    pub(crate) async fn accept_stream(&self) -> Result<Stream, Error> {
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

    /// 入站队列当前深度（仅单测观测：持续偏高说明消费端跟不上）
    #[cfg(test)]
    fn inbound_depth(&self) -> usize {
        self.depth.load(Ordering::Relaxed)
    }

    /// driver 累计被轮询次数（仅单测观测：停滞时两次采样相同即「驱动睡死」）
    #[cfg(test)]
    fn poll_count(&self) -> u64 {
        self.polls.load(Ordering::Relaxed)
    }

    /// 主动关闭会话（发送 FIN，等待 driver 收尾）
    pub(crate) async fn close(&self) {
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

/// 单会话并发流上限：一条公网连接 = 一条 yamux 流，按设计目标（单机万级并发）取 16384
const MAX_NUM_STREAMS: usize = 16_384;

/// yamux 单流初始接收窗口（库内 `DEFAULT_CREDIT`）
const STREAM_CREDIT: usize = 256 * 1024;

/// 单帧发送切分大小：对齐 relay 的自适应缓冲上限（库默认 16 KiB）
///
/// yamux 每个数据帧按 header(12B) + body 两次 `poll_write` 写出，body 超过该值会再切；
/// 经写合并后，一帧在底层承载上只产生一次写出（WS 一条消息 / TCP 一次写出 / TLS 一批
/// 记录）。取 32 KiB 让大流每 32 KiB 只产生一组帧，同时 `32 KiB + 12B` 仍小于 WS 单消息
/// 64 KiB 上限（`ws::MAX_FRAME`），不会把承载打爆。
const SPLIT_SEND_SIZE: usize = 32 * 1024;

/// 默认 yamux 配置：连接级接收窗口上限留出 2× 余量
///
/// 一条公网连接 = 一条 yamux 流，所以流上限直接决定「单客户端能同时承载多少连接」。
/// 512（库默认）在万级并发下会被拒流，表现为公网连接被立即关闭；这里放宽到 16384。
///
/// yamux 的自动调优公式是
/// `connection_limit = 当前窗口 + 连接上限 − 最大流数 × 256 KiB − 已分配增量`。
/// 早先连接上限恰好等于 `最大流数 × 256 KiB`，余量为 0，单流窗口永远停在 256 KiB，
/// 吞吐被 `256 KiB / RTT` 钉死（50ms 约 40 Mbps）。这里预留与基础窗口等量的一份
/// 余量，让单流按 BDP 从 256 KiB 翻倍到 512 KiB，总窗口仍受这个上限约束。
///
/// 注意顺序：窗口必须先放宽，否则 `set_max_num_streams` 的断言会 panic。
pub fn default_config() -> Config {
    let mut config = Config::default();
    config.set_max_connection_receive_window(Some(MAX_NUM_STREAMS * STREAM_CREDIT * 2));
    config.set_max_num_streams(MAX_NUM_STREAMS);
    config.set_split_send_size(SPLIT_SEND_SIZE);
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
    /// （剩余缺陷在 yamux 上游，见 `docs/full-review.md` §4）。因此本用例目前的定位是
    /// **复现与定位工具**，不当作全绿门禁；跑绿一次不代表 F6 已关闭。
    ///
    /// 参数可覆盖：`FRL_STRESS_CONNS`（默认 1200）、`FRL_STRESS_ROUNDS`（默认 8）、
    /// `FRL_STRESS_PAYLOAD`（默认 1024）。打开 `FRL_STRESS_TRACE=1` 可同时输出 yamux 轨迹。
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    #[ignore = "长稳压测用例，按需手动运行"]
    #[allow(deprecated)] // SO_LINGER=0：压测要避免 TIME_WAIT 把动态端口吃光
    async fn stress_soak_short_lived_real_sockets() {
        init_trace();
        let conns = env_usize("FRL_STRESS_CONNS", 1200);
        let rounds = env_usize("FRL_STRESS_ROUNDS", 8);
        let payload = env_usize("FRL_STRESS_PAYLOAD", 1024);

        let (echo_addr, echo_probe) = spawn_echo_server_probed().await;
        // FRL_STRESS_RELAY=1：转发放到生产同款的 `relay` 上（带半关闭静默兜底）
        let relay_mode = std::env::var("FRL_STRESS_RELAY").is_ok();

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
            // accept 顺序与 open 顺序并不一致，两侧各一套探针，按流 id 关联。
            // 接受侧每连接有两个探针（上/下行各一），这样停滞时能区分方向。
            let acceptor_probes: std::sync::Arc<Vec<ConnProbes>> = std::sync::Arc::new(
                (0..conns)
                    .map(|_| ConnProbes {
                        up: std::sync::Arc::new(Probe::default()),
                        down: std::sync::Arc::new(Probe::default()),
                    })
                    .collect(),
            );
            let public_probes: std::sync::Arc<Vec<std::sync::Arc<Probe>>> = std::sync::Arc::new(
                (0..conns)
                    .map(|_| std::sync::Arc::new(Probe::default()))
                    .collect(),
            );

            // 「客户端」（生产形态里的 frlc）：接流 → 读流头 → 连真实目标 → 双向转发
            //
            // 这里**故意不用 `copy_bidirectional`**：它把两个方向揉进一个 future，停滞时
            // 只能知道「在转发」。拆成两条单向泵后，每个 await 都是一个可观测的状态点，
            // 能直接看出是「上行读到 FIN 后卡在半关闭目标」还是「下行写完卡在半关闭 yamux」。
            let acceptor = {
                let session = std::sync::Arc::clone(&server);
                let probes = std::sync::Arc::clone(&acceptor_probes);
                tokio::spawn(async move {
                    let mut tasks = Vec::with_capacity(conns);
                    for pair in probes.iter() {
                        let mut stream = session.accept_stream().await.expect("accept 失败");
                        let up = std::sync::Arc::clone(&pair.up);
                        let down = std::sync::Arc::clone(&pair.down);
                        tasks.push(tokio::spawn(async move {
                            up.enter(STAGE_UP_READ);
                            let id = stream.get_ref().id().val();
                            up.id.store(id, Ordering::Relaxed);
                            down.id.store(id, Ordering::Relaxed);
                            let mut head = [0u8; 5];
                            stream.read_exact(&mut head).await.expect("读流头失败");
                            let upstream = connect_target(echo_addr).await;
                            upstream.set_nodelay(true).ok();
                            upstream.set_linger(Some(Duration::ZERO)).ok();
                            up.local_port.store(
                                upstream.local_addr().map(|a| a.port() as u32).unwrap_or(0),
                                Ordering::Relaxed,
                            );
                            if relay_mode {
                                // 生产同款：`relay_halves` 自带「半关闭后静默超时」兜底。
                                // 打开 FRL_STRESS_RELAY=1 就用这条路径压，用来验证
                                // 兜底确实把「永久挂住」变成了「超时收尾」。
                                let (stream_r, stream_w) = tokio::io::split(stream);
                                let (target_r, target_w) = upstream.into_split();
                                let report = crate::relay::relay_halves(
                                    stream_r,
                                    stream_w,
                                    target_r,
                                    target_w,
                                    crate::relay::HALF_CLOSE_IDLE,
                                )
                                .await;
                                if let Ok(report) = report {
                                    up.progress(report.a_to_b);
                                    down.progress(report.b_to_a);
                                }
                                up.enter(STAGE_DONE);
                                down.enter(STAGE_DONE);
                                return;
                            }
                            let (mut from_client, mut to_client) = tokio::io::split(stream);
                            let (mut from_target, mut to_target) = upstream.into_split();

                            // 上行：客户端 → 目标。读到 FIN 后必须把 FIN 转成对目标的半关闭，
                            // 否则 echo 那边的 copy 永远不返回，下行也永远等不到 EOF。
                            let up_task = tokio::spawn(async move {
                                let mut buf = vec![0u8; 16 * 1024];
                                loop {
                                    up.enter(STAGE_UP_READ);
                                    let n = from_client.read(&mut buf).await.expect("上行读失败");
                                    if n == 0 {
                                        break;
                                    }
                                    up.progress(n as u64);
                                    up.enter(STAGE_UP_WRITE);
                                    to_target.write_all(&buf[..n]).await.expect("上行写失败");
                                }
                                up.enter(STAGE_UP_SHUT);
                                up.shut_port.store(
                                    to_target
                                        .as_ref()
                                        .local_addr()
                                        .map(|a| a.port() as u32)
                                        .unwrap_or(0),
                                    Ordering::Relaxed,
                                );
                                if let Err(err) = to_target.shutdown().await {
                                    up.shut_err
                                        .store(err.raw_os_error().unwrap_or(-1), Ordering::Relaxed);
                                }
                                up.enter(STAGE_DONE);
                            });

                            // 下行：目标 → 客户端。读到 EOF 后的 `shutdown()` 就是客户端
                            // `read_to_end` 能结束的唯一来源，也是本轮要钉住的一步。
                            let down_task = tokio::spawn(async move {
                                let mut buf = vec![0u8; 16 * 1024];
                                loop {
                                    down.enter(STAGE_DOWN_READ);
                                    let n = from_target.read(&mut buf).await.expect("下行读失败");
                                    if n == 0 {
                                        break;
                                    }
                                    down.progress(n as u64);
                                    down.enter(STAGE_DOWN_WRITE);
                                    to_client.write_all(&buf[..n]).await.expect("下行写失败");
                                }
                                down.enter(STAGE_DOWN_SHUT);
                                if let Err(err) = to_client.shutdown().await {
                                    down.shut_err
                                        .store(err.raw_os_error().unwrap_or(-1), Ordering::Relaxed);
                                }
                                down.enter(STAGE_DONE);
                            });

                            up_task.await.expect("上行泵异常");
                            down_task.await.expect("下行泵异常");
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
                    probe.enter(STAGE_PUB_WRITE);
                    stream.write_all(&body).await.expect("写请求失败");
                    stream.flush().await.expect("flush 失败");
                    stream.shutdown().await.expect("半关闭失败");
                    probe.enter(STAGE_PUB_READ);
                    let mut got = Vec::with_capacity(payload);
                    stream.read_to_end(&mut got).await.expect("读回失败");
                    probe.progress(got.len() as u64);
                    // 前 5 字节是流头，由接受侧消费，不会回到公网侧
                    assert_eq!(got.len(), payload - 5, "回显长度不符");
                    probe.enter(STAGE_DONE);
                }));
            }

            let stall_timeout =
                Duration::from_secs(env_usize("FRL_STRESS_TIMEOUT_SECS", 120) as u64);
            let joined = tokio::time::timeout(stall_timeout, async {
                for task in public {
                    task.await.expect("公网侧任务异常");
                }
                acceptor.await.expect("接受侧异常");
            })
            .await;

            if joined.is_err() {
                let driver_polls = sample_driver_polls(&client, &server).await;
                panic!(
                    "第 {round} 轮（{conns} 连接 × {payload} B）停滞：\n{}\n\
                     echo 端：accept={} 收到FIN={} 读错误={} 已回FIN={}；入站队列深度 {}；\
                     400ms 内驱动轮询增量：客户端 +{}、服务端 +{}",
                    dump_stuck(
                        &acceptor_probes,
                        &public_probes,
                        &up_log,
                        &down_log,
                        &echo_probe,
                    ),
                    echo_probe.accepted.load(Ordering::Relaxed),
                    echo_probe.saw_eof.load(Ordering::Relaxed),
                    echo_probe.saw_err.load(Ordering::Relaxed),
                    echo_probe.shut_done.load(Ordering::Relaxed),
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

    /// 契约：公网侧写完即半关闭，对端必须把回显送完并在有界时间内给出 EOF
    ///
    /// F6 的现场正是「回显字节已全部到达、只差一个 EOF」，客户端 `read_to_end` 永不返回。
    /// 这条用例并发小、轮次多，专门钉住「半关闭 → FIN → 对端 EOF → 我的 EOF」这条链路：
    /// 它一旦开始超时，就说明问题在我们自己的收发/关闭路径，而不是压测脚本的写法。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn half_close_after_write_always_yields_eof() {
        init_trace();
        let echo_addr = spawn_echo_server().await;
        let (client_io, server_io) = tcp_pair().await;
        let client = Arc::new(YamuxSession::new(client_io, Mode::Client, default_config()));
        let server = Arc::new(YamuxSession::new(server_io, Mode::Server, default_config()));

        const ROUNDS: usize = 40;
        const CONNS: usize = 32;
        const PAYLOAD: usize = 512;
        // 全量测试会同时跑各 crate 的用例（含 QUIC 与 netstat 子进程），机器饱和时
        // 5s 曾在 `cargo test --all` 里被打穿、单独跑 8/8 却全过。判据是「会不会永久挂住」
        // ——真挂住多久都不会完成，放宽到 15s 不损失检出力，只去掉负载噪声。
        const EOF_TIMEOUT_SECS: u64 = 15;

        for round in 0..ROUNDS {
            let acceptor = {
                let session = Arc::clone(&server);
                tokio::spawn(async move {
                    let mut tasks = Vec::with_capacity(CONNS);
                    for _ in 0..CONNS {
                        let mut stream = session.accept_stream().await.expect("accept 失败");
                        tasks.push(tokio::spawn(async move {
                            let mut head = [0u8; 5];
                            stream.read_exact(&mut head).await.expect("读流头失败");
                            let upstream = connect_target(echo_addr).await;
                            upstream.set_nodelay(true).ok();
                            // 生产同款 relay：比 copy_bidirectional 多「半关闭静默兜底」
                            // 与「shutdown 后确认 + 重试」。Windows 下 poll_shutdown 偶发
                            // 返回 Ok 却没发出 FIN，对端永远收不到 EOF——relay 重试把 FIN
                            // 补回来，配合读侧自唤醒，半关闭链路不再永久挂住
                            // （见 `docs/changes/2026-12-10.md` §13）。
                            let (stream_r, stream_w) = tokio::io::split(stream);
                            let (target_r, target_w) = upstream.into_split();
                            crate::relay::relay_halves(
                                stream_r,
                                stream_w,
                                target_r,
                                target_w,
                                crate::relay::HALF_CLOSE_IDLE,
                            )
                            .await
                            .expect("转发失败");
                        }));
                    }
                    for task in tasks {
                        task.await.expect("转发任务异常");
                    }
                })
            };

            let mut public = Vec::with_capacity(CONNS);
            for _ in 0..CONNS {
                let session = Arc::clone(&client);
                public.push(tokio::spawn(async move {
                    let mut stream = session.open_stream().await.expect("建流失败");
                    let mut body = vec![7u8; PAYLOAD];
                    body[..5].copy_from_slice(&[1, 2, 3, 4, 5]);
                    stream.write_all(&body).await.expect("写请求失败");
                    stream.flush().await.expect("flush 失败");
                    stream.shutdown().await.expect("半关闭失败");
                    let mut got = Vec::with_capacity(PAYLOAD);
                    let started = std::time::Instant::now();
                    let read = tokio::time::timeout(
                        Duration::from_secs(EOF_TIMEOUT_SECS),
                        stream.read_to_end(&mut got),
                    )
                    .await;
                    assert!(
                        read.is_ok(),
                        "第 {round} 轮：半关闭后 {EOF_TIMEOUT_SECS}s 仍未收到 EOF\
                         （回显 {} B，应为 {} B，已等待 {} ms）",
                        got.len(),
                        PAYLOAD - 5,
                        started.elapsed().as_millis()
                    );
                    assert_eq!(got.len(), PAYLOAD - 5, "回显长度不符");
                }));
            }

            for task in public {
                task.await.expect("公网侧任务异常");
            }
            acceptor.await.expect("接受侧异常");
        }
    }

    /// 纯 TCP 对照：不经过 yamux，`shutdown(Write)` 是否总能被对端读到 EOF
    ///
    /// 这条用例的唯一作用是划界：如果它也偶发卡住，说明「半关闭不到对端」发生在
    /// tokio/内核这一层，与 yamux 无关；如果它一次都不卡，问题就回到我们自己的路径。
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    #[ignore = "排查用，手动运行"]
    #[allow(deprecated)]
    async fn plain_tcp_half_close_reaches_peer() {
        let (addr, probe) = spawn_echo_server_probed().await;
        let rounds = env_usize("FRL_TCP_ROUNDS", 30);
        let conns = env_usize("FRL_TCP_CONNS", 100);
        const SIZE: usize = 1024;

        for round in 0..rounds {
            let mut tasks = Vec::with_capacity(conns);
            for _ in 0..conns {
                tasks.push(tokio::spawn(async move {
                    let socket = connect_target(addr).await;
                    socket.set_linger(Some(Duration::ZERO)).ok();
                    let (mut reader, mut writer) = socket.into_split();
                    writer.write_all(&[7u8; SIZE]).await.expect("写失败");
                    writer.shutdown().await.expect("半关闭失败");
                    let mut got = Vec::with_capacity(SIZE);
                    let read =
                        tokio::time::timeout(Duration::from_secs(5), reader.read_to_end(&mut got))
                            .await;
                    assert!(
                        read.is_ok(),
                        "第 {round} 轮纯 TCP：半关闭后 5s 没等到 EOF（回显 {} B）",
                        got.len()
                    );
                    assert_eq!(got.len(), SIZE, "回显长度不符");
                }));
            }
            for task in tasks {
                task.await.expect("纯 TCP 任务异常");
            }
        }

        // 每轮 conns 条，全部应被 echo 收到 FIN 并回 FIN
        let expected = (rounds * conns) as u64;
        assert_eq!(
            probe.accepted.load(Ordering::Relaxed),
            expected,
            "accept 数不符"
        );
        assert_eq!(
            probe.saw_eof.load(Ordering::Relaxed),
            expected,
            "echo 收到 FIN 数不符"
        );
        assert_eq!(
            probe.shut_done.load(Ordering::Relaxed),
            expected,
            "echo 回 FIN 数不符"
        );
    }

    /// 观测手段自检：同步 shutdown 之后 netstat 是否如实显示 FIN_WAIT
    ///
    /// 如果这条都显示 ESTABLISHED，说明 netstat 在这个环境下不可信，前面关于
    /// 「FIN 没发」的推断就得推翻。观测工具本身必须先被验证。
    #[test]
    #[ignore = "排查用：shell 调 netstat 并依赖输出时序，并行跑会假失败"]
    fn diagnostic_netstat_reflects_shutdown() {
        use std::net::{TcpListener, TcpStream};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        let port = client.local_addr().unwrap().port();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let table = std::process::Command::new("netstat")
            .args(["-ano"])
            .output()
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
            .unwrap_or_default();
        let needle = format!(":{port} ");
        let mut seen = Vec::new();
        for line in table.lines() {
            if line.contains(&needle) {
                seen.push(line.trim().to_string());
            }
        }
        println!("shutdown 后本地端口 {port} 的状态行：{seen:?}");
        assert!(
            seen.iter().any(|line| line.contains("FIN_WAIT")),
            "netstat 没有反映 shutdown：{seen:?}"
        );
        drop(client);
        drop(server);
        drop(listener);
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

    /// 单连接进度探针（零成本：一次 Relaxed 原子写）
    ///
    /// 比起「转发中」这种粗粒度阶段，这里要求**每个 await 边界都留痕**：停滞时必须能
    /// 直接答出「卡在哪个 await、上一个动作距今多久、这个方向已经搬了多少字节」，
    /// 否则只能在事后拿线上帧反推。
    #[derive(Default)]
    struct Probe {
        /// 两端共用的 yamux 流 id，用来把停滞连接和线上帧对上
        id: std::sync::atomic::AtomicU32,
        stage: std::sync::atomic::AtomicU8,
        /// 该方向已搬动的字节数
        bytes: AtomicU64,
        /// 最后一次有进展的单调毫秒
        last_ms: AtomicU64,
        /// 半关闭失败时的 OS 错误码（0 = 没有失败）。`shutdown()` 的返回值不能吞掉：
        /// 它一旦失败，FIN 根本没发出去，对端会一直等，症状和「FIN 丢失」一模一样。
        shut_err: std::sync::atomic::AtomicI32,
        /// 本方连到目标的本地端口：停滞时用它去 netstat 查真实 TCP 状态
        local_port: std::sync::atomic::AtomicU32,
        /// 真正执行 `shutdown()` 的那个 socket 自报的端口：用来证明「关的就是这条连接」
        shut_port: std::sync::atomic::AtomicU32,
    }

    impl Probe {
        /// 进入某个阶段，同时刷新「最后有动静」的时间
        fn enter(&self, stage: u8) {
            self.stage.store(stage, Ordering::Relaxed);
            self.last_ms.store(mono_ms(), Ordering::Relaxed);
        }

        fn progress(&self, n: u64) {
            self.bytes.fetch_add(n, Ordering::Relaxed);
            self.last_ms.store(mono_ms(), Ordering::Relaxed);
        }

        fn stage(&self) -> u8 {
            self.stage.load(Ordering::Relaxed)
        }

        fn stalled_ms(&self) -> u64 {
            mono_ms().saturating_sub(self.last_ms.load(Ordering::Relaxed))
        }

        fn done(&self) -> bool {
            self.stage() == STAGE_DONE
        }
    }

    /// 一条隧道流的两条单向泵（上行：客户端 → 目标；下行：目标 → 客户端）
    struct ConnProbes {
        up: std::sync::Arc<Probe>,
        down: std::sync::Arc<Probe>,
    }

    const STAGE_IDLE: u8 = 0;
    const STAGE_UP_READ: u8 = 1;
    const STAGE_UP_WRITE: u8 = 2;
    const STAGE_UP_SHUT: u8 = 3;
    const STAGE_DOWN_READ: u8 = 4;
    const STAGE_DOWN_WRITE: u8 = 5;
    const STAGE_DOWN_SHUT: u8 = 6;
    const STAGE_PUB_WRITE: u8 = 7;
    const STAGE_PUB_READ: u8 = 8;
    const STAGE_DONE: u8 = 9;

    fn stage_name(stage: u8) -> &'static str {
        match stage {
            STAGE_IDLE => "未开始",
            STAGE_UP_READ => "上行-等客户端数据/FIN",
            STAGE_UP_WRITE => "上行-写目标 socket",
            STAGE_UP_SHUT => "上行-已读到 FIN，正在半关闭目标",
            STAGE_DOWN_READ => "下行-等目标回显/FIN",
            STAGE_DOWN_WRITE => "下行-写 yamux 流",
            STAGE_DOWN_SHUT => "下行-已读到 FIN，正在半关闭 yamux 流",
            STAGE_PUB_WRITE => "公网-写请求",
            STAGE_PUB_READ => "公网-等回显/EOF",
            STAGE_DONE => "完成",
            _ => "未知",
        }
    }

    /// 挑出两侧未完成的连接，连同该流的线上帧一起打印（停滞定位的全部依据）
    fn dump_stuck(
        acceptor_probes: &[ConnProbes],
        public_probes: &[std::sync::Arc<Probe>],
        up_log: &std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        down_log: &std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        echo_probe: &EchoProbe,
    ) -> String {
        let up = up_log.lock().unwrap();
        let down = down_log.lock().unwrap();
        let stuck_acceptor = acceptor_probes
            .iter()
            .filter(|pair| !pair.up.done() || !pair.down.done())
            .count();
        let stuck_public = public_probes.iter().filter(|probe| !probe.done()).count();
        let mut out = format!("未完成：接受侧 {stuck_acceptor} 条、公网侧 {stuck_public} 条\n");
        for pair in acceptor_probes.iter() {
            if pair.up.done() && pair.down.done() {
                continue;
            }
            let id = pair.up.id.load(Ordering::Relaxed);
            out.push_str(&format!("  接受侧 未完成：流 {id}\n"));
            for (name, probe) in [("上行", pair.up.as_ref()), ("下行", pair.down.as_ref())] {
                out.push_str(&format!(
                    "    {name} 阶段={} 已传={} B 静默={} ms 半关闭错误={}\n",
                    stage_name(probe.stage()),
                    probe.bytes.load(Ordering::Relaxed),
                    probe.stalled_ms(),
                    match probe.shut_err.load(Ordering::Relaxed) {
                        0 => "无".to_string(),
                        code => format!("os error {code}"),
                    },
                ));
            }
            out.push_str("    上行帧（客户端 → 服务端）:\n");
            out.push_str(&frames_of(&up, id));
            out.push_str("    下行帧（服务端 → 客户端）:\n");
            out.push_str(&frames_of(&down, id));
            let port = pair.up.local_port.load(Ordering::Relaxed);
            let shut_port = pair.up.shut_port.load(Ordering::Relaxed);
            if port != 0 {
                out.push_str(&format!(
                    "    目标侧本地端口 {port}（执行 shutdown 的 socket 自报端口 {shut_port}）：\
                     echo 侧 {}\n",
                    echo_probe.view_of(port as u16)
                ));
                out.push_str(&netstat_of(port));
            }
        }
        for probe in public_probes.iter() {
            if probe.done() {
                continue;
            }
            let id = probe.id.load(Ordering::Relaxed);
            out.push_str(&format!(
                "  公网侧 未完成：流 {id} 阶段={} 已读={} B 静默={} ms\n",
                stage_name(probe.stage()),
                probe.bytes.load(Ordering::Relaxed),
                probe.stalled_ms(),
            ));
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

    /// 查某个本地端口上的 TCP 连接状态（Windows: `netstat -ano`）
    ///
    /// 停滞时这是唯一能区分「FIN 没发出（ESTABLISHED）」「FIN 已发出在等 ACK
    /// （FIN_WAIT_1/2）」「对端已关（CLOSE_WAIT）」的现场证据。
    fn netstat_of(port: u32) -> String {
        let output = match std::process::Command::new("netstat")
            .args(["-ano"])
            .output()
        {
            Ok(output) => output,
            Err(err) => return format!("      （netstat 不可用：{err}）\n"),
        };
        let text = String::from_utf8_lossy(&output.stdout);
        let needle = format!(":{port} ");
        let mut out = String::new();
        for line in text.lines() {
            if line.contains(&needle) {
                out.push_str(&format!("      {line}\n"));
            }
        }
        if out.is_empty() {
            out.push_str("      （查不到该端口：socket 已关闭）\n");
        }
        out
    }

    /// echo 端的可观测性：命中停滞时用它判定「FIN 有没有到目标、目标有没有关」
    #[derive(Default)]
    struct EchoProbe {
        accepted: AtomicU64,
        /// 读到 EOF 的连接数（= 收到我们的 FIN）
        saw_eof: AtomicU64,
        /// 读出错（RST）的连接数——必须与 EOF 分开记，否则「FIN 丢了」和
        /// 「被 RST 掉了」在计数上长得一模一样
        saw_err: AtomicU64,
        /// 完成写侧关闭的连接数（= 目标已经把 FIN 发回去）
        shut_done: AtomicU64,
        /// echo 侧仍存活的连接：对端（= 服务端）本地端口 → 阶段 1=等数据/FIN
        live: std::sync::Mutex<std::collections::HashMap<u16, u8>>,
    }

    impl EchoProbe {
        /// 从 echo 的视角描述某条连接：它还在等、还是已经退出
        fn view_of(&self, peer_port: u16) -> String {
            match self.live.lock().unwrap().get(&peer_port) {
                Some(_) => "仍在等数据/FIN".to_string(),
                None => "已结束（收到 FIN 或错误）".to_string(),
            }
        }
    }

    /// 连目标：万级并发下 Windows 偶尔会瞬时报 10048（源端口冲突），重试几次即可。
    /// 测试基建的噪音不能混进「停滞」的判据里。
    async fn connect_target(addr: std::net::SocketAddr) -> tokio::net::TcpStream {
        let mut last = None;
        for _ in 0..4 {
            match tokio::net::TcpStream::connect(addr).await {
                Ok(socket) => return socket,
                Err(err) => {
                    last = Some(err);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }
        panic!("连接目标失败: {last:?}");
    }

    /// 极简 TCP echo：读到的原样写回，读到 EOF 后半关闭
    async fn spawn_echo_server() -> std::net::SocketAddr {
        spawn_echo_server_probed().await.0
    }

    /// 带探针的 echo：行为与 `spawn_echo_server` 完全一致，只是顺手记账
    #[allow(deprecated)]
    async fn spawn_echo_server_probed() -> (std::net::SocketAddr, std::sync::Arc<EchoProbe>) {
        // 默认 backlog（1024）在 1200 并发下会让部分 connect 直接吃 10061，
        // 制造「连接被拒」的假故障；这里与隧道监听同口径取 16384。
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket
            .bind("127.0.0.1:0".parse().unwrap())
            .expect("echo 绑定失败");
        let listener = socket.listen(16_384).expect("echo 监听失败");
        let addr = listener.local_addr().unwrap();
        let probe = std::sync::Arc::new(EchoProbe::default());
        let shared = std::sync::Arc::clone(&probe);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, peer)) = listener.accept().await else {
                    return;
                };
                socket.set_nodelay(true).ok();
                // 高频重复压测会在本机留下大量 TIME_WAIT，最终把动态端口耗尽，
                // 下一轮的 connect 就会以 10061 失败、被误判成隧道故障。RST 关闭可避免。
                socket.set_linger(Some(Duration::ZERO)).ok();
                shared.accepted.fetch_add(1, Ordering::Relaxed);
                let probe = std::sync::Arc::clone(&shared);
                let peer_port = peer.port();
                probe.live.lock().unwrap().insert(peer_port, 1);
                tokio::spawn(async move {
                    let (mut reader, mut writer) = socket.split();
                    let mut buf = vec![0u8; 16 * 1024];
                    loop {
                        // 读侧 500ms 兜底重轮询：只为区分「FIN 没来」和「FIN 来了但读端
                        // 没被唤醒」。若加了兜底就再也不卡，说明是唤醒丢失，不是 FIN 丢失。
                        let polled = if std::env::var("FRL_ECHO_POLL_FALLBACK").is_ok() {
                            match tokio::time::timeout(
                                Duration::from_millis(500),
                                reader.read(&mut buf),
                            )
                            .await
                            {
                                Ok(result) => result,
                                Err(_) => continue,
                            }
                        } else {
                            reader.read(&mut buf).await
                        };
                        match polled {
                            Ok(0) => {
                                probe.saw_eof.fetch_add(1, Ordering::Relaxed);
                                probe.live.lock().unwrap().remove(&peer_port);
                                break;
                            }
                            Ok(n) => {
                                if writer.write_all(&buf[..n]).await.is_err() {
                                    probe.live.lock().unwrap().remove(&peer_port);
                                    return;
                                }
                            }
                            Err(_) => {
                                probe.saw_err.fetch_add(1, Ordering::Relaxed);
                                probe.live.lock().unwrap().remove(&peer_port);
                                return;
                            }
                        }
                    }
                    let _ = writer.shutdown().await;
                    probe.shut_done.fetch_add(1, Ordering::Relaxed);
                });
            }
        });
        (addr, probe)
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

    /// 记录底层 `poll_write` 长度与 `poll_flush` 次数的包装，用于断言写合并生效
    struct CountingWrite<S> {
        inner: S,
        writes: std::sync::Arc<std::sync::Mutex<Vec<usize>>>,
        flushes: std::sync::Arc<AtomicUsize>,
    }

    impl<S: AsyncRead + Unpin> AsyncRead for CountingWrite<S> {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl<S: AsyncWrite + Unpin> AsyncWrite for CountingWrite<S> {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let poll = std::pin::Pin::new(&mut self.inner).poll_write(cx, buf);
            if let Poll::Ready(Ok(n)) = &poll {
                self.writes.lock().unwrap().push(*n);
            }
            poll
        }

        fn poll_write_vectored(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut Context<'_>,
            bufs: &[std::io::IoSlice<'_>],
        ) -> Poll<std::io::Result<usize>> {
            let poll = std::pin::Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
            if let Poll::Ready(Ok(n)) = &poll {
                self.writes.lock().unwrap().push(*n);
            }
            poll
        }

        fn is_write_vectored(&self) -> bool {
            self.inner.is_write_vectored()
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            self.flushes.fetch_add(1, Ordering::Relaxed);
            std::pin::Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    /// 写合并：一帧 yamux 数据的 12B 头与 32 KiB 体必须合并成一次底层写
    ///
    /// 改动前 yamux 把 header 与 body 分两次 `poll_write`（WS 上两条消息、TLS 多一条小记录）；
    /// 写合并应让一帧只产生一次底层写（vectored 承载走 `poll_write_vectored`，WS 走
    /// `WsStream` 内建缓冲），且单帧必须装得进 WS 单条消息的上限。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn yamux_frame_header_and_body_are_coalesced() {
        const {
            assert!(
                SPLIT_SEND_SIZE + 12 <= crate::ws::MAX_FRAME,
                "一帧 header+body 必须装得进 WS 单条消息上限"
            );
        }

        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let writes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let flushes = std::sync::Arc::new(AtomicUsize::new(0));
        let client_io = CountingWrite {
            inner: client_io,
            writes: std::sync::Arc::clone(&writes),
            flushes: std::sync::Arc::clone(&flushes),
        };
        let client = YamuxSession::new(client_io, Mode::Client, default_config());
        let server = YamuxSession::new(server_io, Mode::Server, default_config());

        let payload: Vec<u8> = (0..SPLIT_SEND_SIZE).map(|i| (i % 251) as u8).collect();
        let expected = payload.clone();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let writer = tokio::spawn(async move {
            let mut stream = client.open_stream().await.expect("建流失败");
            stream.write_all(&payload).await.expect("写失败");
            stream.flush().await.expect("flush 失败");
            // 保持流与会话存活，避免 FIN/RST 控制帧混进本次断言的写记录
            let _ = release_rx.await;
            drop(stream);
            drop(client);
        });

        let mut inbound = tokio::time::timeout(Duration::from_secs(3), server.accept_stream())
            .await
            .expect("accept 超时")
            .expect("accept 失败");
        let mut got = vec![0u8; SPLIT_SEND_SIZE];
        tokio::time::timeout(Duration::from_secs(3), inbound.read_exact(&mut got))
            .await
            .expect("读超时")
            .expect("读失败");
        assert_eq!(got, expected);

        let recorded = writes.lock().unwrap().clone();
        assert!(
            recorded.contains(&(SPLIT_SEND_SIZE + 12)),
            "header(12B)+body({SPLIT_SEND_SIZE}B) 应合并为一次底层写，实际写长度: {recorded:?}"
        );
        // 12B 的独立写出是 yamux 的 Ping/Pong 等控制帧，属正常；关键是数据帧不能只有 body
        assert!(
            !recorded.contains(&SPLIT_SEND_SIZE),
            "不应出现单独的 body 写出（header 未合并），实际写长度: {recorded:?}"
        );
        assert!(
            flushes.load(Ordering::Relaxed) > 0,
            "合并后的数据必须经由 flush 真正写出"
        );

        let _ = release_tx.send(());
        writer.await.unwrap();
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

//! 双向转发：`copy_bidirectional` 的超时兜底版。
//!
//! 与 [`tokio::io::copy_bidirectional`] 的差别只有两点，但都是必需的：
//!
//! 1. **半关闭后静默超时**。一侧读到 EOF 之后，另一侧必须在 [`HALF_CLOSE_IDLE`]
//!    内继续有字节流动、或者也读到 EOF；否则强制收尾。没有这一条，一旦对端
//!    迟迟不回 FIN，整条连接会**永久挂住**：用户既拿不到 EOF，服务端的
//!    `active_streams` 也永远不归零（F6 的真实症状，见 `docs/changes/2026-12-10.md` §13）。
//! 2. **只按静默判死**。判据是「多久没有新字节」，不是「总共跑了多久」：合法的长
//!    响应（SSE、大文件下载）可以在对端半关闭后持续传很久，只要还有数据在流动
//!    就不该被收掉；反过来，真死锁表现为两个方向都零字节。
//!
//! 两条泵用 [`tokio::try_join!`] 并发推进，任一侧出错立刻中止另一侧，不会因为
//! 一方失败而让另一方多挂一个超时周期。
//!
//! 3. **出错也带回已传字节**。`try_join!` 中止另一侧时返回值里带不上计数，而 RST、
//!    会话中断、目标拒绝这些错误连接往往已经搬运了大量数据；失败即归零会让流量
//!    统计与连接日志系统性偏低。`Err` 因此是 [`RelayError`]（内含失败前的
//!    [`RelayReport`]），调用方照常结算即可。
//! 4. **可被外部取消**。隧道被停用 / 删除时，在途连接必须立刻收尾，否则它会一直跑到
//!    对端关闭（用户看到「隧道已经关了，老连接还在传」）。[`relay_limited_with_cancel`]
//!    接收取消令牌，命中后按 `Ok(RelayReport { cancelled: true, .. })` 返回，并照常
//!    带回已传字节——取消走的是「中止另一侧 → [`Progress`] 写回共享计数」这条既有
//!    路径，不会像直接丢弃 future 那样把整段流量记成 0。

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;

/// 一侧半关闭后，另一侧允许的静默时长
///
/// 取值要明显小于控制面心跳超时（默认 120s）：先由这里干净收尾，别让用户等到
/// 心跳超时、连接被整条断掉。
pub const HALF_CLOSE_IDLE: Duration = Duration::from_secs(60);

/// 单方向转发缓冲的起始大小
///
/// 每个数据流两条泵各持一块，也就是每条连接 2 × [`RELAY_BUF`]（服务端与客户端
/// 各一份）。取 4 KiB：短连接通常只传几 KiB 就断开，起始越小每连接的清零与
/// 内存越省——1k 连接省 16 MB、10k 连接省 160 MB（相对 8 KiB 起始）。
///
/// 大流量流会在连续读满后按倍增策略涨到 [`RELAY_BUF_MAX`]，多 1–2 轮读就回到
/// 32 KiB，把每字节的 yamux 帧、TLS 记录与系统调用数摊薄；只读不快的流始终停在
/// 起始大小，内存上限不随并发失控。
const RELAY_BUF: usize = 4 * 1024;

/// 单方向转发缓冲的上限（连续读满 [`RELAY_GROW_AFTER`] 次后倍增，直到这里）
const RELAY_BUF_MAX: usize = 32 * 1024;

/// 连续读满多少次才把缓冲翻倍
const RELAY_GROW_AFTER: u32 = 2;

/// 进程累计「半关闭后静默超时」次数
///
/// 这个数就是 F6 的线上体温计：只要它还在涨，说明仍然存在「一侧已结束、另一侧
/// 永远等不到 FIN」的连接，只是被兜底救回来了。只写日志的话，日志轮转之后
/// 就再也回答不了「到底发生过几次」，所以必须进 `/v1/metrics`。
static STALLED_TOTAL: AtomicU64 = AtomicU64::new(0);

/// 累计命中半关闭静默兜底的次数
pub fn stalled_total() -> u64 {
    STALLED_TOTAL.load(Ordering::Relaxed)
}

// ── Windows 半关闭可靠性兜底 ──────────────────────────────────────────────
// 实测 Windows 下 `TcpStream::poll_shutdown` 偶发返回 Ok 却没把 FIN 真正发出去
// （tokio 把 mio 的 `NotConnected` 映射成了 Ok，见 tokio #4665），并且 mio 偶发
// 漏掉 FIN 的就绪通知——数据其实已到读缓冲，但 read 永远 Pending。两种现象都会
// 让 relay 的半关闭链路死锁：一侧等不到对端的 EOF，整条连接永久挂住（F6）。
// 下面的常量驱动两个兜底：读侧自唤醒（重 poll）+ shutdown 后确认并重试。
// 已用纯 TCP（无 relay / 无 yamux）对照复现，确认根因不在多路复用层。
//
// 自唤醒**只在 Windows 编译**：其它平台没有「漏就绪通知」问题，任何定时重 poll
// 都是纯开销。早先无条件下每 250ms 重 poll，等于每条数据流每秒 8 次无意义唤醒
// （万级并发下每秒 8 万次），且每次循环都要新建并取消一个定时器。

/// 静默多久之后才开始重 poll
///
/// 活跃连接每读到一段数据就复位，定时器随读就绪立即取消；只有真的静默满这个时长，
/// 自唤醒才会真正触发。
#[cfg(windows)]
const SELF_WAKE_FIRST: Duration = Duration::from_secs(2);

/// 自唤醒的退避上限：长时间静默的连接按这个节奏重试即可（兜底不必高频）
#[cfg(windows)]
const SELF_WAKE_MAX: Duration = Duration::from_secs(30);

/// 本方 shutdown 之后等对端确认收尾的宽限
const SHUTDOWN_GRACE: Duration = Duration::from_millis(500);

/// 对端在宽限内没确认时，重试 shutdown 的次数
const SHUTDOWN_RETRIES: usize = 4;

/// 两次重试 shutdown 之间的间隔
const SHUTDOWN_RETRY_INTERVAL: Duration = Duration::from_millis(100);

/// 转发结果
#[derive(Debug, Clone, Copy, Default)]
pub struct RelayReport {
    /// `a` → `b` 的字节数
    pub a_to_b: u64,
    /// `b` → `a` 的字节数
    pub b_to_a: u64,
    /// 是否因半关闭后静默超时被强制收尾（`true` 表示这次转发是「救回来的」）
    pub stalled: bool,
    /// 是否被取消令牌中止（隧道停用 / 删除时强制收尾；字节数仍然有效）
    pub cancelled: bool,
}

/// 失败发生在哪条泵上
///
/// `transport` 只认识 `a`/`b`，认不出业务上谁是访客、谁是内网目标（两个调用点的
/// 方向甚至相反，见 `server::tunnel::describe_relay_failure`），所以这里只记方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// `a` → `b`
    AtoB,
    /// `b` → `a`
    BtoA,
}

/// 失败发生在读还是写
///
/// 光有方向还不够：`a` → `b` 的读失败是「`a` 侧断了」，写失败是「`b` 侧断了」——
/// 两者对应完全不同的排查方向（访客挂断 vs 目标拒绝）。早先只有一条裸
/// `io::Error`，`WSAECONNRESET` 到底是谁发的 RST 根本答不出来。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Read,
    Write,
}

/// 转发失败：错误路径同样要结算字节
///
/// 出错方向返回前、被中止方向被 drop 时，两条泵都会把「已经搬运的字节」写回共享
/// 计数（见 [`Progress`]），所以这里能给出准确的失败前流量，而不是 0。
#[derive(Debug)]
pub struct RelayError {
    /// 失败前已结算的字节（按 `a`/`b` 方向）
    pub report: RelayReport,
    /// 哪条泵失败（`AtoB` = `a` → `b`）
    pub direction: Direction,
    /// 失败在读取还是写入
    pub op: Op,
    /// 真正的 IO 错误
    pub source: io::Error,
}

impl std::fmt::Display for RelayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.source.fmt(f)
    }
}

impl std::error::Error for RelayError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// 进度旁路：泵结束（正常返回、出错、被 `try_join!` 中止后 drop）时把已传字节写回共享计数
///
/// 只在生命周期结束时写一次原子变量，热路径上没有任何额外原子操作；正因如此，
/// 即使是「另一侧刚出错就被中止」的泵，也能把中止前已完成的字节带出来。
struct Progress {
    bytes: u64,
    shared: Arc<AtomicU64>,
}

impl Progress {
    fn new(shared: Arc<AtomicU64>) -> Self {
        Self { bytes: 0, shared }
    }

    fn add(&mut self, n: u64) {
        self.bytes += n;
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        self.shared.store(self.bytes, Ordering::Relaxed);
    }
}

/// 双向转发 `a` ↔ `b`，语义与 `copy_bidirectional` 一致，另加半关闭静默超时
///
/// `idle` 传 [`HALF_CLOSE_IDLE`] 即可；单独参数化是为了用例能把它压到毫秒级。
pub async fn relay<A, B>(a: A, b: B, idle: Duration) -> Result<RelayReport, RelayError>
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    relay_limited(a, b, idle, None).await
}

/// 隧道限速：kbps → 每秒字节数（0 或负数表示不限）
pub fn kbps_to_bps(kbps: i64) -> Option<u64> {
    if kbps <= 0 {
        return None;
    }
    Some((kbps as u64).saturating_mul(1024))
}

/// 带限速的双向转发：`rate_bps` 是**每个方向**的上限
///
/// 之所以放进 `relay` 而不是包一层 `AsyncRead/AsyncWrite`：限速必须作用在真正
/// 被搬运的字节上，包在流外面会让「读到的」和「写出去的」各限一次，实际吞吐
/// 变成一半，且难以解释。
pub async fn relay_limited<A, B>(
    a: A,
    b: B,
    idle: Duration,
    rate_bps: Option<u64>,
) -> Result<RelayReport, RelayError>
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    relay_with_cancel(a, b, idle, rate_bps, None).await
}

/// 带限速与取消的双向转发：隧道停用 / 删除时用它强制收尾在途连接
///
/// 取消命中后返回 `Ok(RelayReport { cancelled: true, .. })`，且 `a_to_b` / `b_to_a`
/// 是两条泵被中止前已搬运的真实字节数（不是 0）——调用方据此写一条带原因的连接日志，
/// 流量统计不会因为「关隧道」而凭空少一段。
pub async fn relay_limited_with_cancel<A, B>(
    a: A,
    b: B,
    idle: Duration,
    rate_bps: Option<u64>,
    cancel: CancellationToken,
) -> Result<RelayReport, RelayError>
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    relay_with_cancel(a, b, idle, rate_bps, Some(cancel)).await
}

/// 双向转发「已拆分两半」的版本：调用方自己按具体类型拆好读/写半再传进来
///
/// 与 [`relay`] 语义完全一致，只是省掉了内部 `tokio::io::split`：`TcpStream` 的
/// 读/写半可用 `into_split()`（`Arc` 共享，无每块读写的互斥锁），而通用
/// `AsyncRead + AsyncWrite` 流仍可用 `tokio::io::split` 在调用点拆好。
pub async fn relay_halves<AR, AW, BR, BW>(
    ar: AR,
    aw: AW,
    br: BR,
    bw: BW,
    idle: Duration,
) -> Result<RelayReport, RelayError>
where
    AR: AsyncRead + Unpin,
    AW: AsyncWrite + Unpin,
    BR: AsyncRead + Unpin,
    BW: AsyncWrite + Unpin,
{
    relay_halves_with_cancel(ar, aw, br, bw, idle, None, None).await
}

/// 带限速与取消、且接收已拆分两半的版本（服务端数据面用）
///
/// 语义与 [`relay_limited_with_cancel`] 完全相同；拆半由调用点按具体类型完成，
/// 让 `TcpStream` 走 `into_split()` 而不是每块读写加一次锁。
pub async fn relay_halves_limited_with_cancel<AR, AW, BR, BW>(
    ar: AR,
    aw: AW,
    br: BR,
    bw: BW,
    idle: Duration,
    rate_bps: Option<u64>,
    cancel: CancellationToken,
) -> Result<RelayReport, RelayError>
where
    AR: AsyncRead + Unpin,
    AW: AsyncWrite + Unpin,
    BR: AsyncRead + Unpin,
    BW: AsyncWrite + Unpin,
{
    relay_halves_with_cancel(ar, aw, br, bw, idle, rate_bps, Some(cancel)).await
}

/// 两个公开入口的共同实现；`cancel` 为 `None` 时泵内不挂任何取消分支
async fn relay_with_cancel<A, B>(
    a: A,
    b: B,
    idle: Duration,
    rate_bps: Option<u64>,
    cancel: Option<CancellationToken>,
) -> Result<RelayReport, RelayError>
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let (ar, aw) = tokio::io::split(a);
    let (br, bw) = tokio::io::split(b);
    relay_halves_with_cancel(ar, aw, br, bw, idle, rate_bps, cancel).await
}

/// 双向转发的核心：接收已拆分的两对读/写半，`cancel` 为 `None` 时不挂取消分支
async fn relay_halves_with_cancel<AR, AW, BR, BW>(
    ar: AR,
    aw: AW,
    br: BR,
    bw: BW,
    idle: Duration,
    rate_bps: Option<u64>,
    cancel: Option<CancellationToken>,
) -> Result<RelayReport, RelayError>
where
    AR: AsyncRead + Unpin,
    AW: AsyncWrite + Unpin,
    BR: AsyncRead + Unpin,
    BW: AsyncWrite + Unpin,
{
    // 任一侧读到 EOF 后通知另一侧：你从现在起只有 idle 的静默预算
    let (a_done_tx, a_done_rx) = watch::channel(false);
    let (b_done_tx, b_done_rx) = watch::channel(false);

    let a_to_b_progress = Arc::new(AtomicU64::new(0));
    let b_to_a_progress = Arc::new(AtomicU64::new(0));

    // 每条泵自己持一份 Arc：`async move` 会把捕获的变量整体移进 future，
    // 事后再读共享计数就必须保留外面这份
    let up_progress = Arc::clone(&a_to_b_progress);
    let down_progress = Arc::clone(&b_to_a_progress);
    let up = async move {
        pump(
            ar,
            bw,
            a_done_rx,
            b_done_tx,
            idle,
            rate_bps.map(Bucket::new),
            Progress::new(up_progress),
        )
        .await
        .map_err(|err| (Direction::AtoB, err))
    };
    let down = async move {
        pump(
            br,
            aw,
            b_done_rx,
            a_done_tx,
            idle,
            rate_bps.map(Bucket::new),
            Progress::new(down_progress),
        )
        .await
        .map_err(|err| (Direction::BtoA, err))
    };

    // 取消只挂在最外层 select：命中后泵 future 被 drop，`Progress::drop` 照常把
    // 已搬运字节写回共享计数。早先在每块数据的读/写 select 里各挂一条取消分支，
    // 大流下每 8 KiB 都要多轮询一次永不就绪的 future（无令牌时恒 Pending）。
    let join = async { tokio::try_join!(up, down) };
    let joined = if let Some(token) = cancel.as_ref() {
        tokio::select! {
            biased;
            _ = token.cancelled() => None,
            result = join => Some(result),
        }
    } else {
        Some(join.await)
    };
    // 先绑定结果再匹配：`try_join!` 的临时 future 在语句结束时才被 drop，
    // 进度旁路要等它 drop 完才会把被中止方向的字节写回共享计数。
    let Some(joined) = joined else {
        return Ok(RelayReport {
            a_to_b: a_to_b_progress.load(Ordering::Relaxed),
            b_to_a: b_to_a_progress.load(Ordering::Relaxed),
            stalled: false,
            cancelled: true,
        });
    };
    match joined {
        Ok(((a_to_b, stalled_up), (b_to_a, stalled_down))) => Ok(RelayReport {
            a_to_b,
            b_to_a,
            stalled: stalled_up || stalled_down,
            cancelled: false,
        }),
        Err((direction, PumpError::Io { op, source })) => Err(RelayError {
            report: RelayReport {
                a_to_b: a_to_b_progress.load(Ordering::Relaxed),
                b_to_a: b_to_a_progress.load(Ordering::Relaxed),
                // 静默兜底是正常收尾（返回 `Ok`），不会走到错误分支
                stalled: false,
                cancelled: false,
            },
            direction,
            op,
            source,
        }),
    }
}

/// 令牌桶：容量为 1 秒的量，允许突发，长期平均不超过 `rate`
///
/// 单次要发的字节可能大于容量（16 KiB 读块 vs 8 KB/s），所以容量会被顶到单次
/// 需求，否则令牌永远攒不够、任务会卡死在这里。
struct Bucket {
    rate: f64,
    tokens: f64,
    cap: f64,
    last: Instant,
}

impl Bucket {
    fn new(bytes_per_sec: u64) -> Self {
        let rate = bytes_per_sec.max(1) as f64;
        Self {
            rate,
            tokens: rate,
            cap: rate,
            last: Instant::now(),
        }
    }

    async fn take(&mut self, n: u64) {
        let need = n as f64;
        if need > self.cap {
            self.cap = need;
            self.tokens = need;
        }
        loop {
            let now = Instant::now();
            let elapsed = now.duration_since(self.last).as_secs_f64();
            self.last = now;
            self.tokens = (self.tokens + elapsed * self.rate).min(self.cap);
            if self.tokens >= need {
                self.tokens -= need;
                return;
            }
            let deficit = need - self.tokens;
            // 分片睡眠：等待期间 tokens 也在增长，睡太久会白白多等
            let wait = (deficit / self.rate).clamp(0.001, 0.25);
            tokio::time::sleep(Duration::from_secs_f64(wait)).await;
        }
    }
}

/// 自己这一侧无论正常结束还是出错，都要让对方知道，否则对方会一直等下去
struct DoneGuard(watch::Sender<bool>);

impl Drop for DoneGuard {
    fn drop(&mut self) {
        let _ = self.0.send(true);
    }
}

/// 泵内失败：带上「读/写」，否则上层只知道某条泵断了，不知道是读端还是写端先没的
enum PumpError {
    Io { op: Op, source: io::Error },
}

/// 单向泵：读 `reader` 写 `writer`，读到 EOF 后把 FIN 转给对方（半关闭）
///
/// 取消由 [`relay_with_cancel`] 在外层 select 统一处理（drop 泵 future 即停，
/// 已传字节靠 [`Progress::drop`] 写回），这里不再逐字节挂取消分支。
#[allow(clippy::too_many_arguments)]
async fn pump<R, W>(
    mut reader: R,
    mut writer: W,
    mut peer_done: watch::Receiver<bool>,
    mine_done: watch::Sender<bool>,
    idle: Duration,
    mut bucket: Option<Bucket>,
    mut progress: Progress,
) -> Result<(u64, bool), PumpError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let done_tx = mine_done.clone();
    let _notify = DoneGuard(mine_done);

    let mut buf = vec![0u8; RELAY_BUF];
    // 连续读满的次数：达到阈值就翻倍缓冲（只给真正跑得满的大流涨，不和空闲连接抢内存）
    let mut full_reads = 0u32;
    // 对端已 EOF 之后才启用；每读到新字节就顺延
    let mut deadline: Option<Instant> = None;
    // Windows 漏就绪通知的兜底：静默超过阈值后按退避节奏重 poll 一次。
    // 其它平台恒为 `None`，热路径上不会创建任何定时器。
    #[cfg(windows)]
    let mut self_wake: Option<Instant> = Some(Instant::now() + SELF_WAKE_FIRST);
    #[cfg(windows)]
    let mut wake_gap = SELF_WAKE_FIRST;
    #[cfg(not(windows))]
    let self_wake: Option<Instant> = None;

    loop {
        if deadline.is_none() && *peer_done.borrow() {
            deadline = Some(Instant::now() + idle);
        }
        // 三种等待形态，只有真的需要时才挂定时器：
        // ① 半关闭兜底（可能叠加自唤醒）② 仅自唤醒 ③ 纯读，零定时器
        let read: io::Result<usize> = match (deadline, self_wake) {
            (Some(stall), wake) => {
                let at = wake.map_or(stall, |wake| wake.min(stall));
                match timeout_at(at, reader.read(&mut buf)).await {
                    Ok(result) => result,
                    Err(_) if at == stall => {
                        STALLED_TOTAL.fetch_add(1, Ordering::Relaxed);
                        tracing::warn!(
                            idle_secs = idle.as_secs(),
                            bytes = progress.bytes,
                            "半关闭后对端静默超时，强制收尾"
                        );
                        // 兜底的目的是「让用户拿到 EOF」，不是「把连接 reset 掉」：
                        // 直接 drop 会在内核缓冲仍有未读数据时发 RST。先把本方向半关闭，
                        // 对端至少拿到干净的 EOF（复审 R7）。
                        let _ =
                            tokio::time::timeout(Duration::from_secs(5), writer.shutdown()).await;
                        return Ok((progress.bytes, true));
                    }
                    Err(_) => {
                        // 自唤醒到点：按退避节奏安排下一次，再重试本轮读
                        #[cfg(windows)]
                        {
                            wake_gap = (wake_gap * 2).min(SELF_WAKE_MAX);
                            self_wake = Some(Instant::now() + wake_gap);
                        }
                        continue;
                    }
                }
            }
            (None, Some(wake)) => tokio::select! {
                result = timeout_at(wake, reader.read(&mut buf)) => match result {
                    Ok(result) => result,
                    Err(_) => {
                        // 长时间静默后的重 poll：捞回被漏掉的就绪通知
                        #[cfg(windows)]
                        {
                            wake_gap = (wake_gap * 2).min(SELF_WAKE_MAX);
                            self_wake = Some(Instant::now() + wake_gap);
                        }
                        continue;
                    }
                },
                changed = peer_done.changed() => {
                    // 发送端没来得及置位就消失了：按「对端已结束」处理，
                    // 否则这里会立刻再次就绪、空转成忙循环
                    if changed.is_err() && !*peer_done.borrow() {
                        deadline = Some(Instant::now() + idle);
                    }
                    continue;
                }
            },
            (None, None) => tokio::select! {
                result = reader.read(&mut buf) => result,
                changed = peer_done.changed() => {
                    if changed.is_err() && !*peer_done.borrow() {
                        deadline = Some(Instant::now() + idle);
                    }
                    continue;
                }
            },
        };
        let n = read.map_err(|source| PumpError::Io {
            op: Op::Read,
            source,
        })?;
        if n == 0 {
            break;
        }
        // 大流自适应：连续读满才翻倍，一次没读满就清零；上限 32 KiB
        if n == buf.len() && buf.len() < RELAY_BUF_MAX {
            full_reads += 1;
            if full_reads >= RELAY_GROW_AFTER {
                let next = (buf.len() * 2).min(RELAY_BUF_MAX);
                buf.resize(next, 0);
                full_reads = 0;
            }
        } else if n < buf.len() {
            full_reads = 0;
        }
        // 有数据流动：自唤醒的退避复位，活跃连接重新回到「不挂定时器」
        #[cfg(windows)]
        {
            wake_gap = SELF_WAKE_FIRST;
            self_wake = Some(Instant::now() + SELF_WAKE_FIRST);
        }
        if let Some(bucket) = bucket.as_mut() {
            bucket.take(n as u64).await;
        }
        // 逐次结算而不是 `write_all`：部分写成功后紧接着失败（对端 RST）时，
        // 已经写出去的字节必须计入，否则失败连接的流量会被系统性低估。
        let mut written = 0usize;
        while written < n {
            let result = writer.write(&buf[written..n]).await;
            match result {
                Ok(0) => {
                    return Err(PumpError::Io {
                        op: Op::Write,
                        source: io::Error::new(io::ErrorKind::WriteZero, "写入返回 0 字节"),
                    });
                }
                Ok(n) => {
                    written += n;
                    progress.add(n as u64);
                }
                Err(source) => {
                    return Err(PumpError::Io {
                        op: Op::Write,
                        source,
                    });
                }
            }
        }
        if deadline.is_some() {
            deadline = Some(Instant::now() + idle);
        }
    }

    // 读到 EOF：把 FIN 转给对方，并等对端确认。Windows 下这次 shutdown 可能没
    // 真发出 FIN，对端就永远收不到 EOF——确认不到就重试几次补回来。
    // 取消由外层 select 统一处理（泵 future 被 drop 即停），这里不再单独挂分支。
    confirm_shutdown(&mut writer, &done_tx, &mut peer_done).await;
    Ok((progress.bytes, false))
}

/// 调用 shutdown 并等待对端泵也收尾（= 对端读到了我方转过去的 EOF）；
/// 宽限内没等到就重试 shutdown，尽量把丢失的 FIN 补回来。
async fn confirm_shutdown<W>(
    writer: &mut W,
    mine_done: &watch::Sender<bool>,
    peer_done: &mut watch::Receiver<bool>,
) where
    W: AsyncWrite + Unpin,
{
    let _ = writer.shutdown().await;
    // 先通知对端「我这方向已结束」，让对端立刻 arm 静默截止；之后的重试只是
    // 尽力把丢失的 FIN 补回来，不能阻塞对端的兜底（否则静默收尾被平白推迟）。
    let _ = mine_done.send(true);
    for _ in 0..SHUTDOWN_RETRIES {
        if peer_finished(peer_done).await {
            return;
        }
        let _ = writer.shutdown().await;
        tokio::time::sleep(SHUTDOWN_RETRY_INTERVAL).await;
    }
    // 重试耗尽仍未确认：FIN 大概率确实丢了，交还给对端泵的静默兜底（满 idle 后
    // 强制收尾）。不在这里钳制对端截止——合法长响应也会长时间不返回，误伤代价更高。
}

/// 对端泵是否已收尾（读到 EOF 并 return / 被 drop）
async fn peer_finished(peer_done: &mut watch::Receiver<bool>) -> bool {
    matches!(
        tokio::time::timeout(SHUTDOWN_GRACE, peer_done.wait_for(|&done| done)).await,
        Ok(Ok(_))
    )
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use tokio::io::ReadBuf;

    use super::*;

    /// `relay_halves` 直接吃已拆分两半：TcpStream 用 into_split() 同样正确传数据与半关闭
    #[tokio::test]
    async fn relay_halves_relays_over_tcp_into_split() {
        async fn tcp_pair() -> (tokio::net::TcpStream, tokio::net::TcpStream) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let client = tokio::net::TcpStream::connect(addr).await.unwrap();
            let (server, _) = listener.accept().await.unwrap();
            (client, server)
        }

        let (mut a_client, a_server) = tcp_pair().await;
        let (b_client, b_server) = tcp_pair().await;
        let (ar, aw) = a_server.into_split();
        let (br, bw) = b_server.into_split();
        let relay_task = tokio::spawn(relay_halves(ar, aw, br, bw, HALF_CLOSE_IDLE));

        a_client.write_all(&[7u8; 4096]).await.unwrap();
        a_client.shutdown().await.unwrap();

        let mut reader = b_client;
        let mut got = Vec::new();
        reader.read_to_end(&mut got).await.unwrap();
        assert_eq!(got.len(), 4096);
        drop(reader);

        let report = relay_task.await.unwrap().unwrap();
        assert_eq!(report.a_to_b, 4096);
        assert!(!report.stalled);
    }

    /// 正常半关闭：一侧写完就半关闭，另一侧必须读到全部数据 + EOF
    #[tokio::test]
    async fn relays_data_and_propagates_half_close() {
        let (a_client, a_server) = tokio::io::duplex(64 * 1024);
        let (b_client, b_server) = tokio::io::duplex(64 * 1024);

        let relay_task = tokio::spawn(relay(a_server, b_server, HALF_CLOSE_IDLE));

        // a 侧写 4 KiB 后半关闭
        let mut writer = a_client;
        writer.write_all(&[7u8; 4096]).await.unwrap();
        writer.shutdown().await.unwrap();

        // b 侧应读到 4096 字节并拿到 EOF（说明 FIN 被转过去了）
        let mut reader = b_client;
        let mut got = Vec::new();
        reader.read_to_end(&mut got).await.unwrap();
        assert_eq!(got.len(), 4096);
        // b 侧也要关掉，另一条泵才会读到 EOF——这与 copy_bidirectional 语义一致
        drop(reader);

        let report = relay_task.await.unwrap().unwrap();
        assert_eq!(report.a_to_b, 4096);
        assert!(!report.stalled);
    }

    /// 对端半关闭后一直静默：必须在 idle 之后收尾，而不是永久挂住
    #[tokio::test]
    async fn closes_a_stream_that_goes_silent_after_half_close() {
        let (a_client, a_server) = tokio::io::duplex(64 * 1024);
        let (b_client, b_server) = tokio::io::duplex(64 * 1024);

        let idle = Duration::from_millis(80);
        let relay_task = tokio::spawn(relay(a_server, b_server, idle));

        // a 侧写完就半关闭
        let mut writer = a_client;
        writer.write_all(b"ping").await.unwrap();
        writer.shutdown().await.unwrap();

        // b 侧只收不关：模拟「对端不回 FIN」
        let mut reader = b_client;
        let mut buf = [0u8; 16];
        let n = reader.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"ping");

        let report = tokio::time::timeout(Duration::from_secs(2), relay_task)
            .await
            .expect("半关闭后静默，转发本应收尾")
            .unwrap()
            .unwrap();
        assert!(report.stalled, "应标记为静默超时收尾");
    }

    /// 限速生效但数据不丢、半关闭照常传递
    #[tokio::test]
    async fn rate_limit_throttles_without_losing_bytes() {
        const RATE: u64 = 32 * 1024;
        const PAYLOAD: usize = 64 * 1024;

        let (a_client, a_server) = tokio::io::duplex(256 * 1024);
        let (b_client, b_server) = tokio::io::duplex(256 * 1024);
        let relay_task = tokio::spawn(relay_limited(
            a_server,
            b_server,
            HALF_CLOSE_IDLE,
            Some(RATE),
        ));

        let started = Instant::now();
        let writer = tokio::spawn(async move {
            let mut writer = a_client;
            writer.write_all(&vec![9u8; PAYLOAD]).await.unwrap();
            writer.shutdown().await.unwrap();
        });

        let mut reader = b_client;
        let mut got = Vec::new();
        reader.read_to_end(&mut got).await.unwrap();
        let elapsed = started.elapsed();

        // 读侧必须也关掉，否则另一条泵会一直等到半关闭兜底（60s）
        drop(reader);
        assert_eq!(got.len(), PAYLOAD, "限速不能丢字节");
        // 64 KiB @ 32 KiB/s，含 1s 突发余量，理论下限约 1s；放宽到 500ms 只验证「确实被限住了」
        assert!(
            elapsed >= Duration::from_millis(500),
            "限速未生效，{PAYLOAD} 字节只用 {elapsed:?}"
        );
        assert!(elapsed < Duration::from_secs(10), "限速过严: {elapsed:?}");

        writer.await.unwrap();
        let report = relay_task.await.unwrap().unwrap();
        assert_eq!(report.a_to_b, PAYLOAD as u64);
    }

    /// 取消必须立刻收尾，并且**照常带回已传字节**（隧道停用不能把整段流量记成 0）
    #[tokio::test]
    async fn cancel_stops_relay_and_keeps_byte_accounting() {
        let (mut a_client, a_server) = tokio::io::duplex(64 * 1024);
        let (mut b_client, b_server) = tokio::io::duplex(64 * 1024);
        let cancel = CancellationToken::new();
        let relay_task = tokio::spawn(relay_limited_with_cancel(
            a_server,
            b_server,
            HALF_CLOSE_IDLE,
            None,
            cancel.clone(),
        ));

        // 先真正搬一段数据：取消后的计数必须是「已传字节」，而不是 0
        a_client.write_all(&[3u8; 2048]).await.unwrap();
        let mut buf = vec![0u8; 2048];
        b_client.read_exact(&mut buf).await.unwrap();

        // 两侧都不主动关闭：只有取消能把这条连接收掉
        cancel.cancel();
        let report = tokio::time::timeout(Duration::from_secs(2), relay_task)
            .await
            .expect("取消后转发本应立即收尾")
            .unwrap()
            .unwrap();
        assert!(report.cancelled, "应标记为取消收尾");
        assert!(!report.stalled, "取消不是半关闭静默兜底");
        assert_eq!(report.a_to_b, 2048, "取消前已搬运的字节必须结算");
        assert_eq!(report.b_to_a, 0);
    }

    /// 写端在指定字节数之后失败：模拟对端 RST / 会话中断
    struct FailAfterWrite {
        budget: usize,
    }

    impl AsyncWrite for FailAfterWrite {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            if self.budget == 0 {
                return Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, "对端已断开")));
            }
            let n = buf.len().min(self.budget);
            self.budget -= n;
            Poll::Ready(Ok(n))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// b 侧：读立刻 EOF，写最多成功 `budget` 字节
    struct HalfBroken {
        writer: FailAfterWrite,
    }

    impl AsyncRead for HalfBroken {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for HalfBroken {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.writer).poll_write(cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.writer).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.writer).poll_shutdown(cx)
        }
    }

    /// 回归：中途出错也必须带回已传字节
    ///
    /// 原先 `try_join!` 出错时两个方向的计数全部丢失，失败连接的流量与连接日志都记 0；
    /// 被 RST 打断的大流量连接因此从账面上「消失」。
    #[tokio::test]
    async fn error_reports_bytes_relayed_before_failure() {
        let (mut a_client, a_server) = tokio::io::duplex(64 * 1024);
        let b = HalfBroken {
            writer: FailAfterWrite { budget: 100 },
        };
        let relay_task = tokio::spawn(relay(a_server, b, HALF_CLOSE_IDLE));

        // 写 4 KiB：转发先成功写出 100 字节，随后在 write 上失败
        a_client.write_all(&[5u8; 4096]).await.unwrap();

        let failure = relay_task.await.unwrap().unwrap_err();
        assert_eq!(
            failure.report.a_to_b, 100,
            "出错前已写出去的字节必须结算，而不是归零"
        );
        assert_eq!(failure.report.b_to_a, 0);
        // 写端是 b（那个只肯收 100 字节的假对端），所以失败属于 a→b 泵的 Write
        assert_eq!(failure.direction, Direction::AtoB);
        assert_eq!(failure.op, Op::Write);
    }

    /// 读立刻失败的假流：验证「读错误」被标记成 `Op::Read`，方向为 a→b
    struct FailRead;

    impl AsyncRead for FailRead {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Err(io::Error::from_raw_os_error(104)))
        }
    }

    impl AsyncWrite for FailRead {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// 读错误要能和写错误区分开：一侧是「谁来读」，另一侧是「谁被写」
    #[tokio::test]
    async fn read_error_marks_op_and_direction() {
        // 两条泵都会立刻读失败，`try_join!` 先轮询 a→b
        let failure = relay(FailRead, FailRead, HALF_CLOSE_IDLE)
            .await
            .unwrap_err();
        assert_eq!(failure.direction, Direction::AtoB);
        assert_eq!(failure.op, Op::Read);
    }
}

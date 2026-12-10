//! 双向转发：`copy_bidirectional` 的超时兜底版。
//!
//! 与 [`tokio::io::copy_bidirectional`] 的差别只有两点，但都是必需的：
//!
//! 1. **半关闭后静默超时**。一侧读到 EOF 之后，另一侧必须在 [`HALF_CLOSE_IDLE`]
//!    内继续有字节流动、或者也读到 EOF；否则强制收尾。没有这一条，一旦对端
//!    迟迟不回 FIN，整条连接会**永久挂住**：用户既拿不到 EOF，服务端的
//!    `active_streams` 也永远不归零（F6 的真实症状，见 `docs/full-review.md` §9.1）。
//! 2. **只按静默判死**。判据是「多久没有新字节」，不是「总共跑了多久」：合法的长
//!    响应（SSE、大文件下载）可以在对端半关闭后持续传很久，只要还有数据在流动
//!    就不该被收掉；反过来，真死锁表现为两个方向都零字节。
//!
//! 两条泵用 [`tokio::try_join!`] 并发推进，任一侧出错立刻中止另一侧，不会因为
//! 一方失败而让另一方多挂一个超时周期。

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};

/// 一侧半关闭后，另一侧允许的静默时长
///
/// 取值要明显小于控制面心跳超时（默认 120s）：先由这里干净收尾，别让用户等到
/// 心跳超时、连接被整条断掉。
pub const HALF_CLOSE_IDLE: Duration = Duration::from_secs(60);

/// 进程累计「半关闭后静默超时」次数
///
/// 这个数就是 F6 的线上体温计：只要它还在涨，说明仍然存在「一侧已结束、另一侧
/// 永远等不到 FIN」的连接，只是被兜底救回来了。只写日志的话，日志轮转之后
/// 就再也回答不了「到底发生过几次」，所以必须进 `/metrics`。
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

/// pending 的读每隔多久重新 poll 一次，兜住「漏就绪通知」
const READ_SELF_WAKE: Duration = Duration::from_millis(250);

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
}

/// 双向转发 `a` ↔ `b`，语义与 `copy_bidirectional` 一致，另加半关闭静默超时
///
/// `idle` 传 [`HALF_CLOSE_IDLE`] 即可；单独参数化是为了用例能把它压到毫秒级。
pub async fn relay<A, B>(a: A, b: B, idle: Duration) -> io::Result<RelayReport>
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
) -> io::Result<RelayReport>
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let (ar, aw) = tokio::io::split(a);
    let (br, bw) = tokio::io::split(b);

    // 任一侧读到 EOF 后通知另一侧：你从现在起只有 idle 的静默预算
    let (a_done_tx, a_done_rx) = watch::channel(false);
    let (b_done_tx, b_done_rx) = watch::channel(false);

    let up = pump(
        ar,
        bw,
        a_done_rx,
        b_done_tx,
        idle,
        rate_bps.map(Bucket::new),
    );
    let down = pump(
        br,
        aw,
        b_done_rx,
        a_done_tx,
        idle,
        rate_bps.map(Bucket::new),
    );

    let ((a_to_b, stalled_up), (b_to_a, stalled_down)) = tokio::try_join!(up, down)?;
    Ok(RelayReport {
        a_to_b,
        b_to_a,
        stalled: stalled_up || stalled_down,
    })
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

/// 单向泵：读 `reader` 写 `writer`，读到 EOF 后把 FIN 转给对方（半关闭）
async fn pump<R, W>(
    mut reader: R,
    mut writer: W,
    mut peer_done: watch::Receiver<bool>,
    mine_done: watch::Sender<bool>,
    idle: Duration,
    mut bucket: Option<Bucket>,
) -> io::Result<(u64, bool)>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let done_tx = mine_done.clone();
    let _notify = DoneGuard(mine_done);

    let mut buf = vec![0u8; 16 * 1024];
    let mut total = 0u64;
    // 对端已 EOF 之后才启用；每读到新字节就顺延
    let mut deadline: Option<Instant> = None;

    loop {
        if deadline.is_none() && *peer_done.borrow() {
            deadline = Some(Instant::now() + idle);
        }
        // 无论是否已 arm 静默截止，读都带自唤醒：Windows 下 FIN 的就绪通知可能
        // 被漏掉（数据已到读缓冲，但 read 永远 Pending），定时重 poll 能捞回来。
        let read: io::Result<usize> = match deadline {
            Some(at) => match tokio::select! {
                r = timeout_at(at, reader.read(&mut buf)) => r,
                _ = tokio::time::sleep(READ_SELF_WAKE) => continue,
            } {
                Ok(result) => result,
                Err(_) => {
                    STALLED_TOTAL.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(
                        idle_secs = idle.as_secs(),
                        bytes = total,
                        "半关闭后对端静默超时，强制收尾"
                    );
                    // 兜底的目的是「让用户拿到 EOF」，不是「把连接 reset 掉」：
                    // 直接 drop 会在内核缓冲仍有未读数据时发 RST。先把本方向半关闭，
                    // 对端至少拿到干净的 EOF（复审 R7）。
                    let _ = tokio::time::timeout(Duration::from_secs(5), writer.shutdown()).await;
                    return Ok((total, true));
                }
            },
            None => tokio::select! {
                result = reader.read(&mut buf) => result,
                changed = peer_done.changed() => {
                    // 发送端没来得及置位就消失了：按「对端已结束」处理，
                    // 否则这里会立刻再次就绪、空转成忙循环
                    if changed.is_err() && !*peer_done.borrow() {
                        deadline = Some(Instant::now() + idle);
                    }
                    continue;
                }
                _ = tokio::time::sleep(READ_SELF_WAKE) => continue,
            },
        };
        let n = read?;
        if n == 0 {
            break;
        }
        if let Some(bucket) = bucket.as_mut() {
            bucket.take(n as u64).await;
        }
        writer.write_all(&buf[..n]).await?;
        total += n as u64;
        if deadline.is_some() {
            deadline = Some(Instant::now() + idle);
        }
    }

    // 读到 EOF：把 FIN 转给对方，并等对端确认。Windows 下这次 shutdown 可能没
    // 真发出 FIN，对端就永远收不到 EOF——确认不到就重试几次补回来。
    confirm_shutdown(&mut writer, &done_tx, &mut peer_done).await;
    Ok((total, false))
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
    use super::*;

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
}

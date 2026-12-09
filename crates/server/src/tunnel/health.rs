//! 目标健康检查：让客户端替服务端去连一次目标。
//!
//! 服务端**看不到** `target_host:target_port`——那是客户端内网的地址，服务端能碰到的
//! 只有客户端那条隧道。所以探测必须借用数据面：开一条 `Probe` 流，客户端在本地连
//! 目标，连通就回 1 字节，连不上就让流以错误收尾。
//!
//! 判据刻意宽松：连续 [`FAIL_THRESHOLD`] 次失败才判 down，避免目标一次抖动就把隧道
//! 摘掉；客户端离线不算失败（`None`），否则一断网所有隧道都会瞬间变红。

use std::sync::atomic::AtomicU8;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

/// 探测周期
const PROBE_INTERVAL: Duration = Duration::from_secs(5);
/// 单次探测超时
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// 连续失败多少次判定 down
const FAIL_THRESHOLD: u32 = 2;

/// 健康状态（`AtomicU8` 的取值）
pub(crate) const HEALTH_UNKNOWN: u8 = 0;
pub(crate) const HEALTH_UP: u8 = 1;
pub(crate) const HEALTH_DOWN: u8 = 2;

pub(crate) fn health_str(value: u8) -> &'static str {
    match value {
        HEALTH_UP => "up",
        HEALTH_DOWN => "down",
        _ => "unknown",
    }
}

/// 单次探测：`None` 表示「探不了」（客户端离线/开流失败），不算目标故障
async fn probe_once(registry: &Registry, client_id: i64, tunnel_id: i64) -> Option<bool> {
    let session = registry.session_of(client_id).await?;
    let mut stream = session.open_stream().await.ok()?;
    let head = u32::try_from(tunnel_id).ok()?;
    stream
        .write_all(&StreamHead::new(head, StreamKind::Probe).encode())
        .await
        .ok()?;
    stream.flush().await.ok()?;
    let mut ack = [0u8; 1];
    match tokio::time::timeout(PROBE_TIMEOUT, stream.read_exact(&mut ack)).await {
        Ok(Ok(_)) => Some(true),
        // 客户端连不上目标时会直接收流，这里是正常路径而非异常
        Ok(Err(_)) => Some(false),
        Err(_) => Some(false),
    }
}

/// 每条隧道一个探测循环，随隧道监听一起取消
pub(super) async fn probe_loop(
    registry: Registry,
    client_id: i64,
    tunnel_id: i64,
    health: Arc<AtomicU8>,
    cancel: CancellationToken,
) {
    let mut ticker = tokio::time::interval(PROBE_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut failures = 0u32;
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = ticker.tick() => {}
        }
        let Some(ok) = probe_once(&registry, client_id, tunnel_id).await else {
            // 探不了就保持现状，不要把「客户端离线」记成「目标挂了」
            continue;
        };
        if ok {
            failures = 0;
            if health.swap(HEALTH_UP, Ordering::Relaxed) == HEALTH_DOWN {
                tracing::info!(tunnel_id, "目标已恢复，隧道重新放行连接");
            }
            continue;
        }
        failures += 1;
        if failures >= FAIL_THRESHOLD && health.load(Ordering::Relaxed) != HEALTH_DOWN {
            health.store(HEALTH_DOWN, Ordering::Relaxed);
            tracing::warn!(
                tunnel_id,
                failures,
                "目标连续探测失败，隧道标记为不可用（新连接将被快速拒绝）"
            );
        }
    }
}

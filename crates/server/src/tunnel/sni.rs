//! SNI 分流：一条公网端口按 `server_name` 分给多条隧道。
//!
//! 与其它隧道最大的不同是**监听不归隧道所有**：端口归「路由表」所有，多条隧道共享
//! 同一个 listener。因此这里没有 per-tunnel 的 accept 循环，只有 per-port 的。
//!
//! 只 sniff ClientHello 的第一个 record，从不做 TLS 终结：握手字节原样转给客户端，
//! 证书与密钥始终在客户端侧（这样才不需要证书生命周期管理）。

use super::*;

/// peek 的缓冲区大小：ClientHello 带 SNI 通常在 200~700 字节，4 KiB 足够覆盖
/// 常见客户端；不足时按「无匹配」处理，绝不因为多读而阻塞握手。
const PEEK_BUF: usize = 4 * 1024;
/// 读 ClientHello 的超时：慢速攻击靠这个兜住，正常客户端是毫秒级
const PEEK_TIMEOUT: Duration = Duration::from_secs(3);

/// 一个端口的路由表（host → 隧道上下文）
pub(super) type Routes = Arc<StdRwLock<HashMap<String, Arc<TunnelCtx>>>>;

pub(super) async fn accept_loop(
    port: u16,
    routes: Routes,
    unmatched: Arc<AtomicU64>,
    listener: TcpListener,
    cancel: CancellationToken,
) {
    tracing::info!(port, "SNI 分流端口已监听");
    loop {
        let accepted = tokio::select! {
            _ = cancel.cancelled() => break,
            result = listener.accept() => result,
        };
        let (socket, peer) = match accepted {
            Ok(pair) => pair,
            Err(err) => {
                tracing::warn!(port, error = %err, "SNI 端口 accept 失败");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let routes = Arc::clone(&routes);
        let unmatched = Arc::clone(&unmatched);
        tokio::spawn(async move {
            if let Err(err) = handle(port, routes, unmatched, socket, peer).await {
                tracing::debug!(port, %peer, error = %err, "SNI 连接结束");
            }
        });
    }
    tracing::info!(port, "SNI 分流端口已停止");
}

async fn handle(
    port: u16,
    routes: Routes,
    unmatched: Arc<AtomicU64>,
    socket: TcpStream,
    peer: SocketAddr,
) -> Result<()> {
    // peek 不消费字节：分流只看，不改写，握手仍由客户端与目标完成
    let mut buf = [0u8; PEEK_BUF];
    let read = tokio::time::timeout(PEEK_TIMEOUT, socket.peek(&mut buf))
        .await
        .map_err(|_| anyhow::anyhow!("等待 ClientHello 超时"))??;
    let host = frl_proto::sni::server_name(&buf[..read]);
    let ctx = match host.as_deref().and_then(|host| {
        routes
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .get(host)
            .cloned()
    }) {
        Some(ctx) => ctx,
        None => {
            unmatched.fetch_add(1, Ordering::Relaxed);
            tracing::debug!(
                port,
                %peer,
                sni = host.as_deref().unwrap_or("-"),
                "没有匹配的 SNI 路由，已断开"
            );
            return Ok(());
        }
    };
    socket.set_nodelay(true).ok();
    super::tcp::forward(&ctx, socket, peer).await
}

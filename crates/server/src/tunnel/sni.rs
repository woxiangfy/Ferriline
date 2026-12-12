//! SNI 分流：一条公网端口按 `server_name` 分给多条隧道。
//!
//! 与其它隧道最大的不同是**监听不归隧道所有**：端口归「路由表」所有，多条隧道共享
//! 同一个 listener。因此这里没有 per-tunnel 的 accept 循环，只有 per-port 的。
//!
//! 只 sniff ClientHello 的第一个 record，从不做 TLS 终结：握手字节原样转给客户端，
//! 证书与密钥始终在客户端侧（这样才不需要证书生命周期管理）。

use super::*;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::RwLock as StdRwLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Result;
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;
// 显式引入 tokio 的 Instant：`use super::*` 带进来的是 std 的，不能用于 `timeout_at`
use tokio::time::{Instant, timeout_at};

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
    let host = peek_server_name(&socket).await?;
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
    // 接入闸门与普通隧道共用：端口虽然归路由表，来源限制/限速/目标健康仍然属于
    // 「这条隧道」。漏掉这一步，SNI 隧道的 allow_cidrs 会静默失效（复审 R1）。
    if !super::tcp::admit(&ctx, peer) {
        return Ok(());
    }
    socket.set_nodelay(true).ok();
    super::tcp::forward(&ctx, socket, peer).await
}

/// 从公网连接上取 SNI：只 peek，不消费字节
///
/// 必须允许「分多次到齐」：ClientHello 完全可能跨多个 TCP 段（Chrome 的后量子
/// 混合密钥交换已经让 ClientHello 涨到 ~1.7 KB，MSS 1460 时天然拆两段）。初版只
/// peek 一次，拿到的是第一段，若 SNI 扩展落在被截断的部分就会判成「无匹配」并
/// 断开——表现为「偶发握手失败」（复审 R4）。
///
/// 续读的边界由记录头自己给出：只等**同一条 record** 读完，不会因为对端慢而无限
/// 阻塞；`PEEK_TIMEOUT` 兜底慢速攻击，`PEEK_BUF` 兜底超长记录。
async fn peek_server_name(socket: &TcpStream) -> Result<Option<String>> {
    let mut buf = [0u8; PEEK_BUF];
    let deadline = Instant::now() + PEEK_TIMEOUT;
    let mut read = 0usize;
    loop {
        let n = match timeout_at(deadline, socket.peek(&mut buf)).await {
            Ok(result) => result?,
            // 超时就用已经读到的字节做最终判断（不完整即按无匹配处理）
            Err(_) => break,
        };
        read = read.max(n);
        let name = frl_proto::sni::server_name(&buf[..read]);
        if name.is_some() {
            return Ok(name);
        }
        match frl_proto::sni::record_len(&buf[..read]) {
            // 记录头声明的长度还没读满：继续等这一条记录
            Some(total) if total > read && read < buf.len() => continue,
            _ => break,
        }
    }
    Ok(frl_proto::sni::server_name(&buf[..read]))
}

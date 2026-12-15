//! 建连准入与监听循环。
//!
//! 「端口上来了一个连接」到「把它变成一条会话」之间的三件事：准入（封禁 / 探测限流 /
//! 并发上限）、承载协商、拉起接受循环。会话建立之后的事全在 [`super::session`]，
//! 鉴权细节在 [`super::auth`]——这里只决定「放不放进来」。

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::Result;
use frl_transport::Mode;
use frl_transport::endpoint::{Allowed, negotiate};
use frl_transport::yamux_session::default_config;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::session::serve_session;
use super::{BridgeCtx, EndpointPlan};
use crate::security;

/// 承载建连与 TLS 握手超时
pub(super) const CONNECT_TIMEOUT: Duration = Duration::from_secs(frl_proto::CONNECT_TIMEOUT_SECS);

/// 并发连接限制器：全局 + 每 IP；上限来自安全策略（热更新后下一次 accept 即生效）
pub(super) struct ConnectionLimiter {
    global: AtomicUsize,
    per_ip: StdMutex<HashMap<IpAddr, usize>>,
}

impl ConnectionLimiter {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            global: AtomicUsize::new(0),
            per_ip: StdMutex::new(HashMap::new()),
        })
    }

    fn acquire(
        self: &Arc<Self>,
        ip: IpAddr,
        max_global: usize,
        max_per_ip: usize,
    ) -> Option<ConnectionGuard> {
        if self.global.load(Ordering::Relaxed) >= max_global {
            return None;
        }
        let mut per_ip = self.per_ip.lock().unwrap_or_else(|err| err.into_inner());
        let count = per_ip.entry(ip).or_insert(0);
        if *count >= max_per_ip {
            return None;
        }
        *count += 1;
        self.global.fetch_add(1, Ordering::Relaxed);
        Some(ConnectionGuard {
            limiter: Arc::clone(self),
            ip,
        })
    }
}

/// 连接槽位：随会话结束释放计数
pub(super) struct ConnectionGuard {
    limiter: Arc<ConnectionLimiter>,
    ip: IpAddr,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.limiter.global.fetch_sub(1, Ordering::Relaxed);
        let mut per_ip = self
            .limiter
            .per_ip
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if let Some(count) = per_ip.get_mut(&self.ip) {
            *count -= 1;
            if *count == 0 {
                per_ip.remove(&self.ip);
            }
        }
    }
}

/// QUIC 接入循环：一条连接即一条会话
pub(super) async fn quic_accept_loop(
    ctx: Arc<BridgeCtx>,
    quic: frl_transport::quic::Endpoint,
    name: String,
    promised: Arc<[String]>,
    cancel: CancellationToken,
) {
    let listen = quic
        .local_addr()
        .map(|addr| addr.to_string())
        .unwrap_or_else(|_| "-".to_string());
    tracing::info!(endpoint = %name, %listen, "接入点开始接受连接（QUIC）");
    loop {
        let incoming = tokio::select! {
            _ = cancel.cancelled() => break,
            item = quic.accept() => item,
        };
        let Some(connecting) = incoming else { break };
        let remote = connecting.remote_address();
        let Some(slot) = admit(&ctx, remote.ip(), "quic") else {
            continue;
        };
        let ctx = Arc::clone(&ctx);
        let promised = Arc::clone(&promised);
        tokio::spawn(async move {
            let conn = match timeout(CONNECT_TIMEOUT, connecting).await {
                Ok(Ok(conn)) => conn,
                Ok(Err(err)) => {
                    crate::metrics::handshake_failed_inc("quic", "tls");
                    tracing::debug!(%remote, error = %err, "QUIC 握手失败");
                    return;
                }
                Err(_) => {
                    crate::metrics::handshake_failed_inc("quic", "timeout");
                    tracing::debug!(%remote, "QUIC 握手超时");
                    return;
                }
            };
            let session = Arc::new(frl_transport::quic::QuicSession::new(conn));
            // QUIC 握手成功即自带加密，明文拦截与 strict 判定都以这个事实为准
            let result =
                serve_session(ctx, session, remote, "quic".to_string(), true, promised).await;
            if let Err(err) = result {
                tracing::debug!(%remote, carrier = "quic", error = %err, "会话结束");
            }
            drop(slot);
        });
    }
    tracing::info!(endpoint = %name, "接入点监听已停止（QUIC）");
}

/// 一个 TCP 接入点的接受循环（ADR-014：端口只认传输族，承载靠协商）
pub(super) async fn tcp_endpoint_loop(
    ctx: Arc<BridgeCtx>,
    endpoint: String,
    listener: TcpListener,
    plan: Arc<EndpointPlan>,
    cancel: CancellationToken,
) {
    let listen = listener
        .local_addr()
        .map(|addr| addr.to_string())
        .unwrap_or_else(|_| "-".to_string());
    tracing::info!(
        endpoint = %endpoint,
        %listen,
        carriers = ?plan.carrier_names,
        "接入点开始接受连接（TCP，方式按连接内容协商）"
    );
    loop {
        let accepted = tokio::select! {
            _ = cancel.cancelled() => break,
            result = listener.accept() => result,
        };
        match accepted {
            Ok((socket, peer)) => {
                if let Err(err) = socket.set_nodelay(true) {
                    tracing::debug!(error = %err, "设置 TCP_NODELAY 失败");
                }
                let Some(slot) = admit(&ctx, peer.ip(), &endpoint) else {
                    continue;
                };
                let ctx = Arc::clone(&ctx);
                // 每连接取一次计划快照（指针克隆）：服务器级握手路径或方式改了，新连接
                // 立刻按新值协商，不必重绑监听（重绑会短暂停掉 accept）。
                // 接入点被删除时本循环会随 reload 取消，这里的 fallback 只兜竞态。
                let current = ctx.plan(&endpoint).unwrap_or_else(|| Arc::clone(&plan));
                let allowed = Arc::clone(&current.tcp_allowed);
                let promised = Arc::clone(&current.carrier_names);
                let decoy = decoy_of(&ctx);
                tokio::spawn(async move {
                    if let Err(err) =
                        serve_endpoint(ctx, socket, peer, allowed, promised, decoy, slot).await
                    {
                        tracing::debug!(%peer, error = %format!("{err:#}"), "会话结束");
                    }
                });
            }
            Err(err) => {
                tracing::warn!(endpoint = %endpoint, error = %err, "accept 失败");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
    tracing::info!(endpoint = %endpoint, "接入点监听已停止");
}

/// 建连准入：fail2ban 封禁 → 探测限流 → 全局/单 IP 连接数
fn admit(ctx: &BridgeCtx, ip: IpAddr, carrier: &str) -> Option<ConnectionGuard> {
    let loaded = ctx.security.current();
    if ctx.security.abuse().is_blocked(ip) {
        ctx.security.note_blocked_conn();
        tracing::warn!(%ip, carrier = %carrier, "该 IP 处于封禁期（fail2ban），已拒绝连接");
        return None;
    }
    if !ctx.security.abuse().allow_probe(ip, &loaded.settings) {
        ctx.security.note_probe_limited();
        tracing::warn!(%ip, carrier = %carrier, "探测频率超限，已拒绝连接");
        return None;
    }
    let guard = ctx.limiter.acquire(
        ip,
        loaded.settings.max_conns_global as usize,
        loaded.settings.max_conns_per_ip as usize,
    );
    if guard.is_none() {
        tracing::warn!(%ip, carrier = %carrier, "连接数超过上限，已拒绝");
    }
    guard
}

/// 当前生效的伪装响应
fn decoy_of(ctx: &BridgeCtx) -> frl_transport::Decoy {
    match ctx.security.current().settings.decoy_response {
        security::Decoy::Nginx404 => frl_transport::Decoy::NotFound,
        security::Decoy::Unauthorized => frl_transport::Decoy::Unauthorized,
        security::Decoy::Close => frl_transport::Decoy::Close,
    }
}

/// 处理一条接入点连接：协商承载（TLS/HTTP 判定在 `transport::endpoint`）→ yamux → 会话
///
/// 承载压缩成「协商结果」，本层不再按承载名分叉；准入仍只走 [`admit`]。
async fn serve_endpoint(
    ctx: Arc<BridgeCtx>,
    socket: TcpStream,
    peer: SocketAddr,
    allowed: Arc<Vec<Allowed>>,
    promised: Arc<[String]>,
    decoy: frl_transport::Decoy,
    _slot: ConnectionGuard,
) -> Result<()> {
    let negotiated = match negotiate(
        socket,
        Some(&ctx.acceptor),
        &allowed,
        decoy,
        CONNECT_TIMEOUT,
    )
    .await
    {
        Ok(negotiated) => negotiated,
        Err(err) => {
            // 失败也要落到指标：同端口协商五种方式，只看日志答不出「哪个方式在失败」
            crate::metrics::handshake_failed_inc(
                err.carrier.unwrap_or("unknown"),
                err.reason.as_str(),
            );
            return Err(anyhow::Error::new(err).context("接入点承载协商失败"));
        }
    };
    let carrier = negotiated.carrier;
    // 是否加密由握手事实决定，不看方式名：明文 HTTP Upgrade 也归在 httpupgrade 名下
    let secure = negotiated.secure;
    let session: Arc<dyn frl_transport::Session> = Arc::new(frl_transport::YamuxSession::new(
        negotiated.io,
        Mode::Server,
        default_config(),
    ));
    serve_session(ctx, session, peer, carrier, secure, promised).await
}

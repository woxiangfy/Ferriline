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

/// 每 IP 在途连接表的分片数（必须是 2 的幂）
const IP_SHARDS: usize = 16;

/// 来源 IP 落在哪个分片：取 IP 各 32 位段的混合低比特，同一 /24 的相邻地址也会散开
fn ip_shard(ip: IpAddr) -> usize {
    let bits: u128 = match ip {
        IpAddr::V4(v4) => u32::from_be_bytes(v4.octets()) as u128,
        IpAddr::V6(v6) => u128::from_be_bytes(v6.octets()),
    };
    ((bits ^ (bits >> 32) ^ (bits >> 64) ^ (bits >> 96)) as usize) & (IP_SHARDS - 1)
}

/// 并发连接限制器：全局 + 每 IP；上限来自安全策略（热更新后下一次 accept 即生效）
///
/// `per_ip` 按来源 IP 分片：accept 与连接结束（守卫 drop）都可能在不同 worker 上
/// 并发，早先单一全局锁会在高建连速率下让不同来源互相串行化。全局名额改为 CAS
/// 原子占位、不再靠分片锁串行，跨分片同时接入也不会突破 `max_conns_global`。
pub(super) struct ConnectionLimiter {
    global: AtomicUsize,
    per_ip: [StdMutex<HashMap<IpAddr, usize>>; IP_SHARDS],
}

impl ConnectionLimiter {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            global: AtomicUsize::new(0),
            per_ip: std::array::from_fn(|_| StdMutex::new(HashMap::new())),
        })
    }

    fn acquire(
        self: &Arc<Self>,
        ip: IpAddr,
        max_global: usize,
        max_per_ip: usize,
    ) -> Option<ConnectionGuard> {
        // 先原子预留全局名额：分片后各 IP 走各自的锁，不能再用锁把「检查 + 自增」串起来
        let mut current = self.global.load(Ordering::Relaxed);
        loop {
            if current >= max_global {
                return None;
            }
            match self.global.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
        let mut per_ip = self.per_ip[ip_shard(ip)]
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let count = per_ip.entry(ip).or_insert(0);
        if *count >= max_per_ip {
            drop(per_ip);
            self.global.fetch_sub(1, Ordering::Relaxed);
            return None;
        }
        *count += 1;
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
        let mut per_ip = self.limiter.per_ip[ip_shard(self.ip)]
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
        // 双栈 listener 上 IPv4 对端可能是 `::ffff:a.b.c.d`：按 v4 归一后再做准入与日志
        let remote = crate::bind::canonical_peer(connecting.remote_address());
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
    let tcp_carriers: Vec<&str> = plan
        .tcp_allowed
        .iter()
        .map(|allowed| allowed.carrier.as_str())
        .collect();
    tracing::info!(
        endpoint = %endpoint,
        %listen,
        carriers = ?tcp_carriers,
        "接入点开始接受连接（TCP，方式按连接内容协商）"
    );
    loop {
        let accepted = tokio::select! {
            _ = cancel.cancelled() => break,
            result = listener.accept() => result,
        };
        match accepted {
            Ok((socket, peer)) => {
                // 双栈接入点上 IPv4 对端以 `::ffff:a.b.c.d` 出现：入口归一成 v4，
                // 准入计数与会话日志沿用旧的 v4 形状
                let peer = crate::bind::canonical_peer(peer);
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
    let acceptor = ctx.acceptor();
    let negotiated =
        match negotiate(socket, Some(&acceptor), &allowed, decoy, CONNECT_TIMEOUT).await {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(last: u8) -> IpAddr {
        IpAddr::from([127, 0, 0, last])
    }

    #[test]
    fn global_limit_is_enforced_across_different_ips() {
        let limiter = ConnectionLimiter::new();
        // 全局上限 3、单 IP 不限：跨不同 IP 合计也只能拿到 3 个
        let a = limiter.acquire(ip(1), 3, 100).expect("名额 1");
        let b = limiter.acquire(ip(2), 3, 100).expect("名额 2");
        let c = limiter.acquire(ip(3), 3, 100).expect("名额 3");
        assert!(
            limiter.acquire(ip(4), 3, 100).is_none(),
            "全局名额用尽必须拒绝"
        );
        drop(b);
        let d = limiter.acquire(ip(4), 3, 100).expect("归还后可再占");
        drop((a, c, d));
        assert!(
            limiter.acquire(ip(1), 3, 100).is_some(),
            "全部归还后名额恢复"
        );
    }

    #[test]
    fn per_ip_limit_is_independent_and_releases_at_zero() {
        let limiter = ConnectionLimiter::new();
        let a = limiter.acquire(ip(10), 100, 1).expect("IP 10 首个");
        assert!(
            limiter.acquire(ip(10), 100, 1).is_none(),
            "同 IP 超限必须拒绝"
        );
        let b = limiter.acquire(ip(11), 100, 1).expect("其他 IP 不受影响");
        drop(a);
        assert!(
            limiter.per_ip[ip_shard(ip(10))]
                .lock()
                .unwrap()
                .get(&ip(10))
                .is_none(),
            "计数归零应移除条目，避免表随来源增长"
        );
        assert!(limiter.acquire(ip(10), 100, 1).is_some());
        drop(b);
    }

    /// 并发抢占时全局在途连接数严格不超过 `max_global`（跨分片也不越界）
    #[test]
    fn concurrent_acquire_never_exceeds_global_limit() {
        let limiter = ConnectionLimiter::new();
        let live = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for thread in 0..8u8 {
            let limiter = Arc::clone(&limiter);
            let live = Arc::clone(&live);
            handles.push(std::thread::spawn(move || {
                let mut held = Vec::new();
                for round in 0..300u32 {
                    let addr = ip(thread * 16 + (round % 16) as u8);
                    if let Some(guard) = limiter.acquire(addr, 8, 4) {
                        let now = live.fetch_add(1, Ordering::SeqCst) + 1;
                        assert!(now <= 8, "全局在途连接数超过上限：{now}");
                        held.push(guard);
                    }
                    if held.len() >= 2 || round % 3 == 0 {
                        while let Some(guard) = held.pop() {
                            live.fetch_sub(1, Ordering::SeqCst);
                            drop(guard);
                        }
                    }
                }
                for guard in held {
                    live.fetch_sub(1, Ordering::SeqCst);
                    drop(guard);
                }
            }));
        }
        for handle in handles {
            handle.join().expect("线程不应 panic");
        }
        assert_eq!(live.load(Ordering::SeqCst), 0, "收尾后不应有残留占用");
    }

    #[test]
    fn concurrent_acquire_and_release_never_leaks_global_slots() {
        let limiter = ConnectionLimiter::new();
        let mut handles = Vec::new();
        for thread in 0..8u8 {
            let limiter = Arc::clone(&limiter);
            handles.push(std::thread::spawn(move || {
                for round in 0..200u32 {
                    // 每个线程轮换 16 个来源，尽量分散到不同分片
                    let addr = ip(thread * 16 + (round % 16) as u8);
                    if let Some(guard) = limiter.acquire(addr, 32, 4) {
                        drop(guard);
                    }
                }
            }));
        }
        for handle in handles {
            handle.join().expect("线程不应 panic");
        }
        // 并发收尾后全局计数归零、每 IP 条目也为空：32 个名额都能重新拿到
        let held: Vec<_> = (0..32u8)
            .map(|n| {
                limiter
                    .acquire(ip(200 + n), 32, 64)
                    .expect("并发归还后名额应全部恢复")
            })
            .collect();
        assert!(
            limiter.acquire(ip(250), 32, 64).is_none(),
            "全局上限仍必须严格生效"
        );
        drop(held);
    }
}

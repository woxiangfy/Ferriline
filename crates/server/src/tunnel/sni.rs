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

/// 一条 SNI 隧道的运行态（没有独立 listener，只有一个路由条目）
pub(super) struct SniRuntime {
    pub(super) port: u16,
    pub(super) host: String,
    pub(super) ctx: Arc<TunnelCtx>,
    pub(super) cancel: CancellationToken,
}

/// 一个 SNI 端口的路由表与监听
pub(super) struct SniPort {
    pub(super) cancel: CancellationToken,
    pub(super) routes: Routes,
    pub(super) unmatched: Arc<AtomicU64>,
}

impl Supervisor {
    /// SNI 分流：维护「一条隧道一个路由条目」与「一个端口一个 listener」
    ///
    /// 监听生命周期与运行态都归本模块：端口归路由表所有，多条隧道共享同一个
    /// listener，所以这里既没有 per-tunnel 的 accept 循环，也没有 per-tunnel 的
    /// 监听器可停——隧道增删改的是路由表，端口增删才动 listener。
    pub(super) async fn reconcile_sni(
        &self,
        rows: &[TunnelRow],
        names: &std::collections::HashMap<i64, ClientMeta>,
        denied_global: bool,
    ) -> Result<bool> {
        // SNI 隧道不走单条 listener，所以 `reconcile` 里那个 `changed` 标记覆盖不到它们。
        // 不单独返回一个标记，新建/删除 SNI 隧道就不会递增 revision、不会记快照、
        // 也不会推配置给在线客户端——客户端要等到重连才知道有新隧道。
        let mut structural = false;
        let sni_rows: Vec<&TunnelRow> = rows
            .iter()
            .filter(|row| row.enabled != 0 && row.kind == "sni")
            .collect();

        let mut wanted: HashMap<u16, HashMap<String, Arc<TunnelCtx>>> = HashMap::new();
        {
            let mut current = self.sni.lock().await;
            let alive: std::collections::HashSet<i64> = sni_rows.iter().map(|row| row.id).collect();
            let dropped: Vec<i64> = current
                .keys()
                .copied()
                .filter(|id| !alive.contains(id))
                .collect();
            for id in dropped {
                if let Some(runtime) = current.remove(&id) {
                    runtime.cancel.cancel();
                    structural = true;
                }
            }

            for row in &sni_rows {
                let port = row.public_port as u16;
                let host = row.sni_host.trim().to_ascii_lowercase();
                if host.is_empty() {
                    // 建隧道时已拦住，这里只防手工改库
                    continue;
                }
                let runtime = match current.get_mut(&row.id) {
                    Some(runtime) => {
                        if runtime.port != port || runtime.host != host {
                            structural = true;
                        }
                        runtime.port = port;
                        runtime.host = host.clone();
                        // SNI 隧道的策略变更同样要进快照（返回值只用于触发广播）
                        if runtime.ctx.policy.apply(
                            &row.allow_cidrs,
                            &row.deny_cidrs,
                            &row.allow_countries,
                            &row.deny_countries,
                            row.rate_kbps,
                            &row.proxy_proto,
                        ) {
                            structural = true;
                        }
                        // SNI 隧道共用端口 listener，但并发上限仍按隧道各算一份
                        let next_limit = row.max_conns.max(0) as usize;
                        if runtime.ctx.max_conns.load(Ordering::Relaxed) != next_limit {
                            runtime.ctx.max_conns.store(next_limit, Ordering::Relaxed);
                            structural = true;
                        }
                        // 拒绝入表开关同样要在这里对齐：漏掉这一处，SNI 隧道的开关要等它
                        // 被重建（端口/域名变更）才生效
                        if runtime.ctx.reject_log.align(row.log_denied, denied_global) {
                            structural = true;
                        }
                        // 本机 SNI 隧道：目标由服务端自己连，改目标必须就地换掉，
                        // 否则会一直往旧地址转发（普通隧道由客户端拿新配置解决）
                        if runtime.ctx.local {
                            let next = (row.target_host.clone(), row.target_port as u16);
                            let moved = {
                                let mut guard = runtime
                                    .ctx
                                    .target
                                    .write()
                                    .unwrap_or_else(|err| err.into_inner());
                                if *guard == next {
                                    false
                                } else {
                                    *guard = next;
                                    true
                                }
                            };
                            if moved {
                                runtime.ctx.health.reset();
                                structural = true;
                            }
                        }
                        runtime
                    }
                    None => {
                        let policy = Arc::new(SourcePolicy::new(
                            self.security.global_geo(),
                            &row.allow_cidrs,
                            &row.deny_cidrs,
                            &row.allow_countries,
                            &row.deny_countries,
                            row.rate_kbps,
                            &row.proxy_proto,
                        ));
                        let cancel = self.cancel.child_token();
                        let meta = meta_of(names, row.client_id);
                        let ctx = Arc::new(self.tunnel_ctx(CtxParts {
                            row,
                            client_name: meta.name,
                            local: meta.local,
                            counters: Arc::new(TunnelCounters::default()),
                            rate: Arc::new(AcceptRate::new()),
                            policy,
                            health: Arc::new(health::HealthCell::default()),
                            target: Arc::new(StdRwLock::new((
                                row.target_host.clone(),
                                row.target_port as u16,
                            ))),
                            limit: Arc::new(std::sync::atomic::AtomicUsize::new(
                                row.max_conns.max(0) as usize,
                            )),
                            reject_log: Arc::new(super::reject::RejectLog::new(
                                row.log_denied,
                                denied_global,
                            )),
                            cancel: cancel.clone(),
                        }));
                        structural = true;
                        current.entry(row.id).or_insert(SniRuntime {
                            port,
                            host: host.clone(),
                            ctx,
                            cancel,
                        })
                    }
                };
                wanted
                    .entry(port)
                    .or_default()
                    .insert(host.clone(), Arc::clone(&runtime.ctx));
            }
        }

        let mut ports = self.sni_ports.lock().await;
        let keep: std::collections::HashSet<u16> = wanted.keys().copied().collect();
        let stale: Vec<u16> = ports
            .keys()
            .copied()
            .filter(|port| !keep.contains(port))
            .collect();
        for port in stale {
            if let Some(entry) = ports.remove(&port) {
                entry.cancel.cancel();
                structural = true;
                tracing::info!(port, "SNI 端口已停止监听（该端口已无隧道）");
            }
        }
        for (port, table) in wanted {
            match ports.get_mut(&port) {
                Some(entry) => {
                    *entry.routes.write().unwrap_or_else(|err| err.into_inner()) = table;
                }
                None => {
                    let bind = format!("0.0.0.0:{port}");
                    match bind_listener(&bind) {
                        Ok(listener) => {
                            let routes: Routes = Arc::new(StdRwLock::new(table));
                            let unmatched = Arc::new(AtomicU64::new(0));
                            let cancel = self.cancel.child_token();
                            tokio::spawn(accept_loop(
                                port,
                                Arc::clone(&routes),
                                Arc::clone(&unmatched),
                                listener,
                                cancel.clone(),
                            ));
                            ports.insert(
                                port,
                                SniPort {
                                    cancel,
                                    routes,
                                    unmatched,
                                },
                            );
                        }
                        Err(err) => {
                            let message = format!("绑定 {bind} 失败: {err}");
                            for row in sni_rows.iter().filter(|row| row.public_port as u16 == port)
                            {
                                if row.state != "error"
                                    || row.last_error.as_deref() != Some(message.as_str())
                                {
                                    self.store
                                        .set_tunnel_state(row.id, "error", Some(&message))
                                        .await?;
                                    tracing::warn!(
                                        tunnel_id = row.id,
                                        tunnel = %row.name,
                                        "SNI 端口不可用: {message}"
                                    );
                                }
                            }
                            continue;
                        }
                    }
                }
            }
            for row in sni_rows.iter().filter(|row| row.public_port as u16 == port) {
                if row.state != "running" {
                    self.store.set_tunnel_state(row.id, "running", None).await?;
                }
            }
        }
        Ok(structural)
    }
}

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

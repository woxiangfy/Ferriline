//! 域名隧道分流：一条公网端口按「域名」分给多条隧道（HTTPS 取 SNI、HTTP 取 Host）。
//!
//! 与其它隧道最大的不同是**监听不归隧道所有**：端口归「路由表」所有，多条隧道共享
//! 同一个 listener。因此这里没有 per-tunnel 的 accept 循环，只有 per-port 的。
//!
//! 只 sniff 首段流量，从不终结 TLS / HTTP：命中后字节原样转给客户端，证书与密钥始终
//! 在客户端侧（这样才不需要证书生命周期管理）。判定语义见
//! `docs/implementation-plan/19-domain-tunnel.md`：
//! - 首字节 `0x16` 走 TLS（解析 ClientHello 的 SNI），其余按 HTTP/1.x 解析 `Host`；
//! - 域名命中后再按该隧道的 `protocol`（tls / http / both）过滤协议；
//! - 未命中（无隧道归属）只计 `frl_sni_unmatched_total`；协议不符按隧道计
//!   `reason="protocol"` 并受拒绝入表开关控制。

use super::*;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::RwLock as StdRwLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Result;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
// 显式引入 tokio 的 Instant：`use super::*` 带进来的是 std 的，不能用于 `timeout_at`
use tokio::time::{Instant, timeout_at};

/// TLS handshake record 的唯一首字节
const BYTE_TLS_HANDSHAKE: u8 = 0x16;
/// 首字节分流与 TLS ClientHello 的初始 peek 缓冲区大小：带 SNI 通常在 200~700 字节，
/// 4 KiB 覆盖常见客户端；记录头声明更长时按需扩到 [`MAX_PEEK_BUF`]
const PEEK_BUF: usize = 4 * 1024;
/// peek 缓冲上限：HTTP/1.x 请求头与超长 TLS ClientHello（后量子混合密钥交换已让
/// ClientHello 涨到 ~1.7 KB）共用，头/记录超过 4 KiB 才扩到这里，仍不够按无匹配处理
const MAX_PEEK_BUF: usize = 8 * 1024;
/// 每个域名端口同时处于「解析阶段」（首字节已到、尚未完成域名判定）的连接上限
///
/// 解析通常毫秒级；名额在首字节可读之后才取，只连不发的空闲连接不再占它。
/// 超限立即断开（立即关闭并计 `frl_sni_sniff_limited_total`）。
const SNIFF_MAX_INFLIGHT: usize = 1024;
/// 每个域名端口同时等待首字节的连接上限（独立于解析名额）
///
/// 空闲连接（只连不发）在这一阶段只占 fd + 一个任务，超时或断开即释放；
/// 单独设闸门防止海量空连接耗尽 fd，同时不挤占合法连接的解析名额。
const FIRST_BYTE_MAX_INFLIGHT: usize = 2048;
/// 等首字节的超时（比解析阶段短）：正常客户端连上后立刻发 ClientHello / 请求行
const FIRST_BYTE_TIMEOUT: Duration = Duration::from_secs(2);
/// 首字节到达后整段解析的总超时：慢速攻击靠这个兜住，正常客户端是毫秒级
const PARSE_TIMEOUT: Duration = Duration::from_secs(3);
/// 缓冲暂未增长时的首轮等待：分片到达（如跨两段的 ClientHello）要尽快被看到
const PEEK_RETRY_INITIAL: Duration = Duration::from_millis(1);
/// 等待退避上限：慢连接最长会等到 3 s，封顶避免高频轮询烧 CPU
const PEEK_RETRY_MAX: Duration = Duration::from_millis(20);

/// 域名隧道接受的协议口径（DB `tunnels.protocol`）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Protocol {
    /// 只接受 HTTPS（按 SNI）
    Tls,
    /// 只接受明文 HTTP/1.x（按 Host）
    Http,
    /// 两者都接受
    Both,
}

impl Protocol {
    /// DB 值 → 运行态；非法/未知值按 `tls` 处理（store 已拦住写入，这里防手工改库）
    fn from_db(value: &str) -> Self {
        match value.trim() {
            "http" => Self::Http,
            "both" => Self::Both,
            _ => Self::Tls,
        }
    }

    /// 该隧道是否接受这种线上协议
    fn accepts(self, wire: WireProto) -> bool {
        matches!(
            (self, wire),
            (Self::Both, _) | (Self::Tls, WireProto::Tls) | (Self::Http, WireProto::Http)
        )
    }
}

/// 连接实际呈现的协议（由首字节分流得出）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WireProto {
    Tls,
    Http,
}

/// 路由条目：隧道上下文 + 该域名接受的协议
///
/// 泛型只为单测能塞一个轻量 payload；生产类型是 `Route<Arc<TunnelCtx>>`。
#[derive(Debug)]
pub(super) struct Route<T> {
    pub(super) ctx: T,
    pub(super) protocol: Protocol,
}

/// 一个端口的路由表（host → 路由条目）
pub(super) type Routes = Arc<StdRwLock<HashMap<String, Route<Arc<TunnelCtx>>>>>;

/// 查表结论（纯函数 [`route_lookup`] 的返回）
#[derive(Debug)]
pub(super) enum RouteVerdict<'a, T> {
    /// 域名命中且协议允许
    Hit(&'a Route<T>),
    /// 域名命中但该隧道的 `protocol` 不接受此协议
    ProtocolDenied(&'a Route<T>),
    /// 域名解析失败或路由表里没有该域名
    Unmatched,
}

/// 路由判定（纯函数，不依赖 socket）：查表 + 协议过滤
///
/// 调用方负责把 `host` 归一化（小写、去尾点）；`None` 表示没解析出域名。
fn route_lookup<'a, T>(
    routes: &'a HashMap<String, Route<T>>,
    host: Option<&str>,
    wire: WireProto,
) -> RouteVerdict<'a, T> {
    let Some(route) = host.and_then(|host| routes.get(host)) else {
        return RouteVerdict::Unmatched;
    };
    if route.protocol.accepts(wire) {
        RouteVerdict::Hit(route)
    } else {
        RouteVerdict::ProtocolDenied(route)
    }
}

/// 一条域名隧道的运行态（没有独立 listener，只有一个路由条目）
pub(super) struct SniRuntime {
    pub(super) port: u16,
    pub(super) host: String,
    pub(super) protocol: Protocol,
    pub(super) ctx: Arc<TunnelCtx>,
}

/// 一个域名端口的共享部件（accept 循环与每条连接共用）
#[derive(Clone)]
pub(super) struct PortShared {
    pub(super) routes: Routes,
    /// 没有匹配路由的连接数（汇总为 `frl_sni_unmatched_total`）
    pub(super) unmatched: Arc<AtomicU64>,
    /// 解析阶段并发名额（首字节可读后取，完成域名判定即释放）
    pub(super) sniff: Arc<Semaphore>,
    /// 因首字节等待 / 解析阶段并发达到上限被立即断开的连接数
    /// （`frl_sni_sniff_limited_total`）
    pub(super) sniff_limited: Arc<AtomicU64>,
    /// 首字节等待阶段名额（先取它，首字节可读后释放）
    pub(super) first_byte: Arc<Semaphore>,
    /// 全局安全策略（嗅探前快路径：全局国家名单直接拒绝来源）
    pub(super) security: Arc<Security>,
    /// 数据面国家库（全局快路径需要查 ISO 码）
    pub(super) geo: Arc<crate::geo::GeoStore>,
}

impl PortShared {
    /// 嗅探前快路径：全局国家名单直接拒绝的来源不占名额、不做嗅探
    ///
    /// 只看全局规则（隧道级规则要等域名命中才能判）；全局规则未配置（两列都空）时
    /// 一次 `is_open` 判断即返回，不查库。判定语义与 per-tunnel 的 `country_gate`
    /// 同源：全局是下限，全局拒绝的来源任何隧道都放不进去。
    fn global_denied(&self, ip: IpAddr) -> bool {
        let rule = self.security.global_geo().rule();
        if rule.is_open() {
            return false;
        }
        !rule.decide(self.geo.classify(ip))
    }
}

/// 一个域名端口的路由表与监听
pub(super) struct SniPort {
    pub(super) cancel: CancellationToken,
    pub(super) shared: PortShared,
}

impl Supervisor {
    /// 域名分流：维护「一条隧道一个路由条目」与「一个端口一个 listener」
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

        let mut wanted: HashMap<u16, HashMap<String, Route<Arc<TunnelCtx>>>> = HashMap::new();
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
                    runtime.ctx.shared.cancel.cancel();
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
                let protocol = Protocol::from_db(&row.protocol);
                let runtime = match current.get_mut(&row.id) {
                    Some(runtime) => {
                        // 协议变化只影响路由过滤，但必须落快照/递增 revision（structural）
                        if runtime.port != port
                            || runtime.host != host
                            || runtime.protocol != protocol
                        {
                            structural = true;
                        }
                        runtime.port = port;
                        runtime.host = host.clone();
                        runtime.protocol = protocol;
                        // 策略变更同样要进快照（返回值只用于触发广播）
                        if runtime.ctx.shared.policy.apply(
                            &row.allow_cidrs,
                            &row.deny_cidrs,
                            &row.allow_countries,
                            &row.deny_countries,
                            row.rate_kbps,
                            &row.proxy_proto,
                        ) {
                            structural = true;
                        }
                        // 域名隧道共用端口 listener，但并发上限仍按隧道各算一份
                        let next_limit = row.max_conns.max(0) as usize;
                        if runtime.ctx.shared.max_conns.load(Ordering::Relaxed) != next_limit {
                            runtime
                                .ctx
                                .shared
                                .max_conns
                                .store(next_limit, Ordering::Relaxed);
                            structural = true;
                        }
                        // 拒绝入表开关同样要在这里对齐：漏掉这一处，域名隧道的开关要等它
                        // 被重建（端口/域名变更）才生效
                        if runtime
                            .ctx
                            .shared
                            .reject_log
                            .align(row.log_denied, denied_global)
                        {
                            structural = true;
                        }
                        // 本机域名隧道：目标由服务端自己连，改目标必须就地换掉，
                        // 否则会一直往旧地址转发（普通隧道由客户端拿新配置解决）
                        if runtime.ctx.shared.local {
                            let next = (row.target_host.clone(), row.target_port as u16);
                            let moved = {
                                let mut guard = runtime
                                    .ctx
                                    .shared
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
                                runtime.ctx.shared.health.reset();
                                structural = true;
                            }
                        }
                        runtime
                    }
                    None => {
                        let meta = meta_of(names, row.client_id);
                        let shared = self.shared_of(row, &meta, denied_global);
                        let ctx = Arc::new(self.tunnel_ctx(&shared));
                        structural = true;
                        current.entry(row.id).or_insert(SniRuntime {
                            port,
                            host: host.clone(),
                            protocol,
                            ctx,
                        })
                    }
                };
                wanted.entry(port).or_default().insert(
                    host.clone(),
                    Route {
                        ctx: Arc::clone(&runtime.ctx),
                        protocol: runtime.protocol,
                    },
                );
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
                tracing::info!(port, "域名端口已停止监听（该端口已无隧道）");
            }
        }
        for (port, table) in wanted {
            match ports.get_mut(&port) {
                Some(entry) => {
                    *entry
                        .shared
                        .routes
                        .write()
                        .unwrap_or_else(|err| err.into_inner()) = table;
                }
                None => {
                    match crate::bind::bind_tunnel_tcp(port) {
                        Ok(listener) => {
                            let shared = PortShared {
                                routes: Arc::new(StdRwLock::new(table)),
                                unmatched: Arc::new(AtomicU64::new(0)),
                                sniff: Arc::new(Semaphore::new(SNIFF_MAX_INFLIGHT)),
                                sniff_limited: Arc::new(AtomicU64::new(0)),
                                first_byte: Arc::new(Semaphore::new(FIRST_BYTE_MAX_INFLIGHT)),
                                security: Arc::clone(&self.security),
                                geo: Arc::clone(&self.geo),
                            };
                            let cancel = self.cancel.child_token();
                            // 崩溃能自愈：panic 后按退避重建该端口监听，并计入
                            // frl_tunnel_restarts_total
                            spawn_port_accept(port, shared.clone(), listener, cancel.clone());
                            ports.insert(port, SniPort { cancel, shared });
                        }
                        Err(err) => {
                            let message = err.to_string();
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
                                        "域名端口不可用: {message}"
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

/// 起一条「崩溃能自愈」的域名端口 accept 任务
///
/// 一个域名端口由多条隧道共享；这里的监管粒度是**端口**（重建时按同一端口重新
/// bind，保留同一份路由表 `PortShared`）。panic 或未取消自行退出按退避重建并计入
/// `frl_tunnel_restarts_total`；bind 失败继续退避重试、不算重建。
fn spawn_port_accept(
    port: u16,
    shared: PortShared,
    listener: TcpListener,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        // 第一次用 ensure_ports 里已经 bind 好的监听，之后的重建自己重新 bind
        let mut pending = Some(listener);
        let scope = crate::tunnel::supervise::Scope::Port(port);
        let restarts =
            crate::tunnel::supervise::supervise(&cancel, scope, "域名端口 accept 循环", {
                let shared = shared.clone();
                let cancel = cancel.clone();
                move || {
                    let shared = shared.clone();
                    let cancel = cancel.clone();
                    let bound = pending.take();
                    async move {
                        let listener = match bound {
                            Some(listener) => Some(listener),
                            None => match crate::bind::bind_tunnel_tcp(port) {
                                Ok(listener) => {
                                    tracing::info!(port, "域名端口监听已重建");
                                    Some(listener)
                                }
                                Err(err) => {
                                    tracing::debug!(
                                        port,
                                        error = %err,
                                        "重建域名端口监听失败，退避后重试"
                                    );
                                    None
                                }
                            },
                        };
                        match listener {
                            Some(listener) => {
                                accept_loop(port, shared, listener, cancel).await;
                                true
                            }
                            None => false,
                        }
                    }
                }
            })
            .await;
        crate::tunnel::supervise::log_summary(scope, "域名端口 accept 循环", restarts);
    });
}

pub(super) async fn accept_loop(
    port: u16,
    shared: PortShared,
    listener: TcpListener,
    cancel: CancellationToken,
) {
    tracing::info!(port, "域名分流端口已监听");
    loop {
        let accepted = tokio::select! {
            _ = cancel.cancelled() => break,
            result = listener.accept() => result,
        };
        let (socket, peer) = match accepted {
            Ok(pair) => pair,
            Err(err) => {
                tracing::warn!(port, error = %err, "域名端口 accept 失败");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        // 双栈监听下 IPv4 访客以 `::ffff:a.b.c.d` 出现：入口归一成 v4，与旧行为一致
        let peer = crate::bind::canonical_peer(peer);
        let shared = shared.clone();
        tokio::spawn(async move {
            if let Err(err) = handle(port, shared, socket, peer).await {
                tracing::debug!(port, %peer, error = %err, "域名隧道连接结束");
            }
        });
    }
    tracing::info!(port, "域名分流端口已停止");
}

async fn handle(port: u16, shared: PortShared, socket: TcpStream, peer: SocketAddr) -> Result<()> {
    // 嗅探前快路径：全局国家名单直接拒绝的来源不占任何名额（也不嗅探）。
    // 判定语义与 per-tunnel 的 `country_gate` 一致（全局是下限），指标口径同理
    if shared.global_denied(peer.ip()) {
        crate::metrics::geo_denied_inc();
        crate::metrics::geo_global_denied_inc();
        tracing::debug!(port, %peer, "来源被全局国家名单拒绝（嗅探前快路径），已立即断开");
        return Ok(());
    }
    // 等首字节：独立名额 + 更短超时。只连不发的空闲连接不占解析名额，
    // 到点即释放（旧实现先占 sniff 名额再等 3 s，1024 条空连接就能让整端口 sniff_limited）
    let first_permit = match Arc::clone(&shared.first_byte).try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            shared.sniff_limited.fetch_add(1, Ordering::Relaxed);
            tracing::debug!(port, %peer, "首字节等待并发已达上限，已立即断开");
            return Ok(());
        }
    };
    let ready = wait_first_byte(&socket, Instant::now() + FIRST_BYTE_TIMEOUT).await?;
    drop(first_permit);
    if !ready {
        return Ok(());
    }
    // 首字节已可读才取解析名额：名额只覆盖毫秒级的解析阶段
    let permit = match Arc::clone(&shared.sniff).try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            shared.sniff_limited.fetch_add(1, Ordering::Relaxed);
            tracing::debug!(port, %peer, "域名嗅探并发已达上限，已立即断开");
            return Ok(());
        }
    };
    // 一次 peek 同时拿到首字节与域名；解析器返回值已归一化（小写、去尾点），可直接查表
    let sniffed = sniff_after_first_byte(&socket, Instant::now() + PARSE_TIMEOUT).await?;
    // 域名判定结束即归还名额：后续慢流量由转发与既有隧道级闸门负责
    drop(permit);
    let Some((wire, raw_host)) = sniffed else {
        return Ok(());
    };
    let routes = &shared.routes;
    let unmatched = &shared.unmatched;
    let host = raw_host.as_deref();
    let (hit, denied) = {
        let table = routes.read().unwrap_or_else(|err| err.into_inner());
        match route_lookup(&table, host, wire) {
            RouteVerdict::Hit(route) => (Some(Arc::clone(&route.ctx)), None),
            RouteVerdict::ProtocolDenied(route) => (None, Some(Arc::clone(&route.ctx))),
            RouteVerdict::Unmatched => (None, None),
        }
    };
    if let Some(ctx) = denied {
        // 协议不符：域名命中有隧道归属 → 按该隧道计丢弃并按拒绝入表三态决定是否落库
        ctx.shared.counters.drop_inc(DropReason::Protocol);
        if let Some(text) = ctx
            .shared
            .reject_log
            .note(RejectKey::Protocol, crate::store::now_ms())
        {
            ctx.shared
                .connlog
                .record(super::tcp::denied_entry(&ctx, peer, text));
        }
        tracing::debug!(
            tunnel_id = ctx.shared.tunnel_id,
            port,
            %peer,
            domain = host.unwrap_or("-"),
            "域名已命中但该隧道不接受此协议，已断开"
        );
        return Ok(());
    }
    let Some(ctx) = hit else {
        unmatched.fetch_add(1, Ordering::Relaxed);
        tracing::debug!(
            port,
            %peer,
            domain = host.unwrap_or("-"),
            "没有匹配的域名路由，已断开"
        );
        return Ok(());
    };
    // 接入闸门与普通隧道共用：端口虽然归路由表，来源限制/限速/目标健康仍然属于
    // 「这条隧道」。漏掉这一步，域名隧道的 allow_cidrs 会静默失效（复审 R1）。
    let Some(slot) = super::tcp::admit(&ctx, peer) else {
        return Ok(());
    };
    socket.set_nodelay(true).ok();
    super::tcp::forward(&ctx, socket, peer, slot).await
}

/// 等首字节真正到达：独立超时，只用 1 字节栈上探针 peek（不分配 4 KiB 缓冲）
///
/// 仅等 `readable()` 不够：就绪通知可能早于数据真正可读（Windows 上尤甚），那样
/// 首字节还没到就会把解析名额占掉。这里用 `peek` 探到首个字节才返回 `true`。
/// 首字节还没到就超时 / 断开 → 返回 `false`（与「连接上没有字节」同口径，不计未命中）
async fn wait_first_byte(socket: &TcpStream, deadline: Instant) -> Result<bool> {
    let mut probe = [0u8; 1];
    let mut delay = PEEK_RETRY_INITIAL;
    loop {
        if Instant::now() >= deadline {
            return Ok(false);
        }
        match timeout_at(deadline, socket.peek(&mut probe)).await {
            Ok(Ok(0)) => return Ok(false),
            Ok(Ok(_)) => return Ok(true),
            Ok(Err(err)) if err.kind() == std::io::ErrorKind::WouldBlock => {
                if !wait_backoff(deadline, &mut delay).await {
                    return Ok(false);
                }
            }
            Ok(Err(err)) => return Err(err.into()),
            Err(_) => return Ok(false),
        }
    }
}

/// 取连接呈现的协议与归一化域名：只 peek，不消费字节
///
/// 首字节已可读后（由 [`wait_first_byte`] 保证，此时才分配缓冲）一次性 peek 进缓冲
/// 并按首字节分流：`0x16` 按 TLS 等 ClientHello 的 SNI（先 4 KiB，记录声明超长按需
/// 扩到 8 KiB），其余按 HTTP/1.x 等 `\r\n\r\n` 取 `Host`（先用 4 KiB，头超 4 KiB
/// 才扩到 8 KiB）。总时限由 `deadline` 兜住。
///
/// 分片到达必须允许「分多次到齐」：ClientHello 完全可能跨多个 TCP 段（Chrome 的后量子
/// 混合密钥交换已经让 ClientHello 涨到 ~1.7 KB，MSS 1460 时天然拆两段）。续读的边界由
/// 记录头/头结束符给出，不会因为对端慢而无限阻塞。
///
/// 缓冲暂未增长时按 1→2→4→…→20 ms 退避等待（旧实现固定 5 ms 轮询，慢连接 3 s 内
/// 会醒约 600 次）；且只有出现新字节（`progressed`）才重新解析/扫描，同一缓冲反复
/// peek 时不重复做全量工作。
async fn sniff_after_first_byte(
    socket: &TcpStream,
    deadline: Instant,
) -> Result<Option<(WireProto, Option<String>)>> {
    let mut buf = vec![0u8; PEEK_BUF];
    let mut read = 0usize;
    let mut wire: Option<WireProto> = None;
    let mut delay = PEEK_RETRY_INITIAL;
    loop {
        if Instant::now() >= deadline {
            break;
        }
        let n = match timeout_at(deadline, socket.peek(&mut buf)).await {
            Ok(Ok(n)) => n,
            // 就绪通知可能早于数据真正可读：按「暂未增长」走退避等待
            Ok(Err(err)) if err.kind() == std::io::ErrorKind::WouldBlock => {
                if !wait_backoff(deadline, &mut delay).await {
                    break;
                }
                continue;
            }
            Ok(Err(err)) => return Err(err.into()),
            Err(_) => break,
        };
        if n == 0 {
            return Ok(None);
        }
        let progressed = n > read;
        read = read.max(n);
        let current = *wire.get_or_insert_with(|| {
            if buf[0] == BYTE_TLS_HANDSHAKE {
                WireProto::Tls
            } else {
                WireProto::Http
            }
        });
        match current {
            WireProto::Tls => {
                // 只有新字节到达才重新解析；同一缓冲反复 peek 时不重复扫
                if progressed && let Some(name) = frl_proto::sni::server_name(&buf[..read]) {
                    return Ok(Some((WireProto::Tls, Some(name))));
                }
                // 只等「同一条 record」读完；缓冲已满但记录声明更长时按需扩到上限
                // （后量子混合 ClientHello 等超长握手），仍读不下或不完整就按已读判断
                match frl_proto::sni::record_len(&buf[..read]) {
                    Some(total) if total > read && read < buf.len() => {}
                    Some(total)
                        if total > read && read >= buf.len() && buf.len() < MAX_PEEK_BUF =>
                    {
                        buf.resize(total.min(MAX_PEEK_BUF), 0);
                    }
                    _ => {
                        let name = frl_proto::sni::server_name(&buf[..read]);
                        return Ok(Some((WireProto::Tls, name)));
                    }
                }
            }
            WireProto::Http => {
                if progressed && let Some(end) = frl_proto::http::header_end(&buf[..read]) {
                    let host = frl_proto::http::parse_host_at(&buf[..read], end);
                    return Ok(Some((WireProto::Http, host)));
                }
                if read >= buf.len() {
                    if buf.len() < MAX_PEEK_BUF {
                        // 头超过 4 KiB：扩到 8 KiB 再读（只有大 Header 请求才会走到）
                        buf.resize(MAX_PEEK_BUF, 0);
                        continue;
                    }
                    return Ok(Some((WireProto::Http, None)));
                }
            }
        }
        if !progressed && !wait_backoff(deadline, &mut delay).await {
            break;
        }
    }
    // 超时：用已读到的字节做最终判断（与旧口径一致：TLS 解析一次，HTTP 未到齐即 None）
    let Some(wire) = wire else {
        return Ok(None);
    };
    let host = match wire {
        WireProto::Tls => frl_proto::sni::server_name(&buf[..read]),
        WireProto::Http => frl_proto::http::header_end(&buf[..read])
            .and_then(|end| frl_proto::http::parse_host_at(&buf[..read], end)),
    };
    Ok(Some((wire, host)))
}

/// 缓冲暂未增长时的退避等待；到截止时间返回 `false`（调用方结束循环）
async fn wait_backoff(deadline: Instant, delay: &mut Duration) -> bool {
    let now = Instant::now();
    if now >= deadline {
        return false;
    }
    tokio::time::sleep((*delay).min(deadline - now)).await;
    *delay = (*delay * 2).min(PEEK_RETRY_MAX);
    true
}

/// 完整嗅探（测试入口）：等首字节 + 解析，总时限由 `deadline` 兜住
#[cfg(test)]
async fn sniff_host(
    socket: &TcpStream,
    deadline: Instant,
) -> Result<Option<(WireProto, Option<String>)>> {
    if !wait_first_byte(socket, deadline).await? {
        return Ok(None);
    }
    sniff_after_first_byte(socket, deadline).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_security() -> Security {
        Security::new(
            crate::security::Preset::Balanced,
            crate::security::Preset::Balanced.baseline(),
            crate::security::Patch::default(),
            false,
            false,
        )
    }

    fn test_geo(tag: &str) -> crate::geo::GeoStore {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "frl-geo-sni-{}-{}-{}",
            std::process::id(),
            tag,
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        crate::geo::GeoStore::new(dir)
    }

    fn table() -> HashMap<String, Route<&'static str>> {
        let mut routes = HashMap::new();
        routes.insert(
            "tls.example.com".to_string(),
            Route {
                ctx: "tls",
                protocol: Protocol::Tls,
            },
        );
        routes.insert(
            "http.example.com".to_string(),
            Route {
                ctx: "http",
                protocol: Protocol::Http,
            },
        );
        routes.insert(
            "both.example.com".to_string(),
            Route {
                ctx: "both",
                protocol: Protocol::Both,
            },
        );
        routes
    }

    #[test]
    fn lookup_hits_and_filters_protocol() {
        let routes = table();
        // 命中 + 协议允许
        match route_lookup(&routes, Some("tls.example.com"), WireProto::Tls) {
            RouteVerdict::Hit(route) => assert_eq!(route.ctx, "tls"),
            other => panic!("应命中 tls 隧道: {other:?}"),
        }
        match route_lookup(&routes, Some("http.example.com"), WireProto::Http) {
            RouteVerdict::Hit(route) => assert_eq!(route.ctx, "http"),
            other => panic!("应命中 http 隧道: {other:?}"),
        }
        // both 两种协议都放行
        assert!(matches!(
            route_lookup(&routes, Some("both.example.com"), WireProto::Tls),
            RouteVerdict::Hit(route) if route.ctx == "both"
        ));
        assert!(matches!(
            route_lookup(&routes, Some("both.example.com"), WireProto::Http),
            RouteVerdict::Hit(route) if route.ctx == "both"
        ));
    }

    #[test]
    fn lookup_unmatched_and_protocol_mismatch() {
        let routes = table();
        // 未命中：域名不存在或没解析出域名
        assert!(matches!(
            route_lookup(&routes, Some("nobody.example.com"), WireProto::Tls),
            RouteVerdict::Unmatched
        ));
        assert!(matches!(
            route_lookup(&routes, None, WireProto::Http),
            RouteVerdict::Unmatched
        ));
        // 协议不符：命中隧道但 protocol 不允许
        assert!(matches!(
            route_lookup(&routes, Some("tls.example.com"), WireProto::Http),
            RouteVerdict::ProtocolDenied(route) if route.ctx == "tls"
        ));
        assert!(matches!(
            route_lookup(&routes, Some("http.example.com"), WireProto::Tls),
            RouteVerdict::ProtocolDenied(route) if route.ctx == "http"
        ));
    }

    #[test]
    fn db_protocol_values_map_to_runtime() {
        assert_eq!(Protocol::from_db("tls"), Protocol::Tls);
        assert_eq!(Protocol::from_db("http"), Protocol::Http);
        assert_eq!(Protocol::from_db("both"), Protocol::Both);
        // 手工改库写成未知值：按 tls（行为与升级前一致）
        assert_eq!(Protocol::from_db("bogus"), Protocol::Tls);
        assert_eq!(Protocol::from_db(""), Protocol::Tls);
    }

    #[test]
    fn parser_output_is_normalized_for_lookup() {
        // 路由表键小写且无尾点；解析器返回值直接可用于查表（handle 不再二次归一化）
        let http = b"GET / HTTP/1.1\r\nHost: HTTP.Example.COM.:8080\r\n\r\n";
        let host = frl_proto::http::parse_host(http).expect("应解析出 Host");
        assert_eq!(host, "http.example.com");
        let routes = table();
        assert!(matches!(
            route_lookup(&routes, Some(host.as_str()), WireProto::Http),
            RouteVerdict::Hit(route) if route.ctx == "http"
        ));
    }

    /// 分两段到达的 HTTP 头：第一段没有 `\r\n\r\n` 必须等到第二段，不能把第一段当未命中
    #[tokio::test]
    async fn sniff_waits_for_split_http_header() {
        use tokio::io::AsyncWriteExt;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let client = tokio::spawn(async move {
            let mut stream = TcpStream::connect(addr).await.expect("connect");
            stream
                .write_all(b"GET / HTTP/1.1\r\nHost: Split.Example.com\r\n")
                .await
                .expect("write part1");
            tokio::time::sleep(Duration::from_millis(30)).await;
            stream.write_all(b"\r\n").await.expect("write part2");
            stream
        });
        let (server, _) = listener.accept().await.expect("accept");
        let (wire, host) = sniff_host(&server, Instant::now() + PARSE_TIMEOUT)
            .await
            .expect("sniff")
            .expect("首字节已到");
        assert!(matches!(wire, WireProto::Http));
        assert_eq!(host.as_deref(), Some("split.example.com"));
        drop(server);
        drop(client.await.expect("client task"));
    }

    /// 满 4 KiB 且不含 `\r\n\r\n`：缓冲可读时 peek 立即就绪，仍须在 deadline 收口（防自旋挂死）
    #[tokio::test]
    async fn sniff_incomplete_header_closes_at_deadline() {
        use tokio::io::AsyncWriteExt;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let client = tokio::spawn(async move {
            let mut stream = TcpStream::connect(addr).await.expect("connect");
            stream.write_all(&[b'x'; PEEK_BUF]).await.expect("write");
            stream
        });
        let (server, _) = listener.accept().await.expect("accept");
        let started = Instant::now();
        let (wire, host) = sniff_host(&server, started + Duration::from_millis(150))
            .await
            .expect("sniff")
            .expect("首字节已到");
        assert!(matches!(wire, WireProto::Http));
        assert_eq!(host, None);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "应在 150ms deadline 收口，而不是挂住"
        );
        drop(server);
        drop(client.await.expect("client task"));
    }

    /// 构造一条声明指定长度的 handshake record（负载内容不保证合法，只用于验证等待/扩容）
    fn tls_record_with_len(payload_len: usize) -> Vec<u8> {
        let mut record = vec![0u8; 5 + payload_len];
        record[0] = BYTE_TLS_HANDSHAKE;
        record[1] = 0x03;
        record[2] = 0x01;
        record[3..5].copy_from_slice(&(payload_len as u16).to_be_bytes());
        record
    }

    /// TLS 记录声明超过 4 KiB：4 KiB 处不得提前判「无匹配」，应扩容并等整条记录读完
    #[tokio::test]
    async fn sniff_tls_expands_for_long_record() {
        use tokio::io::AsyncWriteExt;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let record = tls_record_with_len(6000);
        let client = tokio::spawn(async move {
            let mut stream = TcpStream::connect(addr).await.expect("connect");
            stream
                .write_all(&record[..PEEK_BUF])
                .await
                .expect("write part1");
            tokio::time::sleep(Duration::from_millis(60)).await;
            stream
                .write_all(&record[PEEK_BUF..])
                .await
                .expect("write part2");
            stream
        });
        let (server, _) = listener.accept().await.expect("accept");
        let started = Instant::now();
        let (wire, host) = sniff_host(&server, started + PARSE_TIMEOUT)
            .await
            .expect("sniff")
            .expect("首字节已到");
        assert!(matches!(wire, WireProto::Tls));
        assert_eq!(host, None);
        assert!(
            started.elapsed() >= Duration::from_millis(50),
            "4 KiB 处不得提前收口，应等扩容后的记录读完"
        );
        drop(server);
        drop(client.await.expect("client task"));
    }

    /// 记录声明远超 8 KiB 上限：扩到上限后按已读判断收口，不能无限等
    #[tokio::test]
    async fn sniff_tls_stops_expanding_at_max_buf() {
        use tokio::io::AsyncWriteExt;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let record = tls_record_with_len(12_000);
        let client = tokio::spawn(async move {
            let mut stream = TcpStream::connect(addr).await.expect("connect");
            stream
                .write_all(&record[..PEEK_BUF])
                .await
                .expect("write part1");
            tokio::time::sleep(Duration::from_millis(20)).await;
            stream
                .write_all(&record[PEEK_BUF..MAX_PEEK_BUF])
                .await
                .expect("write part2");
            stream
        });
        let (server, _) = listener.accept().await.expect("accept");
        let started = Instant::now();
        let (wire, host) = sniff_host(&server, started + PARSE_TIMEOUT)
            .await
            .expect("sniff")
            .expect("首字节已到");
        assert!(matches!(wire, WireProto::Tls));
        assert_eq!(host, None);
        assert!(
            started.elapsed() < Duration::from_millis(800),
            "应在 8 KiB 上限处收口，而不是等到 3 s deadline"
        );
        drop(server);
        drop(client.await.expect("client task"));
    }

    /// 每端口首字节等待并发上限：名额占满后新连接立即关闭并计入 sniff_limited，
    /// 且只连不发的连接不占用解析名额
    #[tokio::test]
    async fn sniff_limit_closes_extra_connections_and_counts() {
        use tokio::io::AsyncReadExt;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let shared = PortShared {
            routes: Arc::new(StdRwLock::new(HashMap::new())),
            unmatched: Arc::new(AtomicU64::new(0)),
            sniff: Arc::new(Semaphore::new(SNIFF_MAX_INFLIGHT)),
            sniff_limited: Arc::new(AtomicU64::new(0)),
            first_byte: Arc::new(Semaphore::new(2)),
            security: Arc::new(test_security()),
            geo: Arc::new(test_geo("first-byte-limit")),
        };
        let cancel = CancellationToken::new();
        let task = tokio::spawn(accept_loop(0, shared.clone(), listener, cancel.clone()));

        // 两条不发数据的连接占满「等首字节」名额（停在等首字节，不占解析名额）
        let mut holders = Vec::new();
        for _ in 0..2 {
            holders.push(TcpStream::connect(addr).await.expect("connect holder"));
        }
        tokio::time::timeout(Duration::from_secs(1), async {
            while shared.first_byte.available_permits() != 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("两条连接应占满首字节等待名额");
        assert_eq!(
            shared.sniff.available_permits(),
            SNIFF_MAX_INFLIGHT,
            "只连不发的连接不应占用解析名额"
        );

        // 第一条超额连接：应立即断开（读到 EOF / 连接重置）并计数
        let mut extra = TcpStream::connect(addr).await.expect("connect extra");
        let mut probe = [0u8; 1];
        let read = tokio::time::timeout(Duration::from_secs(1), extra.read(&mut probe))
            .await
            .expect("超额连接应立即被关闭");
        assert!(
            matches!(read, Ok(0) | Err(_)),
            "超额连接应被关闭而不是继续嗅探: {read:?}"
        );
        assert_eq!(shared.sniff_limited.load(Ordering::Relaxed), 1);

        cancel.cancel();
        drop(holders);
        let _ = tokio::time::timeout(Duration::from_secs(1), task).await;
    }

    /// 解析名额在首字节到达后才占：一条慢速头部的连接占住解析名额时，下一条已发首字节的连接被挡下
    #[tokio::test]
    async fn sniff_permit_taken_only_after_first_byte() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let shared = PortShared {
            routes: Arc::new(StdRwLock::new(HashMap::new())),
            unmatched: Arc::new(AtomicU64::new(0)),
            sniff: Arc::new(Semaphore::new(1)),
            sniff_limited: Arc::new(AtomicU64::new(0)),
            first_byte: Arc::new(Semaphore::new(8)),
            security: Arc::new(test_security()),
            geo: Arc::new(test_geo("parse-limit")),
        };
        let cancel = CancellationToken::new();
        let task = tokio::spawn(accept_loop(0, shared.clone(), listener, cancel.clone()));

        // A：发一段不含 \r\n\r\n 的 HTTP 头 → 通过首字节闸门后占住唯一解析名额
        let mut slow = TcpStream::connect(addr).await.expect("connect slow");
        slow.write_all(b"GET / HTTP/1.1\r\nHost: partial")
            .await
            .expect("write slow");
        tokio::time::timeout(Duration::from_secs(1), async {
            while shared.sniff.available_permits() != 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("A 应在首字节到达后占住解析名额");

        // B：首字节可读后取解析名额失败 → 立即断开并计数
        let mut second = TcpStream::connect(addr).await.expect("connect second");
        second
            .write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .expect("write second");
        let mut probe = [0u8; 1];
        let read = tokio::time::timeout(Duration::from_secs(1), second.read(&mut probe))
            .await
            .expect("B 应被立即断开");
        assert!(matches!(read, Ok(0) | Err(_)), "B 应被关闭: {read:?}");
        assert_eq!(shared.sniff_limited.load(Ordering::Relaxed), 1);

        cancel.cancel();
        drop(slow);
        let _ = tokio::time::timeout(Duration::from_secs(1), task).await;
    }

    /// 全局国家名单快路径：被全局拒绝的来源在占用任何名额前就被断开
    #[tokio::test]
    async fn global_deny_rejects_before_first_byte_gate() {
        use tokio::io::AsyncReadExt;
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "frl-geo-sni-global-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("创建测试目录");
        std::fs::write(dir.join("country-v4.csv"), "127.0.0.0,127.0.0.255,XK\n").expect("写测试库");
        let geo = crate::geo::GeoStore::new(dir.clone());
        geo.load().expect("加载测试库");
        let settings = crate::security::Settings {
            deny_countries: "XK".to_string(),
            ..crate::security::Preset::Balanced.baseline()
        };
        let security = Arc::new(Security::new(
            crate::security::Preset::Balanced,
            settings,
            crate::security::Patch::default(),
            false,
            false,
        ));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let shared = PortShared {
            routes: Arc::new(StdRwLock::new(HashMap::new())),
            unmatched: Arc::new(AtomicU64::new(0)),
            sniff: Arc::new(Semaphore::new(SNIFF_MAX_INFLIGHT)),
            sniff_limited: Arc::new(AtomicU64::new(0)),
            // 首字节名额为 0：若没有全局快路径，连接会被名额闸门挡下并计数 sniff_limited
            first_byte: Arc::new(Semaphore::new(0)),
            security,
            geo: Arc::new(geo),
        };
        let cancel = CancellationToken::new();
        let task = tokio::spawn(accept_loop(0, shared.clone(), listener, cancel.clone()));

        let mut probe = TcpStream::connect(addr).await.expect("connect");
        let mut buf = [0u8; 1];
        let read = tokio::time::timeout(Duration::from_secs(1), probe.read(&mut buf))
            .await
            .expect("全局拒绝应立即断开");
        assert!(matches!(read, Ok(0) | Err(_)), "应直接关闭: {read:?}");
        assert_eq!(
            shared.sniff_limited.load(Ordering::Relaxed),
            0,
            "全局快路径应在首字节名额拦截之前生效，不消耗 sniff 闸门计数"
        );

        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(1), task).await;
        let _ = std::fs::remove_dir_all(dir);
    }
}

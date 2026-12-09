//! 承载接入与控制面会话（M0）。
//!
//! 每个承载独立监听；每条承载连接上跑 yamux，客户端打开的首条流固定为控制流。
//! M0 控制面只做 `Hello` / `HelloAck` / `ConfigSync` / 心跳，数据面在 M1 接入。

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use frl_proto::msg::{
    ConfigAck, ConfigSync, ErrorCode, ErrorMsg, Hello, HelloAck, MsgType, Ping, PolicyView, Pong,
    Reason, StatsSync,
};
use frl_proto::{
    DEAD_AFTER_SECS, HEARTBEAT_SECS, HELLO_TIMEOUT_SECS, PROTO_VER, PROTO_VER_MIN, VERSION,
};
use frl_transport::tls;
use frl_transport::yamux_session::default_config;
use frl_transport::{Mode, TlsAcceptor, frameio};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::policy::ClientPolicy;
use crate::registry::Registry;
use crate::security::{self, Security};
use crate::stats::StatsHub;
use crate::store::{CarrierRow, ClientRow, Store, now_ms};

/// 承载建连与 TLS 握手超时
const CONNECT_TIMEOUT: Duration = Duration::from_secs(frl_proto::CONNECT_TIMEOUT_SECS);
/// `Hello` 阶段超时（等待控制流 + 等待首帧）
const HELLO_TIMEOUT: Duration = Duration::from_secs(HELLO_TIMEOUT_SECS);
/// 客户端最后活跃时间的落库间隔
const TOUCH_INTERVAL: Duration = Duration::from_secs(60);
/// 在线会话重新校验（停用 / 凭据到期）的间隔，设计文档 8.6 要求 30s 内断开
const REVALIDATE_INTERVAL: Duration = Duration::from_secs(30);
/// fail2ban 状态的清理间隔
const ABUSE_PRUNE_INTERVAL: Duration = Duration::from_secs(600);
/// 拒绝接入后等 Error 帧落到 socket 的时间
///
/// `serve` 返回后 `YamuxSession` 会被 drop 并 abort driver；如果此时 Error 帧还躺在
/// 流的发送队列里没被 driver 取出写走，对端只会看到 EOF，无法区分「鉴权失败」与
/// 「网络抖动」，也就不会走长退避。
const REJECT_FLUSH_DELAY: Duration = Duration::from_millis(150);

/// ws/wss/httpupgrade 的默认路径
const DEFAULT_BRIDGE_PATH: &str = "/__frl/bridge";

/// 并发连接限制器：全局 + 每 IP；上限来自安全策略（热更新后下一次 accept 即生效）
struct ConnectionLimiter {
    global: AtomicUsize,
    per_ip: StdMutex<HashMap<IpAddr, usize>>,
}

impl ConnectionLimiter {
    fn new() -> Arc<Self> {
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
struct ConnectionGuard {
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

/// 承载接入上下文
pub struct BridgeCtx {
    pub store: Store,
    pub registry: Registry,
    /// 客户端上报的统计（StatsSync）
    pub stats: StatsHub,
    /// 安全策略（热更新后新连接立即生效）
    pub security: Arc<Security>,
    /// 进程级退出信号：会话收到后回 `GoAway` 再断开，让 客户端 3s 后重连
    pub cancel: CancellationToken,
    allow_plaintext_token: bool,
    acceptor: Option<TlsAcceptor>,
    limiter: Arc<ConnectionLimiter>,
    /// 实际监听中的承载名单（`HelloAck` 只承诺这些）
    carrier_names: Vec<String>,
    /// 承载名 → 是否自带加密（鉴权时的明文拦截要用）
    carrier_secure: HashMap<String, bool>,
}

/// 启动所有已启用的承载监听；返回实际绑定的列表
///
/// 装配函数，参数多但彼此语义独立（存储、注册表、统计、安全策略、证书、取消令牌），
/// 收进结构体反而会让调用方多绕一层，故保留扁平签名。
#[allow(clippy::too_many_arguments)]
pub async fn start(
    store: Store,
    registry: Registry,
    stats: StatsHub,
    security: Arc<Security>,
    allow_plaintext_token: bool,
    cert_pem: &str,
    key_pem: &str,
    cancel: CancellationToken,
) -> Result<Vec<(String, String)>> {
    let rows = store.carriers().await?;
    let mut enabled: Vec<CarrierRow> = Vec::new();
    for row in rows.into_iter().filter(|row| row.enabled != 0) {
        // DB 里出现本版本未实现的承载只告警跳过，不能假装在服务
        if frl_proto::carrier::implemented(&row.name) {
            enabled.push(row);
        } else {
            tracing::warn!(
                carrier = %row.name,
                "该承载在本版本未实现，已跳过（避免误以为在提供服务）"
            );
        }
    }
    if enabled.is_empty() {
        return Err(anyhow!("没有已启用的承载，至少启用 tls 或 tcp"));
    }

    let acceptor = if enabled.iter().any(|row| row.secure != 0) {
        Some(tls::acceptor_from_pem(cert_pem, key_pem).context("构造 TLS 接收器失败")?)
    } else {
        None
    };

    let ctx = Arc::new(BridgeCtx {
        store,
        registry,
        stats,
        security: Arc::clone(&security),
        cancel: cancel.clone(),
        allow_plaintext_token,
        acceptor,
        limiter: ConnectionLimiter::new(),
        carrier_names: enabled.iter().map(|row| row.name.clone()).collect(),
        carrier_secure: enabled
            .iter()
            .map(|row| (row.name.clone(), row.secure != 0))
            .collect(),
    });

    // fail2ban 状态定期清理，避免长期运行时 HashMap 无限增长
    {
        let security = Arc::clone(&security);
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(ABUSE_PRUNE_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = ticker.tick() => {}
                }
                security.abuse().prune(&security.current().settings);
            }
        });
    }

    let mut bound = Vec::new();
    let mut tcp_listeners = Vec::new();
    for row in enabled {
        if row.name == "quic" {
            let addr: SocketAddr = row
                .listen
                .parse()
                .with_context(|| format!("quic 承载监听地址非法: {}", row.listen))?;
            let endpoint = frl_transport::quic::server_endpoint(addr, cert_pem, key_pem)
                .with_context(|| format!("quic 承载绑定 {} 失败", row.listen))?;
            bound.push((row.name.clone(), row.listen.clone()));
            let ctx = Arc::clone(&ctx);
            let cancel = cancel.clone();
            let carrier = row.name.clone();
            tokio::spawn(async move {
                quic_accept_loop(ctx, endpoint, carrier, cancel).await;
            });
            continue;
        }
        let listener = TcpListener::bind(&row.listen)
            .await
            .with_context(|| format!("承载 {} 绑定 {} 失败", row.name, row.listen))?;
        bound.push((row.name.clone(), row.listen.clone()));
        tcp_listeners.push((row, listener));
    }

    for (row, listener) in tcp_listeners {
        let ctx = Arc::clone(&ctx);
        let cancel = cancel.clone();
        tokio::spawn(async move {
            accept_loop(ctx, row, listener, cancel).await;
        });
    }
    Ok(bound)
}

/// QUIC 接入循环：一条连接即一条会话
async fn quic_accept_loop(
    ctx: Arc<BridgeCtx>,
    endpoint: frl_transport::quic::Endpoint,
    carrier: String,
    cancel: CancellationToken,
) {
    tracing::info!(carrier = %carrier, listen = %endpoint.local_addr().map(|a| a.to_string()).unwrap_or_else(|_| "-".into()), "承载开始接受连接");
    loop {
        let incoming = tokio::select! {
            _ = cancel.cancelled() => break,
            item = endpoint.accept() => item,
        };
        let Some(connecting) = incoming else { break };
        let remote = connecting.remote_address();
        let Some(slot) = admit(&ctx, remote.ip(), &carrier) else {
            continue;
        };
        let ctx = Arc::clone(&ctx);
        let carrier = carrier.clone();
        tokio::spawn(async move {
            let conn = match timeout(CONNECT_TIMEOUT, connecting).await {
                Ok(Ok(conn)) => conn,
                Ok(Err(err)) => {
                    tracing::debug!(%remote, error = %err, "QUIC 握手失败");
                    return;
                }
                Err(_) => {
                    tracing::debug!(%remote, "QUIC 握手超时");
                    return;
                }
            };
            let session = Arc::new(frl_transport::quic::QuicSession::new(conn));
            let result = serve_session(ctx, session, remote, carrier.clone()).await;
            if let Err(err) = result {
                tracing::debug!(%remote, carrier = %carrier, error = %err, "会话结束");
            }
            drop(slot);
        });
    }
    tracing::info!(carrier = %carrier, "承载监听已停止");
}

async fn accept_loop(
    ctx: Arc<BridgeCtx>,
    row: CarrierRow,
    listener: TcpListener,
    cancel: CancellationToken,
) {
    tracing::info!(carrier = %row.name, listen = %row.listen, "承载开始接受连接");
    let secure = row.secure != 0;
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
                let Some(slot) = admit(&ctx, peer.ip(), &row.name) else {
                    continue;
                };
                let ctx = Arc::clone(&ctx);
                let carrier = row.name.clone();
                let path = row
                    .path
                    .clone()
                    .unwrap_or_else(|| DEFAULT_BRIDGE_PATH.to_string());
                let decoy = decoy_of(&ctx);
                tokio::spawn(async move {
                    if let Err(err) =
                        serve_tcp(ctx, socket, peer, carrier, secure, path, decoy, slot).await
                    {
                        tracing::debug!(%peer, error = %err, "会话结束");
                    }
                });
            }
            Err(err) => {
                tracing::warn!(carrier = %row.name, error = %err, "accept 失败");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
    tracing::info!(carrier = %row.name, "承载监听已停止");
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

/// 处理一条 TCP 族承载连接：TLS（可选）→ 承载握手 → yamux → 会话
///
/// 参数由 accept 循环逐一准备好后传入，拆分结构体只会让所有权转移更绕，故保留。
#[allow(clippy::too_many_arguments)]
async fn serve_tcp(
    ctx: Arc<BridgeCtx>,
    socket: TcpStream,
    peer: SocketAddr,
    carrier: String,
    secure: bool,
    path: String,
    decoy: frl_transport::Decoy,
    _slot: ConnectionGuard,
) -> Result<()> {
    let io: frl_transport::BoxStream = if secure {
        let acceptor = ctx
            .acceptor
            .as_ref()
            .ok_or_else(|| anyhow!("承载 {carrier} 缺少 TLS 配置"))?;
        let stream = timeout(CONNECT_TIMEOUT, acceptor.accept(socket))
            .await
            .map_err(|_| anyhow!("TLS 握手超时"))?
            .context("TLS 握手失败")?;
        Box::new(stream)
    } else {
        Box::new(socket)
    };

    // ws/wss/httpupgrade 在字节通道上再做一次应用层握手，之后统一交给 yamux
    let session: Arc<dyn frl_transport::Session> = match carrier.as_str() {
        "ws" | "wss" => {
            let stream = timeout(
                CONNECT_TIMEOUT,
                frl_transport::ws::server_with(io, &path, decoy),
            )
            .await
            .map_err(|_| anyhow!("WebSocket 握手超时"))?
            .context("WebSocket 握手失败")?;
            Arc::new(frl_transport::YamuxSession::new(
                stream,
                Mode::Server,
                default_config(),
            ))
        }
        "httpupgrade" => {
            let stream = timeout(
                CONNECT_TIMEOUT,
                frl_transport::httpupgrade::server_with(io, &path, decoy),
            )
            .await
            .map_err(|_| anyhow!("httpupgrade 握手超时"))?
            .context("httpupgrade 握手失败")?;
            Arc::new(frl_transport::YamuxSession::new(
                stream,
                Mode::Server,
                default_config(),
            ))
        }
        _ => Arc::new(frl_transport::YamuxSession::new(
            io,
            Mode::Server,
            default_config(),
        )),
    };

    serve_session(ctx, session, peer, carrier).await
}

/// 会话级流程：控制流 → Hello → 鉴权 → HelloAck/ConfigSync → 会话循环
async fn serve_session(
    ctx: Arc<BridgeCtx>,
    session: Arc<dyn frl_transport::Session>,
    peer: SocketAddr,
    carrier: String,
) -> Result<()> {
    let secure = ctx.carrier_secure.get(&carrier).copied().unwrap_or(false);

    // 首条入站流固定为控制流
    let mut ctrl = timeout(HELLO_TIMEOUT, session.accept_stream())
        .await
        .map_err(|_| anyhow!("等待控制流超时"))??;

    let (msg_type, _flags, payload) = timeout(HELLO_TIMEOUT, frameio::read_frame_auto(&mut ctrl))
        .await
        .map_err(|_| anyhow!("等待 Hello 超时"))??;

    if MsgType::from_u8(msg_type) != Some(MsgType::Hello) {
        return Err(anyhow!("首帧不是 Hello（type={msg_type}）"));
    }
    let hello: Hello = frameio::parse_msg(&payload)?;

    let (client, policy) = match authorize(&ctx, &hello, &carrier, secure, peer.ip()).await {
        Ok(ok) => ok,
        Err(reject) => {
            tracing::warn!(
                %peer,
                carrier = %carrier,
                reason = reject.reason.map(Reason::as_str).unwrap_or("-"),
                "鉴权失败: {}",
                reject.message
            );
            // 计数并累计 fail2ban（端口扫描/爆破的直觉反馈）
            let settings = ctx.security.current().settings.clone();
            if ctx.security.abuse().record_failure(peer.ip(), &settings) {
                tracing::warn!(
                    %peer,
                    block_secs = settings.block_secs,
                    "该 IP 失败次数达到阈值（fail2ban），已临时封禁"
                );
            }
            let _ = frameio::write_msg(
                &mut ctrl,
                MsgType::Error,
                &ErrorMsg {
                    code: reject.code,
                    reason: reject.reason,
                    message: reject.message,
                    tunnel_id: None,
                },
            )
            .await;
            tokio::time::sleep(REJECT_FLUSH_DELAY).await;
            return Ok(());
        }
    };

    let loaded = ctx.security.current();
    let max_streams = policy.effective_max_streams(loaded.settings.max_streams_per_client);

    frameio::write_msg(
        &mut ctrl,
        MsgType::HelloAck,
        &HelloAck {
            server_ver: VERSION.to_string(),
            heartbeat_secs: HEARTBEAT_SECS,
            config_revision: 0,
            max_streams,
            carriers: ctx.carrier_names.clone(),
        },
    )
    .await?;

    // 下发该客户端的隧道与策略（M1 起是真实快照）
    let revision = ctx.store.config_revision().await?;
    let tunnel_defs = ctx.store.tunnel_defs(client.id).await?;
    frameio::write_msg(
        &mut ctrl,
        MsgType::ConfigSync,
        &ConfigSync {
            revision,
            tunnels: tunnel_defs,
            policy: PolicyView {
                target_allowlist: policy.target_allowlist.clone(),
                max_streams,
                allowed_kinds: policy.allowed_kinds.clone(),
            },
        },
    )
    .await?;

    ctx.store.mark_enrolled(client.id).await?;
    ctx.store
        .set_online(
            client.id,
            true,
            Some(&carrier),
            Some(&hello.client_ver),
            hello.hostname.as_deref(),
        )
        .await?;

    let (config_tx, config_rx) = mpsc::channel(8);
    let (guard, kick) = ctx
        .registry
        .insert(
            &client,
            &carrier,
            &peer.to_string(),
            Arc::clone(&session),
            config_tx,
            max_streams,
        )
        .await;
    tracing::info!(
        client = %client.name,
        %peer,
        carrier = %carrier,
        client= %hello.client_ver,
        "客户端已接入"
    );

    let result = session_loop(&ctx, &client, ctrl, config_rx, kick).await;

    let was_latest = guard.finish().await;
    // 优雅关闭最多等 2s：对端异常时 yamux 可能一直在等流关闭，
    // 超时后直接 drop（YamuxSession::Drop 会 abort driver 并关闭底层连接）
    let _ = timeout(Duration::from_secs(2), session.close()).await;
    ctx.stats.remove_client(client.id).await;
    // 只有最新会话才能清在线状态，避免快速重连时把新会话写成离线
    if was_latest {
        ctx.store
            .set_online(client.id, false, None, None, None)
            .await?;
    }
    tracing::info!(client = %client.name, "客户端已断开");
    result
}

/// 鉴权结果
struct Rejected {
    code: ErrorCode,
    reason: Option<Reason>,
    message: String,
}

fn reject(code: ErrorCode, reason: Option<Reason>, message: &str) -> Rejected {
    Rejected {
        code,
        reason,
        message: message.to_string(),
    }
}

/// 协议版本闸门：兼容窗口内放行（旧版本额外告警），窗口外拒绝
///
/// 抽成独立函数是为了能被单测直接钉住——这条判断决定「滚动升级会不会全量断连」，
/// 属于最不该靠人工回归验证的一类逻辑。
fn proto_gate(hello: &Hello) -> Result<(), Rejected> {
    if !frl_proto::proto_compatible(hello.proto_ver) {
        crate::metrics::proto_reject_inc();
        return Err(reject(
            ErrorCode::ProtocolMismatch,
            None,
            &format!(
                "协议版本不兼容：服务端 {PROTO_VER}（可接受 {PROTO_VER_MIN}..={PROTO_VER}），\
                 客户端 {}；请升级客户端到同一大版本",
                hello.proto_ver
            ),
        ));
    }
    if frl_proto::proto_deprecated(hello.proto_ver) {
        // 能连上但不是当前版本：滚动升级期间属正常，用于提示「该升了」
        crate::metrics::proto_legacy_inc();
        tracing::warn!(
            client_ver = hello.proto_ver,
            server_ver = PROTO_VER,
            name = hello.name.as_deref().unwrap_or("-"),
            "客户端使用旧协议版本接入，功能可能受限，请安排升级"
        );
    }
    Ok(())
}

/// `Hello` 阶段的全部校验（执行点见设计文档 8.5）
async fn authorize(
    ctx: &BridgeCtx,
    hello: &Hello,
    carrier: &str,
    secure: bool,
    peer_ip: IpAddr,
) -> Result<(ClientRow, ClientPolicy), Rejected> {
    proto_gate(hello)?;

    let loaded = ctx.security.current();
    let grace_ms = loaded.settings.token_grace_hours as i64 * 3_600_000;

    let hash = frl_proto::invite::token_hash_hex(&hello.token);
    let client = ctx
        .store
        .find_client_by_token_hash(&hash, grace_ms)
        .await
        .map_err(|err| reject(ErrorCode::Internal, None, &format!("查询客户端失败: {err}")))?
        .ok_or_else(|| reject(ErrorCode::Unauthorized, None, "token 无效"))?;

    if client.enabled == 0 {
        return Err(reject(
            ErrorCode::Unauthorized,
            Some(Reason::Disabled),
            "客户端已被停用",
        ));
    }

    let now = now_ms();
    // 首次接入截止只对「从未接入过」的客户端生效
    if client.enrolled_at.is_none()
        && let Some(deadline) = client.enroll_expires_at
        && now > deadline
    {
        return Err(reject(
            ErrorCode::Unauthorized,
            Some(Reason::EnrollExpired),
            "接入码已过首次接入截止时间，请重新签发",
        ));
    }
    if let Some(deadline) = client.token_expires_at
        && now > deadline
    {
        return Err(reject(
            ErrorCode::Unauthorized,
            Some(Reason::TokenExpired),
            "凭据已到期，请重新签发接入码",
        ));
    }

    // 策略非法时拒绝接入：回退到默认值等于静默放宽安全约束
    let policy = ClientPolicy::parse(&client.policy_json).map_err(|err| {
        tracing::warn!(client = %client.name, error = %err, "客户端策略 JSON 非法");
        reject(
            ErrorCode::PolicyDenied,
            None,
            "客户端策略配置非法，请联系服务端管理员",
        )
    })?;

    if !policy.carrier_allowed(carrier) {
        return Err(reject(
            ErrorCode::Unauthorized,
            Some(Reason::CarrierDenied),
            &format!("承载 {carrier} 未被该客户端允许"),
        ));
    }
    // 预设层面：strict 只放行加密承载（DB 里误开明文承载也不生效）
    if !security::carrier_allowed_by_preset(loaded.preset, carrier, secure) {
        return Err(reject(
            ErrorCode::Unauthorized,
            Some(Reason::CarrierDenied),
            &format!(
                "当前预设 {} 不允许明文承载 {carrier}",
                loaded.preset.as_str()
            ),
        ));
    }
    // IP 白名单：配了就强制执行；全局开启白名单时，没配的客户端拒绝接入
    if policy.ip_allowlist.is_empty() {
        if loaded.settings.ip_allowlist_enabled {
            return Err(reject(
                ErrorCode::Unauthorized,
                Some(Reason::IpDenied),
                "全局已启用 IP 白名单，但该客户端未配置 ip_allowlist",
            ));
        }
    } else {
        match frl_proto::rule::ip_allowed(&policy.ip_allowlist, peer_ip) {
            Ok(true) => {}
            Ok(false) => {
                return Err(reject(
                    ErrorCode::Unauthorized,
                    Some(Reason::IpDenied),
                    &format!("来源 IP {peer_ip} 不在白名单内"),
                ));
            }
            Err(err) => {
                tracing::warn!(client = %client.name, error = %err, "IP 白名单规则非法");
                return Err(reject(
                    ErrorCode::PolicyDenied,
                    None,
                    "客户端 IP 白名单配置非法，请检查规则格式",
                ));
            }
        }
    }
    if !secure && (!ctx.allow_plaintext_token || loaded.preset.requires_secure_carrier()) {
        return Err(reject(
            ErrorCode::Unauthorized,
            Some(Reason::PlaintextDenied),
            "明文承载不允许携带 token（需在 TOML 打开 allow_plaintext_token）",
        ));
    }

    Ok((client, policy))
}

/// 已接入会话的读循环：心跳应答 + 配置确认 + 配置热推送 + 踢下线
async fn session_loop(
    ctx: &BridgeCtx,
    client: &ClientRow,
    ctrl: frl_transport::BoxStream,
    mut config_rx: mpsc::Receiver<ConfigSync>,
    kick: CancellationToken,
) -> Result<()> {
    let dead_after = Duration::from_secs(DEAD_AFTER_SECS);
    let mut last_touch = Instant::now();
    // 停用 / 凭据到期必须在 30s 内断开已建立的会话（设计文档 8.6）
    let mut revalidate = tokio::time::interval(REVALIDATE_INTERVAL);
    revalidate.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // 读与写必须拆开：配置推送要在同一个 select 里写控制流
    let (mut reader, mut writer) = tokio::io::split(ctrl);

    loop {
        tokio::select! {
            _ = kick.cancelled() => {
                tracing::info!(client = %client.name, "管理面要求断开会话");
                return Ok(());
            }
            _ = ctx.cancel.cancelled() => {
                // 优雅退出：先告诉 客户端什么时候回来，再断开；否则 客户端会按指数退避慢慢等
                tracing::info!(client = %client.name, "服务端正在退出，通知 客户端稍后重连");
                let _ = frameio::write_msg(
                    &mut writer,
                    MsgType::GoAway,
                    &frl_proto::msg::GoAway {
                        reason: "服务端正在重启".to_string(),
                        retry_after_ms: 3_000,
                    },
                )
                .await;
                return Ok(());
            }
            _ = revalidate.tick() => {
                let Some(row) = ctx.store.client_by_id(client.id).await? else {
                    tracing::warn!(client = %client.name, "客户端已被删除，断开会话");
                    return Ok(());
                };
                let reason = if row.enabled == 0 {
                    Some("客户端已被停用")
                } else if row.token_expires_at.is_some_and(|deadline| now_ms() > deadline) {
                    Some("凭据已到期")
                } else {
                    None
                };
                if let Some(reason) = reason {
                    tracing::warn!(client = %client.name, reason, "会话已失效，主动断开");
                    let _ = frameio::write_msg(
                        &mut writer,
                        MsgType::GoAway,
                        &frl_proto::msg::GoAway {
                            reason: reason.to_string(),
                            retry_after_ms: 60_000,
                        },
                    )
                    .await;
                    return Ok(());
                }
            }
            frame = timeout(dead_after, frameio::read_frame_auto(&mut reader)) => {
                let Ok(frame) = frame else {
                    tracing::info!(client = %client.name, "心跳超时，断开会话");
                    return Ok(());
                };
                let (msg_type, _flags, payload) = match frame {
                    Ok(frame) => frame,
                    Err(err) => {
                        tracing::debug!(client = %client.name, error = %err, "控制流读取失败");
                        return Ok(());
                    }
                };

                match MsgType::from_u8(msg_type) {
                    Some(MsgType::Ping) => {
                        let ping: Ping = frameio::parse_msg(&payload)?;
                        frameio::write_msg(&mut writer, MsgType::Pong, &Pong { ts: ping.ts }).await?;
                    }
                    Some(MsgType::Pong) => {}
                    Some(MsgType::ConfigAck) => {
                        let ack: ConfigAck = frameio::parse_msg(&payload)?;
                        if ack.failed.is_empty() {
                            tracing::debug!(
                                client = %client.name,
                                revision = ack.revision,
                                applied = ack.applied,
                                "配置已应用"
                            );
                        } else {
                            // 客户端侧应用失败：不改 state（state 只表示服务端是否在监听），
                            // 先记日志让运维在服务端日志里能看到具体隧道与原因
                            for failed in &ack.failed {
                                tracing::warn!(
                                    client = %client.name,
                                    revision = ack.revision,
                                    tunnel_id = failed.id,
                                    code = %failed.code,
                                    "客户端未能应用隧道配置"
                                );
                            }
                        }
                    }
                    Some(MsgType::StatsSync) => {
                        let stats: StatsSync = frameio::parse_msg(&payload)?;
                        ctx.stats.report(client.id, stats).await;
                    }
                    Some(MsgType::Error) => {
                        let err: ErrorMsg = frameio::parse_msg(&payload)?;
                        tracing::warn!(client = %client.name, code = ?err.code, "客户端报告错误: {}", err.message);
                    }
                    Some(other) => {
                        tracing::debug!(client = %client.name, ?other, "忽略未处理的控制消息");
                    }
                    None => {
                        tracing::debug!(client = %client.name, msg_type, "忽略未知消息类型");
                    }
                }

                if last_touch.elapsed() >= TOUCH_INTERVAL {
                    ctx.store.touch_client(client.id).await?;
                    last_touch = Instant::now();
                }
            }
            Some(sync) = config_rx.recv() => {
                if let Err(err) = frameio::write_msg(&mut writer, MsgType::ConfigSync, &sync).await {
                    tracing::debug!(client = %client.name, error = %err, "下发配置失败");
                    return Ok(());
                }
                tracing::debug!(
                    client = %client.name,
                    revision = sync.revision,
                    tunnels = sync.tunnels.len(),
                    "已推送配置快照"
                );
            }
        }
    }
}

#[cfg(test)]
mod proto_gate_tests {
    use super::*;

    fn hello(ver: u16) -> Hello {
        Hello {
            proto_ver: ver,
            client_ver: "0.0.0-test".to_string(),
            carrier: "tls".to_string(),
            token: "token".to_string(),
            name: None,
            hostname: None,
        }
    }

    #[test]
    fn accepts_the_current_version() {
        assert!(proto_gate(&hello(PROTO_VER)).is_ok());
    }

    /// 窗口下限必须放行：这正是「服务端先升、客户端后升」能用起来的前提
    #[test]
    fn accepts_the_window_floor() {
        assert!(
            proto_gate(&hello(PROTO_VER_MIN)).is_ok(),
            "兼容窗口下限 {PROTO_VER_MIN} 被拒绝，滚动升级会全量断连"
        );
    }

    /// 两侧越界都必须拒绝，且必须报 ProtocolMismatch（客户端据此走长退避）
    #[test]
    fn rejects_outside_the_window() {
        let newer = proto_gate(&hello(PROTO_VER + 1)).expect_err("高于服务端版本必须拒绝");
        assert_eq!(newer.code, ErrorCode::ProtocolMismatch);

        if PROTO_VER_MIN > 1 {
            let older = proto_gate(&hello(PROTO_VER_MIN - 1)).expect_err("低于窗口下限必须拒绝");
            assert_eq!(older.code, ErrorCode::ProtocolMismatch);
        }
    }

    /// 拒绝信息要把可接受区间写出来，否则排障只能靠猜
    #[test]
    fn rejection_message_states_the_window() {
        let rejected = proto_gate(&hello(PROTO_VER + 1)).expect_err("应当拒绝");
        assert!(rejected.message.contains(&PROTO_VER_MIN.to_string()));
        assert!(rejected.message.contains(&PROTO_VER.to_string()));
    }
}

//! 本机归属隧道的数据面：服务端自己连目标，不经过任何客户端会话。
//!
//! 当隧道挂在 `clients.kind = 'local'` 这条内置记录（「服务端自身」）下时，
//! `tcp::forward` 不再找 `registry` 要会话，而是直接 `connect(target)` 后双向转发：
//! 字节路径与客户端侧完全相同（同样走
//! [`frl_transport::relay_halves_limited_with_cancel`]，同样按
//! `proxy_proto` 先给目标写 PROXY 前缀），区别只是「最后一跳」由谁执行。
//!
//! 三件事与远端隧道保持同一口径：
//! 1. **健康判定**：连接目标的成败就是证据，连续 [`frl_proto::HEALTH_FAIL_THRESHOLD`]
//!    次网络层失败判 `down`，`accept` 闸门据此快速拒绝（判定规则见
//!    [`frl_proto::target`]，与客户端侧同源）；
//! 2. **PROXY 前缀**：复用 `StreamHead::proxy_prefix()` 的渲染，不另写一份；
//! 3. **计数**：`active`/`total` 从「目标连上」那一刻开始记，失败连接不进这两个数。
//!
//! 不适用的是客户端侧那层闸门（`target_allowlist`、客户端本地 `allowed_kinds`）：
//! 本机归属没有客户端配置可依。因此这类隧道的目标约束只有服务端这一侧的策略，
//! 创建页与 `docs/deployment.md` §4.4 都把这条限制写明了。

use super::*;

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use frl_proto::stream::StreamHead;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::time::timeout;

/// 连目标的超时
///
/// 与客户端连内网目标共用协议层常量：两侧都等同一个上限，健康判定里的
/// 「超时算不可达」才对同一种现象给出同样的结论。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(frl_proto::CONNECT_TIMEOUT_SECS);

/// 本机归属的在途连接闸门（按隧道计，随 drop 归还）
///
/// 上限取 `max_streams_per_client`：不新增设置项，也不让本机形态拥有一套独立限额。
/// 读取的是当前生效值（`Security::current()`），管理面调小上限对新连接立即生效。
struct Inflight {
    counter: Arc<std::sync::atomic::AtomicU64>,
}

impl Inflight {
    fn try_acquire(ctx: &TunnelCtx) -> Option<Self> {
        let limit = ctx
            .shared
            .security
            .current()
            .settings
            .max_streams_per_client
            .max(1) as u64;
        let counter = Arc::clone(&ctx.local_inflight);
        // 先加后判：超限立刻回滚。避免「检查-使用」之间被其它连接插队，
        // 代价只是瞬时可能多占一个计数，不会真的多放行一条连接。
        if counter.fetch_add(1, Ordering::AcqRel) >= limit {
            counter.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(Self { counter })
    }
}

impl Drop for Inflight {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

/// 一条本机隧道的公网连接：读当前目标 → 拨号 → PROXY 前缀 → 双向转发
///
/// 返回 `(公网→目标字节, 目标→公网字节, 是否进入转发, 结果)`：字节数在失败时也要
/// 如实返回，由调用方统一结算（与远端路径一致，RST 打断的长连接不能按 0 记账）；
/// 第三项决定调用方是否写连接日志（没能连上目标 / 被并发闸门拒绝的连接只进指标）。
pub(super) async fn forward(
    ctx: &TunnelCtx,
    public: tokio::net::TcpStream,
    peer: SocketAddr,
    slot: super::tcp::AdmitSlot,
) -> (u64, u64, bool, Result<()>) {
    // 并发闸门：远端隧道的配额按客户端会话结算（`registry::try_acquire_stream`），
    // 本机归属没有会话，不设闸门就会成为唯一不受并发约束的形态——一个公网端口
    // 打满 fd 足以拖垮整个进程。这里复用同一个设置值，只把计数维度换成「这条隧道」。
    let Some(_inflight) = Inflight::try_acquire(ctx) else {
        ctx.shared.counters.drop_inc(DropReason::Quota);
        return (
            0,
            0,
            false,
            Err(anyhow!(
                "本机隧道在途连接已达上限（max_streams_per_client={}）",
                ctx.shared
                    .security
                    .current()
                    .settings
                    .max_streams_per_client
            )),
        );
    };

    // 每次连接都读一次目标：管理面改目标后，后续连接立刻走新地址
    let (host, port) = {
        let guard = ctx
            .shared
            .target
            .read()
            .unwrap_or_else(|err| err.into_inner());
        (guard.0.clone(), guard.1)
    };
    let target = format!("{host}:{port}");

    // 用 (host, port) 解析：IPv6 字面量目标（如 `::1`）不能拼成 `::1:8080`。
    // 解析走共享缓存（与客户端 `DnsCache` 同口径：TTL 30s / 256 条 / 失败不缓存），
    // 解析与拨号共用同一个 `CONNECT_TIMEOUT` 预算，最坏首连耗时仍是一次超时。
    let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
    let addrs =
        match tokio::time::timeout_at(deadline, ctx.shared.resolver.resolve(&host, port)).await {
            Ok(Ok(addrs)) => addrs,
            Ok(Err(err)) => {
                return (
                    0,
                    0,
                    false,
                    Err(err).with_context(|| format!("解析本机目标 {target} 失败")),
                );
            }
            Err(_) => {
                // 解析超时同样算网络层不可达证据（单一 deadline 口径与客户端一致）
                ctx.shared.health.note_connect_fail();
                return (0, 0, false, Err(anyhow!("解析本机目标 {target} 超时")));
            }
        };
    // 多个地址按序尝试，任一个连上即成功；整体仍受同一个 deadline 约束
    let connected = tokio::time::timeout_at(deadline, async {
        let mut last_err = None;
        for addr in addrs.iter() {
            match TcpStream::connect(*addr).await {
                Ok(upstream) => return Ok(upstream),
                Err(err) => last_err = Some(err),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "本机目标没有可用地址")
        }))
    })
    .await;
    let mut upstream = match connected {
        Ok(Ok(upstream)) => {
            ctx.shared.health.note_connect_ok();
            upstream
        }
        Ok(Err(err)) => {
            if frl_proto::target::counts_as_unreachable(&err) {
                ctx.shared.health.note_connect_fail();
            }
            return (
                0,
                0,
                false,
                Err(err).with_context(|| format!("连接本机目标 {target} 失败")),
            );
        }
        Err(_) => {
            // 超时没有 io::Error，直接算证据（CONNECT_TIMEOUT 是明确的网络层判据）
            ctx.shared.health.note_connect_fail();
            return (0, 0, false, Err(anyhow!("连接本机目标 {target} 超时")));
        }
    };
    upstream.set_nodelay(true).ok();

    let Ok(tunnel_id) = u32::try_from(ctx.shared.tunnel_id) else {
        return (0, 0, false, Err(anyhow!("隧道 id 超出 u32 范围")));
    };
    // 与远端路径同一套地址：访客实际连到的地址（NAT 后也准确），失败时退回监听端口；
    // PROXY 关闭时不取 `local_addr`（前缀本就不含地址）
    let proxy = ctx.shared.policy.proxy_mode();
    let local = if proxy == frl_proto::stream::ProxyMode::None {
        SocketAddr::from(([0, 0, 0, 0], ctx.shared.public_port))
    } else {
        public
            .local_addr()
            .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], ctx.shared.public_port)))
    };
    let prefix = StreamHead::tcp(tunnel_id, proxy, peer, local).proxy_prefix();
    if let Some(prefix) = prefix
        && let Err(err) = upstream.write_all(&prefix).await
    {
        return (0, 0, false, Err(err).context("写入 PROXY 协议头失败"));
    }

    // 到这里才算「真的开了一条流」：目标已连上才计入 active/total
    // （active 已在准入时预占，这里接管并补计 total）
    let _active = slot.into_active();

    // a = 公网连接，b = 目标：`a_to_b` 是用户上传，`b_to_a` 是回给用户的字节
    // 取消令牌与远端路径同一语义：隧道停用 / 删除时立刻收尾在途连接
    // 两侧都是 TcpStream：都走 into_split()，避免 tokio::io::split 的每块读写锁
    let (public_r, public_w) = public.into_split();
    let (upstream_r, upstream_w) = upstream.into_split();
    let copied = frl_transport::relay_halves_limited_with_cancel(
        public_r,
        public_w,
        upstream_r,
        upstream_w,
        frl_transport::HALF_CLOSE_IDLE,
        ctx.shared.policy.rate_bps(),
        ctx.shared.cancel.clone(),
    )
    .await;
    let (bytes_in, bytes_out) = match &copied {
        Ok(report) => (report.a_to_b, report.b_to_a),
        Err(failure) => (failure.report.a_to_b, failure.report.b_to_a),
    };
    if matches!(&copied, Ok(report) if report.stalled) {
        tracing::warn!(
            tunnel_id = ctx.shared.tunnel_id,
            %peer,
            target = %target,
            bytes_in,
            bytes_out,
            idle_secs = frl_transport::HALF_CLOSE_IDLE.as_secs(),
            "半关闭后对端静默超时，连接已强制收尾"
        );
    }
    let result = match copied {
        Ok(report) if report.cancelled => Err(anyhow!("隧道已停用或删除，连接被强制关闭")),
        Ok(_) => Ok(()),
        // 失败也要结算已传字节：RST / 中断前搬运的数据真实发生过。
        // a = 公网连接、b = 目标，所以主语与远端路径正好相反，不能共用同一组标签。
        Err(failure) => Err(anyhow!(
            "{}",
            super::describe_relay_failure("访客侧", "本机目标", &failure)
        )),
    };
    (bytes_in, bytes_out, true, result)
}

/// 本机归属的 UDP 会话：把「上游」从客户端流换成本地 connected socket
///
/// 会话表、空闲回收、容量上限全部复用 `udp.rs` 的那一套，这里只负责建 socket；
/// 与目标之间搬运数据报由 `udp.rs` 的会话任务完成。
///
/// **不产生健康证据**：客户端侧对 UDP 也不做判定（UDP 没有「连上」这一步，
/// `connect` 只解析地址），服务端若在这里改健康状态，同一套目标在两种部署形态下
/// 会给出不同结论——本机 UDP 恒报 `up`、远端 UDP 恒 `unknown`。保持同口径：
/// UDP 隧道的健康一律 `unknown`，不做快速拒绝。
pub(crate) async fn connect_udp(ctx: &crate::udp::UdpCtx) -> Result<tokio::net::UdpSocket> {
    let (host, port) = {
        let guard = ctx
            .shared
            .target
            .read()
            .unwrap_or_else(|err| err.into_inner());
        (guard.0.clone(), guard.1)
    };
    let target = format!("{host}:{port}");
    // 先解析目标再按地址族绑本地 UDP socket：写死 `0.0.0.0:0` 时连不上 IPv6 目标。
    // 与 TCP 路径共用同一份解析缓存（同目标新建会话不再反复查系统解析器）。
    let addrs = ctx
        .shared
        .resolver
        .resolve(&host, port)
        .await
        .with_context(|| format!("解析本机目标 {target} 失败"))?;
    let addr = *addrs
        .first()
        .ok_or_else(|| anyhow!("本机目标 {target} 没有可用地址"))?;
    let bind = if addr.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let socket = tokio::net::UdpSocket::bind(bind)
        .await
        .context("绑定本地 UDP 端口失败")?;
    match timeout(CONNECT_TIMEOUT, socket.connect(addr)).await {
        Ok(Ok(())) => Ok(socket),
        Ok(Err(err)) => Err(err).with_context(|| format!("连接本机目标 {target} 失败")),
        Err(_) => Err(anyhow!("连接本机目标 {target} 超时")),
    }
}

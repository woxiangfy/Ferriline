//! UDP 端口映射（M3）。
//!
//! 会话表 `key = 源 IP:端口`：首次收到某源地址的包就开一条流（流头 `kind=udp`），
//! 之后每包按 `[u16 len][payload]` 分帧；目标回包走同一条流回到原源地址。
//! 会话空闲按 `udp_session_idle_secs`（默认 60s）回收，表容量按
//! `max_udp_sessions_per_tunnel`（默认 8192）限制，超限与队列满都计入 `dropped`。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};
use std::time::Duration;

use frl_proto::stream::{
    STREAM_HEAD_MAX_LEN, StreamHead, StreamKind, UDP_FRAME_LEN, UDP_MAX_PAYLOAD, append_udp_frame,
    decode_udp_len,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::registry::StreamSlot;
use crate::store::{ConnLogEntry, now_ms};
use crate::tunnel::{
    ActiveGuard, AdmitSlot, CountryGate, DropReason, OpenError, RejectKey, TunnelShared,
    open_tunnel_stream,
};

/// 会话空闲检查间隔
const JANITOR_INTERVAL: Duration = Duration::from_secs(1);
/// 单会话发送队列长度，满即丢包（UDP 没有重传语义，积压只会放大延迟）
const SESSION_QUEUE: usize = 256;
/// UDP 写合并阈值：一次 `write_all` 最多攒这么多成帧字节
///
/// 队列里已经就绪的包并成一段连续 `[len][payload]` 写出，流格式与逐包写一致，
/// 只是减少 yamux 帧、TLS 记录与系统调用次数；不等待、不延时。
const UDP_WRITE_BATCH: usize = 64 * 1024;
/// 每会话复用的空闲载荷缓冲个数
const POOL_SPARE_MAX: usize = 8;
/// 超过这个容量（约 16 KiB）的缓冲不再回池，避免大包把每会话内存钉在高位
const POOL_KEEP_CAP: usize = 16 * 1024;
/// 同一来源的建连占位租约：覆盖一次建会话的最长耗时
/// （选路 + 开流失败重试一次最坏 2×10s；本机连目标 10s）
const PENDING_LEASE_MS: i64 = 22_000;
/// 建连失败后的同源冷却：避免高 pps 下每个包都触发一次建连任务
const PENDING_FAIL_COOLDOWN_MS: i64 = 1_000;
/// 同时在建立中的来源数上限（与连接总量同一量级，防建连任务暴涨）
const PENDING_MAX: usize = 1024;

/// 建连占位表：`peer → 允许再次尝试建会话的时刻（ms）`
///
/// 主循环在锁外 `spawn` 建会话任务，期间同源的新包按本表丢弃（UDP 允许丢包，
/// 源端会重传），避免同一个包流触发多个并发建连；失败留冷却，避免高 pps 刷任务。
type PendingMap = StdRwLock<HashMap<SocketAddr, i64>>;

/// 一条 UDP 隧道的上下文：共享运行态 + UDP 专属参数
pub struct UdpCtx {
    /// 共享运行态（与 supervisor / 统计共用同一份 `Arc`）
    pub(crate) shared: Arc<crate::tunnel::TunnelShared>,
    pub(crate) max_sessions: usize,
    /// 会话空闲回收阈值
    pub(crate) idle: Duration,
}

/// 一条 UDP 隧道的运行时部件（收包循环、建会话任务与 janitor 共用）
///
/// 早先 socket / sessions / epoch / cancel 等各自作为参数传进
/// `create_session` / `local_session` / `insert_session`，参数长到要挂
/// `#[allow(clippy::too_many_arguments)]`；收成一份后建会话只传运行时与本次请求。
struct UdpRuntime {
    ctx: Arc<UdpCtx>,
    socket: Arc<UdpSocket>,
    sessions: Arc<StdRwLock<HashMap<SocketAddr, Session>>>,
    pending: Arc<PendingMap>,
    epoch: Arc<AtomicU64>,
}

/// 单会话计数
#[derive(Default)]
struct UdpStats {
    bytes_in: AtomicU64,
    bytes_out: AtomicU64,
}

/// 来源判定的缓存键：ACL / 全局国家规则 / GeoIP 库任一变化都会让旧结论失效
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VerdictKey {
    policy: u64,
    global: u64,
    geo: u64,
}

/// 来源判定结论（放行，或命中的拒绝类别与归因）
#[derive(Debug, Clone, Copy)]
enum SourceVerdict {
    Allow,
    Acl(crate::acl::AclVerdict),
    Geo(CountryGate),
}

/// 会话级来源判定缓存
///
/// UDP 会话按源地址建立且源地址不变，同一个来源的判断结果在配置/库未变化时恒定；
/// 早先每个包都取策略锁 + 查 GeoIP 库，高 pps 下锁切换先于带宽成为瓶颈。
#[derive(Debug, Clone, Copy)]
struct CachedVerdict {
    key: VerdictKey,
    verdict: SourceVerdict,
}

type VerdictCache = StdRwLock<CachedVerdict>;

/// 每会话复用的载荷缓冲池（`Vec<u8>` 通道逐包分配改为复用）
#[derive(Default)]
struct VecPool {
    spare: StdMutex<Vec<Vec<u8>>>,
}

impl VecPool {
    fn take(&self) -> Vec<u8> {
        self.spare
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .pop()
            .unwrap_or_default()
    }

    fn put(&self, mut buf: Vec<u8>) {
        if buf.capacity() > POOL_KEEP_CAP {
            return;
        }
        buf.clear();
        let mut spare = self.spare.lock().unwrap_or_else(|err| err.into_inner());
        if spare.len() < POOL_SPARE_MAX {
            spare.push(buf);
        }
    }
}

/// 每包快路径要用的会话句柄（收进一份 `Arc`：每包只做一次引用计数）
///
/// 早先每包为 tx / stats / last_active / verdict / pool 各克隆一次 `Arc`（5 次原子加），
/// 现在统一挂在 `SessionInner` 下，热路径取句柄只克隆一个 `Arc`。
struct SessionInner {
    tx: mpsc::Sender<Vec<u8>>,
    stats: UdpStats,
    last_active: AtomicU64,
    /// 来源判定缓存（随策略/库代际校验）
    verdict: VerdictCache,
    /// 发送载荷缓冲池
    pool: VecPool,
}

type SessionHandle = Arc<SessionInner>;

/// 会话表条目
struct Session {
    /// 区分同一源地址的先后会话，避免旧任务把新会话删掉
    epoch: u64,
    inner: SessionHandle,
    started_at: i64,
    /// 在途会话计数：随条目移除自动减一
    _guard: ActiveGuard,
    /// 并发流配额：随条目移除自动归还（本机归属没有客户端会话，因此没有配额）
    _stream_slot: Option<StreamSlot>,
}

/// 起一条「崩溃能自愈」的 UDP 收包任务
///
/// 与 TCP accept / 域名端口共用 [`crate::tunnel::supervise::supervise`]：panic 或
/// 未取消自行退出时按退避重建 UDP socket（同一公网端口）并计入
/// `frl_tunnel_restarts_total`，不再让端口静默失联而 DB 仍显示 `running`。
pub fn spawn(ctx: Arc<UdpCtx>, socket: UdpSocket) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // 第一次用 reconcile 里已经 bind 好的 socket，之后的重建自己重新 bind
        let cancel = ctx.shared.cancel.clone();
        let mut pending = Some(socket);
        let scope = crate::tunnel::supervise::Scope::Tunnel(ctx.shared.tunnel_id);
        let restarts =
            crate::tunnel::supervise::supervise(&cancel, scope, "UDP 隧道接收循环", {
                let ctx = Arc::clone(&ctx);
                move || {
                    let ctx = Arc::clone(&ctx);
                    let bound = pending.take();
                    async move {
                        let socket = match bound {
                            Some(socket) => Some(socket),
                            None => {
                                let port = ctx.shared.public_port;
                                match crate::bind::bind_tunnel_udp(port) {
                                    Ok(socket) => {
                                        tracing::info!(
                                            tunnel_id = ctx.shared.tunnel_id,
                                            port,
                                            "UDP 隧道监听已重建"
                                        );
                                        Some(socket)
                                    }
                                    Err(err) => {
                                        tracing::debug!(
                                            tunnel_id = ctx.shared.tunnel_id,
                                            port,
                                            error = %err,
                                            "重建 UDP 隧道监听失败，退避后重试"
                                        );
                                        None
                                    }
                                }
                            }
                        };
                        match socket {
                            Some(socket) => {
                                run(ctx, socket).await;
                                true
                            }
                            None => false,
                        }
                    }
                }
            })
            .await;
        crate::tunnel::supervise::log_summary(scope, "UDP 隧道接收循环", restarts);
    })
}

/// 启动 UDP 隧道监听
pub async fn run(ctx: Arc<UdpCtx>, socket: UdpSocket) {
    let runtime = Arc::new(UdpRuntime {
        ctx,
        socket: Arc::new(socket),
        sessions: Arc::new(StdRwLock::new(HashMap::new())),
        pending: Arc::new(StdRwLock::new(HashMap::new())),
        epoch: Arc::new(AtomicU64::new(0)),
    });
    // 热路径直接用共享体的引用（一次解引用），逐包访问不再穿过两层 `Arc`
    let shared: &TunnelShared = &runtime.ctx.shared;
    let cancel = shared.cancel.clone();

    tracing::info!(
        tunnel_id = shared.tunnel_id,
        client = %shared.client_name(),
        port = shared.public_port,
        max_sessions = runtime.ctx.max_sessions,
        "UDP 隧道已监听公网端口"
    );

    let janitor = tokio::spawn(janitor_loop(Arc::clone(&runtime)));

    let mut buf = vec![0u8; UDP_MAX_PAYLOAD + 1];
    loop {
        let received = tokio::select! {
            _ = cancel.cancelled() => break,
            result = runtime.socket.recv_from(&mut buf) => result,
        };
        let (len, peer) = match received {
            Ok(received) => received,
            Err(err) => {
                tracing::warn!(tunnel_id = shared.tunnel_id, error = %err, "UDP 接收失败");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        if len > UDP_MAX_PAYLOAD {
            shared.counters.drop_inc(DropReason::Oversize);
            tracing::warn!(tunnel_id = shared.tunnel_id, len, "UDP 包超出上限，已丢弃");
            continue;
        }

        // 已建会话：来源判定走会话缓存（只在策略或库变化时重算），每包只取一次
        // 会话表读锁；尚无会话才走完整判定再建会话（建会话慢不拖住快路径）。
        let handle = match lookup_session(&runtime.sessions, peer) {
            Some(handle) => {
                let verdict = cached_verdict(shared, &handle.verdict, peer);
                if !matches!(verdict, SourceVerdict::Allow) {
                    // 日志/连接记录用归一后的来源地址；会话表键与回包地址仍是原始 peer
                    deny_packet(shared, crate::bind::canonical_peer(peer), verdict);
                    continue;
                }
                handle
            }
            None => {
                let verdict = evaluate_source(shared, peer);
                if !matches!(verdict, SourceVerdict::Allow) {
                    deny_packet(shared, crate::bind::canonical_peer(peer), verdict);
                    continue;
                }
                // 慢路径（选路 / 开流最长 10s，本机连目标同理）绝不在收包循环里 await：
                // 早先同步 await 会让整条 UDP 隧道在新会话建立期间不回收任何包。
                // 这里只登记占位并 spawn；同源在建期间的包直接丢弃（UDP 本就允许丢包），
                // 失败留 1s 冷却，避免高 pps 下每个包都触发一次建连任务。
                if !claim_pending(&runtime.pending, peer) {
                    shared.counters.drop_inc(DropReason::OpenStream);
                    continue;
                }
                let first_packet = buf[..len].to_vec();
                let key = verdict_key(shared);
                let task_runtime = Arc::clone(&runtime);
                tokio::spawn(async move {
                    let built =
                        create_session(&task_runtime, peer, key, verdict, Some(first_packet))
                            .await
                            .is_some();
                    let mut map = task_runtime
                        .pending
                        .write()
                        .unwrap_or_else(|err| err.into_inner());
                    if built {
                        map.remove(&peer);
                    } else {
                        map.insert(peer, now_ms() + PENDING_FAIL_COOLDOWN_MS);
                    }
                });
                continue;
            }
        };

        handle.last_active.store(now_ms() as u64, Ordering::Relaxed);
        let mut payload = handle.pool.take();
        payload.clear();
        payload.extend_from_slice(&buf[..len]);
        if let Err(err) = handle.tx.try_send(payload) {
            match err {
                mpsc::error::TrySendError::Full(payload)
                | mpsc::error::TrySendError::Closed(payload) => handle.pool.put(payload),
            }
            // 队列满说明该会话下游已经跟不上；丢弃并计数，不能阻塞其它会话
            shared.counters.drop_inc(DropReason::QueueFull);
            tracing::debug!(tunnel_id = shared.tunnel_id, %peer, "UDP 会话发送队列已满，丢包");
        } else {
            // 只结算真正进入转发队列的字节，口径与 TCP（写成功才计数）保持一致。
            // 早先这里只写会话级 `UdpStats`，隧道级 `counters.bytes_*` 从未累加，
            // 于是 UDP 隧道在管理面/指标里的流量恒为 0。
            handle
                .stats
                .bytes_in
                .fetch_add(len as u64, Ordering::Relaxed);
            shared.counters.add_in(len as u64);
        }
    }

    runtime
        .sessions
        .write()
        .unwrap_or_else(|err| err.into_inner())
        .clear();
    runtime
        .pending
        .write()
        .unwrap_or_else(|err| err.into_inner())
        .clear();
    janitor.abort();
    tracing::info!(tunnel_id = shared.tunnel_id, "UDP 隧道监听已停止");
}

/// 尝试为某来源占一个建连名额：已在建立中 / 冷却中 / 名额已满时返回 `false`
fn claim_pending(pending: &PendingMap, peer: SocketAddr) -> bool {
    let now = now_ms();
    let mut map = pending.write().unwrap_or_else(|err| err.into_inner());
    if let Some(&until) = map.get(&peer)
        && now < until
    {
        return false;
    }
    // 过期条目由 janitor 回收；已有同源条目的覆盖不会增大表
    if map.len() >= PENDING_MAX && !map.contains_key(&peer) {
        return false;
    }
    map.insert(peer, now + PENDING_LEASE_MS);
    true
}

/// 取已建立且仍存活的会话句柄（不创建）
fn lookup_session(
    sessions: &StdRwLock<HashMap<SocketAddr, Session>>,
    peer: SocketAddr,
) -> Option<SessionHandle> {
    let map = sessions.read().unwrap_or_else(|err| err.into_inner());
    let session = map.get(&peer)?;
    if session.inner.tx.is_closed() {
        return None;
    }
    Some(Arc::clone(&session.inner))
}

/// 当前来源判定的缓存键（三次原子读）
fn verdict_key(shared: &TunnelShared) -> VerdictKey {
    VerdictKey {
        policy: shared.policy.revision(),
        global: shared.security.global_geo().generation(),
        geo: shared.geo.generation(),
    }
}

/// 完整来源判定：ACL → 国家名单
fn evaluate_source(shared: &TunnelShared, peer: SocketAddr) -> SourceVerdict {
    let acl_verdict = shared.policy.acl_verdict(peer.ip());
    if !matches!(acl_verdict, None | Some(crate::acl::AclVerdict::Allow))
        && let Some(verdict) = acl_verdict
    {
        return SourceVerdict::Acl(verdict);
    }
    // 国家名单（全局 ∧ 隧道）：两级都空时两次原子读就返回，不查库。
    // 与 TCP 走同一个判定入口，日志、指标与拒绝记录口径也一致（含全局/隧道归属）。
    let verdict = shared
        .policy
        .country_gate(peer.ip(), &shared.geo, shared.security.global_geo());
    if verdict != CountryGate::Allow {
        return SourceVerdict::Geo(verdict);
    }
    SourceVerdict::Allow
}

/// 取会话级来源判定；缓存键过期（策略 / 全局规则 / GeoIP 库变了）时重算并写回
fn cached_verdict(shared: &TunnelShared, cache: &VerdictCache, peer: SocketAddr) -> SourceVerdict {
    let key = verdict_key(shared);
    {
        let cached = cache.read().unwrap_or_else(|err| err.into_inner());
        if cached.key == key {
            return cached.verdict;
        }
    }
    let verdict = evaluate_source(shared, peer);
    *cache.write().unwrap_or_else(|err| err.into_inner()) = CachedVerdict { key, verdict };
    verdict
}

/// 被来源闸门拒绝的包：计数、节流日志、按开关注入拒绝日志
fn deny_packet(shared: &TunnelShared, peer: SocketAddr, verdict: SourceVerdict) {
    match verdict {
        SourceVerdict::Allow => {}
        SourceVerdict::Acl(verdict) => {
            shared.counters.drop_inc(DropReason::Acl);
            tracing::debug!(
                tunnel_id = shared.tunnel_id,
                %peer,
                "来源地址不在隧道允许范围，UDP 包已丢弃"
            );
            // 拒绝入表（15 册阶段 3）：无锁计数 + 窗口首条落库，落库语义与 TCP 一致
            if shared.reject_log.enabled()
                && let Some(key) = RejectKey::of_acl(verdict)
                && let Some(text) = shared.reject_log.note_udp(key, now_ms())
            {
                shared.connlog.record(ConnLogEntry::denied(
                    shared.tunnel_id,
                    shared.client_id,
                    peer,
                    text,
                ));
            }
        }
        SourceVerdict::Geo(gate) => {
            shared.counters.drop_inc(DropReason::Geo);
            // 记录与控制台日志共用 `note_country_denied` 的同一道 60s 窗口
            let note = shared
                .policy
                .note_country_denied(shared.tunnel_id, peer, &gate);
            if shared.reject_log.enabled()
                && let Some(note) = note
            {
                shared.connlog.record(ConnLogEntry::denied(
                    shared.tunnel_id,
                    shared.client_id,
                    peer,
                    note.text(),
                ));
            }
        }
    }
}

/// 尚无会话时的慢路径：建流 / 建连并登记进会话表
///
/// 建流与连目标都在会话表锁外完成（单会话慢不再拖住整条隧道的收包与 janitor，
/// F4 的修复点）；登记时再查一次重与容量（见 [`insert_session`]）。
async fn create_session(
    run: &Arc<UdpRuntime>,
    peer: SocketAddr,
    key: VerdictKey,
    verdict: SourceVerdict,
    first_packet: Option<Vec<u8>>,
) -> Option<SessionHandle> {
    let ctx = &run.ctx;
    let shared: &TunnelShared = &ctx.shared;
    // 取消（隧道停用）后不再建会话：主循环已退出，此时登记的会话没人回收
    if shared.cancel.is_cancelled() {
        return None;
    }
    // 快路径与容量预检：锁内只做同步操作，取出即释放（慢路径每新会话只取一次写锁）
    {
        let mut map = run.sessions.write().unwrap_or_else(|err| err.into_inner());
        if let Some(session) = map.get(&peer) {
            if !session.inner.tx.is_closed() {
                let handle = Arc::clone(&session.inner);
                // 预检窗口内别人刚登记了会话：首包转交给它，别静默丢掉
                if let Some(packet) = first_packet {
                    let _ = handle.tx.try_send(packet);
                }
                return Some(handle);
            }
            // 发送端已关闭说明会话已死，先清掉再重建（也避免陈旧条目占满容量）
            map.remove(&peer);
        }
        if map.len() >= ctx.max_sessions {
            shared.counters.drop_inc(DropReason::TableFull);
            return None;
        }
    }

    // 以下建流全部在锁外：单会话建流慢（客户端离目标远、目标不可达）不再拖住
    // 整条隧道的收包与 janitor —— 这是 F4 的修复点。
    if shared.local {
        return local_session(run, peer, key, verdict, first_packet).await;
    }
    let Ok(tunnel_id) = u32::try_from(shared.tunnel_id) else {
        tracing::warn!(tunnel_id = shared.tunnel_id, "隧道 id 超出 u32 范围");
        return None;
    };
    // 选路 + 配额 + 开流 + 写流头：失败会摘除坏会话并换另一条会话重试一次（与 TCP 共用）
    let mut head_buf = [0u8; STREAM_HEAD_MAX_LEN];
    let head_len = StreamHead::new(tunnel_id, StreamKind::Udp).encode_into(&mut head_buf);
    let head = &head_buf[..head_len];
    let (stream, stream_slot) =
        match open_tunnel_stream(&shared.registry, shared.client_id, head).await {
            Ok(opened) => opened,
            Err(OpenError::Offline) => {
                shared.counters.drop_inc(DropReason::Offline);
                tracing::debug!(tunnel_id = shared.tunnel_id, "客户端不在线，UDP 包已丢弃");
                return None;
            }
            Err(OpenError::Quota) => {
                shared.counters.drop_inc(DropReason::Quota);
                tracing::debug!(
                    tunnel_id = shared.tunnel_id,
                    "并发流已达上限，UDP 会话未建立"
                );
                return None;
            }
            Err(OpenError::OpenStream(err)) => {
                shared.counters.drop_inc(DropReason::OpenStream);
                tracing::debug!(
                    tunnel_id = shared.tunnel_id,
                    error = %format!("{err:#}"),
                    "会话上开流/写头失败，UDP 会话未建立"
                );
                return None;
            }
        };
    if shared.cancel.is_cancelled() {
        return None;
    }

    let session_id = shared.tunnel_id;
    let NewSession {
        inner,
        mut rx,
        epoch: session_epoch,
    } = match insert_session(run, peer, Some(stream_slot), key, verdict, first_packet) {
        Some(Inserted::New(session)) => session,
        // 并发建流时别人已经插好一条：复用它，自己这条流直接丢弃（对端会看到 FIN）
        Some(Inserted::Existing(handle)) => {
            drop(stream);
            return Some(handle);
        }
        // 容量 / 并发上限已满（已计入 dropped）：流与配额随作用域归还
        None => {
            drop(stream);
            return None;
        }
    };
    if shared.cancel.is_cancelled() {
        // 刚登记就遇到取消：立即回收，不挂转发任务（主循环已退出，没人替它回收）
        drop(stream);
        finish_session(shared, &run.sessions, peer, session_epoch);
        return None;
    }
    tracing::debug!(tunnel_id = shared.tunnel_id, %peer, "已建立 UDP 会话");

    let (mut reader, mut writer) = tokio::io::split(stream);

    // 写：公网包 → 隧道流（队列里已就绪的包合并成一段连续帧一次写出）
    let writer_inner = Arc::clone(&inner);
    tokio::spawn(async move {
        // 复用一块成帧缓冲；载荷缓冲编码完即回池，避免每包一次分配。
        // 容量按实际攒到的数据增长，空闲会话不再先占 64 KiB
        let mut frame = Vec::new();
        while let Some(first) = rx.recv().await {
            frame.clear();
            if let Err(err) = append_udp_frame(&mut frame, &first) {
                writer_inner.pool.put(first);
                tracing::debug!(tunnel_id = session_id, error = %err, "UDP 包编码失败，已丢弃");
                continue;
            }
            writer_inner.pool.put(first);
            // 写合并：只排空已入队的包，不等待、不增加延迟；流上仍是连续的
            // `[len][payload]`，与逐包写协议兼容
            let mut closed = false;
            while frame.len() < UDP_WRITE_BATCH {
                match rx.try_recv() {
                    Ok(payload) => {
                        let encoded = append_udp_frame(&mut frame, &payload);
                        writer_inner.pool.put(payload);
                        if let Err(err) = encoded {
                            tracing::debug!(
                                tunnel_id = session_id,
                                error = %err,
                                "UDP 包编码失败，已丢弃"
                            );
                        }
                    }
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        closed = true;
                        break;
                    }
                }
            }
            if writer.write_all(&frame).await.is_err() {
                break;
            }
            if closed {
                break;
            }
        }
        let _ = writer.shutdown().await;
    });

    // 读：目标回包 → 公网源地址；结束时回收会话
    {
        let socket = Arc::clone(&run.socket);
        let reader_inner = Arc::clone(&inner);
        let sessions = Arc::clone(&run.sessions);
        let ctx = Arc::clone(ctx);
        tokio::spawn(async move {
            // 按需增长一次，之后整条会话复用（不回缩，上限 UDP_MAX_PAYLOAD）
            let mut payload = Vec::new();
            loop {
                let mut len_buf = [0u8; UDP_FRAME_LEN];
                if reader.read_exact(&mut len_buf).await.is_err() {
                    break;
                }
                let Ok(len) = decode_udp_len(len_buf) else {
                    tracing::warn!(tunnel_id = ctx.shared.tunnel_id, "UDP 分帧长度非法，关闭流");
                    break;
                };
                if payload.len() < len {
                    payload.resize(len, 0);
                }
                if reader.read_exact(&mut payload[..len]).await.is_err() {
                    break;
                }
                if socket.send_to(&payload[..len], peer).await.is_err() {
                    break;
                }
                // 发送成功才结算：口径与收包侧、TCP 侧一致
                reader_inner
                    .stats
                    .bytes_out
                    .fetch_add(len as u64, Ordering::Relaxed);
                ctx.shared.counters.add_out(len as u64);
            }
            finish_session(&ctx.shared, &sessions, peer, session_epoch);
        });
    }

    Some(inner)
}

/// 本机归属的会话：上游换成 connected UDP socket，其余与会话表口径完全一致
///
/// 与远端路径的差别只有「上游是谁」：远端从客户端会话开一条流并写 `[len][payload]`
/// 分帧，本机直接把数据报发给目标。因此这里不占用并发流配额（那个配额按客户端
/// 会话结算，本机归属没有会话），容量上限仍由 `max_udp_sessions_per_tunnel` 与
/// `max_conns` 兜住。
async fn local_session(
    run: &Arc<UdpRuntime>,
    peer: SocketAddr,
    key: VerdictKey,
    verdict: SourceVerdict,
    first_packet: Option<Vec<u8>>,
) -> Option<SessionHandle> {
    let ctx = &run.ctx;
    let shared: &TunnelShared = &ctx.shared;
    let target = match crate::tunnel::local::connect_udp(ctx).await {
        Ok(socket) => Arc::new(socket),
        Err(err) => {
            shared.counters.drop_inc(DropReason::OpenStream);
            tracing::debug!(
                tunnel_id = shared.tunnel_id,
                %peer,
                error = %format!("{err:#}"),
                "本机 UDP 目标连接失败，包已丢弃"
            );
            return None;
        }
    };

    if shared.cancel.is_cancelled() {
        return None;
    }
    let NewSession {
        inner,
        mut rx,
        epoch: session_epoch,
    } = match insert_session(run, peer, None, key, verdict, first_packet) {
        Some(Inserted::New(session)) => session,
        // 并发建连时别人已经插好一条：复用它，自己这条到目标的连接随作用域丢弃
        Some(Inserted::Existing(handle)) => return Some(handle),
        None => return None,
    };
    if shared.cancel.is_cancelled() {
        finish_session(shared, &run.sessions, peer, session_epoch);
        return None;
    }
    tracing::debug!(tunnel_id = shared.tunnel_id, %peer, "已建立本机 UDP 会话");

    // 本机归属没有「流被对端关掉」这个信号：目标不回包时 `recv` 会一直挂着，
    // 所以用 token 把上下行绑在一起——上行结束（janitor 回收会话 → 发送端被丢弃）
    // 就取消下行，否则每个空闲会话都会留下一个永远阻塞的任务和 fd。
    let stop = CancellationToken::new();

    // 上行：公网包 → 目标（connected socket，地址固定，不做放大器）
    {
        let target = Arc::clone(&target);
        let stop = stop.clone();
        let inner = Arc::clone(&inner);
        tokio::spawn(async move {
            while let Some(payload) = rx.recv().await {
                let sent = target.send(&payload).await.is_ok();
                inner.pool.put(payload);
                if !sent {
                    break;
                }
            }
            stop.cancel();
        });
    }

    // 下行：目标回包 → 公网源地址；结束时回收会话
    {
        let socket = Arc::clone(&run.socket);
        let sessions = Arc::clone(&run.sessions);
        let ctx = Arc::clone(ctx);
        let stats = Arc::clone(&inner);
        tokio::spawn(async move {
            // 回包接收缓冲按需增长（初始 2 KiB，超出当前上限的包丢弃并扩容，
            // 见 `frl_transport::udp_buf`）：本机 UDP 会话不再各预置 65 KiB
            let mut reply = frl_transport::udp_buf::DatagramRecvBuf::new();
            loop {
                let len = tokio::select! {
                    _ = stop.cancelled() => break,
                    received = target.recv(reply.buffer_mut()) => match received {
                        Ok(len) => len,
                        Err(_) => break,
                    },
                };
                let Some(payload) = reply.accept(len) else {
                    tracing::debug!(
                        tunnel_id = ctx.shared.tunnel_id,
                        %peer,
                        len,
                        "本机 UDP 回包超出当前接收缓冲，已丢弃并扩容"
                    );
                    continue;
                };
                if socket.send_to(payload, peer).await.is_err() {
                    break;
                }
                stats
                    .stats
                    .bytes_out
                    .fetch_add(len as u64, Ordering::Relaxed);
                ctx.shared.counters.add_out(len as u64);
            }
            stop.cancel();
            finish_session(&ctx.shared, &sessions, peer, session_epoch);
        });
    }

    Some(inner)
}

/// 一条刚登记进会话表的新会话：共享句柄与上行接收端交给调用方去接上下游
struct NewSession {
    inner: SessionHandle,
    rx: mpsc::Receiver<Vec<u8>>,
    epoch: u64,
}

/// `insert_session` 的两种结果
enum Inserted {
    /// 并发建流 / 建连时别人已经插好一条：复用它，调用方把自己刚建的上游丢弃
    Existing(SessionHandle),
    New(NewSession),
}

/// 把一条新建的会话登记进会话表（远端与本机两条路径共用）
///
/// 锁内只有同步操作：查重 → 查容量 → 原子预占并发槽 → 插入。建流 / 建连都在锁外
/// 完成（单会话慢不再拖住整条隧道的收包与 janitor，F4 的修复点），因此回到锁内时
/// 别人可能已经插好同源地址的会话——这时复用它，本条上游作废；容量或并发上限已满
/// 则放弃本条并计入 `dropped`，并发流配额随传入的 `stream_slot` 一并归还。
fn insert_session(
    run: &Arc<UdpRuntime>,
    peer: SocketAddr,
    stream_slot: Option<StreamSlot>,
    key: VerdictKey,
    verdict: SourceVerdict,
    first_packet: Option<Vec<u8>>,
) -> Option<Inserted> {
    let ctx = &run.ctx;
    let shared: &TunnelShared = &ctx.shared;
    let (tx, rx) = mpsc::channel::<Vec<u8>>(SESSION_QUEUE);
    let session_epoch = run.epoch.fetch_add(1, Ordering::Relaxed) + 1;
    let max_conns = shared.max_conns.load(Ordering::Relaxed);
    let mut map = run.sessions.write().unwrap_or_else(|err| err.into_inner());
    if let Some(existing) = map.get(&peer) {
        if !existing.inner.tx.is_closed() {
            let handle = Arc::clone(&existing.inner);
            // 并发建会话时别人先登记成功：把首包转交给已有会话，避免丢掉首个包
            if let Some(packet) = first_packet {
                let _ = handle.tx.try_send(packet);
            }
            return Some(Inserted::Existing(handle));
        }
        map.remove(&peer);
    }
    if map.len() >= ctx.max_sessions {
        shared.counters.drop_inc(DropReason::TableFull);
        return None;
    }
    // 隧道级并发上限：按会话数原子预占（与 TCP 连接共用 `max_conns` 开关）
    let Some(slot) = AdmitSlot::reserve(Arc::clone(&shared.counters), max_conns) else {
        shared.counters.drop_inc(DropReason::TunnelLimit);
        tracing::debug!(
            tunnel_id = shared.tunnel_id,
            %peer,
            max = max_conns,
            "隧道并发会话已达上限，UDP 会话未建立"
        );
        return None;
    };
    // 首包先入队再登记进表：登记之后主循环立刻可能 lookup 到本会话并投递新包，
    // 先入队保证首包排在新包之前（会话内 FIFO 顺序）
    if let Some(packet) = first_packet {
        let _ = tx.try_send(packet);
    }
    let inner = Arc::new(SessionInner {
        tx: tx.clone(),
        stats: UdpStats::default(),
        last_active: AtomicU64::new(now_ms() as u64),
        verdict: StdRwLock::new(CachedVerdict { key, verdict }),
        pool: VecPool::default(),
    });
    map.insert(
        peer,
        Session {
            epoch: session_epoch,
            inner: Arc::clone(&inner),
            started_at: now_ms(),
            _guard: slot.into_active(),
            _stream_slot: stream_slot,
        },
    );
    drop(map);
    Some(Inserted::New(NewSession {
        inner,
        rx,
        epoch: session_epoch,
    }))
}

/// 会话回收定时器：空闲超时或发送端已关闭的条目移除
async fn janitor_loop(run: Arc<UdpRuntime>) {
    let idle_ms = run.ctx.idle.as_millis() as u64;
    let cancel = run.ctx.shared.cancel.clone();
    let mut ticker = tokio::time::interval(JANITOR_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = ticker.tick() => {}
        }
        let now = now_ms() as u64;
        // 清理过期的建连占位（租约 / 失败冷却已到期），避免只发包不建会话的来源把表撑大
        run.pending
            .write()
            .unwrap_or_else(|err| err.into_inner())
            .retain(|_, until| *until > now as i64);
        let expired: Vec<(SocketAddr, u64)> = {
            let map = run.sessions.read().unwrap_or_else(|err| err.into_inner());
            map.iter()
                .filter(|(_, session)| {
                    session.inner.tx.is_closed()
                        || now.saturating_sub(session.inner.last_active.load(Ordering::Relaxed))
                            > idle_ms
                })
                .map(|(peer, session)| (*peer, session.epoch))
                .collect()
        };
        for (peer, epoch) in expired {
            finish_session(&run.ctx.shared, &run.sessions, peer, epoch);
        }
    }
}

/// 移除会话（校验 epoch，避免删掉同源地址的新会话）并写连接日志
fn finish_session(
    shared: &TunnelShared,
    sessions: &StdRwLock<HashMap<SocketAddr, Session>>,
    peer: SocketAddr,
    epoch: u64,
) {
    let removed = {
        let mut map = sessions.write().unwrap_or_else(|err| err.into_inner());
        match map.get(&peer) {
            Some(session) if session.epoch == epoch => map.remove(&peer),
            _ => None,
        }
    };
    if let Some(session) = removed {
        let shown = crate::bind::canonical_peer(peer);
        shared.connlog.record(ConnLogEntry {
            tunnel_id: shared.tunnel_id,
            client_id: shared.client_id,
            remote: shown,
            started_at: session.started_at,
            ended_at: now_ms(),
            bytes_in: session.inner.stats.bytes_in.load(Ordering::Relaxed) as i64,
            bytes_out: session.inner.stats.bytes_out.load(Ordering::Relaxed) as i64,
            error: None,
            stage: crate::store::STAGE_CONN,
        });
        tracing::debug!(tunnel_id = shared.tunnel_id, peer = %shown, "UDP 会话已回收");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 建连占位：同一来源只允许一个在建任务；租约到期后可重新尝试
    #[test]
    fn pending_claim_dedups_per_peer_until_lease_expires() {
        let pending: PendingMap = StdRwLock::new(HashMap::new());
        let peer: SocketAddr = "192.0.2.10:5353".parse().unwrap();
        let other: SocketAddr = "192.0.2.11:5353".parse().unwrap();

        assert!(claim_pending(&pending, peer), "首次应为该来源占位");
        assert!(!claim_pending(&pending, peer), "占位期内同源不应重复建连");
        assert!(claim_pending(&pending, other), "不同来源互不影响");

        // 模拟租约/冷却到期：到期后允许再次尝试
        pending
            .write()
            .unwrap_or_else(|err| err.into_inner())
            .insert(peer, 0);
        assert!(claim_pending(&pending, peer), "到期后应允许重新建连");
    }

    /// 占位表上限：满载时新来源被挡下（同源覆盖不占新名额）
    #[test]
    fn pending_claim_respects_capacity() {
        let pending: PendingMap = StdRwLock::new(HashMap::new());
        {
            let mut map = pending.write().unwrap_or_else(|err| err.into_inner());
            for idx in 0..PENDING_MAX {
                let addr: SocketAddr = format!("198.51.100.{}:{}", idx / 256, idx % 256 + 1)
                    .parse()
                    .unwrap();
                map.insert(addr, i64::MAX);
            }
        }
        let fresh: SocketAddr = "203.0.113.1:1".parse().unwrap();
        assert!(!claim_pending(&pending, fresh), "满载时新来源应被挡下");
    }
}

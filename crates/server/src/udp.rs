//! UDP 端口映射（M3）。
//!
//! 会话表 `key = 源 IP:端口`：首次收到某源地址的包就开一条流（流头 `kind=udp`），
//! 之后每包按 `[u16 len][payload]` 分帧；目标回包走同一条流回到原源地址。
//! 会话空闲按 `udp_session_idle_secs`（默认 60s）回收，表容量按
//! `max_udp_sessions_per_tunnel`（默认 8192）限制，超限与队列满都计入 `dropped`。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::RwLock as StdRwLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use frl_proto::stream::{
    StreamHead, StreamKind, UDP_FRAME_LEN, UDP_MAX_PAYLOAD, decode_udp_len, encode_udp_frame_into,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UdpSocket;
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

use crate::connlog::ConnLogger;
use crate::registry::{Registry, StreamSlot};
use crate::security::Security;
use crate::store::{ConnLogEntry, now_ms};
use crate::tunnel::{ActiveGuard, DropReason, RejectKey, TunnelCounters};

/// 会话空闲检查间隔
const JANITOR_INTERVAL: Duration = Duration::from_secs(1);
/// 单会话发送队列长度，满即丢包（UDP 没有重传语义，积压只会放大延迟）
const SESSION_QUEUE: usize = 256;

/// 一条 UDP 隧道的运行上下文
pub struct UdpCtx {
    pub tunnel_id: i64,
    pub client_id: i64,
    pub client_name: String,
    pub public_port: u16,
    pub registry: Registry,
    pub connlog: ConnLogger,
    pub counters: Arc<TunnelCounters>,
    pub max_sessions: usize,
    pub idle: Duration,
    /// 并发流配额用（UDP 会话同样算一条流）
    pub security: Arc<Security>,
    /// 来源规则：UDP 没有 accept 环节，只能在建会话（收到第一个包）时按来源判断
    pub policy: Arc<crate::tunnel::SourcePolicy>,
    /// 数据面国家黑白名单的本地库
    pub geo: Arc<crate::geo::GeoStore>,
    /// 归属是「服务端自身」：会话上游是本地 socket，不找客户端开流
    pub local: bool,
    /// 当前目标；本地归属每个新会话读一次（改目标对已建会话不生效，下一次会话生效）
    pub target: Arc<StdRwLock<(String, u16)>>,
    /// 拒绝连接入表：开关与 60s 汇总窗口（与 TCP 同一个实现，按隧道各自一份）
    pub reject_log: Arc<crate::tunnel::RejectLog>,
}

/// 单会话计数
#[derive(Default)]
struct UdpStats {
    bytes_in: AtomicU64,
    bytes_out: AtomicU64,
}

/// 会话表条目
struct Session {
    /// 区分同一源地址的先后会话，避免旧任务把新会话删掉
    epoch: u64,
    tx: mpsc::Sender<Vec<u8>>,
    last_active: Arc<AtomicU64>,
    stats: Arc<UdpStats>,
    started_at: i64,
    /// 在途会话计数：随条目移除自动减一
    _guard: ActiveGuard,
    /// 并发流配额：随条目移除自动归还（本机归属没有客户端会话，因此没有配额）
    _stream_slot: Option<StreamSlot>,
}

/// 启动 UDP 隧道监听
pub async fn run(ctx: Arc<UdpCtx>, socket: UdpSocket, cancel: CancellationToken) {
    let socket = Arc::new(socket);
    let sessions: Arc<Mutex<HashMap<SocketAddr, Session>>> = Arc::new(Mutex::new(HashMap::new()));
    let epoch = Arc::new(AtomicU64::new(0));

    tracing::info!(
        tunnel_id = ctx.tunnel_id,
        client = %ctx.client_name,
        port = ctx.public_port,
        max_sessions = ctx.max_sessions,
        "UDP 隧道已监听公网端口"
    );

    let janitor = tokio::spawn(janitor_loop(
        Arc::clone(&ctx),
        Arc::clone(&sessions),
        cancel.clone(),
    ));

    let mut buf = vec![0u8; UDP_MAX_PAYLOAD + 1];
    loop {
        let received = tokio::select! {
            _ = cancel.cancelled() => break,
            result = socket.recv_from(&mut buf) => result,
        };
        let (len, peer) = match received {
            Ok(received) => received,
            Err(err) => {
                tracing::warn!(tunnel_id = ctx.tunnel_id, error = %err, "UDP 接收失败");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        if len > UDP_MAX_PAYLOAD {
            ctx.counters.drop_inc(DropReason::Oversize);
            tracing::warn!(tunnel_id = ctx.tunnel_id, len, "UDP 包超出上限，已丢弃");
            continue;
        }
        // 来源规则：每个包都判一次，比「建会话时判一次」更可靠——UDP 源地址可以
        // 伪造，会话随着源地址走，按包判定才不会漏。初版完全没接这条规则，导致
        // UDP 隧道的 allow_cidrs/deny_cidrs 配了等于没配（复审 R2）。
        //
        // 判定只做一次：verdict 同时供放行判断与拒绝归因——为拿文案再查一遍规则
        // 表要在 policy 的 Mutex 里排队，被扫时万级 pps 不可接受（15 册阶段 3）。
        let acl_verdict = ctx.policy.acl_verdict(peer.ip());
        if !matches!(acl_verdict, None | Some(crate::acl::AclVerdict::Allow)) {
            ctx.counters.drop_inc(DropReason::Acl);
            tracing::debug!(
                tunnel_id = ctx.tunnel_id,
                %peer,
                "来源地址不在隧道允许范围，UDP 包已丢弃"
            );
            // 拒绝入表（15 册阶段 3）：无锁计数 + 窗口首条落库，落库语义与 TCP 一致
            if ctx.reject_log.enabled()
                && let Some(verdict) = acl_verdict
                && let Some(key) = RejectKey::of_acl(verdict)
                && let Some(text) = ctx.reject_log.note_udp(key, now_ms())
            {
                ctx.connlog.record(ConnLogEntry::denied(
                    ctx.tunnel_id,
                    ctx.client_id,
                    peer,
                    text,
                ));
            }
            continue;
        }
        // 国家名单（全局 ∧ 隧道）：两级都空时两次原子读就返回，不查库。
        // 与 TCP 走同一个判定入口，日志、指标与拒绝记录口径也一致（含全局/隧道归属）。
        let verdict = ctx
            .policy
            .country_gate(peer.ip(), &ctx.geo, ctx.security.global_geo());
        if verdict != crate::tunnel::CountryGate::Allow {
            ctx.counters.drop_inc(DropReason::Geo);
            // 记录与控制台日志共用 `note_country_denied` 的同一道 60s 窗口
            let note = ctx
                .policy
                .note_country_denied(ctx.tunnel_id, peer, &verdict);
            if ctx.reject_log.enabled()
                && let Some(note) = note
            {
                ctx.connlog.record(ConnLogEntry::denied(
                    ctx.tunnel_id,
                    ctx.client_id,
                    peer,
                    note.text(),
                ));
            }
            continue;
        }
        let payload = &buf[..len];

        let Some((tx, stats, last_active)) =
            session_of(&ctx, &sessions, &socket, &epoch, peer).await
        else {
            continue;
        };
        last_active.store(now_ms() as u64, Ordering::Relaxed);
        if tx.try_send(payload.to_vec()).is_err() {
            // 队列满说明该会话下游已经跟不上；丢弃并计数，不能阻塞其它会话
            ctx.counters.drop_inc(DropReason::QueueFull);
            tracing::debug!(tunnel_id = ctx.tunnel_id, %peer, "UDP 会话发送队列已满，丢包");
        } else {
            // 只结算真正进入转发队列的字节，口径与 TCP（写成功才计数）保持一致。
            // 早先这里只写会话级 `UdpStats`，隧道级 `counters.bytes_*` 从未累加，
            // 于是 UDP 隧道在管理面/指标里的流量恒为 0。
            stats.bytes_in.fetch_add(len as u64, Ordering::Relaxed);
            ctx.counters.add_in(len as u64);
        }
    }

    sessions.lock().await.clear();
    janitor.abort();
    tracing::info!(tunnel_id = ctx.tunnel_id, "UDP 隧道监听已停止");
}

/// 取该源地址的会话发送端；不存在则新建一条流
async fn session_of(
    ctx: &Arc<UdpCtx>,
    sessions: &Arc<Mutex<HashMap<SocketAddr, Session>>>,
    socket: &Arc<UdpSocket>,
    epoch: &Arc<AtomicU64>,
    peer: SocketAddr,
) -> Option<(mpsc::Sender<Vec<u8>>, Arc<UdpStats>, Arc<AtomicU64>)> {
    // 快路径与容量预检：锁内只做同步操作，取出即释放
    {
        let mut map = sessions.lock().await;
        if let Some(session) = map.get(&peer) {
            // 发送端已关闭说明会话已死，先清掉再重建
            if !session.tx.is_closed() {
                return Some((
                    session.tx.clone(),
                    Arc::clone(&session.stats),
                    Arc::clone(&session.last_active),
                ));
            }
            map.remove(&peer);
        }
        if map.len() >= ctx.max_sessions {
            ctx.counters.drop_inc(DropReason::TableFull);
            return None;
        }
    }

    // 以下建流全部在锁外：单会话建流慢（客户端离目标远、目标不可达）不再拖住
    // 整条隧道的收包与 janitor —— 这是 F4 的修复点。
    if ctx.local {
        return local_session(ctx, sessions, socket, epoch, peer).await;
    }
    let Some(client_session) = ctx.registry.session_of(ctx.client_id).await else {
        ctx.counters.drop_inc(DropReason::Offline);
        tracing::debug!(tunnel_id = ctx.tunnel_id, "客户端不在线，UDP 包已丢弃");
        return None;
    };
    // 并发流配额：UDP 会话与 TCP 连接共用同一份上限
    let global_max = ctx.security.current().settings.max_streams_per_client;
    let Some(stream_slot) = ctx
        .registry
        .try_acquire_stream(ctx.client_id, global_max)
        .await
    else {
        ctx.counters.drop_inc(DropReason::Quota);
        tracing::debug!(tunnel_id = ctx.tunnel_id, "并发流已达上限，UDP 会话未建立");
        return None;
    };
    let Ok(tunnel_id) = u32::try_from(ctx.tunnel_id) else {
        tracing::warn!(tunnel_id = ctx.tunnel_id, "隧道 id 超出 u32 范围");
        return None;
    };
    let Ok(mut stream) = client_session.open_stream().await else {
        ctx.counters.drop_inc(DropReason::OpenStream);
        return None;
    };
    if stream
        .write_all(&StreamHead::new(tunnel_id, StreamKind::Udp).encode())
        .await
        .is_err()
        || stream.flush().await.is_err()
    {
        ctx.counters.drop_inc(DropReason::OpenStream);
        return None;
    }

    let session_id = ctx.tunnel_id;
    let NewSession {
        tx,
        mut rx,
        stats,
        last_active,
        epoch: session_epoch,
    } = match insert_session(ctx, sessions, epoch, peer, Some(stream_slot)).await {
        Some(Inserted::New(session)) => session,
        // 并发建流时别人已经插好一条：复用它，自己这条流直接丢弃（对端会看到 FIN）
        Some(Inserted::Existing(tx, stats, last_active)) => {
            drop(stream);
            return Some((tx, stats, last_active));
        }
        // 容量已满（已计入 dropped）：流与配额随作用域归还
        None => {
            drop(stream);
            return None;
        }
    };
    tracing::debug!(tunnel_id = ctx.tunnel_id, %peer, "已建立 UDP 会话");

    let (mut reader, mut writer) = tokio::io::split(stream);

    // 写：公网包 → 隧道流
    tokio::spawn(async move {
        // 复用一块缓冲：UDP 每个包都要成帧，逐包新建 Vec 等于给高 pps 白加一次分配
        let mut frame = Vec::new();
        while let Some(payload) = rx.recv().await {
            match encode_udp_frame_into(&mut frame, &payload) {
                Ok(()) => {
                    if writer.write_all(&frame).await.is_err() {
                        break;
                    }
                }
                Err(err) => {
                    tracing::debug!(tunnel_id = session_id, error = %err, "UDP 包编码失败，已丢弃");
                }
            }
        }
        let _ = writer.shutdown().await;
    });

    // 读：目标回包 → 公网源地址；结束时回收会话
    {
        let socket = Arc::clone(socket);
        let stats = Arc::clone(&stats);
        let sessions = Arc::clone(sessions);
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
                    tracing::warn!(tunnel_id = ctx.tunnel_id, "UDP 分帧长度非法，关闭流");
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
                stats.bytes_out.fetch_add(len as u64, Ordering::Relaxed);
                ctx.counters.add_out(len as u64);
            }
            finish_session(&ctx, &sessions, peer, session_epoch).await;
        });
    }

    Some((tx, stats, last_active))
}

/// 本机归属的会话：上游换成 connected UDP socket，其余与会话表口径完全一致
///
/// 与远端路径的差别只有「上游是谁」：远端从客户端会话开一条流并写 `[len][payload]`
/// 分帧，本机直接把数据报发给目标。因此这里不占用并发流配额（那个配额按客户端
/// 会话结算，本机归属没有会话），容量上限仍由 `max_udp_sessions_per_tunnel` 兜住。
async fn local_session(
    ctx: &Arc<UdpCtx>,
    sessions: &Arc<Mutex<HashMap<SocketAddr, Session>>>,
    socket: &Arc<UdpSocket>,
    epoch: &Arc<AtomicU64>,
    peer: SocketAddr,
) -> Option<(mpsc::Sender<Vec<u8>>, Arc<UdpStats>, Arc<AtomicU64>)> {
    let target = match crate::tunnel::local::connect_udp(ctx).await {
        Ok(socket) => Arc::new(socket),
        Err(err) => {
            ctx.counters.drop_inc(DropReason::OpenStream);
            tracing::debug!(
                tunnel_id = ctx.tunnel_id,
                %peer,
                error = %format!("{err:#}"),
                "本机 UDP 目标连接失败，包已丢弃"
            );
            return None;
        }
    };

    let NewSession {
        tx,
        mut rx,
        stats,
        last_active,
        epoch: session_epoch,
    } = match insert_session(ctx, sessions, epoch, peer, None).await {
        Some(Inserted::New(session)) => session,
        // 并发建连时别人已经插好一条：复用它，自己这条到目标的连接随作用域丢弃
        Some(Inserted::Existing(tx, stats, last_active)) => return Some((tx, stats, last_active)),
        None => return None,
    };
    tracing::debug!(tunnel_id = ctx.tunnel_id, %peer, "已建立本机 UDP 会话");

    // 本机归属没有「流被对端关掉」这个信号：目标不回包时 `recv` 会一直挂着，
    // 所以用 token 把上下行绑在一起——上行结束（janitor 回收会话 → 发送端被丢弃）
    // 就取消下行，否则每个空闲会话都会留下一个永远阻塞的任务和 fd。
    let stop = CancellationToken::new();

    // 上行：公网包 → 目标（connected socket，地址固定，不做放大器）
    {
        let target = Arc::clone(&target);
        let stop = stop.clone();
        tokio::spawn(async move {
            while let Some(payload) = rx.recv().await {
                if target.send(&payload).await.is_err() {
                    break;
                }
            }
            stop.cancel();
        });
    }

    // 下行：目标回包 → 公网源地址；结束时回收会话
    {
        let socket = Arc::clone(socket);
        let sessions = Arc::clone(sessions);
        let ctx = Arc::clone(ctx);
        let stats = Arc::clone(&stats);
        tokio::spawn(async move {
            // 回包缓冲按 UDP 单包上限预置：`recv` 截断是静默的，不能靠按需增长发现
            let mut reply = vec![0u8; UDP_MAX_PAYLOAD + 1];
            loop {
                let len = tokio::select! {
                    _ = stop.cancelled() => break,
                    received = target.recv(&mut reply) => match received {
                        Ok(len) => len,
                        Err(_) => break,
                    },
                };
                if socket.send_to(&reply[..len], peer).await.is_err() {
                    break;
                }
                stats.bytes_out.fetch_add(len as u64, Ordering::Relaxed);
                ctx.counters.add_out(len as u64);
            }
            stop.cancel();
            finish_session(&ctx, &sessions, peer, session_epoch).await;
        });
    }

    Some((tx, stats, last_active))
}

/// 一条刚登记进会话表的新会话：通道与计数交给调用方去接上下游
struct NewSession {
    tx: mpsc::Sender<Vec<u8>>,
    rx: mpsc::Receiver<Vec<u8>>,
    stats: Arc<UdpStats>,
    last_active: Arc<AtomicU64>,
    epoch: u64,
}

/// `insert_session` 的两种结果
enum Inserted {
    /// 并发建流 / 建连时别人已经插好一条：复用它，调用方把自己刚建的上游丢弃
    Existing(mpsc::Sender<Vec<u8>>, Arc<UdpStats>, Arc<AtomicU64>),
    New(NewSession),
}

/// 把一条新建的会话登记进会话表（远端与本机两条路径共用）
///
/// 锁内只有同步操作：查重 → 查容量 → 插入。建流 / 建连都在锁外完成（单会话慢不再
/// 拖住整条隧道的收包与 janitor，F4 的修复点），因此回到锁内时别人可能已经插好
/// 同源地址的会话——这时复用它，本条上游作废；容量已满则放弃本条并计入 `dropped`，
/// 并发流配额随传入的 `stream_slot` 一并归还。
async fn insert_session(
    ctx: &Arc<UdpCtx>,
    sessions: &Arc<Mutex<HashMap<SocketAddr, Session>>>,
    epoch: &Arc<AtomicU64>,
    peer: SocketAddr,
    stream_slot: Option<StreamSlot>,
) -> Option<Inserted> {
    let (tx, rx) = mpsc::channel::<Vec<u8>>(SESSION_QUEUE);
    let stats = Arc::new(UdpStats::default());
    let last_active = Arc::new(AtomicU64::new(now_ms() as u64));
    let session_epoch = epoch.fetch_add(1, Ordering::Relaxed) + 1;
    {
        let mut map = sessions.lock().await;
        if let Some(existing) = map.get(&peer) {
            if !existing.tx.is_closed() {
                return Some(Inserted::Existing(
                    existing.tx.clone(),
                    Arc::clone(&existing.stats),
                    Arc::clone(&existing.last_active),
                ));
            }
            map.remove(&peer);
        }
        if map.len() >= ctx.max_sessions {
            ctx.counters.drop_inc(DropReason::TableFull);
            return None;
        }
        map.insert(
            peer,
            Session {
                epoch: session_epoch,
                tx: tx.clone(),
                last_active: Arc::clone(&last_active),
                stats: Arc::clone(&stats),
                started_at: now_ms(),
                _guard: ActiveGuard::new(Arc::clone(&ctx.counters)),
                _stream_slot: stream_slot,
            },
        );
    }
    Some(Inserted::New(NewSession {
        tx,
        rx,
        stats,
        last_active,
        epoch: session_epoch,
    }))
}

/// 会话回收定时器：空闲超时或发送端已关闭的条目移除
async fn janitor_loop(
    ctx: Arc<UdpCtx>,
    sessions: Arc<Mutex<HashMap<SocketAddr, Session>>>,
    cancel: CancellationToken,
) {
    let idle_ms = ctx.idle.as_millis() as u64;
    let mut ticker = tokio::time::interval(JANITOR_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = ticker.tick() => {}
        }
        let now = now_ms() as u64;
        let expired: Vec<(SocketAddr, u64)> = {
            let map = sessions.lock().await;
            map.iter()
                .filter(|(_, session)| {
                    session.tx.is_closed()
                        || now.saturating_sub(session.last_active.load(Ordering::Relaxed)) > idle_ms
                })
                .map(|(peer, session)| (*peer, session.epoch))
                .collect()
        };
        for (peer, epoch) in expired {
            finish_session(&ctx, &sessions, peer, epoch).await;
        }
    }
}

/// 移除会话（校验 epoch，避免删掉同源地址的新会话）并写连接日志
async fn finish_session(
    ctx: &UdpCtx,
    sessions: &Mutex<HashMap<SocketAddr, Session>>,
    peer: SocketAddr,
    epoch: u64,
) {
    let removed = {
        let mut map = sessions.lock().await;
        match map.get(&peer) {
            Some(session) if session.epoch == epoch => map.remove(&peer),
            _ => None,
        }
    };
    if let Some(session) = removed {
        ctx.connlog.record(ConnLogEntry {
            tunnel_id: ctx.tunnel_id,
            client_id: ctx.client_id,
            remote: peer.to_string(),
            started_at: session.started_at,
            ended_at: now_ms(),
            bytes_in: session.stats.bytes_in.load(Ordering::Relaxed) as i64,
            bytes_out: session.stats.bytes_out.load(Ordering::Relaxed) as i64,
            error: None,
            stage: crate::store::STAGE_CONN,
        });
        tracing::debug!(tunnel_id = ctx.tunnel_id, %peer, "UDP 会话已回收");
    }
}

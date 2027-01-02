//! 在线会话注册表与并发配额。
//!
//! 写入方是 `bridge`（接入与会话收尾），读取方是 `tunnel`/`udp`（数据面开流与配额）
//! 和 `admin`（踢下线、改流上限）。因此它不属于承载握手逻辑，独立成模块，
//! 避免数据面反向依赖 `bridge` 的内部实现。
//!
//! ADR-014 第 4 条起，同一客户端可以**并行**持有多条会话（典型是 tcp 族一条 + udp 族一条）。
//! 所以注册表按「客户端 → 会话集合」组织，数据面开流时按 [`Selection`] 挑一条：
//!
//! - `primary_backup`（默认）：永远用最早建立的那条；它断开后集合里剩下的自动顶上，
//!   新连接走备线，已建立的流不迁移（不打断在途业务）。
//! - `round_robin`：每条新连接轮转一条，把多条承载的吞吐叠起来。

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};

use frl_proto::msg::{CAP_COMMAND_V1, Command, ConfigSync, has_cap};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::store::{ClientRow, now_ms};

/// 会话收尾钩子：参数为结束的 `session_id`
type SessionEndHook = Arc<dyn Fn(u64) + Send + Sync>;

/// 命令下发被阻塞的原因（管理面 `command_block_reason` 与 422 文案共用）
///
/// 优先级顺序见 14-command-channel.md §2.7：`server_disabled` → `policy_disabled` →
/// `offline` → `no_secure_session` → `no_capability` → `busy`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandBlockReason {
    ServerDisabled,
    PolicyDisabled,
    Offline,
    NoSecureSession,
    NoCapability,
    Busy,
}

impl CommandBlockReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ServerDisabled => "server_disabled",
            Self::PolicyDisabled => "policy_disabled",
            Self::Offline => "offline",
            Self::NoSecureSession => "no_secure_session",
            Self::NoCapability => "no_capability",
            Self::Busy => "busy",
        }
    }
}

/// 数据面选路策略（`settings.data_plane`）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selection {
    /// 主备：固定走最早建立的会话
    PrimaryBackup,
    /// 轮转：每条新连接换一条会话
    RoundRobin,
}

impl Selection {
    /// 解析设置值：未知值一律退回默认主备（宁可保守，不要因为写错一个词就乱选路）
    pub fn parse(text: Option<&str>) -> Self {
        match text.map(str::trim) {
            Some("round_robin") | Some("round-robin") | Some("roundrobin") => Self::RoundRobin,
            _ => Self::PrimaryBackup,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::PrimaryBackup => "primary_backup",
            Self::RoundRobin => "round_robin",
        }
    }

    fn code(self) -> u8 {
        match self {
            Self::PrimaryBackup => 0,
            Self::RoundRobin => 1,
        }
    }

    fn from_code(code: u8) -> Self {
        match code {
            1 => Self::RoundRobin,
            _ => Self::PrimaryBackup,
        }
    }
}

/// 会话 RTT 采样：控制面写、管理面读
///
/// 测量方式是**旁路**在已有心跳上的：服务端回完对端 `Pong` 之后，顺手发一个自己的
/// `Ping`；对端本来就对 `Ping` 回 `Pong`，于是服务端用**本地单调时钟**量一次往返。
/// 因此客户端零改动、不新增连接、不新增定时任务。
///
/// 两个时钟各管一件事，不能混：
/// - 测值用单调时钟（调用方用 `Instant` 求差），系统时间被 NTP 调整也不影响；
/// - `at_ms` 记墙上时间，只用于管理面判「这个数新不新鲜」（超过 3 个心跳周期就显示 `-`）。
#[derive(Debug, Default)]
pub struct RttSample {
    /// 最近一次实测往返 + 1（毫秒）
    ///
    /// 存 `ms + 1` 是为了让 0 单独表示「从未采样」——**0ms 本身是合法测量值**
    /// （本机回环上很常见），若拿 0 当哨兵就会把首个数丢掉、白等一个心跳周期。
    ms: AtomicU32,
    /// 最近一次采样的墙上时间（毫秒时间戳）；0 = 从未采样
    at_ms: AtomicI64,
}

/// 超过这个时长没有新采样，就认为数据已过期（3 个心跳周期 = 45s）
pub const RTT_STALE_MS: i64 = 45_000;

impl RttSample {
    /// 记录一次实测值
    pub fn record(&self, ms: u32, now_ms: i64) {
        // 先写值再写时间：读侧先读时间判新鲜度，再读值，最多读到「新时间 + 旧值」，
        // 不会把过期值当新的（反过来会）
        self.ms.store(ms.saturating_add(1), Ordering::Relaxed);
        self.at_ms.store(now_ms, Ordering::Release);
    }

    /// 最近一次实测值；从未采样或已过期时返回 `None`
    pub fn fresh(&self, now_ms: i64) -> Option<u32> {
        if now_ms.saturating_sub(self.at_ms.load(Ordering::Acquire)) > RTT_STALE_MS {
            return None;
        }
        self.last()
    }

    /// 最近一次采样值（不判新鲜度）
    pub fn last(&self) -> Option<u32> {
        match self.ms.load(Ordering::Relaxed) {
            0 => None,
            // 存的是 `ms + 1`，减回来；0ms 也能正常返回
            stored => Some(stored - 1),
        }
    }
}

/// 在线会话信息（管理面 `/api/sessions` 展示）
#[derive(Debug, Clone)]
pub struct OnlineSession {
    pub session_id: u64,
    pub client_id: i64,
    pub client_name: String,
    pub carrier: String,
    /// 槽位号：同一客户端同一传输族内并行会话的编号（`0..上限-1`）
    pub slot: u8,
    pub peer: String,
    pub since_ms: i64,
    /// 被选路选中过的次数（每开一条数据流 +1）
    ///
    /// 多会话时这是「这条线到底有没有在干活」的唯一直接证据：主备下备线应长期为 0，
    /// 轮转下两条都该 > 0。运维看到「两条会话在线但一条 routed 恒为 0」就知道掉线没被
    /// 感知（对端已死但空闲超时还没到）。
    routed: Arc<AtomicU64>,
    /// 本会话到客户端的往返延迟（见 [`RttSample`]）
    rtt: Arc<RttSample>,
}

impl OnlineSession {
    /// 该会话被选路选中的次数
    pub fn routed(&self) -> u64 {
        self.routed.load(Ordering::Relaxed)
    }

    /// 该会话当前的新鲜 RTT（毫秒）；未采样或超过 [`RTT_STALE_MS`] 为 `None`
    pub fn rtt_ms(&self) -> Option<u32> {
        self.rtt.fresh(now_ms())
    }
}

/// 每客户端在途流计数表的分片数（必须是 2 的幂）
///
/// 早先所有客户端共用一把全局 `Mutex<HashMap<client_id, 在途流数>>`：每次开流
/// （[`Registry::pick_session_and_acquire`]）与每次流结束（[`StreamSlot::drop`]）
/// 都要抢这把锁，高建连速率下不同客户端互相串行化。按 `client_id` 分片后只有
/// 落到同一分片的客户端才竞争；计数语义（按客户端共享、离线清理）保持不变。
const STREAM_SHARDS: usize = 16;

/// 每客户端在途流计数（按 `client_id` 分片，用于 `max_streams` 配额）
struct StreamQuota {
    shards: [StdMutex<HashMap<i64, usize>>; STREAM_SHARDS],
}

impl Default for StreamQuota {
    fn default() -> Self {
        Self {
            shards: std::array::from_fn(|_| StdMutex::new(HashMap::new())),
        }
    }
}

impl StreamQuota {
    fn shard(&self, client_id: i64) -> &StdMutex<HashMap<i64, usize>> {
        &self.shards[(client_id as usize) & (STREAM_SHARDS - 1)]
    }

    /// 尝试申请一个名额；已达 `limit` 返回 `false`
    fn try_acquire(&self, client_id: i64, limit: usize) -> bool {
        let mut map = self
            .shard(client_id)
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let count = map.entry(client_id).or_insert(0);
        if *count >= limit {
            return false;
        }
        *count += 1;
        true
    }

    /// 归还一个名额（随 `StreamSlot` 结束）；客户端已离线被清理时是空操作
    fn release(&self, client_id: i64) {
        let mut map = self
            .shard(client_id)
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if let Some(count) = map.get_mut(&client_id) {
            *count -= 1;
            // 归零即移除：表里不会残留 0 计数条目（旧实现在线客户端逐个留下空条目）
            if *count == 0 {
                map.remove(&client_id);
            }
        }
    }

    /// 客户端彻底离线：清掉残留计数，避免下次接入继承脏配额
    fn forget(&self, client_id: i64) {
        self.shard(client_id)
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(&client_id);
    }
}

/// 在线会话注册表
#[derive(Clone, Default)]
pub struct Registry {
    /// 客户端 → 会话集合，按建立先后排列（第 0 条是主）
    ///
    /// **单索引**：管理面要的「全部会话」与数据面要的「某客户端的候选会话」都从这一张表
    /// 派生。早先另存一张按 `session_id` 的表，两表必须同写，于是不得不约定加锁顺序
    /// （`inner` → `sessions`）防死锁，而且释放路径一漏就是「展示有、选路无」的漂移。
    /// 会话数在单机是几十到几百，扁平化遍历的代价远小于维护两张表。
    sessions: Arc<StdRwLock<HashMap<i64, Vec<SessionSlot>>>>,
    /// 每个客户端当前在途的数据流数（含 UDP 会话），用于 `max_streams` 配额
    streams: Arc<StreamQuota>,
    /// 选路策略，管理面改设置后热切换
    selection: Arc<AtomicU8>,
    /// 轮转游标（只在 `round_robin` 下使用）
    cursor: Arc<AtomicUsize>,
    next_id: Arc<AtomicU64>,
    /// 会话收尾钩子（命令通道用：选中会话收尾时把在途命令置 lost）
    session_end_hook: Arc<StdMutex<Option<SessionEndHook>>>,
}

/// 已接入会话的句柄
#[derive(Clone)]
struct SessionSlot {
    /// 对外展示的信息（管理面 `/api/sessions`）
    info: OnlineSession,
    /// 隧道转发用它在会话上开流
    session: Arc<dyn frl_transport::Session>,
    /// 配置热更新：由控制面循环取出后写回控制流
    config_tx: mpsc::Sender<ConfigSync>,
    /// 管理面踢下线用；取消后控制面循环立即收尾
    kick: CancellationToken,
    /// 该客户端生效的并发流上限（握手时合并，策略变更时由管理面更新）
    max_streams: Arc<AtomicUsize>,
    /// 承载协商的实际加密结果（不按承载名反推）
    secure: bool,
    /// 协商后的能力名（HelloAck.caps）
    caps: Vec<String>,
    /// 命令通道发送端（`session_loop` 写控制流）
    command_tx: mpsc::Sender<Command>,
}

/// 数据流配额槽：随转发任务结束自动归还
pub struct StreamSlot {
    streams: Arc<StreamQuota>,
    client_id: i64,
}

/// 合并「选路 + 配额申请」的失败原因（调用方据此区分离线与超配额）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickError {
    /// 客户端当前没有任何在线会话
    Offline,
    /// 该客户端并发流已达上限
    Quota,
}

impl Drop for StreamSlot {
    fn drop(&mut self) {
        self.streams.release(self.client_id);
    }
}

impl std::fmt::Debug for Registry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registry").finish_non_exhaustive()
    }
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 启动时从 DB 装载选路策略
    pub fn with_selection(mut self, selection: Selection) -> Self {
        self.selection = Arc::new(AtomicU8::new(selection.code()));
        self
    }

    /// 注册会话收尾钩子（命令通道在启动时挂上：选中会话收尾即把在途命令置 lost）
    pub fn set_session_end_hook(&self, hook: Arc<dyn Fn(u64) + Send + Sync>) {
        *self
            .session_end_hook
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = Some(hook);
    }

    /// 为命令通道挑选会话：在线 ∧ 实际加密 ∧ caps 含 `command.v1` 中最早建立的一条
    ///
    /// 不受 `data_plane` 影响（命令归属按建立顺序，不参与数据面轮转）。
    pub fn command_session(
        &self,
        client_id: i64,
    ) -> Result<(u64, mpsc::Sender<Command>), CommandBlockReason> {
        let map = self.sessions.read().unwrap_or_else(|err| err.into_inner());
        let Some(slots) = map.get(&client_id) else {
            return Err(CommandBlockReason::Offline);
        };
        if slots.is_empty() {
            return Err(CommandBlockReason::Offline);
        }
        let mut any_secure = false;
        for slot in slots {
            if !slot.secure {
                continue;
            }
            any_secure = true;
            if has_cap(&slot.caps, CAP_COMMAND_V1) {
                return Ok((slot.info.session_id, slot.command_tx.clone()));
            }
        }
        if any_secure {
            Err(CommandBlockReason::NoCapability)
        } else {
            Err(CommandBlockReason::NoSecureSession)
        }
    }

    /// 某客户端是否有可用命令会话（`None` = 就绪；不检查 server/policy/busy）
    pub fn command_session_block(&self, client_id: i64) -> Option<CommandBlockReason> {
        self.command_session(client_id).err()
    }

    /// 热切换选路策略（管理面改设置后调用；不影响已建立的流）
    pub fn set_selection(&self, selection: Selection) {
        self.selection.store(selection.code(), Ordering::Relaxed);
    }

    pub fn selection(&self) -> Selection {
        Selection::from_code(self.selection.load(Ordering::Relaxed))
    }

    /// 插入一条会话；同一客户端同一传输族的同一槽位只保留最新一条
    ///
    /// 「同（族, 槽位）顶替」不是优化而是必需：客户端进程被强杀后，旧会话可能还挂在注册表里
    /// （QUIC 没有 CONNECTION_CLOSE，只能等空闲超时）。若留着它，它的建立时间更早，
    /// 主备选路会一直指向这条对端已死的会话，新连接全被吞掉。新会话接入即顶掉旧的，
    /// 并把旧的控制面取消掉让它尽快收尾。
    ///
    /// 族按**实际协商的承载**判定（`carrier` 不由 `Hello.carrier` 决定）：同族同槽位
    /// （含 `tls → wss` 换承载）互相顶替，不同槽位或不同族（tcp / udp）互不影响。
    #[allow(clippy::too_many_arguments)]
    pub async fn insert(
        &self,
        client: &ClientRow,
        carrier: &str,
        slot: u8,
        peer: &str,
        session: Arc<dyn frl_transport::Session>,
        config_tx: mpsc::Sender<ConfigSync>,
        command_tx: mpsc::Sender<Command>,
        max_streams: u32,
        secure: bool,
        caps: Vec<String>,
    ) -> (SessionGuard, CancellationToken) {
        let session_id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let kick = CancellationToken::new();
        let rtt = Arc::new(RttSample::default());
        let slot_entry = SessionSlot {
            info: OnlineSession {
                session_id,
                client_id: client.id,
                client_name: client.name.clone(),
                carrier: carrier.to_string(),
                slot,
                peer: peer.to_string(),
                since_ms: now_ms(),
                routed: Arc::new(AtomicU64::new(0)),
                rtt: Arc::clone(&rtt),
            },
            session,
            config_tx,
            kick: kick.clone(),
            max_streams: Arc::new(AtomicUsize::new(max_streams as usize)),
            secure,
            caps,
            command_tx,
        };

        let family = carrier_family(carrier);
        let replaced: Vec<(u64, CancellationToken)> = {
            let mut map = self.sessions.write().unwrap_or_else(|err| err.into_inner());
            let slots = map.entry(client.id).or_default();
            let replaced: Vec<(u64, CancellationToken)> = slots
                .iter()
                .filter(|old| old.info.slot == slot && carrier_family(&old.info.carrier) == family)
                .map(|old| (old.info.session_id, old.kick.clone()))
                .collect();
            if !replaced.is_empty() {
                slots.retain(|old| {
                    !(old.info.slot == slot && carrier_family(&old.info.carrier) == family)
                });
            }
            slots.push(slot_entry);
            replaced
        };

        for (old_id, old_kick) in &replaced {
            tracing::info!(
                client = %client.name,
                carrier = %carrier,
                slot,
                old_session = old_id,
                new_session = session_id,
                "同族同槽位上有旧会话，已被新接入顶替（旧对端多半已失联）"
            );
            old_kick.cancel();
        }

        (
            SessionGuard {
                sessions: Arc::clone(&self.sessions),
                streams: Arc::clone(&self.streams),
                session_end_hook: Arc::clone(&self.session_end_hook),
                session_id,
                client_id: client.id,
                rtt,
                finished: false,
            },
            kick,
        )
    }

    /// 当前在线会话（同一客户端可能出现多条）
    pub async fn snapshot(&self) -> Vec<OnlineSession> {
        let mut list: Vec<OnlineSession> = {
            let map = self.sessions.read().unwrap_or_else(|err| err.into_inner());
            map.values()
                .flatten()
                .map(|slot| slot.info.clone())
                .collect()
        };
        list.sort_by_key(|item| (item.since_ms, item.session_id));
        list
    }

    /// 在线会话数（同一客户端的多条会话分别计数）
    pub async fn len(&self) -> usize {
        self.sessions
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .values()
            .map(Vec::len)
            .sum()
    }

    /// 在线客户端数（按客户端去重）
    pub async fn client_count(&self) -> usize {
        self.sessions
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .len()
    }

    /// 取客户端某条会话的句柄（按 [`Selection`] 选路；不在线时返回 `None`）
    ///
    /// 选路在「开一条新数据流」时发生，已在转发的流继续用它当初选中的会话——
    /// 中途把流搬到另一条会话会丢字节，收益远小于代价。
    #[cfg(test)]
    pub async fn session_of(&self, client_id: i64) -> Option<Arc<dyn frl_transport::Session>> {
        let map = self.sessions.read().unwrap_or_else(|err| err.into_inner());
        let slots = map.get(&client_id)?;
        let picked = match self.selection() {
            Selection::PrimaryBackup => 0,
            Selection::RoundRobin => self.cursor.fetch_add(1, Ordering::Relaxed) % slots.len(),
        };
        let slot = slots.get(picked)?;
        slot.info.routed.fetch_add(1, Ordering::Relaxed);
        Some(Arc::clone(&slot.session))
    }

    /// 选路并在同一次会话表读内申请流配额
    ///
    /// 开流热路径原来要进两次会话表锁（`try_acquire_stream` 查上限、`session_of` 选路）：
    /// 高并发建连时两把锁串行化所有客户端。合并成一次读锁后，选路、上限读取与配额
    /// 检查只取一次快照；`routed` 只在配额真的申请到时才累加。
    ///
    /// 返回 `(会话 id, 会话句柄, 流配额槽)`。`exclude` 是调用方要跳过的会话 id：
    /// 开流/写流头失败后摘除该会话，再带它重试一次，避免重试选到刚判定坏掉的那条。
    pub async fn pick_session_and_acquire(
        &self,
        client_id: i64,
        exclude: &[u64],
    ) -> Result<(u64, Arc<dyn frl_transport::Session>, StreamSlot), PickError> {
        let (session_id, session, limit, routed) = {
            let map = self.sessions.read().unwrap_or_else(|err| err.into_inner());
            let slots = map.get(&client_id).ok_or(PickError::Offline)?;
            // 不分配候选 Vec：先数可用数，再按选路策略直接取第 k 个（排除列表通常为空）
            let available = if exclude.is_empty() {
                slots.len()
            } else {
                slots
                    .iter()
                    .filter(|slot| !exclude.contains(&slot.info.session_id))
                    .count()
            };
            if available == 0 {
                return Err(PickError::Offline);
            }
            let index = match self.selection() {
                Selection::PrimaryBackup => 0,
                Selection::RoundRobin => self.cursor.fetch_add(1, Ordering::Relaxed) % available,
            };
            let slot = if exclude.is_empty() {
                slots.get(index)
            } else {
                slots
                    .iter()
                    .filter(|slot| !exclude.contains(&slot.info.session_id))
                    .nth(index)
            }
            .ok_or(PickError::Offline)?;
            (
                slot.info.session_id,
                Arc::clone(&slot.session),
                slot.max_streams.load(Ordering::Relaxed),
                Arc::clone(&slot.info.routed),
            )
        };
        if !self.streams.try_acquire(client_id, limit) {
            return Err(PickError::Quota);
        }
        routed.fetch_add(1, Ordering::Relaxed);
        Ok((
            session_id,
            session,
            StreamSlot {
                streams: Arc::clone(&self.streams),
                client_id,
            },
        ))
    }

    /// 摘除一条在开流阶段失败的会话：移出选路表并取消它的控制面令牌
    ///
    /// 「尚未写出任何业务字节就失败」说明承载已经不可用（对端已死 / 驱动停滞 / 连接关闭）。
    /// 留在表里的话主备会一直选中它，后续每条新连接都要先失败一次，直到 45s 看门狗判死；
    /// 移出选路表立刻生效，取消令牌让该会话的控制面循环收尾并触发客户端重连。
    pub async fn mark_failed(&self, client_id: i64, session_id: u64) -> bool {
        let kick = {
            let mut map = self.sessions.write().unwrap_or_else(|err| err.into_inner());
            let Some(slots) = map.get_mut(&client_id) else {
                return false;
            };
            let Some(pos) = slots
                .iter()
                .position(|slot| slot.info.session_id == session_id)
            else {
                return false;
            };
            let slot = slots.remove(pos);
            if slots.is_empty() {
                map.remove(&client_id);
            }
            slot.kick
        };
        kick.cancel();
        true
    }

    /// 某客户端当前各条会话的承载名（按建立顺序，管理面展示与排障用）
    pub async fn sessions_of(&self, client_id: i64) -> Vec<String> {
        let map = self.sessions.read().unwrap_or_else(|err| err.into_inner());
        match map.get(&client_id) {
            Some(slots) => slots.iter().map(|slot| slot.info.carrier.clone()).collect(),
            None => Vec::new(),
        }
    }

    /// 在线客户端列表（用于配置变更后广播）
    pub async fn client_ids(&self) -> Vec<i64> {
        self.sessions
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    /// 向在线客户端的所有会话推送配置快照；至少一条送成功即算成功
    ///
    /// 每条会话各自维护控制流，必须都收到——否则备线接管时会拿着一份旧配置。
    /// 通道满或会话已结束的丢弃即可，下次握手会带来最新快照。
    pub async fn push_config(&self, client_id: i64, sync: ConfigSync) -> bool {
        let senders: Vec<mpsc::Sender<ConfigSync>> = {
            let map = self.sessions.read().unwrap_or_else(|err| err.into_inner());
            match map.get(&client_id) {
                Some(slots) => slots.iter().map(|slot| slot.config_tx.clone()).collect(),
                None => return false,
            }
        };
        let mut delivered = false;
        for tx in senders {
            if tx.send(sync.clone()).await.is_ok() {
                delivered = true;
            }
        }
        delivered
    }

    /// 主动踢下线（停用/删除客户端时用）：取消该客户端**全部**会话
    ///
    /// 只取消会话令牌，由控制面循环自己收尾。**不能**改成 `session.close()`：
    /// yamux 的优雅关闭会等待所有流关闭，而控制流正被该循环持有，双方互等会让会话变僵尸
    /// （仍在注册表里计数，却不再响应）。
    pub async fn kick(&self, client_id: i64) -> bool {
        let kicks: Vec<CancellationToken> = {
            let map = self.sessions.read().unwrap_or_else(|err| err.into_inner());
            match map.get(&client_id) {
                Some(slots) => slots.iter().map(|slot| slot.kick.clone()).collect(),
                None => return false,
            }
        };
        for kick in &kicks {
            kick.cancel();
        }
        !kicks.is_empty()
    }

    /// 更新某客户端生效的并发流上限（单客户端策略变更后调用）
    pub async fn set_max_streams(&self, client_id: i64, max_streams: u32) {
        let limits: Vec<Arc<AtomicUsize>> = {
            let map = self.sessions.read().unwrap_or_else(|err| err.into_inner());
            match map.get(&client_id) {
                Some(slots) => slots
                    .iter()
                    .map(|slot| Arc::clone(&slot.max_streams))
                    .collect(),
                None => return,
            }
        };
        for limit in limits {
            limit.store(max_streams as usize, Ordering::Relaxed);
        }
    }

    /// 申请一条数据流配额；超出上限返回 `None`（调用方应关闭连接）
    ///
    /// 配额按客户端计（不是按会话）：同一个客户端的多条会话共用一份上限，
    /// 否则并行接入两条会话会把 `max_streams_per_client` 变相翻倍。
    #[cfg(test)]
    pub async fn try_acquire_stream(
        &self,
        client_id: i64,
        fallback_max: u32,
    ) -> Option<StreamSlot> {
        let limit = {
            let map = self.sessions.read().unwrap_or_else(|err| err.into_inner());
            match map.get(&client_id).and_then(|slots| slots.first()) {
                Some(slot) => slot.max_streams.load(Ordering::Relaxed),
                None => fallback_max as usize,
            }
        };
        if !self.streams.try_acquire(client_id, limit) {
            return None;
        }
        Some(StreamSlot {
            streams: Arc::clone(&self.streams),
            client_id,
        })
    }
}

/// 承载所属传输族：按实际协商的承载名判定（`Hello.carrier` 仅供观测，不可信）
fn carrier_family(carrier: &str) -> &'static str {
    if frl_proto::carrier::is_udp(carrier) {
        "udp"
    } else {
        "tcp"
    }
}

/// 从注册表移除一条会话，返回「该客户端是否已完全离线」
fn release(
    sessions: &Arc<StdRwLock<HashMap<i64, Vec<SessionSlot>>>>,
    streams: &Arc<StreamQuota>,
    session_end_hook: &Arc<StdMutex<Option<SessionEndHook>>>,
    session_id: u64,
    client_id: i64,
) -> bool {
    let offline = {
        let mut map = sessions.write().unwrap_or_else(|err| err.into_inner());
        match map.get_mut(&client_id) {
            Some(slots) => {
                slots.retain(|slot| slot.info.session_id != session_id);
                if slots.is_empty() {
                    map.remove(&client_id);
                    true
                } else {
                    false
                }
            }
            None => true,
        }
    };
    if offline {
        // 客户端已彻底离线：残留的流计数一并清掉，避免下次接入继承脏配额
        streams.forget(client_id);
    }
    // 会话收尾通知（命令通道据此把选中会话上的在途命令置 lost，不换会话补发）
    let hook = session_end_hook
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .clone();
    if let Some(hook) = hook {
        hook(session_id);
    }
    offline
}

/// 会话守卫：随会话结束自动从注册表移除自己那一条
pub struct SessionGuard {
    sessions: Arc<StdRwLock<HashMap<i64, Vec<SessionSlot>>>>,
    streams: Arc<StreamQuota>,
    session_end_hook: Arc<StdMutex<Option<SessionEndHook>>>,
    session_id: u64,
    client_id: i64,
    /// 本会话的 RTT 采样槽（与控制面循环共享，会话结束随之失效）
    rtt: Arc<RttSample>,
    /// `finish()` 已收尾，Drop 不必再补一刀
    finished: bool,
}

impl SessionGuard {
    /// 会话标识：统计按会话归集（同一客户端可并行持有多条会话）
    pub fn session_id(&self) -> u64 {
        self.session_id
    }

    /// 本会话的 RTT 采样槽：控制面循环用它写，管理面通过注册表快照读
    pub fn rtt(&self) -> Arc<RttSample> {
        Arc::clone(&self.rtt)
    }

    /// 正常收尾：移除自己的会话记录，返回「该客户端是否已完全没有会话」
    ///
    /// 返回值决定要不要写回离线状态。判断与清除在同一把锁内完成——先 Drop 再回头判断
    /// 会让结果永远为真，客户端就再也写不回离线。
    pub async fn finish(mut self) -> bool {
        self.finished = true;
        release(
            &self.sessions,
            &self.streams,
            &self.session_end_hook,
            self.session_id,
            self.client_id,
        )
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let sessions = Arc::clone(&self.sessions);
        let streams = Arc::clone(&self.streams);
        let session_end_hook = Arc::clone(&self.session_end_hook);
        let session_id = self.session_id;
        let client_id = self.client_id;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                release(
                    &sessions,
                    &streams,
                    &session_end_hook,
                    session_id,
                    client_id,
                );
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use frl_transport::{BoxStream, Error};

    /// 只需要能被区分身份，行为不重要——测试看的是「哪一条被选中 / 何时被摘掉」
    #[derive(Debug)]
    struct FakeSession;

    #[async_trait::async_trait]
    impl frl_transport::Session for FakeSession {
        async fn open_stream(&self) -> Result<BoxStream, Error> {
            Err(Error::Closed)
        }

        async fn accept_stream(&self) -> Result<BoxStream, Error> {
            Err(Error::Closed)
        }

        async fn close(&self) {}
    }

    fn client(id: i64) -> ClientRow {
        ClientRow {
            id,
            name: format!("c{id}"),
            kind: crate::store::REMOTE_CLIENT_KIND.to_string(),
            token_hash: String::new(),
            token_prev_hash: None,
            token_prev_at: None,
            enroll_expires_at: None,
            enrolled_at: None,
            token_expires_at: None,
            policy_json: "{}".to_string(),
            enabled: 1,
            remark: None,
            client_version: None,
            client_hostname: None,
            last_carrier: None,
            last_peer: None,
            online: 0,
            last_seen_at: None,
            created_at: 0,
        }
    }

    /// 插入一条假会话（槽位 0），返回（守卫, 句柄）
    async fn add(
        registry: &Registry,
        client_id: i64,
        carrier: &str,
        max_streams: u32,
    ) -> (SessionGuard, Arc<dyn frl_transport::Session>) {
        add_at(registry, client_id, carrier, 0, max_streams).await
    }

    /// 插入一条指定槽位的假会话，返回（守卫, 句柄）
    async fn add_at(
        registry: &Registry,
        client_id: i64,
        carrier: &str,
        slot: u8,
        max_streams: u32,
    ) -> (SessionGuard, Arc<dyn frl_transport::Session>) {
        let handle: Arc<dyn frl_transport::Session> = Arc::new(FakeSession);
        let (tx, rx) = mpsc::channel(1);
        let (command_tx, _command_rx) = mpsc::channel(1);
        let (guard, kick) = registry
            .insert(
                &client(client_id),
                carrier,
                slot,
                "127.0.0.1:1",
                Arc::clone(&handle),
                tx,
                command_tx,
                max_streams,
                true,
                Vec::new(),
            )
            .await;
        // 守卫持在返回者手里，kick 通道丢掉不影响断言
        drop(kick);
        drop(rx);
        (guard, handle)
    }

    #[tokio::test]
    async fn parallel_sessions_stay_until_last_one_leaves() {
        let registry = Registry::new();
        let (first, _a) = add(&registry, 7, "tls", 16).await;
        let (second, _b) = add(&registry, 7, "quic", 16).await;
        assert_eq!(registry.len().await, 2);
        assert_eq!(registry.client_count().await, 1);
        assert_eq!(registry.sessions_of(7).await, vec!["tls", "quic"]);

        // 主会话先断：客户端仍然在线，剩下那条顶上
        assert!(!first.finish().await);
        assert_eq!(registry.len().await, 1);
        assert!(registry.session_of(7).await.is_some());

        // 最后一条也断：客户端才算离线（`finish` 返回 true 才会写回离线状态）
        assert!(second.finish().await);
        assert!(registry.session_of(7).await.is_none());
        assert_eq!(registry.client_count().await, 0);
    }

    #[tokio::test]
    async fn primary_backup_keeps_using_the_first_session() {
        let registry = Registry::new();
        let (_first, primary) = add(&registry, 3, "tls", 16).await;
        let (_second, _backup) = add(&registry, 3, "quic", 16).await;

        // 主备语义：重复取值必须稳定落在最早那条，而不是随机挑
        for _ in 0..4 {
            let picked = registry.session_of(3).await.unwrap();
            assert!(Arc::ptr_eq(&picked, &primary));
        }
    }

    #[tokio::test]
    async fn round_robin_alternates_between_sessions() {
        let registry = Registry::new().with_selection(Selection::RoundRobin);
        let (_a, first) = add(&registry, 5, "tls", 16).await;
        let (_b, second) = add(&registry, 5, "quic", 16).await;

        let one = registry.session_of(5).await.unwrap();
        let two = registry.session_of(5).await.unwrap();
        let three = registry.session_of(5).await.unwrap();
        assert!(Arc::ptr_eq(&one, &first));
        assert!(Arc::ptr_eq(&two, &second));
        assert!(Arc::ptr_eq(&three, &first), "游标应在两条会话间往返");

        // 计数是「轮转真的分到了两条」的可观测证据（管理面 `/api/sessions` 的 routed）
        let routed: Vec<u64> = registry
            .snapshot()
            .await
            .iter()
            .map(|item| item.routed())
            .collect();
        assert_eq!(routed, vec![2, 1], "第一条被选两次、第二条一次");
    }

    #[tokio::test]
    async fn primary_backup_leaves_the_backup_unrouted() {
        let registry = Registry::new();
        let (_first, _) = add(&registry, 6, "tls", 16).await;
        let (_second, _) = add(&registry, 6, "quic", 16).await;
        for _ in 0..3 {
            registry.session_of(6).await.unwrap();
        }
        let routed: Vec<u64> = registry
            .snapshot()
            .await
            .iter()
            .map(|item| item.routed())
            .collect();
        // 主备下备线不该被选中：这正是「备线只在主断后才干活」的可观测含义
        assert_eq!(routed, vec![3, 0]);
    }

    #[tokio::test]
    async fn stream_quota_is_shared_across_sessions() {
        let registry = Registry::new();
        let (_first, _) = add(&registry, 9, "tls", 1).await;
        let (_second, _) = add(&registry, 9, "quic", 1).await;

        // 上限 1：两条会话共用一份配额，第二条流必须被挡下（否则并行接入等于翻倍）
        let held = registry.try_acquire_stream(9, 8).await;
        assert!(held.is_some());
        assert!(registry.try_acquire_stream(9, 8).await.is_none());
        drop(held);
        assert!(registry.try_acquire_stream(9, 8).await.is_some());
    }

    /// 分片后配额语义不变：多客户端并发申请/归还不互相干扰、不超限，也不泄漏名额
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sharded_stream_quota_holds_under_concurrent_clients() {
        let registry = Arc::new(Registry::new());
        const CLIENTS: i64 = 64;
        // 保留会话守卫，避免客户端被异步注销后退化成「无会话用 fallback 限额」
        let mut guards = Vec::new();
        for id in 1..=CLIENTS {
            guards.push(add(&registry, id, "tls", 2).await.0);
        }

        let mut tasks = Vec::new();
        for id in 1..=CLIENTS {
            let registry = Arc::clone(&registry);
            tasks.push(tokio::spawn(async move {
                for _ in 0..40 {
                    let first = registry.try_acquire_stream(id, 1).await.expect("首个名额");
                    let second = registry
                        .try_acquire_stream(id, 1)
                        .await
                        .expect("第二个名额");
                    // 上限 2：再多一条必须被挡住
                    assert!(registry.try_acquire_stream(id, 1).await.is_none());
                    drop(first);
                    // 归还一条后又可以申请；另一条仍占着，总数不能越界
                    let again = registry
                        .try_acquire_stream(id, 1)
                        .await
                        .expect("归还后重占");
                    assert!(registry.try_acquire_stream(id, 1).await.is_none());
                    drop(second);
                    drop(again);
                }
                // 全部归还后两个名额都回来了（分片计数无泄漏）
                let a = registry
                    .try_acquire_stream(id, 1)
                    .await
                    .expect("收尾名额一");
                let b = registry
                    .try_acquire_stream(id, 1)
                    .await
                    .expect("收尾名额二");
                assert!(registry.try_acquire_stream(id, 1).await.is_none());
                drop(a);
                drop(b);
            }));
        }
        for task in tasks {
            task.await.expect("并发配额任务不应 panic");
        }
        // 所有任务结束后每个客户端仍可申请满额（没有残留占用）
        for id in 1..=CLIENTS {
            let held = registry
                .try_acquire_stream(id, 1)
                .await
                .expect("客户端名额已归零");
            drop(held);
        }
        drop(guards);
    }

    #[tokio::test]
    async fn leaving_one_session_keeps_the_stream_quota() {
        let registry = Registry::new();
        let (first, _) = add(&registry, 11, "tls", 1).await;
        let (_second, _) = add(&registry, 11, "quic", 1).await;
        let held = registry.try_acquire_stream(11, 1).await.unwrap();

        // 掉一条会话不该把在途计数清零（清了就等于把上限临时放大一倍）
        let _ = first.finish().await;
        assert!(registry.try_acquire_stream(11, 1).await.is_none());
        drop(held);
        assert!(registry.try_acquire_stream(11, 1).await.is_some());
    }

    #[tokio::test]
    async fn kick_and_config_push_reach_every_session() {
        let registry = Registry::new();
        let (tx_a, mut rx_a) = mpsc::channel(4);
        let (tx_b, mut rx_b) = mpsc::channel(4);
        let (command_tx_a, _command_rx_a) = mpsc::channel(1);
        let (command_tx_b, _command_rx_b) = mpsc::channel(1);
        let (guard_a, kick_a) = registry
            .insert(
                &client(13),
                "tls",
                0,
                "127.0.0.1:1",
                Arc::new(FakeSession),
                tx_a,
                command_tx_a,
                8,
                true,
                Vec::new(),
            )
            .await;
        let (_guard_b, kick_b) = registry
            .insert(
                &client(13),
                "quic",
                0,
                "127.0.0.1:2",
                Arc::new(FakeSession),
                tx_b,
                command_tx_b,
                8,
                true,
                Vec::new(),
            )
            .await;

        let sync = ConfigSync {
            revision: 42,
            tunnels: Vec::new(),
            policy: frl_proto::msg::PolicyView::default(),
        };
        assert!(registry.push_config(13, sync.clone()).await);
        // 两条会话都得收到：备线接管时不能拿着旧配置
        assert!(rx_a.recv().await.is_some());
        assert!(rx_b.recv().await.is_some());

        assert!(registry.kick(13).await);
        assert!(kick_a.is_cancelled());
        assert!(kick_b.is_cancelled());
        drop(guard_a);
    }

    #[tokio::test]
    async fn new_session_on_same_carrier_replaces_the_stale_one() {
        let registry = Registry::new();
        let (stale, _) = add(&registry, 17, "quic", 8).await;
        let (fresh, fresh_handle) = add(&registry, 17, "quic", 8).await;

        // 客户端重启后旧会话可能还没超时：同承载的新会话必须顶掉它，否则主备选路
        // 会一直指向对端已死的旧会话，新连接全被吞掉
        assert_eq!(registry.len().await, 1);
        assert_eq!(registry.sessions_of(17).await, vec!["quic"]);
        let picked = registry.session_of(17).await.unwrap();
        assert!(Arc::ptr_eq(&picked, &fresh_handle));

        // 旧守卫收尾时它已不是最后一条，不能把客户端写成离线
        assert!(!stale.finish().await);
        assert_eq!(registry.len().await, 1);
        drop(fresh);
    }

    #[tokio::test]
    async fn selection_parsing_defaults_to_primary_backup() {
        assert_eq!(Selection::parse(None), Selection::PrimaryBackup);
        assert_eq!(Selection::parse(Some("")), Selection::PrimaryBackup);
        assert_eq!(Selection::parse(Some("nonsense")), Selection::PrimaryBackup);
        assert_eq!(Selection::parse(Some("round_robin")), Selection::RoundRobin);
        assert_eq!(Selection::parse(Some("round-robin")), Selection::RoundRobin);
        assert_eq!(Selection::RoundRobin.as_str(), "round_robin");
    }

    #[test]
    fn rtt_sample_starts_unknown_and_tracks_freshness() {
        let sample = RttSample::default();
        // 从未采样：值和新鲜度都不该凭空给出一个数
        assert_eq!(sample.fresh(1_000), None);
        assert_eq!(sample.last(), None);

        sample.record(23, 1_000);
        assert_eq!(sample.fresh(1_000), Some(23));
        assert_eq!(sample.fresh(1_000 + RTT_STALE_MS), Some(23));

        // 超过 3 个心跳周期没有新采样 → 判过期，管理面显示 `-` 而不是旧值
        assert_eq!(sample.fresh(1_001 + RTT_STALE_MS), None);
        // 但原始值仍在：过期只是「不给前端看」，不是清零
        assert_eq!(sample.last(), Some(23));

        // 过期的会话重新回到新鲜：新值立即生效
        sample.record(41, 200_000);
        assert_eq!(sample.fresh(200_000), Some(41));
    }

    #[test]
    fn rtt_sample_accepts_zero_millisecond() {
        // 本机回环上 0ms 完全合法；它必须和「从未采样」区分开，否则首个样本被丢掉，
        // 管理面要白等一个心跳周期（15s）才有数
        let sample = RttSample::default();
        assert_eq!(sample.last(), None);
        sample.record(0, 1_000);
        assert_eq!(sample.last(), Some(0));
        assert_eq!(sample.fresh(1_000), Some(0));
    }

    #[test]
    fn rtt_sample_ignores_clock_going_backwards() {
        // 墙上时间被 NTP 往回调：`saturating_sub` 当成 0 龄，不能把新鲜数据判成过期
        let sample = RttSample::default();
        sample.record(15, 100_000);
        assert_eq!(sample.fresh(90_000), Some(15));
    }

    /// 选路排除：重试时跳过已失败的会话，主备与轮转都只在剩余候选里选
    #[tokio::test]
    async fn pick_session_skips_excluded() {
        let registry = Registry::new();
        let (_first_guard, first) = add(&registry, 21, "tls", 8).await;
        let (_second_guard, second) = add(&registry, 21, "quic", 8).await;
        let first_id = registry.snapshot().await[0].session_id;

        // 不带排除 → 主备取最早一条
        let (id, session, _slot) = registry
            .pick_session_and_acquire(21, &[])
            .await
            .expect("应有可用会话");
        assert_eq!(id, first_id);
        assert!(Arc::ptr_eq(&session, &first));

        // 排除第一条 → 落到备线
        let (id, session, _slot) = registry
            .pick_session_and_acquire(21, &[first_id])
            .await
            .expect("排除后应选到另一条");
        assert_ne!(id, first_id);
        assert!(Arc::ptr_eq(&session, &second));

        // 全部排除 → Offline 而不是继续选到坏会话
        let all = vec![first_id, registry.snapshot().await[1].session_id];
        assert!(matches!(
            registry.pick_session_and_acquire(21, &all).await,
            Err(PickError::Offline)
        ));
    }

    /// 坏会话摘除：立即移出在线列表并取消控制面令牌（触发客户端重连）
    #[tokio::test]
    async fn mark_failed_removes_session_and_kicks_loop() {
        let registry = Registry::new();
        let handle: Arc<dyn frl_transport::Session> = Arc::new(FakeSession);
        let (tx, rx) = mpsc::channel(1);
        let (command_tx, _command_rx) = mpsc::channel(1);
        let (guard, kick) = registry
            .insert(
                &client(29),
                "tls",
                0,
                "127.0.0.1:1",
                Arc::clone(&handle),
                tx,
                command_tx,
                8,
                true,
                Vec::new(),
            )
            .await;
        drop(rx);
        let session_id = registry.snapshot().await[0].session_id;

        assert!(registry.mark_failed(29, session_id).await);
        assert!(kick.is_cancelled(), "摘除必须取消控制面令牌让连接收尾");
        assert_eq!(registry.len().await, 0);
        assert!(registry.session_of(29).await.is_none());
        // 重复摘除 / 未知会话 id 都不应报错或影响别人
        assert!(!registry.mark_failed(29, session_id).await);
        assert!(!registry.mark_failed(29, 9_999).await);
        // 守卫收尾时该客户端已无会话 → 返回 true（写回离线）
        assert!(guard.finish().await);
    }

    /// 同族不同槽位可共存；同族同槽位换承载（tls → wss）顶替旧会话
    #[tokio::test]
    async fn slots_are_independent_and_same_slot_replaces_across_carriers() {
        let registry = Registry::new();
        let (g0, _h0) = add_at(&registry, 31, "tls", 0, 8).await;
        let (g1, _h1) = add_at(&registry, 31, "wss", 1, 8).await;
        assert_eq!(registry.len().await, 2, "同族不同槽位应共存");
        assert_eq!(registry.sessions_of(31).await, vec!["tls", "wss"]);
        let slots: Vec<u8> = registry.snapshot().await.iter().map(|s| s.slot).collect();
        assert_eq!(slots, vec![0, 1]);

        // 槽位 0 从 tls 换到 wss：顶替旧槽位 0（族同为 tcp），槽位 1 不受影响
        let (g0_new, h0_new) = add_at(&registry, 31, "wss", 0, 8).await;
        assert_eq!(registry.len().await, 2);
        assert_eq!(registry.sessions_of(31).await, vec!["wss", "wss"]);
        let snapshot = registry.snapshot().await;
        let mut slots: Vec<u8> = snapshot.iter().map(|s| s.slot).collect();
        slots.sort_unstable();
        assert_eq!(slots, vec![0, 1], "顶替只换掉同槽位那条");
        // 新 slot 0 是最后插入的：主备仍取最早建立的 slot 1
        let picked = registry.session_of(31).await.unwrap();
        assert!(Arc::ptr_eq(&picked, &_h1));
        // 被顶替的旧守卫收尾时客户端仍有会话，不能写回离线
        assert!(!g0.finish().await);
        g1.finish().await;
        let _ = g0_new;
        let _ = h0_new;
    }

    /// 同槽位同族被顶替后，旧 guard.finish 不能把客户端判离线
    #[tokio::test]
    async fn replaced_slot_guard_does_not_mark_offline() {
        let registry = Registry::new();
        let (stale, _) = add_at(&registry, 33, "tls", 0, 8).await;
        let (fresh, _) = add_at(&registry, 33, "ws", 0, 8).await;
        assert_eq!(registry.len().await, 1, "tls → ws 同族同槽位应顶替");
        assert!(!stale.finish().await);
        assert_eq!(registry.len().await, 1);
        drop(fresh);
    }

    /// 不同族（tcp / udp）即使槽位号相同也互不顶替
    #[tokio::test]
    async fn same_slot_across_families_coexist() {
        let registry = Registry::new();
        let (_a, _) = add_at(&registry, 35, "wss", 0, 8).await;
        let (_b, _) = add_at(&registry, 35, "quic", 0, 8).await;
        assert_eq!(registry.len().await, 2);
        assert_eq!(registry.sessions_of(35).await, vec!["wss", "quic"]);
    }
}

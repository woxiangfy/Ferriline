//! 隧道数据面：TCP / UDP / SNI 三种隧道。
//!
//! 按 DB 中的隧道定义绑定公网端口（SNI 隧道按域名共享端口，见 [`sni`]）；每条公网
//! 连接在客户端会话上开一条独立流，先写 6 字节流头 `[tunnel_id][kind][flags]`（yamux 惰性
//! 建流，不写就永远不发出 SYN），再 [`frl_transport::relay()`] 双向转发并结算字节数
//! （比 `copy_bidirectional` 多一层「半关闭后静默超时」兜底，见 `relay` 模块文档）。
//!
//! supervisor 以「事件通知 + 15s 兜底轮询」对齐 DB：管理面写完库后调用
//! [`Supervisor::notify`]，变更在毫秒级生效；轮询只是兜底（外部直接改库、漏通知），
//! 收敛慢十几秒无妨——每轮要读全表隧道与客户端，高频扫描反而白烧 CPU 与 DB 连接。
//!
//! 子模块：`counters`（逐隧道计数与 accept 限速）、`policy`（来源策略
//! [`SourcePolicy`]）、`tcp`（公网监听与单连接转发）、`sni`（按域名共享端口）、
//! `health`（客户端上报的目标健康）。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::RwLock as StdRwLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;

use crate::confighub::ConfigHub;
use crate::connlog::ConnLogger;
use crate::registry::Registry;
use crate::security::Security;
use crate::store::{Store, TunnelRow};

/// 没有操作者信息时写进快照的 actor（轮询收敛、外部直接改库都走这条）
const SYSTEM_ACTOR: &str = "system";

/// supervisor 兜底轮询间隔（事件通知是主路径）
///
/// 每轮都会全量读 `tunnels` + `clients` 两张表，千级隧道时是一笔实打实的 CPU 与 DB
/// 开销；只有「外部直接改库 / 漏通知」才需要它兜底，因此放在 15s 量级。
const RECONCILE_INTERVAL: Duration = Duration::from_secs(15);
/// UDP 会话空闲回收默认值（秒）
const DEFAULT_UDP_IDLE_SECS: i64 = 60;
/// UDP 每隧道会话上限默认值
const DEFAULT_UDP_MAX_SESSIONS: i64 = 8192;

/// 一条正在监听中的隧道
struct Running {
    cancel: CancellationToken,
    counters: Arc<TunnelCounters>,
    policy: Arc<SourcePolicy>,
    health: Arc<health::HealthCell>,
    client_id: i64,
    client_name: String,
    kind: String,
    public_port: u16,
    /// 当前目标；本地隧道的数据面直接读它（改目标不必重建监听）
    target: Arc<StdRwLock<(String, u16)>>,
}

/// 隧道的归属客户端（名称 + 是否本机）
#[derive(Clone)]
struct ClientMeta {
    name: String,
    local: bool,
}

/// 取归属信息；库里查不到时用 `#id` 兜底（外键正常情况下不会缺）
fn meta_of(clients: &HashMap<i64, ClientMeta>, client_id: i64) -> ClientMeta {
    clients.get(&client_id).cloned().unwrap_or(ClientMeta {
        name: format!("#{client_id}"),
        local: false,
    })
}

/// 一条 SNI 隧道的运行态（没有独立 listener，只有一个路由条目）
struct SniRuntime {
    port: u16,
    host: String,
    ctx: Arc<TunnelCtx>,
    cancel: CancellationToken,
}

/// 一个 SNI 端口的路由表与监听
struct SniPort {
    cancel: CancellationToken,
    routes: sni::Routes,
    unmatched: Arc<AtomicU64>,
}

/// 隧道监听 supervisor
pub struct Supervisor {
    store: Store,
    registry: Registry,
    connlog: ConnLogger,
    security: Arc<Security>,
    /// 数据面国家黑白名单的本地库（全局共享，按文件变化热重载）
    geo: Arc<crate::geo::GeoStore>,
    /// 隧道变更后的配置下发（与监听器生命周期解耦）
    config: ConfigHub,
    running: Mutex<HashMap<i64, Running>>,
    /// SNI 隧道按 tunnel_id 的运行态（与 `running` 并列，供统计与热更新）
    sni: Mutex<HashMap<i64, SniRuntime>>,
    /// SNI 端口级监听与路由表（按 public_port）
    sni_ports: Mutex<HashMap<u16, SniPort>>,
    cancel: CancellationToken,
    /// 管理面写完库后用它唤醒对齐（避免等到下一个轮询周期）
    notify: Notify,
    /// 下一次对齐要写进配置快照的 actor
    ///
    /// 隧道变更真正落库在管理面/CLI，但快照是在对齐时统一记的；中间隔一个轮询，
    /// 所以把「谁改的」暂存在这里。并发写会互相覆盖（记成最后一个），这对
    /// 「谁改的」够用——精确到人的记录在审计里，那份是逐条的。
    /// 每轮对齐开始都会取走并复位（即使本轮没有任何变更），不留残值。
    next_actor: StdMutex<String>,
}

impl Supervisor {
    pub fn new(
        store: Store,
        registry: Registry,
        connlog: ConnLogger,
        security: Arc<Security>,
        geo: Arc<crate::geo::GeoStore>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            config: ConfigHub::new(store.clone(), registry.clone(), Arc::clone(&security)),
            store,
            registry,
            connlog,
            security,
            geo,
            running: Mutex::new(HashMap::new()),
            sni: Mutex::new(HashMap::new()),
            sni_ports: Mutex::new(HashMap::new()),
            cancel,
            notify: Notify::new(),
            next_actor: StdMutex::new(SYSTEM_ACTOR.to_string()),
        }
    }

    pub fn geo(&self) -> &Arc<crate::geo::GeoStore> {
        &self.geo
    }

    /// 写入国家名单前确保库可用；不可用则尝试加载一次，仍失败就返回错误
    pub async fn ensure_geo_ready(&self) -> anyhow::Result<()> {
        if self.geo.is_loaded() {
            return Ok(());
        }
        let geo = Arc::clone(&self.geo);
        tokio::task::spawn_blocking(move || geo.load())
            .await
            .context("GeoIP 加载任务失败")??;
        Ok(())
    }

    /// 带操作者的对齐请求：写进配置快照的 actor
    pub fn notify_as(&self, actor: &str) {
        if let Ok(mut slot) = self.next_actor.lock() {
            *slot = actor.to_string();
        }
        self.notify.notify_one();
    }

    /// 取走本次对齐的 actor（取完复位成 system，避免上一次的人名粘在下一次上）
    fn take_actor(&self) -> String {
        match self.next_actor.lock() {
            Ok(mut slot) => std::mem::replace(&mut *slot, SYSTEM_ACTOR.to_string()),
            Err(err) => std::mem::replace(&mut *err.into_inner(), SYSTEM_ACTOR.to_string()),
        }
    }

    /// 客户端重新接入时把隧道健康状态退回 unknown
    ///
    /// `down` 只对「客户端在线时目标到底通不通」有意义。掉线期间客户端不会再产生
    /// 真实连接，也就没有新证据；若不复位，客户端刚回来就会撞上「隧道不可用，快速
    /// 拒绝」，而它的新连接正是重新判定的唯一途径。退回 unknown 后由下一条真实连接
    /// 重判，宁可多试一次也不误拒。
    pub async fn reset_health(&self, client_id: i64) {
        let map = self.running.lock().await;
        let mut cleared = Vec::new();
        for (id, run) in map.iter() {
            if run.client_id == client_id && run.health.reset() {
                cleared.push(*id);
            }
        }
        drop(map);
        let sni = self.sni.lock().await;
        for (id, runtime) in sni.iter() {
            if runtime.ctx.client_id == client_id && runtime.ctx.health.reset() {
                cleared.push(*id);
            }
        }
        if !cleared.is_empty() {
            tracing::info!(
                client_id,
                tunnels = ?cleared,
                "客户端重新接入，隧道健康状态已复位（等真实连接重判）"
            );
        }
    }

    /// 采信一次客户端上报（`StatsSync` 里的 `TunnelStats.health`）
    ///
    /// 只看该客户端名下的隧道；取值非法或没有对应监听的上报直接忽略。状态真正
    /// 变化时打一条日志，方便对照「用户看到秒失败」的时间点。
    pub async fn apply_health(&self, client_id: i64, reports: &[frl_proto::msg::TunnelStats]) {
        let mut changed = Vec::new();
        {
            let running = self.running.lock().await;
            for report in reports {
                let Some(run) = running.get(&report.tunnel_id) else {
                    continue;
                };
                if run.client_id == client_id && run.health.apply(report.health) {
                    changed.push((report.tunnel_id, report.health));
                }
            }
        }
        {
            let sni = self.sni.lock().await;
            for report in reports {
                let Some(runtime) = sni.get(&report.tunnel_id) else {
                    continue;
                };
                if runtime.ctx.client_id == client_id && runtime.ctx.health.apply(report.health) {
                    changed.push((report.tunnel_id, report.health));
                }
            }
        }
        for (tunnel_id, state) in changed {
            match state {
                health::HEALTH_DOWN => tracing::warn!(
                    tunnel_id,
                    "客户端报告目标不可达，隧道标记为不可用（新连接将被快速拒绝）"
                ),
                health::HEALTH_UP => {
                    tracing::info!(tunnel_id, "客户端报告目标可达，隧道恢复放行连接")
                }
                _ => tracing::info!(tunnel_id, "目标健康状态退回未知"),
            }
        }
    }

    /// 首轮对齐 + 起后台任务
    pub async fn start(self: &Arc<Self>) -> Result<()> {
        self.reconcile().await?;
        let me = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(RECONCILE_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = me.cancel.cancelled() => break,
                    _ = me.notify.notified() => {}
                    _ = ticker.tick() => {}
                }
                if let Err(err) = me.reconcile().await {
                    tracing::warn!(error = %err, "隧道对齐失败，下个周期重试");
                }
            }
            let mut running = me.running.lock().await;
            for (tunnel_id, entry) in running.drain() {
                entry.cancel.cancel();
                tracing::info!(tunnel_id, "隧道监听随进程退出而停止");
            }
        });
        Ok(())
    }

    /// 当前所有在监听隧道的统计
    pub async fn stats(&self) -> Vec<TunnelStat> {
        let running = self.running.lock().await;
        let mut stats: Vec<TunnelStat> = running
            .iter()
            .map(|(tunnel_id, entry)| TunnelStat {
                tunnel_id: *tunnel_id,
                client_id: entry.client_id,
                client_name: entry.client_name.clone(),
                kind: entry.kind.clone(),
                public_port: entry.public_port,
                active_streams: entry.counters.active.load(Ordering::Relaxed),
                total_streams: entry.counters.total.load(Ordering::Relaxed),
                failed: entry.counters.failed.load(Ordering::Relaxed),
                bytes_in: entry.counters.bytes_in.load(Ordering::Relaxed),
                bytes_out: entry.counters.bytes_out.load(Ordering::Relaxed),
                dropped: entry.counters.dropped_total(),
                dropped_by_reason: entry.counters.dropped_by_reason(),
                health: health::health_str(entry.health.state()),
            })
            .collect();
        drop(running);
        // SNI 隧道没有独立 listener，但同样要有统计
        for (tunnel_id, runtime) in self.sni.lock().await.iter() {
            stats.push(stat_of_ctx(*tunnel_id, &runtime.ctx));
        }
        stats.sort_by_key(|stat| stat.tunnel_id);
        stats
    }

    /// SNI 端口累计「没有匹配路由」的连接数
    ///
    /// 这个数涨得厉害通常意味着有人在扫端口或者域名写错了，都是运维想知道的。
    pub async fn sni_unmatched_total(&self) -> u64 {
        self.sni_ports
            .lock()
            .await
            .values()
            .map(|port| port.unmatched.load(Ordering::Relaxed))
            .sum()
    }

    /// 单条隧道的实时统计
    pub async fn stat_of(&self, tunnel_id: i64) -> Option<TunnelStat> {
        self.stats()
            .await
            .into_iter()
            .find(|stat| stat.tunnel_id == tunnel_id)
    }

    /// 与 DB 对齐：起停监听器、回写状态、必要时广播配置
    pub(crate) async fn reconcile(&self) -> Result<()> {
        // actor 每轮都必须取走，无论本轮有没有变更：管理面 PATCH 可能只是把字段
        // 改成与库里相同的值（reconcile 判定「无变化」），名字若留在槽里，就会粘到
        // 下一次无关的系统对齐上，让快照记错人。
        let actor = self.take_actor();
        let rows = self.store.tunnels().await?;
        let clients = self.store.clients().await?;
        let names: HashMap<i64, ClientMeta> = clients
            .into_iter()
            .map(|client| {
                let local = client.is_local();
                (
                    client.id,
                    ClientMeta {
                        name: client.name,
                        local,
                    },
                )
            })
            .collect();

        let mut changed = false;

        // 1) 停掉已删除 / 已禁用 / 端口或归属变化的监听
        //    （端口变化必须重建监听；仅目标变化不需要）
        //    先建一次索引再比对：原来对每条运行中隧道线性扫全部行，是 O(运行中 × 行数)
        let serving: HashMap<i64, (u16, i64)> = rows
            .iter()
            .filter(|row| row.enabled != 0)
            .map(|row| (row.id, (row.public_port as u16, row.client_id)))
            .collect();
        let stale: Vec<i64> = {
            let running = self.running.lock().await;
            running
                .iter()
                .filter(|(tunnel_id, entry)| {
                    serving.get(tunnel_id) != Some(&(entry.public_port, entry.client_id))
                })
                .map(|(tunnel_id, _)| *tunnel_id)
                .collect()
        };
        for tunnel_id in stale {
            if let Some(entry) = self.running.lock().await.remove(&tunnel_id) {
                entry.cancel.cancel();
                changed = true;
                tracing::info!(
                    tunnel_id,
                    port = entry.public_port,
                    "隧道监听已停止（配置变更或禁用）"
                );
            }
        }

        // 2) 按需起监听（失败只影响自身，不阻塞其它隧道）
        for row in rows.iter() {
            if row.enabled == 0 {
                if row.state != "stopped" {
                    self.store.set_tunnel_state(row.id, "stopped", None).await?;
                }
                continue;
            }
            if !frl_proto::stream::is_tunnel_kind(&row.kind) {
                // 未实现的类型不能假装在服务
                continue;
            }
            if row.kind == "sni" {
                // SNI 共享端口，监听不归单条隧道所有，统一在 reconcile_sni 里处理
                continue;
            }

            // 已在监听：只同步内存路由（目标变化只需推送配置，不必重建监听）
            let running_state = {
                let mut running = self.running.lock().await;
                match running.get_mut(&row.id) {
                    Some(entry) => {
                        let meta = meta_of(&names, row.client_id);
                        let (target_host, target_port) = {
                            let guard = entry.target.read().unwrap_or_else(|err| err.into_inner());
                            (guard.0.clone(), guard.1)
                        };
                        let target_moved =
                            target_host != row.target_host || target_port != row.target_port as u16;
                        let renamed = entry.client_name != meta.name;
                        if target_moved || renamed {
                            if target_moved {
                                *entry.target.write().unwrap_or_else(|err| err.into_inner()) =
                                    (row.target_host.clone(), row.target_port as u16);
                            }
                            entry.client_name = meta.name;
                        }
                        // 目标换了，旧目标的健康结论对新目标无效：退回 unknown 等真实连接重判。
                        // 不复位的话，「旧目标已死（down）+ 新目标可用」会卡在快速拒绝里，
                        // 而快速拒绝又让客户端拿不到新的证据，最长要等它一个过期窗口（90s）。
                        if target_moved {
                            entry.health.reset();
                            tracing::info!(
                                tunnel_id = row.id,
                                target = %format!("{}:{}", row.target_host, row.target_port),
                                "隧道目标已变更，健康状态退回 unknown（等下一条真实连接重判）"
                            );
                        }
                        // 来源规则/国家名单/限速就地生效，不重建监听；但要落快照
                        let policy_changed = entry.policy.apply(
                            &row.allow_cidrs,
                            &row.deny_cidrs,
                            &row.allow_countries,
                            &row.deny_countries,
                            row.rate_kbps,
                            &row.proxy_proto,
                        );
                        Some(target_moved || renamed || policy_changed)
                    }
                    None => None,
                }
            };
            if let Some(config_changed) = running_state {
                if row.state != "running" {
                    self.store.set_tunnel_state(row.id, "running", None).await?;
                }
                // 目标变了要通知客户端；来源规则/国家名单/限速变了要落快照
                if config_changed {
                    changed = true;
                }
                continue;
            }

            let counters = Arc::new(TunnelCounters::default());
            let rate = Arc::new(AcceptRate::new());
            let policy = Arc::new(SourcePolicy::new(
                &row.allow_cidrs,
                &row.deny_cidrs,
                &row.allow_countries,
                &row.deny_countries,
                row.rate_kbps,
                &row.proxy_proto,
            ));
            let health = Arc::new(health::HealthCell::default());
            let cancel = self.cancel.child_token();
            let meta = meta_of(&names, row.client_id);
            let client_name = meta.name;
            // 目标用共享单元：本地隧道的数据面直接读它，改目标不必重建监听
            let target = Arc::new(StdRwLock::new((
                row.target_host.clone(),
                row.target_port as u16,
            )));

            let bound = if row.kind == "udp" {
                let bind = format!("0.0.0.0:{}", row.public_port);
                match tokio::net::UdpSocket::bind(&bind).await {
                    Ok(socket) => {
                        let max_sessions = self
                            .store
                            .setting_i64("max_udp_sessions_per_tunnel", DEFAULT_UDP_MAX_SESSIONS)
                            .await?
                            .clamp(1, 65_535) as usize;
                        let idle_secs = self
                            .store
                            .setting_i64("udp_session_idle_secs", DEFAULT_UDP_IDLE_SECS)
                            .await?
                            .clamp(1, 3_600) as u64;
                        let ctx = Arc::new(crate::udp::UdpCtx {
                            tunnel_id: row.id,
                            client_id: row.client_id,
                            client_name: client_name.clone(),
                            public_port: row.public_port as u16,
                            registry: self.registry.clone(),
                            connlog: self.connlog.clone(),
                            counters: Arc::clone(&counters),
                            max_sessions,
                            idle: Duration::from_secs(idle_secs),
                            security: Arc::clone(&self.security),
                            policy: Arc::clone(&policy),
                            geo: Arc::clone(&self.geo),
                            local: meta.local,
                            target: Arc::clone(&target),
                        });
                        tokio::spawn(crate::udp::run(ctx, socket, cancel.clone()));
                        Ok(())
                    }
                    Err(err) => Err(format!("绑定 {bind} 失败: {err}")),
                }
            } else {
                let bind = format!("0.0.0.0:{}", row.public_port);
                match bind_listener(&bind) {
                    Ok(listener) => {
                        let ctx = Arc::new(TunnelCtx {
                            tunnel_id: row.id,
                            client_id: row.client_id,
                            client_name: client_name.clone(),
                            public_port: row.public_port as u16,
                            registry: self.registry.clone(),
                            connlog: self.connlog.clone(),
                            counters: Arc::clone(&counters),
                            security: Arc::clone(&self.security),
                            rate: Arc::clone(&rate),
                            policy: Arc::clone(&policy),
                            health: Arc::clone(&health),
                            geo: Arc::clone(&self.geo),
                            kind: row.kind.clone(),
                            local: meta.local,
                            target: Arc::clone(&target),
                            local_inflight: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                        });
                        tokio::spawn(accept_loop(ctx, listener, cancel.clone()));
                        Ok(())
                    }
                    Err(err) => Err(format!("绑定 {bind} 失败: {err}")),
                }
            };

            match bound {
                Ok(()) => {
                    self.running.lock().await.insert(
                        row.id,
                        Running {
                            cancel,
                            counters,
                            policy,
                            health: Arc::clone(&health),
                            client_id: row.client_id,
                            client_name,
                            kind: row.kind.clone(),
                            public_port: row.public_port as u16,
                            target,
                        },
                    );
                    self.store.set_tunnel_state(row.id, "running", None).await?;
                    // 健康不再由服务端探测：客户端用真实数据连接被动判定，随
                    // `StatsSync` 上报（见 `Supervisor::apply_health`）
                    changed = true;
                }
                Err(message) => {
                    // 每轮都写库没有意义：同一错误只记一次
                    if row.state != "error" || row.last_error.as_deref() != Some(message.as_str()) {
                        self.store
                            .set_tunnel_state(row.id, "error", Some(&message))
                            .await?;
                        tracing::warn!(
                            tunnel_id = row.id,
                            tunnel = %row.name,
                            "隧道不可用: {message}"
                        );
                    }
                }
            }
        }

        let sni_changed = self.reconcile_sni(&rows, &names).await?;

        if changed || sni_changed {
            self.config.broadcast(&actor).await?;
        }
        Ok(())
    }

    /// SNI 分流：维护「一条隧道一个路由条目」与「一个端口一个 listener」
    async fn reconcile_sni(
        &self,
        rows: &[TunnelRow],
        names: &std::collections::HashMap<i64, ClientMeta>,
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
                        let counters = Arc::new(TunnelCounters::default());
                        let policy = Arc::new(SourcePolicy::new(
                            &row.allow_cidrs,
                            &row.deny_cidrs,
                            &row.allow_countries,
                            &row.deny_countries,
                            row.rate_kbps,
                            &row.proxy_proto,
                        ));
                        let health = Arc::new(health::HealthCell::default());
                        let cancel = self.cancel.child_token();
                        let meta = meta_of(names, row.client_id);
                        let ctx = Arc::new(TunnelCtx {
                            tunnel_id: row.id,
                            client_id: row.client_id,
                            client_name: meta.name,
                            public_port: port,
                            registry: self.registry.clone(),
                            connlog: self.connlog.clone(),
                            counters: Arc::clone(&counters),
                            security: Arc::clone(&self.security),
                            rate: Arc::new(AcceptRate::new()),
                            policy,
                            health,
                            geo: Arc::clone(&self.geo),
                            kind: "sni".to_string(),
                            local: meta.local,
                            target: Arc::new(StdRwLock::new((
                                row.target_host.clone(),
                                row.target_port as u16,
                            ))),
                            local_inflight: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                        });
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
                            let routes: sni::Routes = Arc::new(StdRwLock::new(table));
                            let unmatched = Arc::new(AtomicU64::new(0));
                            let cancel = self.cancel.child_token();
                            tokio::spawn(sni::accept_loop(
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

/// 由运行期上下文生成统计行（SNI 与普通隧道共用）
fn stat_of_ctx(tunnel_id: i64, ctx: &TunnelCtx) -> TunnelStat {
    TunnelStat {
        tunnel_id,
        client_id: ctx.client_id,
        client_name: ctx.client_name.clone(),
        kind: ctx.kind.clone(),
        public_port: ctx.public_port,
        active_streams: ctx.counters.active.load(Ordering::Relaxed),
        total_streams: ctx.counters.total.load(Ordering::Relaxed),
        failed: ctx.counters.failed.load(Ordering::Relaxed),
        bytes_in: ctx.counters.bytes_in.load(Ordering::Relaxed),
        bytes_out: ctx.counters.bytes_out.load(Ordering::Relaxed),
        dropped: ctx.counters.dropped_total(),
        dropped_by_reason: ctx.counters.dropped_by_reason(),
        health: health::health_str(ctx.health.state()),
    }
}

mod counters;
pub(crate) mod health;
pub(crate) mod local;
mod policy;
mod sni;
mod tcp;

use tcp::{TunnelCtx, accept_loop, bind_listener};

pub use counters::TunnelStat;
pub(crate) use counters::{AcceptRate, DropReason, TunnelCounters};
pub(crate) use policy::SourcePolicy;
pub(crate) use tcp::ActiveGuard;

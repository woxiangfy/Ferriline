//! 隧道数据面：TCP / UDP / SNI 三种隧道。
//!
//! 按 DB 中的隧道定义绑定公网端口（SNI 隧道按域名共享端口，见 [`sni`]）；每条公网
//! 连接在客户端会话上开一条独立流，先写 6 字节流头 `[tunnel_id][kind][flags]`（yamux 惰性
//! 建流，不写就永远不发出 SYN），再 [`frl_transport::relay_halves_limited_with_cancel`]
//! 双向转发并结算字节数（比 `copy_bidirectional` 多一层「半关闭后静默超时」兜底，见
//! `relay` 模块文档）。
//!
//! supervisor 以「事件通知 + 15s 兜底轮询」对齐 DB：管理面写完库后调用
//! [`Supervisor::notify`]，变更在毫秒级生效；轮询只是兜底（外部直接改库、漏通知），
//! 收敛慢十几秒无妨——每轮要读全表隧道与客户端，高频扫描反而白烧 CPU 与 DB 连接。
//!
//! 子模块：`counters`（逐隧道计数与 accept 限速）、`policy`（来源策略
//! [`SourcePolicy`]）、`reject`（拒绝入表节流）、`tcp`（公网监听与单连接转发）、
//! `sni`（按域名共享端口）、`local`（本机归属直连）、`health`（客户端上报的目标健康）。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::RwLock as StdRwLock;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;

use crate::confighub::ConfigHub;
use crate::connlog::ConnLogger;
use crate::registry::Registry;
use crate::security::Security;
use crate::store::settings::keys;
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

/// 一条隧道的共享运行态（TCP / UDP / SNI 与 supervisor 共用同一份）
///
/// 身份与可热更新的运行态只有这一处出处：`reconcile` 直接改这份共享体，数据面、
/// 统计与配置快照看到的是同一个 `Arc`。`client_name` 用读写锁只因为改名要热生效；
/// 它只在日志 / 连接日志 / 错误路径读取，不在逐包热路径上。
pub(crate) struct TunnelShared {
    pub(crate) tunnel_id: i64,
    pub(crate) client_id: i64,
    pub(crate) kind: String,
    /// 归属是「服务端自身」：不找客户端会话，直接连 `target`（见 `tunnel/local.rs`）
    pub(crate) local: bool,
    pub(crate) public_port: u16,
    client_name: StdRwLock<Arc<str>>,
    pub(crate) registry: Registry,
    pub(crate) connlog: ConnLogger,
    pub(crate) security: Arc<Security>,
    /// 数据面国家黑白名单的本地库
    pub(crate) geo: Arc<crate::geo::GeoStore>,
    pub(crate) counters: Arc<TunnelCounters>,
    pub(crate) policy: Arc<SourcePolicy>,
    pub(crate) health: Arc<health::HealthCell>,
    /// 当前目标；本地隧道的数据面每次连接读它（改目标不必重建监听）
    pub(crate) target: Arc<StdRwLock<(String, u16)>>,
    /// 隧道级并发上限（`0` = 不限）：与数据面共享，改完热生效
    pub(crate) max_conns: Arc<std::sync::atomic::AtomicUsize>,
    /// 拒绝连接入表：开关与 60s 汇总窗口（与数据面共享，改完热生效）
    pub(crate) reject_log: Arc<reject::RejectLog>,
    /// 隧道级取消令牌：监听停止 / 隧道停用时在途连接随之收尾
    pub(crate) cancel: CancellationToken,
    /// 本机归属隧道的目标地址解析缓存（全服务端共享一份，见 `resolve.rs`）
    pub(crate) resolver: Arc<resolve::ResolveCache>,
}

impl TunnelShared {
    /// 当前客户端名（改名热生效；只在日志 / 连接日志路径读）
    pub(crate) fn client_name(&self) -> Arc<str> {
        self.client_name
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    /// 同步客户端名，返回是否真的变化（改名也要进配置快照）
    fn set_client_name(&self, name: &str) -> bool {
        let mut guard = self
            .client_name
            .write()
            .unwrap_or_else(|err| err.into_inner());
        if &**guard == name {
            return false;
        }
        *guard = Arc::from(name);
        true
    }

    /// 管理面统计行：TCP / UDP / SNI 同口径，只从共享体取
    pub(crate) fn stat(&self) -> TunnelStat {
        TunnelStat {
            tunnel_id: self.tunnel_id,
            client_id: self.client_id,
            client_name: self.client_name().to_string(),
            kind: self.kind.clone(),
            public_port: self.public_port,
            active_streams: self.counters.active.load(Ordering::Relaxed),
            total_streams: self.counters.total.load(Ordering::Relaxed),
            failed: self.counters.failed.load(Ordering::Relaxed),
            bytes_in: self.counters.bytes_in.load(Ordering::Relaxed),
            bytes_out: self.counters.bytes_out.load(Ordering::Relaxed),
            dropped: self.counters.dropped_total(),
            dropped_by_reason: self.counters.dropped_by_reason(),
            health: health::health_str(self.health.state()),
        }
    }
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

/// 隧道监听 supervisor
pub struct Supervisor {
    store: Store,
    registry: Registry,
    connlog: ConnLogger,
    security: Arc<Security>,
    /// 数据面国家黑白名单的本地库（全局共享，按文件变化热重载）
    geo: Arc<crate::geo::GeoStore>,
    /// 本机归属隧道的目标地址解析缓存（所有本机隧道共享一份）
    resolver: Arc<resolve::ResolveCache>,
    /// 隧道变更后的配置下发（与监听器生命周期解耦）
    config: ConfigHub,
    running: Mutex<HashMap<i64, Arc<TunnelShared>>>,
    /// SNI 隧道按 tunnel_id 的运行态（与 `running` 并列，供统计与热更新）
    sni: Mutex<HashMap<i64, sni::SniRuntime>>,
    /// SNI 端口级监听与路由表（按 public_port）
    sni_ports: Mutex<HashMap<u16, sni::SniPort>>,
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
            resolver: Arc::new(resolve::ResolveCache::new()),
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
            if runtime.ctx.shared.client_id == client_id && runtime.ctx.shared.health.reset() {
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
                if runtime.ctx.shared.client_id == client_id
                    && runtime.ctx.shared.health.apply(report.health)
                {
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
        let mut stats: Vec<TunnelStat> = running.values().map(|entry| entry.stat()).collect();
        drop(running);
        // SNI 隧道没有独立 listener，但同样要有统计
        for runtime in self.sni.lock().await.values() {
            stats.push(runtime.ctx.shared.stat());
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
            .map(|port| port.shared.unmatched.load(Ordering::Relaxed))
            .sum()
    }

    /// SNI 端口累计「嗅探并发达到上限被立即断开」的连接数
    ///
    /// 大于 0 说明慢连接/扫描已经顶到每端口的 sniff 并发闸门，需要看是否被攻击或调高上限。
    pub async fn sni_sniff_limited_total(&self) -> u64 {
        self.sni_ports
            .lock()
            .await
            .values()
            .map(|port| port.shared.sniff_limited.load(Ordering::Relaxed))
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
        // 拒绝连接入表的全局开关：整轮只读一次，别放进 per-tunnel 循环
        let denied_global = self
            .store
            .setting_i64(keys::LOG_DENIED_CONNECTIONS, 0)
            .await?
            > 0;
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
                        let renamed = entry.set_client_name(&meta.name);
                        if target_moved {
                            *entry.target.write().unwrap_or_else(|err| err.into_inner()) =
                                (row.target_host.clone(), row.target_port as u16);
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
                        // 并发上限同样是就地生效：改造它不必重建监听（会打断在途连接）
                        let next_limit = row.max_conns.max(0) as usize;
                        let limit_changed = entry.max_conns.load(Ordering::Relaxed) != next_limit;
                        if limit_changed {
                            entry.max_conns.store(next_limit, Ordering::Relaxed);
                        }
                        // 拒绝入表开关也热生效。返回值只跟「隧道字段变了」走：全局翻转会改变
                        // 生效值但不是隧道配置变更，不该每轮都记配置快照
                        let denied_changed = entry.reject_log.align(row.log_denied, denied_global);
                        Some(
                            target_moved
                                || renamed
                                || policy_changed
                                || limit_changed
                                || denied_changed,
                        )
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

            let meta = meta_of(&names, row.client_id);
            let shared = self.shared_of(row, &meta, denied_global);

            let bound = if row.kind == "udp" {
                let port = row.public_port as u16;
                match crate::bind::bind_tunnel_udp(port) {
                    Ok(socket) => {
                        let max_sessions = self
                            .store
                            .setting_i64(
                                keys::MAX_UDP_SESSIONS_PER_TUNNEL,
                                DEFAULT_UDP_MAX_SESSIONS,
                            )
                            .await?
                            .clamp(1, 65_535) as usize;
                        let idle_secs = self
                            .store
                            .setting_i64(keys::UDP_SESSION_IDLE_SECS, DEFAULT_UDP_IDLE_SECS)
                            .await?
                            .clamp(1, 3_600) as u64;
                        let ctx = Arc::new(crate::udp::UdpCtx {
                            shared: Arc::clone(&shared),
                            max_sessions,
                            idle: Duration::from_secs(idle_secs),
                        });
                        // 崩溃能自愈：panic 后按退避重建 UDP socket，并计入 frl_tunnel_restarts_total
                        let _task = crate::udp::spawn(ctx, socket);
                        Ok(())
                    }
                    Err(err) => Err(err.to_string()),
                }
            } else {
                let port = row.public_port as u16;
                match crate::bind::bind_tunnel_tcp(port) {
                    Ok(listener) => {
                        let ctx = Arc::new(self.tunnel_ctx(&shared));
                        // 崩溃能自愈：panic 后按退避重建监听，并计入 frl_tunnel_restarts_total
                        let _task = spawn_accept(ctx, listener);
                        Ok(())
                    }
                    Err(err) => Err(err.to_string()),
                }
            };

            match bound {
                Ok(()) => {
                    self.running.lock().await.insert(row.id, shared);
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

        let sni_changed = self.reconcile_sni(&rows, &names, denied_global).await?;

        if changed || sni_changed {
            self.config.broadcast(&actor).await?;
        }
        Ok(())
    }

    /// 组装一条隧道的共享运行态（TCP / UDP / SNI 共用同一套字段与初始值）
    ///
    /// 普通隧道起监听与 SNI 建路由条目都只经这一处构造；`tunnel_ctx` 只补
    /// accept 限速与本机在途计数，类型特有的字段留在各自的薄包装里。
    fn shared_of(
        &self,
        row: &TunnelRow,
        meta: &ClientMeta,
        denied_global: bool,
    ) -> Arc<TunnelShared> {
        Arc::new(TunnelShared {
            tunnel_id: row.id,
            client_id: row.client_id,
            kind: row.kind.clone(),
            local: meta.local,
            public_port: row.public_port as u16,
            client_name: StdRwLock::new(Arc::from(meta.name.as_str())),
            registry: self.registry.clone(),
            connlog: self.connlog.clone(),
            security: Arc::clone(&self.security),
            geo: Arc::clone(&self.geo),
            counters: Arc::new(TunnelCounters::default()),
            policy: Arc::new(SourcePolicy::new(
                self.security.global_geo(),
                &row.allow_cidrs,
                &row.deny_cidrs,
                &row.allow_countries,
                &row.deny_countries,
                row.rate_kbps,
                &row.proxy_proto,
            )),
            health: Arc::new(health::HealthCell::default()),
            target: Arc::new(StdRwLock::new((
                row.target_host.clone(),
                row.target_port as u16,
            ))),
            max_conns: Arc::new(std::sync::atomic::AtomicUsize::new(
                row.max_conns.max(0) as usize
            )),
            reject_log: Arc::new(reject::RejectLog::new(row.log_denied, denied_global)),
            cancel: self.cancel.child_token(),
            resolver: Arc::clone(&self.resolver),
        })
    }

    /// 普通隧道起监听与 SNI 建路由条目共用的上下文（共享体 + TCP 侧私有部件）
    fn tunnel_ctx(&self, shared: &Arc<TunnelShared>) -> TunnelCtx {
        TunnelCtx {
            shared: Arc::clone(shared),
            rate: Arc::new(AcceptRate::new()),
            local_inflight: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }
}

/// 把转发失败翻译成「哪一侧 + 读/写 + 系统语义」
///
/// `transport` 只认识 `a`/`b`，而两个调用点的方向语义还相反：
/// - 远端隧道：`a` = 客户端隧道流，`b` = 公网访客连接；
/// - 本机隧道：`a` = 公网访客连接，`b` = 本机目标。
///
/// 所以「谁是谁」由调用点用 `a_label` / `b_label` 给出，这里只做方向与读写到「侧」
/// 的换算。落库的 `connection_logs.error` 与界面提示共用这一段文本，不再是一句
/// 认不出主语的 `os error 10054`。
pub(crate) fn describe_relay_failure(
    a_label: &str,
    b_label: &str,
    failure: &frl_transport::RelayError,
) -> String {
    use frl_transport::{Direction, Op};
    // 读失败归 reader 那侧、写失败归 writer 那侧；AtoB 泵的 reader/writer 就是 a/b
    let side = match (failure.direction, failure.op) {
        (Direction::AtoB, Op::Read) => a_label,
        (Direction::AtoB, Op::Write) => b_label,
        (Direction::BtoA, Op::Read) => b_label,
        (Direction::BtoA, Op::Write) => a_label,
    };
    let reason = io_reason(&failure.source);
    match failure.op {
        Op::Read => format!("{side}读取失败：{reason}"),
        Op::Write => format!("向{side}写入失败：{reason}"),
    }
}

/// 常见 socket 错误的中文语义；认不出来就保留系统原文（已含 os error 码）
fn io_reason(err: &std::io::Error) -> String {
    let Some(code) = err.raw_os_error() else {
        return err.to_string();
    };
    let label = match code {
        // Windows WinSock
        10053 => "连接已被本机中止",
        10054 => "连接被对端重置",
        10060 => "连接超时",
        10061 => "连接被拒绝",
        // Unix
        32 => "连接已被本机中止（EPIPE）",
        104 => "连接被对端重置（ECONNRESET）",
        110 => "连接超时（ETIMEDOUT）",
        111 => "连接被拒绝（ECONNREFUSED）",
        _ => return err.to_string(),
    };
    format!("{label}（os error {code}）")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    use crate::security::{Patch, Preset, Security};

    /// 最小共享体夹具：验证共享单元的身份与热更新语义（不绑端口、不建库）
    fn test_shared(name: &str) -> Arc<TunnelShared> {
        let security = Arc::new(Security::new(
            Preset::Balanced,
            Preset::Balanced.baseline(),
            Patch::default(),
            false,
            false,
        ));
        let geo = Arc::new(crate::geo::GeoStore::new(
            std::env::temp_dir().join(format!("frl-shared-test-{}-{}", std::process::id(), name)),
        ));
        Arc::new(TunnelShared {
            tunnel_id: 7,
            client_id: 3,
            kind: "tcp".to_string(),
            local: false,
            public_port: 10_011,
            client_name: StdRwLock::new(Arc::from("client-a")),
            registry: Registry::new(),
            connlog: ConnLogger::for_test(),
            policy: Arc::new(SourcePolicy::new(
                security.global_geo(),
                "",
                "",
                "",
                "",
                0,
                "none",
            )),
            security,
            geo,
            counters: Arc::new(TunnelCounters::default()),
            health: Arc::new(health::HealthCell::default()),
            target: Arc::new(StdRwLock::new(("127.0.0.1".to_string(), 9))),
            max_conns: Arc::new(AtomicUsize::new(4)),
            reject_log: Arc::new(reject::RejectLog::new(-1, false)),
            cancel: CancellationToken::new(),
            resolver: Arc::new(resolve::ResolveCache::new()),
        })
    }

    /// 回归：上下文与 supervisor 必须共用同一份共享体
    ///
    /// 早先 `Running` / `TunnelCtx` / `UdpCtx` 各存一份字段，改名只改到 `Running`，
    /// 监听上下文仍持旧名；目标与并发上限也依赖手工同步。现在它们共享同一个
    /// `Arc<TunnelShared>`，改共享体即对所有持有方生效。
    #[test]
    fn shared_state_is_single_source_across_handles() {
        let shared = test_shared("single-source");
        let ctx = TunnelCtx {
            shared: Arc::clone(&shared),
            rate: Arc::new(AcceptRate::new()),
            local_inflight: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
        assert_eq!(&*shared.client_name(), "client-a");
        assert!(!shared.set_client_name("client-a"), "同名不应报告变化");
        assert!(shared.set_client_name("client-b"), "改名应报告变化");
        assert_eq!(
            &*ctx.shared.client_name(),
            "client-b",
            "监听上下文必须看到 supervisor 的改名结果"
        );
        assert_eq!(shared.stat().client_name, "client-b");

        shared.max_conns.store(9, Ordering::Relaxed);
        assert_eq!(ctx.shared.max_conns.load(Ordering::Relaxed), 9);
        *shared.target.write().unwrap_or_else(|err| err.into_inner()) =
            ("10.0.0.2".to_string(), 80);
        assert_eq!(
            ctx.shared
                .target
                .read()
                .unwrap_or_else(|err| err.into_inner())
                .clone(),
            ("10.0.0.2".to_string(), 80)
        );
        assert!(Arc::ptr_eq(&shared, &ctx.shared));
    }
}

mod counters;
pub(crate) mod health;
pub(crate) mod local;
mod policy;
mod reject;
mod resolve;
mod sni;
pub(crate) mod supervise;
mod tcp;

use tcp::{TunnelCtx, spawn_accept};

pub use counters::TunnelStat;
pub(crate) use counters::{AcceptRate, DropReason, TunnelCounters};
pub(crate) use policy::{CountryGate, SourcePolicy};
pub(crate) use reject::RejectKey;
pub(crate) use tcp::{ActiveGuard, AdmitSlot, OpenError, open_tunnel_stream};

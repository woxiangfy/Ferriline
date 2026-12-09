//! 隧道数据面（M1 只做 TCP，M2 接入端口分配与热更新）。
//!
//! 按 DB 中的隧道定义绑定公网端口；每条公网连接在客户端会话上开一条独立流，
//! 先写 5 字节流头 `[tunnel_id][kind]`（yamux 惰性建流，不写就永远不发出 SYN），
//! 再 [`frl_transport::relay`] 双向转发并结算字节数（比 `copy_bidirectional` 多一层
//! 「半关闭后静默超时」兜底，见 `relay` 模块文档）。
//!
//! supervisor 以「事件通知 + 500ms 兜底轮询」对齐 DB：管理面写完库后调用
//! [`Supervisor::notify`]，变更在毫秒级生效；轮询保证数据库被外部改动时也能收敛。
//! M4 会换成纯事件模型。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use frl_proto::stream::{StreamHead, StreamKind};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;

use crate::confighub::ConfigHub;
use crate::connlog::ConnLogger;
use crate::registry::Registry;
use crate::security::Security;
use crate::store::{ConnLogEntry, Store, now_ms};

/// supervisor 兜底轮询间隔（事件通知是主路径）
const RECONCILE_INTERVAL: Duration = Duration::from_millis(500);
/// UDP 会话空闲回收默认值（秒）
const DEFAULT_UDP_IDLE_SECS: i64 = 60;
/// UDP 每隧道会话上限默认值
const DEFAULT_UDP_MAX_SESSIONS: i64 = 8192;

/// 单条隧道的并发与字节计数
#[derive(Debug, Default)]
pub(crate) struct TunnelCounters {
    /// TCP：在途连接数；UDP：在途会话数
    pub(crate) active: AtomicUsize,
    pub(crate) total: AtomicU64,
    pub(crate) bytes_in: AtomicU64,
    pub(crate) bytes_out: AtomicU64,
    /// 因表满/队列满/超限/限速而丢弃的包或连接数
    pub(crate) dropped: AtomicU64,
}

/// 每秒 accept 计数器（简单的固定窗口限速）
#[derive(Debug)]
struct AcceptRate {
    window: StdMutex<(Instant, u32)>,
}

impl AcceptRate {
    fn new() -> Self {
        Self {
            window: StdMutex::new((Instant::now(), 0)),
        }
    }

    /// `per_sec == 0` 表示不限
    fn allow(&self, per_sec: u32) -> bool {
        if per_sec == 0 {
            return true;
        }
        let mut guard = self.window.lock().unwrap_or_else(|err| err.into_inner());
        let (start, count) = &mut *guard;
        if start.elapsed() >= Duration::from_secs(1) {
            *start = Instant::now();
            *count = 0;
        }
        if *count >= per_sec {
            return false;
        }
        *count += 1;
        true
    }
}

/// 隧道统计（管理面展示与验收用）
#[derive(Debug, Clone, serde::Serialize)]
pub struct TunnelStat {
    pub tunnel_id: i64,
    pub client_id: i64,
    pub client_name: String,
    pub kind: String,
    pub public_port: u16,
    /// TCP：在途公网连接数；UDP：在途会话数；全部断开后必须归零
    pub active_streams: usize,
    pub total_streams: u64,
    /// 公网 → 隧道（用户上传）的字节数
    pub bytes_in: u64,
    /// 隧道 → 公网（回给用户）的字节数
    pub bytes_out: u64,
    /// UDP 丢包数（表满/队列满/超长）；TCP 恒为 0
    pub dropped: u64,
}

/// 一条正在监听中的隧道
struct Running {
    cancel: CancellationToken,
    counters: Arc<TunnelCounters>,
    client_id: i64,
    client_name: String,
    kind: String,
    public_port: u16,
    target_host: String,
    target_port: u16,
}

/// 隧道监听 supervisor
pub struct Supervisor {
    store: Store,
    registry: Registry,
    connlog: ConnLogger,
    security: Arc<Security>,
    /// 隧道变更后的配置下发（与监听器生命周期解耦）
    config: ConfigHub,
    running: Mutex<HashMap<i64, Running>>,
    cancel: CancellationToken,
    /// 管理面写完库后用它唤醒对齐（避免等到下一个轮询周期）
    notify: Notify,
}

impl Supervisor {
    pub fn new(
        store: Store,
        registry: Registry,
        connlog: ConnLogger,
        security: Arc<Security>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            config: ConfigHub::new(store.clone(), registry.clone(), Arc::clone(&security)),
            store,
            registry,
            connlog,
            security,
            running: Mutex::new(HashMap::new()),
            cancel,
            notify: Notify::new(),
        }
    }

    /// 请求尽快对齐一次（配置变更后调用）
    pub fn notify(&self) {
        self.notify.notify_one();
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
                bytes_in: entry.counters.bytes_in.load(Ordering::Relaxed),
                bytes_out: entry.counters.bytes_out.load(Ordering::Relaxed),
                dropped: entry.counters.dropped.load(Ordering::Relaxed),
            })
            .collect();
        stats.sort_by_key(|stat| stat.tunnel_id);
        stats
    }

    /// 单条隧道的实时统计
    pub async fn stat_of(&self, tunnel_id: i64) -> Option<TunnelStat> {
        self.stats()
            .await
            .into_iter()
            .find(|stat| stat.tunnel_id == tunnel_id)
    }

    /// 与 DB 对齐：起停监听器、回写状态、必要时广播配置
    async fn reconcile(&self) -> Result<()> {
        let rows = self.store.tunnels().await?;
        let clients = self.store.clients().await?;
        let names: HashMap<i64, String> = clients
            .into_iter()
            .map(|client| (client.id, client.name))
            .collect();

        let mut changed = false;

        // 1) 停掉已删除 / 已禁用 / 端口或归属变化的监听
        //    （端口变化必须重建监听；仅目标变化不需要）
        let stale: Vec<i64> = {
            let running = self.running.lock().await;
            running
                .iter()
                .filter(|(tunnel_id, entry)| {
                    !rows.iter().any(|row| {
                        row.id == **tunnel_id
                            && row.enabled != 0
                            && row.public_port as u16 == entry.public_port
                            && row.client_id == entry.client_id
                    })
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
            if !frl_proto::stream::StreamKind::is_known(&row.kind) {
                // 未实现的类型不能假装在服务
                continue;
            }

            // 已在监听：只同步内存路由（目标变化只需推送配置，不必重建监听）
            let running_state = {
                let mut running = self.running.lock().await;
                match running.get_mut(&row.id) {
                    Some(entry) => {
                        let client_name = names
                            .get(&row.client_id)
                            .cloned()
                            .unwrap_or_else(|| format!("#{}", row.client_id));
                        let target_changed = entry.target_host != row.target_host
                            || entry.target_port != row.target_port as u16
                            || entry.client_name != client_name;
                        if target_changed {
                            entry.target_host = row.target_host.clone();
                            entry.target_port = row.target_port as u16;
                            entry.client_name = client_name;
                        }
                        Some(target_changed)
                    }
                    None => None,
                }
            };
            if let Some(target_changed) = running_state {
                if row.state != "running" {
                    self.store.set_tunnel_state(row.id, "running", None).await?;
                }
                // 目标变了要通知 客户端 ，否则它还在往旧地址转发
                if target_changed {
                    changed = true;
                }
                continue;
            }

            let counters = Arc::new(TunnelCounters::default());
            let rate = Arc::new(AcceptRate::new());
            let cancel = self.cancel.child_token();
            let client_name = names
                .get(&row.client_id)
                .cloned()
                .unwrap_or_else(|| format!("#{}", row.client_id));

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
                            client_id: row.client_id,
                            client_name,
                            kind: row.kind.clone(),
                            public_port: row.public_port as u16,
                            target_host: row.target_host.clone(),
                            target_port: row.target_port as u16,
                        },
                    );
                    self.store.set_tunnel_state(row.id, "running", None).await?;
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

        if changed {
            self.config.broadcast().await?;
        }
        Ok(())
    }
}

mod tcp;

use tcp::{TunnelCtx, accept_loop, bind_listener};

pub(crate) use tcp::ActiveGuard;

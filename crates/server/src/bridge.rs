//! 承载接入与控制面会话。
//!
//! 每个接入点独立监听；每条承载连接上跑 yamux（QUIC 用原生多流），客户端打开的首条流
//! 固定为控制流，之后数据流由 `tunnel`/`udp` 按需打开。
//!
//! 本文件只做「装配与热重载」：从 DB 读出接入点、算出协商计划、按差量启停监听。
//! 一条连接进来之后的三段拆在子模块里：
//!
//! - [`admit`]：准入（封禁 / 探测限流 / 并发上限）、承载协商、accept 循环；
//! - [`auth`]：协议版本闸门与 `Hello` 阶段校验；
//! - [`session`]：控制流握手、配置下发与读循环。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use frl_transport::TlsAcceptor;
use frl_transport::endpoint::Allowed;
use frl_transport::tls;
use tokio::sync::Mutex;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::registry::Registry;
use crate::security::Security;
use crate::stats::StatsHub;
use crate::store::{EndpointRow, Store};

mod admit;
mod auth;
mod session;

use admit::{ConnectionLimiter, quic_accept_loop, tcp_endpoint_loop};

/// fail2ban 状态的清理间隔
const ABUSE_PRUNE_INTERVAL: Duration = Duration::from_secs(600);

/// 承载接入上下文
///
/// 只放「所有接入点共享」的东西：会话收尾要用的存储、注册表、安全策略，以及协商判定要的
/// 承载集合。接入点与承载集合都是**热可换**的（见 [`Bridge::reload`]），所以后者不在这里
/// 构造期冻结，而是放在 [`Routing`] 后面按需替换；证书在进程生命周期内不变。
pub struct BridgeCtx {
    pub store: Store,
    pub registry: Registry,
    /// 客户端上报的统计（StatsSync）
    pub stats: StatsHub,
    /// 安全策略（热更新后新连接立即生效）
    pub security: Arc<Security>,
    /// 进程级退出信号：会话收到后回 `GoAway` 再断开，让 客户端 3s 后重连
    pub cancel: CancellationToken,
    /// 隧道监管器：客户端重新接入时复位健康状态（见 `Supervisor::reset_health`）
    tunnels: Arc<crate::tunnel::Supervisor>,
    allow_plaintext_token: bool,
    /// 接入点上的 TLS 接收器（ALPN 同时列 `frl/1` 与 `http/1.1`；最低版本随预设热更新）
    acceptor: StdRwLock<TlsAcceptor>,
    limiter: Arc<ConnectionLimiter>,
    /// 数据面证书：新增 udp 接入点时要就地起 quinn 端点
    cert_pem: String,
    key_pem: String,
    routing: StdRwLock<Arc<Routing>>,
}

/// 接入面上「能被协商出来」的承载集合
///
/// 换承载开关（`carriers.enabled`）时整块替换：新连接按新集合协商，已建立的会话不受影响
/// （会话的承载在握手时就定了，中途改集合只该影响后来者）。
#[derive(Clone, Default)]
struct Routing {
    /// 端点名 → 该端点的协商计划（整份不可变，热更新时整体换 `Arc`）
    endpoints: HashMap<String, Arc<EndpointPlan>>,
}

/// 单个接入点允许谈什么（ADR-015：方式跟着端点走，不再是全局一套）
#[derive(Clone, Default)]
struct EndpointPlan {
    /// tcp 侧候选（按 rank 排序：日志、协商判定两处同序）
    ///
    /// 用 `Arc` 共享：每条新连接只克隆指针，不再深拷贝整个候选列表
    tcp_allowed: Arc<Vec<Allowed>>,
    /// `HelloAck` 承诺的方式名单：本端点勾选的**全部**方式（含 UDP 的 `quic`）
    ///
    /// 不按当前会话走哪个族裁剪——「这个地址支持什么」是端点级事实，TCP 与 QUIC
    /// 两个 accept 循环下发同一份，客户端据此停止尝试本端点未启用的传输族。
    /// 用不可变 `Arc` 共享：每条新连接只克隆指针，零拷贝
    carrier_names: Arc<[String]>,
    /// 是否接受 quic（占 UDP 端口）
    quic: bool,
}

impl EndpointPlan {
    /// 该端点是否需要监听（两个族都空，它就是死的）
    fn listens(&self) -> bool {
        !self.tcp_allowed.is_empty() || self.quic
    }
}

impl BridgeCtx {
    /// 新连接握手用的 TLS 接收器快照（热更新后新连接立即按新下限握手）
    fn acceptor(&self) -> TlsAcceptor {
        self.acceptor
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    /// 取某个接入点的协商计划（每次 accept 取一次快照，改配置立刻影响新连接）
    fn plan(&self, endpoint: &str) -> Option<Arc<EndpointPlan>> {
        let routing = self.routing.read().unwrap_or_else(|err| err.into_inner());
        routing.endpoints.get(endpoint).cloned()
    }
}

/// 接入点监管器
///
/// 「监听」不再是一次性动作：管理面改接入点（增删、改端口、停用）后调 [`Bridge::reload`]
/// 按 DB 与运行状态的差量启停，不用重启进程——重启会掐断所有在线会话，而改一个端口
/// 本来不该有这种代价。
pub struct Bridge {
    ctx: Arc<BridgeCtx>,
    /// 运行中的接入点：名称 → 任务。它同时是 `reload` 的串行锁，
    /// 两个管理面请求同时点「重载」不会互相抢同一个端口
    running: Mutex<HashMap<String, Running>>,
}

/// 一个接入点的运行态
///
/// 可能同时有两条 accept 循环：同一个端口号上 TCP 与 UDP 各一份（端口空间独立）。
struct Running {
    listen: String,
    /// 监听参数指纹（地址 + 方式）：变了就得重绑，未变则保留在线会话。
    /// 握手路径是服务器级设置，不在指纹里（accept 时现取计划，无需重绑）。
    signature: String,
    cancel: CancellationToken,
    handles: Vec<tokio::task::JoinHandle<()>>,
}

/// 一个接入点的运行态快照
#[derive(Debug, Clone, serde::Serialize)]
pub struct LiveEndpoint {
    pub name: String,
    pub listen: String,
}

/// 一次热重载的结果（管理面回显与日志用）
#[derive(Debug, Default, serde::Serialize)]
pub struct ReloadReport {
    /// 新开始监听的接入点（`名称@地址`）
    pub started: Vec<String>,
    /// 被停掉的接入点（名称）
    pub stopped: Vec<String>,
    /// 失败的接入点（`名称: 原因`）——成功的照常生效，不因一个端口被占就整体回滚
    pub failed: Vec<String>,
}

impl ReloadReport {
    /// 是否有失败项
    pub fn has_failure(&self) -> bool {
        !self.failed.is_empty()
    }
}

/// 建立监管器并完成首次监听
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
    tunnels: Arc<crate::tunnel::Supervisor>,
    cancel: CancellationToken,
) -> Result<Arc<Bridge>> {
    // 接入点要同时接受裸 tls 与 HTTP 族，ALPN 必须两个都列上。
    // 无条件建接收器：只开明文承载时它只是用不上，构造代价可忽略，
    // 换来的是「之后在管理面启用加密承载」不需要重启。
    let min_version = security.current().preset.tls_min_version();
    let acceptor = tls::acceptor_from_pem_alpn_min_version(
        cert_pem,
        key_pem,
        &[tls::ALPN, tls::ALPN_HTTP],
        min_version,
    )
    .context("构造 TLS 接收器失败")?;
    tracing::info!(
        tls_min_version = min_version.as_str(),
        "数据面 TLS 接收器已建立（最低版本随安全预设）"
    );

    let ctx = Arc::new(BridgeCtx {
        store,
        registry,
        stats,
        security: Arc::clone(&security),
        cancel: cancel.clone(),
        tunnels,
        allow_plaintext_token,
        acceptor: StdRwLock::new(acceptor),
        limiter: ConnectionLimiter::new(),
        cert_pem: cert_pem.to_string(),
        key_pem: key_pem.to_string(),
        routing: StdRwLock::new(Arc::new(Routing::default())),
    });
    let bridge = Arc::new(Bridge {
        ctx: Arc::clone(&ctx),
        running: Mutex::new(HashMap::new()),
    });

    // fail2ban 状态定期清理，避免长期运行时 HashMap 无限增长
    {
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

    let report = bridge.reload().await.context("首次建立接入点监听失败")?;
    // 一个都没绑上就等于没在服务：启动阶段必须硬失败，不能起个「活着但不接客」的进程
    if report.started.is_empty() {
        return Err(anyhow!(
            "没有任何接入点成功建立监听：{}",
            if report.failed.is_empty() {
                "（没有已启用的接入点）".to_string()
            } else {
                report.failed.join("；")
            }
        ));
    }
    Ok(bridge)
}

#[cfg(test)]
impl Bridge {
    /// 单测用空监管器：不绑定任何接入点，只满足 `AdminState` 的构造（v1 路由测试不触碰接入点）
    pub(crate) fn for_test(
        store: Store,
        registry: Registry,
        stats: StatsHub,
        security: Arc<Security>,
        tunnels: Arc<crate::tunnel::Supervisor>,
        cancel: CancellationToken,
    ) -> Arc<Self> {
        let params =
            rcgen::CertificateParams::new(vec!["localhost".to_string()]).expect("测试证书参数");
        let key_pair = rcgen::KeyPair::generate().expect("测试密钥");
        let cert = params.self_signed(&key_pair).expect("测试自签证书");
        let cert_pem = cert.pem();
        let key_pem = key_pair.serialize_pem();
        let acceptor = tls::acceptor_from_pem_alpn_min_version(
            &cert_pem,
            &key_pem,
            &[tls::ALPN, tls::ALPN_HTTP],
            security.current().preset.tls_min_version(),
        )
        .expect("测试 TLS 接收器");
        let ctx = Arc::new(BridgeCtx {
            store,
            registry,
            stats,
            security,
            cancel,
            tunnels,
            allow_plaintext_token: false,
            acceptor: StdRwLock::new(acceptor),
            limiter: ConnectionLimiter::new(),
            cert_pem,
            key_pem,
            routing: StdRwLock::new(Arc::new(Routing::default())),
        });
        Arc::new(Bridge {
            ctx,
            running: Mutex::new(HashMap::new()),
        })
    }
}

impl Bridge {
    /// 运行中的接入点，管理面展示「实际在听什么」用
    pub async fn running(&self) -> Vec<LiveEndpoint> {
        let mut list: Vec<LiveEndpoint> = self
            .running
            .lock()
            .await
            .iter()
            .map(|(name, task)| LiveEndpoint {
                name: name.clone(),
                listen: task.listen.clone(),
            })
            .collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        list
    }

    /// 按当前安全预设重建数据面 TLS 接收器（最低版本变化热生效，仅影响新连接）
    ///
    /// 证书与私钥在进程生命周期内不变，只有 `tls_min_version` 随预设切换；
    /// 已建立的会话继续用原握手结果，不需要断线。
    pub async fn refresh_tls(&self) -> Result<()> {
        let min_version = self.ctx.security.current().preset.tls_min_version();
        let acceptor = tls::acceptor_from_pem_alpn_min_version(
            &self.ctx.cert_pem,
            &self.ctx.key_pem,
            &[tls::ALPN, tls::ALPN_HTTP],
            min_version,
        )
        .context("构造 TLS 接收器失败")?;
        *self
            .ctx
            .acceptor
            .write()
            .unwrap_or_else(|err| err.into_inner()) = acceptor;
        tracing::info!(
            tls_min_version = min_version.as_str(),
            "数据面 TLS 最低版本已更新（新连接生效）"
        );
        Ok(())
    }

    /// 按 DB 差量重建接入点监听
    ///
    /// 顺序是**先停后启**：同一端口不先关就绑不上。停掉的接入点上的在线会话会被断开
    /// （客户端按退避重连到剩下的接入点），这是改端口的必然代价，日志里会写清楚。
    pub async fn reload(&self) -> Result<ReloadReport> {
        let routing = self.read_routing().await?;
        let endpoints: Vec<EndpointRow> = self
            .ctx
            .store
            .bridge_endpoints()
            .await?
            .into_iter()
            .filter(|row| row.enabled != 0)
            .collect();

        // 协商计划先换：新连接立刻按新集合协商，已有会话不受影响
        let names_changed = {
            let mut guard = self
                .ctx
                .routing
                .write()
                .unwrap_or_else(|err| err.into_inner());
            let mut before: Vec<String> = guard.endpoints.keys().cloned().collect();
            before.sort();
            let mut after: Vec<String> = routing.endpoints.keys().cloned().collect();
            after.sort();
            *guard = Arc::new(routing);
            before != after
        };
        if names_changed {
            tracing::info!("接入面端点集合已更新（新连接生效）");
        }

        let mut report = ReloadReport::default();
        let mut running = self.running.lock().await;

        // 1) 停：被删、停用、或监听参数（地址 / 方式）变了的。
        //    方式变化必须重绑，否则协商集合会不对；路径是服务器级设置，已在上面随
        //    `Routing` 一起更新，不需要重绑（重绑会掐断在线会话）。
        let stale: Vec<String> = running
            .iter()
            .filter(
                |(name, task)| match endpoints.iter().find(|row| &row.name == *name) {
                    Some(row) => endpoint_signature(row) != task.signature,
                    None => true,
                },
            )
            .map(|(name, _)| name.clone())
            .collect();
        for name in stale {
            if let Some(task) = running.remove(&name) {
                task.cancel.cancel();
                let listen = task.listen.clone();
                // 等它真正释放端口再绑新的：accept 在 select 里，取消后立即返回
                for handle in task.handles {
                    let _ = timeout(Duration::from_secs(2), handle).await;
                }
                tracing::info!(endpoint = %name, %listen, "接入点监听已停止");
                report.stopped.push(name);
            }
        }

        // 2) 启：新增与（刚停下的）变更项
        for endpoint in &endpoints {
            if running.contains_key(&endpoint.name) {
                continue;
            }
            match self.spawn_endpoint(endpoint).await {
                Ok(task) => {
                    tracing::info!(
                        endpoint = %endpoint.name,
                        listen = %endpoint.listen,
                        methods = %endpoint.methods,
                        "接入点已开始监听"
                    );
                    report
                        .started
                        .push(format!("{}@{}", endpoint.name, endpoint.listen));
                    running.insert(endpoint.name.clone(), task);
                }
                Err(err) => {
                    tracing::error!(
                        endpoint = %endpoint.name,
                        listen = %endpoint.listen,
                        error = %err,
                        "接入点监听失败（其余接入点照常服务）"
                    );
                    report.failed.push(format!("{}: {err}", endpoint.name));
                }
            }
        }
        Ok(report)
    }

    /// 从 DB 推导「每个接入点允许谈什么」
    ///
    /// 方式自带传输族：`quic` 归 UDP，其余归 TCP。同一个端点因此可能同时出现在两个族的
    /// 监听里——这正是「一个端口同时开 TCP 与 UDP」的实现方式，不需要额外的开关。
    async fn read_routing(&self) -> Result<Routing> {
        let rows = self.ctx.store.bridge_endpoints().await?;
        // 握手路径是服务器级设置：所有接入点共用同一条，客户端切换地址后仍用接入码里的 `p`
        let path = self.ctx.store.bridge_path().await?;
        let mut endpoints: HashMap<String, Arc<EndpointPlan>> = HashMap::new();
        for row in rows.iter().filter(|row| row.enabled != 0) {
            let methods = frl_proto::carrier::normalize(&row.method_list());
            if methods.is_empty() {
                tracing::warn!(
                    endpoint = %row.name,
                    "接入点没有勾选任何接入方式（或全部未实现），已跳过"
                );
                continue;
            }
            let plan = plan_from_methods(methods, &path);
            let Some(plan) = plan else {
                continue;
            };
            endpoints.insert(row.name.clone(), Arc::new(plan));
        }
        if endpoints.is_empty() {
            return Err(anyhow!(
                "没有可服务的接入点：至少需要一个已启用、且勾了接入方式的接入点"
            ));
        }
        Ok(Routing { endpoints })
    }

    /// 为一个接入点建监听并起接受循环
    ///
    /// 两个族都要绑：先把 socket 全绑上再起循环，避免「UDP 绑成功、TCP 失败」留下一个
    /// 没人收的半开端口。
    async fn spawn_endpoint(&self, endpoint: &EndpointRow) -> Result<Running> {
        let plan = self
            .ctx
            .plan(&endpoint.name)
            .ok_or_else(|| anyhow!("接入点没有可服务的接入方式"))?;
        if !plan.listens() {
            return Err(anyhow!("接入点没有可服务的接入方式"));
        }

        let cancel = self.ctx.cancel.child_token();
        let ctx = Arc::clone(&self.ctx);
        let listen = endpoint.listen.clone();
        let addr: SocketAddr = listen
            .parse()
            .with_context(|| format!("监听地址非法: {listen}"))?;

        let quic = if plan.quic {
            Some(
                frl_transport::quic::server_endpoint(addr, &ctx.cert_pem, &ctx.key_pem)
                    .with_context(|| format!("绑定 {listen}/udp 失败"))?,
            )
        } else {
            None
        };
        let tcp = if plan.tcp_allowed.is_empty() {
            None
        } else {
            Some(
                crate::bind::tcp_listener(addr, crate::bind::SERVICE_BACKLOG)
                    .with_context(|| format!("绑定 {listen}/tcp 失败"))?,
            )
        };

        let mut handles = Vec::new();
        if let Some(quic) = quic {
            handles.push(tokio::spawn(quic_accept_loop(
                Arc::clone(&ctx),
                quic,
                endpoint.name.clone(),
                Arc::clone(&plan.carrier_names),
                cancel.clone(),
            )));
        }
        if let Some(listener) = tcp {
            handles.push(tokio::spawn(tcp_endpoint_loop(
                Arc::clone(&ctx),
                endpoint.name.clone(),
                listener,
                plan,
                cancel.clone(),
            )));
        }

        Ok(Running {
            listen,
            signature: endpoint_signature(endpoint),
            cancel,
            handles,
        })
    }
}

/// 监听参数指纹：地址 + 方式
///
/// 路径不在其中：它是服务器级设置，变化时 `reload` 会先更新协商计划（`Routing`），
/// 监听器本身按新计划判定，不需要重绑（重绑会掐断在线会话）。
fn endpoint_signature(row: &EndpointRow) -> String {
    format!("{}|{}", row.listen, row.methods)
}

/// 由接入点的规范化方式列表构造协商计划；没有任何可服务方式时返回 `None`
fn plan_from_methods(methods: Vec<String>, path: &str) -> Option<EndpointPlan> {
    let tcp_names: Vec<String> = methods
        .iter()
        .filter(|method| !frl_proto::carrier::is_udp(method))
        .cloned()
        .collect();
    let tcp_allowed: Vec<Allowed> = tcp_names
        .iter()
        .map(|name| Allowed::new(name.clone(), path))
        .collect();
    let quic = methods
        .iter()
        .any(|method| frl_proto::carrier::is_udp(method));
    let plan = EndpointPlan {
        tcp_allowed: Arc::new(tcp_allowed),
        carrier_names: methods.into(),
        quic,
    };
    plan.listens().then_some(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `HelloAck.carriers` 必须覆盖端点勾选的全部方式：TCP 会话也要告诉客户端
    /// 本端点是否启用了 QUIC，否则客户端会继续在旧接入码上白试已取消的 quic。
    #[test]
    fn hello_ack_carriers_cover_both_transport_families() {
        let methods = frl_proto::carrier::normalize(&[
            "quic".to_string(),
            "httpupgrade".to_string(),
            "wss".to_string(),
        ]);
        let plan = plan_from_methods(methods, "/ws/test").unwrap();
        assert_eq!(
            plan.carrier_names.as_ref(),
            &[
                "wss".to_string(),
                "httpupgrade".to_string(),
                "quic".to_string()
            ]
        );
        assert_eq!(
            plan.tcp_allowed
                .iter()
                .map(|allowed| allowed.carrier.as_str())
                .collect::<Vec<_>>(),
            vec!["wss", "httpupgrade"],
            "TCP 协商候选不能混入 quic"
        );
        assert!(plan.quic);
    }

    #[test]
    fn plan_without_methods_is_skipped() {
        assert!(plan_from_methods(Vec::new(), "/ws/test").is_none());
    }
}

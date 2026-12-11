//! 隧道数据面：TCP / UDP / SNI 三种隧道。
//!
//! 按 DB 中的隧道定义绑定公网端口（SNI 隧道按域名共享端口，见 [`sni`]）；每条公网
//! 连接在客户端会话上开一条独立流，先写 6 字节流头 `[tunnel_id][kind][flags]`（yamux 惰性
//! 建流，不写就永远不发出 SYN），再 [`frl_transport::relay`] 双向转发并结算字节数
//! （比 `copy_bidirectional` 多一层「半关闭后静默超时」兜底，见 `relay` 模块文档）。
//!
//! supervisor 以「事件通知 + 3s 兜底轮询」对齐 DB：管理面写完库后调用
//! [`Supervisor::notify`]，变更在毫秒级生效；轮询只是兜底（外部直接改库、漏通知），
//! 收敛慢几秒无妨，高频扫描反而白烧 CPU 与 DB 连接。

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::RwLock as StdRwLock;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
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
use crate::store::{ConnLogEntry, Store, TunnelRow, now_ms};

/// 没有操作者信息时写进快照的 actor（轮询收敛、外部直接改库都走这条）
const SYSTEM_ACTOR: &str = "system";

/// supervisor 兜底轮询间隔（事件通知是主路径）
const RECONCILE_INTERVAL: Duration = Duration::from_secs(3);
/// UDP 会话空闲回收默认值（秒）
const DEFAULT_UDP_IDLE_SECS: i64 = 60;
/// UDP 每隧道会话上限默认值
const DEFAULT_UDP_MAX_SESSIONS: i64 = 8192;

/// 丢弃原因
///
/// 早先所有丢弃共用一个 `dropped` 计数，于是「被扫描」「被 ACL 拒」「目标挂了」
/// 「会话表满」「发送队列满」在指标上长得一模一样：既没法据此告警，也没法判断
/// 该调 ACL、调容量还是查目标。按原因拆开后，`dropped`（总数）仍保留，便于旧
/// 报表继续工作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DropReason {
    /// 每隧道 accept 速率超限
    RateLimit,
    /// 来源白/黑名单不匹配
    Acl,
    /// 来源国家不在允许范围
    Geo,
    /// 目标健康检查判定不可用，快速拒绝
    TargetDown,
    /// UDP 会话表已满
    TableFull,
    /// UDP 会话发送队列已满
    QueueFull,
    /// 客户端离线 / 没有可用会话
    Offline,
    /// 并发流配额用尽
    Quota,
    /// UDP 包超过单包上限
    Oversize,
    /// 开流或写流头失败
    OpenStream,
}

impl DropReason {
    const COUNT: usize = 10;

    const ALL: [Self; Self::COUNT] = [
        Self::RateLimit,
        Self::Acl,
        Self::Geo,
        Self::TargetDown,
        Self::TableFull,
        Self::QueueFull,
        Self::Offline,
        Self::Quota,
        Self::Oversize,
        Self::OpenStream,
    ];

    /// 指标标签值（`frl_tunnel_dropped_reason_total{reason=...}`）
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::RateLimit => "rate_limit",
            Self::Acl => "acl",
            Self::Geo => "geo",
            Self::TargetDown => "target_down",
            Self::TableFull => "table_full",
            Self::QueueFull => "queue_full",
            Self::Offline => "offline",
            Self::Quota => "quota",
            Self::Oversize => "oversize",
            Self::OpenStream => "open_stream",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// 单条隧道的并发与字节计数
#[derive(Debug, Default)]
pub(crate) struct TunnelCounters {
    /// TCP：在途连接数；UDP：在途会话数
    pub(crate) active: AtomicUsize,
    pub(crate) total: AtomicU64,
    /// 未正常完成的连接（开流失败、转发中断等）
    pub(crate) failed: AtomicU64,
    pub(crate) bytes_in: AtomicU64,
    pub(crate) bytes_out: AtomicU64,
    /// 按 [`DropReason`] 下标计数
    dropped: [AtomicU64; DropReason::COUNT],
}

impl TunnelCounters {
    /// 结算「公网 → 隧道」字节：同时累加进程级累计（overview / Prometheus 用）
    pub(crate) fn add_in(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        self.bytes_in.fetch_add(bytes, Ordering::Relaxed);
        crate::metrics::add_bytes(bytes, 0);
    }

    /// 结算「隧道 → 公网」字节
    pub(crate) fn add_out(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        self.bytes_out.fetch_add(bytes, Ordering::Relaxed);
        crate::metrics::add_bytes(0, bytes);
    }

    pub(crate) fn drop_inc(&self, reason: DropReason) {
        self.dropped[reason.index()].fetch_add(1, Ordering::Relaxed);
    }

    /// 记一次失败连接（只在错误分支调用）
    pub(crate) fn fail_inc(&self) {
        self.failed.fetch_add(1, Ordering::Relaxed);
    }

    /// 丢弃总数（等于各原因之和）
    pub(crate) fn dropped_total(&self) -> u64 {
        self.dropped
            .iter()
            .map(|counter| counter.load(Ordering::Relaxed))
            .sum()
    }

    /// 按原因拆分（只带非零项，避免 JSON 与指标里塞满 0）
    pub(crate) fn dropped_by_reason(&self) -> BTreeMap<&'static str, u64> {
        DropReason::ALL
            .iter()
            .filter_map(|reason| {
                let count = self.dropped[reason.index()].load(Ordering::Relaxed);
                (count > 0).then(|| (reason.as_str(), count))
            })
            .collect()
    }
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
    /// 未正常完成的连接数
    pub failed: u64,
    /// 公网 → 隧道（用户上传）的字节数
    pub bytes_in: u64,
    /// 隧道 → 公网（回给用户）的字节数
    pub bytes_out: u64,
    /// 丢弃总数（`dropped_by_reason` 之和）
    pub dropped: u64,
    /// 按原因拆分的丢弃数（只含非零项，原因见 `DropReason::as_str`）
    pub dropped_by_reason: BTreeMap<&'static str, u64>,
    /// 目标健康状态：up / down / unknown（探测未出结果或客户端离线）
    pub health: &'static str,
}

/// 隧道级运行期策略：来源过滤与限速
///
/// 刻意做成「可原地更新」而不是随监听重建：改一条 CIDR 就断掉在途连接没有任何
/// 道理，而重建监听还要冒一次 bind 失败的风险。
pub(crate) struct TunnelPolicy {
    acl: StdMutex<Option<crate::acl::Acl>>,
    raw: StdMutex<(String, String)>,
    countries: StdMutex<crate::geo::CountryRule>,
    raw_countries: StdMutex<(String, String)>,
    /// 每方向限速（字节/秒），0 = 不限
    rate_bps: AtomicU64,
    /// PROXY protocol 注入模式（`ProxyMode` 的 u8 值）
    proxy: AtomicU8,
}

impl TunnelPolicy {
    fn new(
        allow: &str,
        deny: &str,
        allow_countries: &str,
        deny_countries: &str,
        rate_kbps: i64,
        proxy_proto: &str,
    ) -> Self {
        Self {
            acl: StdMutex::new(Some(parse_acl_or_deny(allow, deny))),
            raw: StdMutex::new((allow.to_string(), deny.to_string())),
            countries: StdMutex::new(parse_countries_or_deny(allow_countries, deny_countries)),
            raw_countries: StdMutex::new((allow_countries.to_string(), deny_countries.to_string())),
            rate_bps: AtomicU64::new(rate_bps_of(rate_kbps).unwrap_or(0)),
            proxy: AtomicU8::new(parse_proxy_mode(proxy_proto).as_u8()),
        }
    }

    /// `None` 表示这条隧道不做来源过滤
    fn acl(&self) -> Option<crate::acl::Acl> {
        self.acl
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    /// 规则为空时返回 `true`，调用方不必先查 is_open
    ///
    /// `pub(crate)` 是为了让 UDP 数据面也能复用同一份判定：UDP 没有 accept 环节，
    /// 只能在建会话（收第一个包）时按来源判断。
    pub(crate) fn permits(&self, ip: IpAddr) -> bool {
        match self.acl() {
            Some(acl) => acl.permits(ip),
            None => true,
        }
    }

    /// 国家黑白名单；两列都空时直接放行，不查 Geo 库
    ///
    /// 这里**不克隆规则**：UDP 每个包都会走一遍，克隆两个 `Vec` 等于给高 pps 场景
    /// 加一份无谓的分配。锁只覆盖纯内存判定，写侧（配置变更）极少，不会成为热点。
    pub(crate) fn permits_country(&self, ip: IpAddr, geo: &crate::geo::GeoStore) -> bool {
        self.countries
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .permits(ip, geo)
    }

    pub(crate) fn rate_bps(&self) -> Option<u64> {
        match self.rate_bps.load(Ordering::Relaxed) {
            0 => None,
            value => Some(value),
        }
    }

    /// 当前 PROXY protocol 注入模式（数据面每次建流读一次，纯原子读）
    pub(crate) fn proxy_mode(&self) -> frl_proto::stream::ProxyMode {
        frl_proto::stream::ProxyMode::from_u8(self.proxy.load(Ordering::Relaxed))
            .unwrap_or_default()
    }

    /// 热更新；返回策略是否真的变了（来源规则 / 国家名单 / 限速 / PROXY 模式）
    ///
    /// 调用方用这个返回值决定要不要落配置快照：只改国家名单或限速同样是配置变更，
    /// 不回快照的话「回滚到上一版」会悄悄丢掉这些字段。
    fn apply(
        &self,
        allow: &str,
        deny: &str,
        allow_countries: &str,
        deny_countries: &str,
        rate_kbps: i64,
        proxy_proto: &str,
    ) -> bool {
        let new_rate = rate_bps_of(rate_kbps).unwrap_or(0);
        let rate_changed = self.rate_bps.swap(new_rate, Ordering::Relaxed) != new_rate;
        // 模式变了必须触发广播：客户端要拿到新的 TunnelDef 才会通过注入前的核对
        let proxy_changed = self
            .proxy
            .swap(parse_proxy_mode(proxy_proto).as_u8(), Ordering::Relaxed)
            != parse_proxy_mode(proxy_proto).as_u8();

        let acl_changed = {
            let mut raw = self.raw.lock().unwrap_or_else(|err| err.into_inner());
            if raw.0 == allow && raw.1 == deny {
                false
            } else {
                *self.acl.lock().unwrap_or_else(|err| err.into_inner()) =
                    Some(parse_acl_or_deny(allow, deny));
                *raw = (allow.to_string(), deny.to_string());
                true
            }
        };

        let geo_changed = {
            let mut raw = self
                .raw_countries
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            if raw.0 == allow_countries && raw.1 == deny_countries {
                false
            } else {
                *self.countries.lock().unwrap_or_else(|err| err.into_inner()) =
                    parse_countries_or_deny(allow_countries, deny_countries);
                *raw = (allow_countries.to_string(), deny_countries.to_string());
                true
            }
        };

        rate_changed || acl_changed || geo_changed || proxy_changed
    }
}

/// 解析来源规则；解析失败一律退化成「全部拒绝」并打错误日志
///
/// 写库前已校验过（`store::add_tunnel_full` / `set_tunnel_net_policy`），这里仍是
/// 必要的第二道：手工改库、降级回旧版本留下的数据都可能带非法规则，而「静默放行」
/// 恰恰是安全策略最不能接受的失效方式。
fn parse_acl_or_deny(allow: &str, deny: &str) -> crate::acl::Acl {
    match crate::acl::Acl::parse(allow, deny) {
        Ok(acl) => acl,
        Err(err) => {
            tracing::error!(allow, deny, %err, "来源规则无法解析，已按「拒绝所有来源」处理");
            crate::acl::Acl::deny_all()
        }
    }
}

/// 国家规则的兜底与 CIDR 一致：解析失败按「拒绝一切」处理
fn parse_countries_or_deny(allow: &str, deny: &str) -> crate::geo::CountryRule {
    match crate::geo::CountryRule::parse(allow, deny) {
        Ok(rule) => rule,
        Err(err) => {
            tracing::error!(
                allow_countries = allow,
                deny_countries = deny,
                %err,
                "来源国家规则无法解析，已按「拒绝所有来源」处理"
            );
            crate::geo::CountryRule::deny_all()
        }
    }
}

fn rate_bps_of(rate_kbps: i64) -> Option<u64> {
    frl_transport::kbps_to_bps(rate_kbps)
}

/// 解析 PROXY 模式；非法值退化为 `none`（写库前已校验，这里防手工改库）
fn parse_proxy_mode(value: &str) -> frl_proto::stream::ProxyMode {
    match frl_proto::stream::ProxyMode::parse(value) {
        Some(mode) => mode,
        None => {
            tracing::error!(proxy_proto = value, "PROXY 模式非法，已按「不注入」处理");
            frl_proto::stream::ProxyMode::None
        }
    }
}

/// 一条正在监听中的隧道
struct Running {
    cancel: CancellationToken,
    counters: Arc<TunnelCounters>,
    policy: Arc<TunnelPolicy>,
    health: Arc<std::sync::atomic::AtomicU8>,
    client_id: i64,
    client_name: String,
    kind: String,
    public_port: u16,
    target_host: String,
    target_port: u16,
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
    /// `down` 只对「客户端在线时目标到底通不通」有意义。客户端掉线到被回收之间，
    /// 探测拿到的是**已死但还没被摘掉**的会话（QUIC 要等空闲超时），于是把目标
    /// 误判成 down；若不复位，客户端刚回来就会撞上「隧道不可用，快速拒绝」。
    /// 退回 unknown 后由下一次探测（≤5s）重新判定，宁可多试一次也不误拒。
    pub async fn reset_health(&self, client_id: i64) {
        let map = self.running.lock().await;
        let mut cleared = Vec::new();
        for (id, run) in map.iter() {
            if run.client_id == client_id
                && run.health.swap(health::HEALTH_UNKNOWN, Ordering::Relaxed) == health::HEALTH_DOWN
            {
                cleared.push(*id);
            }
        }
        if !cleared.is_empty() {
            tracing::info!(
                client_id,
                tunnels = ?cleared,
                "客户端重新接入，隧道健康状态已复位（等下一次探测重判）"
            );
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
                health: health::health_str(entry.health.load(Ordering::Relaxed)),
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
                        // 来源规则/国家名单/限速就地生效，不重建监听；但要落快照
                        let policy_changed = entry.policy.apply(
                            &row.allow_cidrs,
                            &row.deny_cidrs,
                            &row.allow_countries,
                            &row.deny_countries,
                            row.rate_kbps,
                            &row.proxy_proto,
                        );
                        Some(target_changed || policy_changed)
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
            let policy = Arc::new(TunnelPolicy::new(
                &row.allow_cidrs,
                &row.deny_cidrs,
                &row.allow_countries,
                &row.deny_countries,
                row.rate_kbps,
                &row.proxy_proto,
            ));
            let health = Arc::new(std::sync::atomic::AtomicU8::new(health::HEALTH_UNKNOWN));
            let cancel = self.cancel.child_token();
            let probe_cancel = cancel.clone();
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
                            policy: Arc::clone(&policy),
                            geo: Arc::clone(&self.geo),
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
                            target_host: row.target_host.clone(),
                            target_port: row.target_port as u16,
                        },
                    );
                    self.store.set_tunnel_state(row.id, "running", None).await?;
                    // 探测跟着监听走：监听被取消时探测也退出。
                    // UDP 除外：探测是「在客户端 TCP 连一次目标」，UDP 目标上必然失败，
                    // 结果就是所有健康 UDP 隧道在管理面长期显示 down（复审 R5）。
                    // UDP 没有可用握手的探测手段，保持 unknown 比报一个错的 down 诚实。
                    if row.kind != "udp" {
                        tokio::spawn(health::probe_loop(
                            self.registry.clone(),
                            row.client_id,
                            row.id,
                            health,
                            probe_cancel,
                        ));
                    }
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
        names: &std::collections::HashMap<i64, String>,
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
        let mut fresh: Vec<(i64, Arc<TunnelCtx>, CancellationToken)> = Vec::new();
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
                        runtime
                    }
                    None => {
                        let counters = Arc::new(TunnelCounters::default());
                        let policy = Arc::new(TunnelPolicy::new(
                            &row.allow_cidrs,
                            &row.deny_cidrs,
                            &row.allow_countries,
                            &row.deny_countries,
                            row.rate_kbps,
                            &row.proxy_proto,
                        ));
                        let health =
                            Arc::new(std::sync::atomic::AtomicU8::new(health::HEALTH_UNKNOWN));
                        let cancel = self.cancel.child_token();
                        let client_name = names
                            .get(&row.client_id)
                            .cloned()
                            .unwrap_or_else(|| format!("#{}", row.client_id));
                        let ctx = Arc::new(TunnelCtx {
                            tunnel_id: row.id,
                            client_id: row.client_id,
                            client_name,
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
                        });
                        structural = true;
                        fresh.push((row.id, Arc::clone(&ctx), cancel.clone()));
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

        for (tunnel_id, ctx, cancel) in fresh {
            tokio::spawn(health::probe_loop(
                self.registry.clone(),
                ctx.client_id,
                tunnel_id,
                Arc::clone(&ctx.health),
                cancel,
            ));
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
        health: health::health_str(ctx.health.load(Ordering::Relaxed)),
    }
}

mod health;
mod sni;
mod tcp;

use tcp::{TunnelCtx, accept_loop, bind_listener};

pub(crate) use tcp::ActiveGuard;

#[cfg(test)]
mod tests {
    use super::*;

    /// 回归：字节结算必须同时进「逐隧道」与「进程级累计」
    ///
    /// UDP 早先只写会话级计数、从不调用这里，导致 UDP 隧道流量在管理面与指标里
    /// 恒为 0；本用例锁住这条统一的结算入口。
    #[test]
    fn counters_account_bytes_and_drop_reasons() {
        let counters = TunnelCounters::default();
        let before_in = crate::metrics::bytes_in_total();
        let before_out = crate::metrics::bytes_out_total();

        counters.add_in(1024);
        counters.add_out(2048);
        assert_eq!(counters.bytes_in.load(Ordering::Relaxed), 1024);
        assert_eq!(counters.bytes_out.load(Ordering::Relaxed), 2048);
        assert!(
            crate::metrics::bytes_in_total() >= before_in + 1024,
            "进程级累计必须同步增长"
        );
        assert!(crate::metrics::bytes_out_total() >= before_out + 2048);

        counters.drop_inc(DropReason::TableFull);
        counters.drop_inc(DropReason::TableFull);
        counters.drop_inc(DropReason::Acl);
        assert_eq!(counters.dropped_total(), 3);
        let reasons = counters.dropped_by_reason();
        assert_eq!(reasons.get("table_full"), Some(&2));
        assert_eq!(reasons.get("acl"), Some(&1));
        assert!(!reasons.contains_key("queue_full"), "只带非零项");
    }
}

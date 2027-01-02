//! SQLite 存储层（sqlx + bundled，无 CGO）。
//!
//! 覆盖管理面所需仓储：客户端、接入点、隧道、设置、连接日志、审计与配置快照。
//! 冲突（端口被占、同名）用 [`TunnelConflict`] / [`ColumnConflict`] 表达，参数非法用
//! [`TunnelInvalid`] 表达，供 REST 层分别映射为 409 / 422，而不是笼统的 500。

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{Row, SqlitePool};

/// 版本化迁移（`migrations/<version>_<desc>.sql`，由 `_sqlx_migrations` 记录已执行版本）
static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

/// 拒绝「合并迁移之前」创建的旧库
///
/// 0.1.0 未对外发版，历史上的 0001~0014 已合并成单一 `0001_init.sql`：旧库的
/// `_sqlx_migrations` 里还有 0002 以后的记录，版本 1 的 checksum 也必然对不上。
/// sqlx 自己的报错（`migration 1 was previously applied but has been modified`）看不出
/// 该怎么办，这里提前给一条能执行的出路，而不是让启动失败停在半路。
///
/// 判据是「库里执行过的版本号是否有本二进制不认识的」：合并前那批库里会留下
/// 3~14 这些当前不存在的版本；而正常升级（1 → 2 → …）每个版本都认识，必须放行。
/// 用「最大版本号 > 1」当判据在发布第二个迁移后就会把正常库误杀。
async fn reject_legacy_schema(pool: &SqlitePool) -> Result<()> {
    let recorded: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'",
    )
    .fetch_one(pool)
    .await?;
    if recorded == 0 {
        return Ok(());
    }
    let known: std::collections::HashSet<i64> = MIGRATOR.iter().map(|step| step.version).collect();
    let applied: Vec<i64> = sqlx::query_scalar("SELECT version FROM _sqlx_migrations")
        .fetch_all(pool)
        .await?;
    if applied.iter().any(|version| !known.contains(version)) {
        let latest = applied.iter().copied().max().unwrap_or(0);
        bail!(
            "数据库由合并前的拆分迁移创建（已执行到版本 {latest}），当前二进制只认识 \
             0001_init.sql 起的单线迁移。0.1.0 未对外发版，不提供跨这条线升级：先把整个 \
             data_dir 复制留档，再删除其中的 frl.db（连同 -wal / -shm）重新初始化。"
        );
    }
    Ok(())
}

/// 当前毫秒时间戳
pub fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 客户端记录（字段与 schema 对齐，M0 只用到其中一部分）
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ClientRow {
    pub id: i64,
    pub name: String,
    /// `remote`（接入码接入）或 `local`（服务端自身，本机转发）
    pub kind: String,
    pub token_hash: String,
    pub token_prev_hash: Option<String>,
    /// 上一份凭据开始生效的时间（毫秒）；宽限期判定用
    pub token_prev_at: Option<i64>,
    pub enroll_expires_at: Option<i64>,
    pub enrolled_at: Option<i64>,
    pub token_expires_at: Option<i64>,
    pub policy_json: String,
    pub enabled: i64,
    pub remark: Option<String>,
    pub client_version: Option<String>,
    pub client_hostname: Option<String>,
    pub last_carrier: Option<String>,
    /// 最近一次成功接入的来源地址（ip:port；离线后仍保留，便于识别「上次从哪连来的」）
    pub last_peer: Option<String>,
    pub online: i64,
    pub last_seen_at: Option<i64>,
    pub created_at: i64,
}

impl ClientRow {
    /// 是否是「服务端自身」这条内置记录
    ///
    /// 它的隧道不经过任何客户端会话：服务端直接连目标（见 `tunnel/local.rs`），
    /// 因此不能删、不能轮换凭据、也不能踢下线。
    pub fn is_local(&self) -> bool {
        self.kind == LOCAL_CLIENT_KIND
    }
}

/// 客户端归属类型：接入码接入的普通客户端
pub const REMOTE_CLIENT_KIND: &str = "remote";
/// 客户端归属类型：服务端自身（本机转发）
pub const LOCAL_CLIENT_KIND: &str = "local";
/// 「服务端自身」这条内置记录的固定名称
pub const LOCAL_CLIENT_NAME: &str = "server-self";

/// 接入点记录（ADR-015：一个 `ip:port` + 该端口允许的接入方式）
///
/// 握手路径不在端点里：ADR-016 起它是服务器级设置（`settings.bridge_path`），
/// 所有接入点共用一条路径，故障切换后客户端仍用同一个 `p`。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct EndpointRow {
    pub id: i64,
    pub name: String,
    /// `ip:port`
    pub listen: String,
    /// 允许的接入方式，JSON 数组如 `["tls","wss","quic"]`
    ///
    /// 没有 `transport` 列：方式自带传输族（quic 走 UDP，其余走 TCP），
    /// 同一个端口因此可以同时开两种（ADR-015）。
    pub methods: String,
    pub enabled: i64,
}

impl EndpointRow {
    /// 解析方式列表；解析不出来按空处理（该端点不服务任何连接）
    pub fn method_list(&self) -> Vec<String> {
        serde_json::from_str(&self.methods).unwrap_or_default()
    }
}

/// 隧道记录（字段与 schema 对齐）
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct TunnelRow {
    pub id: i64,
    pub client_id: i64,
    pub name: String,
    pub kind: String,
    pub public_port: i64,
    /// `sni` 隧道的分流主机名；其它类型为空串
    pub sni_host: String,
    /// 域名隧道接受的协议：tls / http / both（非 sni 恒为 tls）
    pub protocol: String,
    pub target_host: String,
    pub target_port: i64,
    pub enabled: i64,
    pub state: String,
    pub last_error: Option<String>,
    pub created_at: i64,
    /// 逗号分隔的来源白名单（空 = 不限）
    pub allow_cidrs: String,
    /// 逗号分隔的来源黑名单（优先于白名单）
    pub deny_cidrs: String,
    /// 逗号分隔的允许国家（ISO 3166-1 alpha-2，空 = 不限）
    pub allow_countries: String,
    /// 逗号分隔的拒绝国家（优先于允许列表）
    pub deny_countries: String,
    /// 每方向限速 KB/s（0 = 不限）
    pub rate_kbps: i64,
    /// 隧道级并发连接上限（0 = 不限）；UDP 隧道不用它（见 `max_udp_sessions_per_tunnel`）
    pub max_conns: i64,
    /// PROXY protocol 注入模式：none / v1 / v2（仅 tcp、sni 有效）
    pub proxy_proto: String,
    /// 拒绝连接入表三态：-1 跟随全局（默认）/ 0 强制不记 / 1 强制记录
    ///
    /// 生效值 = `log_denied == -1 ? 全局开关 : log_denied`；隧道只能覆盖自己，
    /// 不能反向放宽全局。见 `docs/implementation-plan/15-denied-conn-logs.md`。
    pub log_denied: i64,
}

/// 隧道端口/同名冲突（REST 需据此返回 409）
#[derive(Debug)]
pub struct TunnelConflict(pub String);

impl std::fmt::Display for TunnelConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TunnelConflict {}

/// 隧道参数不合法：类型、名称、目标、sni_host、来源规则、限速（REST 需据此返回 422）
///
/// 与 [`TunnelConflict`] 分开是因为状态码不同：参数错是 422（改参数就好），
/// 冲突是 409（对方占着，改参数也可能还撞）。校验本身放在 store，管理面只管映射。
#[derive(Debug)]
pub struct TunnelInvalid(pub String);

impl std::fmt::Display for TunnelInvalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TunnelInvalid {}

/// 唯一列冲突（如客户端重名）
#[derive(Debug)]
pub struct ColumnConflict(pub String);

impl std::fmt::Display for ColumnConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ColumnConflict {}

/// 连接阶段：进过转发的真实连接（`connection_logs.stage`）
pub const STAGE_CONN: &str = "conn";
/// 连接阶段：没进转发、被闸门拒绝（拒绝记录固定 `bytes_* = 0`、起止同一时刻）
pub const STAGE_DENIED: &str = "denied";

/// 连接日志条目（数据面写、管理面读）
///
/// `stage` 用 `&'static str` 而不是 `String`：它只在两个常量之间摆动，这样结构体保持
/// `Clone` 且组装时零分配，`push_bind` 直接可用（读出侧仍是 `String`，`FromRow` 要拥有数据）。
#[derive(Debug, Clone)]
pub struct ConnLogEntry {
    pub tunnel_id: i64,
    pub client_id: i64,
    /// 来源地址：数据面带 `SocketAddr` 进来，写库时再格式化（每连接省一次字符串分配）
    pub remote: std::net::SocketAddr,
    pub started_at: i64,
    pub ended_at: i64,
    pub bytes_in: i64,
    pub bytes_out: i64,
    pub error: Option<String>,
    /// [`STAGE_CONN`] 或 [`STAGE_DENIED`]
    pub stage: &'static str,
}

impl ConnLogEntry {
    /// 一条「被闸门拒绝」的记录（TCP / UDP 共用）
    ///
    /// 没进转发，因此字节恒 0、起止同一时刻。`client_id` 必须填该隧道的归属客户端：
    /// 漏了它，日志页「客户端」列全是 0。
    pub fn denied(
        tunnel_id: i64,
        client_id: i64,
        peer: std::net::SocketAddr,
        text: String,
    ) -> Self {
        let at = now_ms();
        Self {
            tunnel_id,
            client_id,
            remote: peer,
            started_at: at,
            ended_at: at,
            bytes_in: 0,
            bytes_out: 0,
            error: Some(text),
            stage: STAGE_DENIED,
        }
    }
}

/// 连接日志记录
#[derive(Debug, Clone, sqlx::FromRow, serde::Serialize)]
pub struct ConnLogRow {
    pub id: i64,
    pub tunnel_id: i64,
    pub client_id: i64,
    pub remote: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub bytes_in: i64,
    pub bytes_out: i64,
    pub error: Option<String>,
    /// `conn` / `denied`：界面据此把「拒绝」与「失败」分成两种说法
    pub stage: String,
}

/// 存储句柄
#[derive(Debug, Clone)]
pub struct Store {
    pool: SqlitePool,
    /// API 令牌 `last_used_*` 写库节流：同一令牌最多每 60 秒写一次。
    /// 挂在库实例上而不是进程全局静态，避免同进程多个库（测试）的令牌 id 互相干扰。
    token_touch: Arc<Mutex<HashMap<i64, Instant>>>,
}

/// 审计条目（写入用）
#[derive(Debug, Clone)]
pub struct AuditEntry {
    pub at: i64,
    /// 操作者：管理面用户名，或 `anonymous`（登录失败/系统动作）
    pub actor: String,
    /// 动作：`client.create`、`tunnel.update`、`policy.update`…
    pub action: String,
    /// 作用对象：`client:3`、`tunnel:7`、`carrier:wss`
    pub target: Option<String>,
    /// 变更摘要（不得包含 token 明文）
    pub detail: Option<String>,
    /// 来源 IP
    pub ip: Option<String>,
}

/// 审计记录（读取/展示用）
#[derive(Debug, Clone, sqlx::FromRow, serde::Serialize)]
pub struct AuditRow {
    pub id: i64,
    pub at: i64,
    pub actor: String,
    pub action: String,
    pub target: Option<String>,
    pub detail: Option<String>,
    pub ip: Option<String>,
}

/// 配置导出/导入的完整快照（`frl config export`）
///
/// 含 `token_hash`：**没有它，导入后所有接入码都会失效**（客户端手里的码不会被重发）。
/// 它是不可逆的 SHA-256，泄露出去不能直接当凭据用；但足以让「某个已知 token」被验证，
/// 所以导出文件仍按密钥管理（不要进版本库、不要走聊天工具传输）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ConfigBundle {
    pub version: u32,
    pub exported_at: i64,
    pub settings: Vec<SettingEntry>,
    /// v3 起以接入点取代 `carriers`：方式跟着端点走。
    /// 旧文件里的 `carriers` 键被忽略（serde 不拒绝未知字段），端点维持现状。
    #[serde(default)]
    pub endpoints: Vec<EndpointExport>,
    #[serde(default)]
    pub clients: Vec<ClientExport>,
    pub tunnels: Vec<TunnelExport>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SettingEntry {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct EndpointExport {
    pub name: String,
    pub listen: String,
    pub methods: String,
    pub enabled: i64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ClientExport {
    /// `remote`（接入码接入）或 `local`（服务端自身）。v7 新增：
    /// 旧 bundle 没有这个键，按 `remote` 处理——它的语义就是「有凭据的普通客户端」
    #[serde(default = "default_remote_client_kind")]
    pub kind: String,
    pub name: String,
    pub token_hash: String,
    pub token_prev_hash: Option<String>,
    pub token_prev_at: Option<i64>,
    pub enroll_expires_at: Option<i64>,
    pub enrolled_at: Option<i64>,
    pub token_expires_at: Option<i64>,
    pub policy_json: String,
    pub enabled: i64,
    pub remark: Option<String>,
    pub created_at: i64,
}

fn default_remote_client_kind() -> String {
    REMOTE_CLIENT_KIND.to_string()
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TunnelExport {
    pub client: String,
    pub name: String,
    pub kind: String,
    pub public_port: i64,
    pub target_host: String,
    pub target_port: i64,
    pub enabled: i64,
    // v2 新增：v1 的导出里没有这几项，用回滚会把 sni 分流与 ACL 抹掉。
    // 带 `serde(default)` 是为了让 v1 的导出文件仍然能被导入。
    #[serde(default)]
    pub sni_host: String,
    #[serde(default)]
    pub allow_cidrs: String,
    #[serde(default)]
    pub deny_cidrs: String,
    // v5 新增：数据面国家黑白名单
    #[serde(default)]
    pub allow_countries: String,
    #[serde(default)]
    pub deny_countries: String,
    #[serde(default)]
    pub rate_kbps: i64,
    // v8 新增：隧道级并发连接上限（0 = 不限；旧文件按 0 处理）
    #[serde(default)]
    pub max_conns: i64,
    // v9 新增：拒绝连接入表三态（-1 跟随全局 / 0 强制不记 / 1 强制记录）
    //
    // 必须用**自定义** default：裸 `#[serde(default)]` 对 i64 给的是 `0`，语义是
    // 「强制不记」，正好与「跟随全局」相反——用旧 v8 文件导入会把开关静默钉死。
    // `max_conns` 用裸 default 是对的（`0` = 不限，是中性值），这里不能照抄。
    #[serde(default = "default_log_denied")]
    pub log_denied: i64,
    // v6 新增：隧道级 PROXY protocol 注入模式（旧文件用 none）
    #[serde(default = "default_none")]
    pub proxy_proto: String,
    // v10 新增：域名隧道协议（tls / http / both）；旧文件按 tls 还原，行为不变
    #[serde(default = "default_protocol")]
    pub protocol: String,
}

/// v10 之前没有 `protocol` 键：旧快照按 `tls` 还原（存量 sni 隧道行为不变）
fn default_protocol() -> String {
    "tls".to_string()
}

/// 旧 bundle（v9 之前）没有这个键：按「跟随全局」处理，不改变旧配置的行为
fn default_log_denied() -> i64 {
    -1
}

fn default_none() -> String {
    "none".to_string()
}

/// 配置快照的列表项（不含 bundle 正文，列表接口不该把整库配置一次性吐出来）
#[derive(Debug, Clone, serde::Serialize, sqlx::FromRow)]
pub struct SnapshotMeta {
    pub revision: i64,
    pub actor: String,
    pub reason: String,
    pub created_at: i64,
    /// bundle 字节数，用于在 UI 上判断「这条快照是不是特别大」
    pub bytes: i64,
}

/// 单条快照（含 bundle 正文，用于查看与 diff）
#[derive(Debug, Clone, serde::Serialize, sqlx::FromRow)]
pub struct SnapshotRow {
    pub revision: i64,
    pub actor: String,
    pub reason: String,
    pub created_at: i64,
    pub bundle_json: String,
}

/// 回滚结果
#[derive(Debug, Clone, serde::Serialize)]
pub struct RestoreReport {
    /// 回滚后产生的新版本号（回滚本身也是一次变更）
    pub revision: i64,
    /// 目标快照的版本号
    pub from: i64,
    pub settings: usize,
    pub endpoints: usize,
    pub clients: usize,
    pub tunnels: usize,
    /// 因「快照里没有」而被删除的隧道（形如 `client/name`）
    pub deleted_tunnels: Vec<String>,
    /// 因冲突/外键不存在而跳过的条目
    pub skipped: Vec<String>,
}

/// 导入结果
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ImportReport {
    pub settings: usize,
    pub endpoints: usize,
    pub clients: usize,
    pub tunnels: usize,
    /// 因冲突/外键不存在而跳过的条目
    pub skipped: Vec<String>,
}

impl Store {
    /// 打开（必要时创建）数据库并执行初始化脚本
    pub async fn open(data_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(data_dir)
            .with_context(|| format!("创建数据目录失败: {}", data_dir.display()))?;
        let db_path = data_dir.join("frl.db");

        let options = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5))
            .foreign_keys(true);

        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(options)
            .await
            .with_context(|| format!("打开数据库失败: {}", db_path.display()))?;

        reject_legacy_schema(&pool).await?;
        MIGRATOR.run(&pool).await.context("执行数据库迁移失败")?;

        let store = Self {
            pool,
            token_touch: Arc::new(Mutex::new(HashMap::new())),
        };
        store.ensure_local_client().await?;
        store.seed_bridge_endpoints().await?;
        Ok(store)
    }

    /// 健康检查
    pub async fn healthy(&self) -> bool {
        sqlx::query("SELECT 1").fetch_one(&self.pool).await.is_ok()
    }
}

mod api_tokens;
mod audit;
pub mod backup;
mod bundle;
mod clients;
mod commands;
mod endpoints;
mod logs;
mod schedules;
pub mod settings;
mod snapshots;
mod traffic;
mod tunnels;

pub use api_tokens::{ApiTokenNameTaken, ApiTokenRow};
pub use commands::{CommandFinish, CommandRow};
pub use endpoints::{validate_listen, validate_methods};
pub use logs::ConnLogFilter;
pub use schedules::{
    FireOutcome, ScheduleAction, SchedulePatch, ScheduleRow, ScheduleSpec, schedule_next_runs,
};
pub use settings::{
    SETTING_KEYS, is_editable_setting, max_sessions_default, max_sessions_effective,
    validate_setting_value,
};
pub use snapshots::{PROTECTED_SETTINGS, SNAPSHOT_KEEP, SNAPSHOT_RETENTION_DAYS};
pub use traffic::{TrafficDelta, TrafficPoint, TrafficTier, floor_to as traffic_floor};
pub use tunnels::{MAX_TUNNEL_CONNS, TunnelPatch, TunnelSpec};

#[cfg(test)]
impl Store {
    /// 测试注入：执行任意 SQL（如 `DROP TABLE` 制造写库失败）
    pub(crate) async fn exec_for_test(&self, sql: &'static str) -> Result<()> {
        sqlx::query(sql).execute(&self.pool).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;

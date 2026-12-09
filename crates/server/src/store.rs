//! SQLite 存储层（sqlx + bundled，无 CGO）。
//!
//! M2 起覆盖管理面所需仓储：客户端、隧道、承载、设置、连接日志。
//! 冲突（端口被占、同名）用 [`TunnelConflict`] / [`ColumnConflict`] 表达，
//! 供 REST 层映射为 409，而不是笼统的 500。

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{Row, SqlitePool};

/// 版本化迁移（`migrations/<version>_<desc>.sql`，由 `_sqlx_migrations` 记录已执行版本）
static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

/// 当前毫秒时间戳
pub fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 客户端记录（字段与 schema 对齐，M0 只用到其中一部分）
#[allow(dead_code)]
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ClientRow {
    pub id: i64,
    pub name: String,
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
    pub online: i64,
    pub last_seen_at: Option<i64>,
    pub created_at: i64,
}

/// 承载记录（字段与 schema 对齐，证书路径与扩展字段在 M4 使用）
#[allow(dead_code)]
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct CarrierRow {
    pub name: String,
    pub enabled: i64,
    pub listen: String,
    /// 是否自带加密（决定是否套 TLS、是否允许携带 token）
    pub secure: i64,
    pub path: Option<String>,
}

/// 隧道记录（字段与 schema 对齐）
#[allow(dead_code)]
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct TunnelRow {
    pub id: i64,
    pub client_id: i64,
    pub name: String,
    pub kind: String,
    pub public_port: i64,
    /// `sni` 隧道的分流主机名；其它类型为空串
    pub sni_host: String,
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
    /// 每方向限速 KB/s（0 = 不限）
    pub rate_kbps: i64,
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

/// 唯一列冲突（如客户端重名）
#[derive(Debug)]
pub struct ColumnConflict(pub String);

impl std::fmt::Display for ColumnConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ColumnConflict {}

/// 连接日志条目（数据面写、管理面读）
#[derive(Debug, Clone)]
pub struct ConnLogEntry {
    pub tunnel_id: i64,
    pub client_id: i64,
    pub remote: String,
    pub started_at: i64,
    pub ended_at: i64,
    pub bytes_in: i64,
    pub bytes_out: i64,
    pub error: Option<String>,
}

/// 连接日志记录
#[allow(dead_code)]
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
}

/// 存储句柄
#[derive(Debug, Clone)]
pub struct Store {
    pool: SqlitePool,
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
/// 含 `token_hash`：**没有它，导入后所有接入码都会失效**。因此导出文件等同凭据，
/// 必须按密钥管理（不要进版本库、不要走聊天工具传输）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ConfigBundle {
    pub version: u32,
    pub exported_at: i64,
    pub settings: Vec<SettingEntry>,
    pub carriers: Vec<CarrierExport>,
    pub clients: Vec<ClientExport>,
    pub tunnels: Vec<TunnelExport>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SettingEntry {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CarrierExport {
    pub name: String,
    pub enabled: i64,
    pub listen: String,
    pub secure: i64,
    pub path: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ClientExport {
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
    #[serde(default)]
    pub rate_kbps: i64,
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
    pub carriers: usize,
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
    pub carriers: usize,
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

        MIGRATOR.run(&pool).await.context("执行数据库迁移失败")?;

        let store = Self { pool };
        store.seed_carriers().await?;
        Ok(store)
    }

    /// 健康检查
    pub async fn healthy(&self) -> bool {
        sqlx::query("SELECT 1").fetch_one(&self.pool).await.is_ok()
    }

    /// 补齐默认承载（幂等）
    ///
    /// 用 `INSERT OR IGNORE`：老库升级后自动补齐新承载，且不会覆盖管理员已改过的行。
    /// `tcp`/`ws` 默认关闭：明文承载需显式启用。
    async fn seed_carriers(&self) -> Result<()> {
        for meta in frl_proto::carrier::CARRIERS {
            sqlx::query(
                "INSERT OR IGNORE INTO carriers (name, enabled, listen, secure, path)
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(meta.name)
            .bind(if meta.enabled { 1 } else { 0 })
            .bind(meta.listen)
            .bind(if meta.secure { 1 } else { 0 })
            .bind(meta.path)
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }
}

/// 生成 32 字节随机 token（base64url，43 字符）
fn random_token() -> String {
    use rand::RngExt;
    let mut bytes = [0u8; 32];
    rand::rng().fill(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

mod audit;
pub mod backup;
mod bundle;
mod carriers;
mod clients;
mod logs;
mod settings;
mod snapshots;
mod tunnels;

pub use snapshots::{SNAPSHOT_KEEP, SNAPSHOT_RETENTION_DAYS};
pub use tunnels::TunnelSpec;

#[cfg(test)]
mod tests;

//! 配置快照与回滚。
//!
//! 快照的唯一写入点是 [`Store::record_config`]：它把「递增 revision」「读全量 bundle」
//! 「写快照行」放进**同一个事务**。这样不会出现「配置改了、快照没记」的错位，也不会
//! 出现「快照记了、配置没改」的幻影——这两类错位都会让回滚退到错误的状态。
//!
//! revision 的取号刻意是 `max(settings.config_revision, max(snapshot.revision)) + 1`：
//! 回滚会把 bundle 里的旧 `config_revision` 一起写回来，只看 settings 会取到倒退的号，
//! 直接撞上已有快照的主键。

use std::collections::HashSet;

use sqlx::SqliteConnection;

use super::bundle::{export_config_on, import_config_on};
use super::settings::keys;
use super::*;

/// 默认保留份数
pub const SNAPSHOT_KEEP: i64 = 50;
/// 默认保留天数
pub const SNAPSHOT_RETENTION_DAYS: i64 = 90;

/// 回滚时永不删除、展示时也不该出现的设置项
///
/// `config_revision`：由 `record_config_on` 自己写，删了也无意义；
/// `admin_password_hash`：删了回滚就会把管理员锁在门外——回滚是运维手段，不能反噬登录。
/// 回滚与 UI 裁剪共用这一份：两处各写一份名单迟早会漂移。
pub const PROTECTED_SETTINGS: [&str; 2] = [keys::CONFIG_REVISION, keys::ADMIN_PASSWORD_HASH];

/// 是否是「写事务撞车」类错误
///
/// 快照事务是 `BEGIN DEFERRED`：先读后写。若这期间另一个写事务提交了，SQLite 会直接
/// 返回 `SQLITE_BUSY_SNAPSHOT`（错误信息即 `database is locked`），**busy_timeout 不生效**。
/// 这不是数据问题，隔几十毫秒重试一定成功，所以在这里识别出来交给调用方重试。
fn is_write_conflict(err: &anyhow::Error) -> bool {
    let text = err.to_string();
    text.contains("database is locked") || text.contains("database table is locked")
}

/// 重试写事务（最多 3 次，间隔 30ms）
async fn retry_write<T, F, Fut>(mut op: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut attempt = 0;
    loop {
        match op().await {
            Ok(value) => return Ok(value),
            Err(err) if is_write_conflict(&err) && attempt < 3 => {
                attempt += 1;
                tracing::debug!(attempt, error = %err, "写事务冲突，重试");
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            }
            Err(err) => return Err(err),
        }
    }
}

/// 两份 bundle 的「配置内容」是否相同
///
/// 忽略两处天然会变的东西：`exported_at`（时间戳）与 settings 里的 `config_revision`
/// （它是被比较的对象的编号，参与比较就成了循环依赖）。
fn config_unchanged(left: &str, right: &str) -> bool {
    fn strip(text: &str) -> Option<serde_json::Value> {
        let mut value: serde_json::Value = serde_json::from_str(text).ok()?;
        let object = value.as_object_mut()?;
        object.remove("exported_at");
        if let Some(settings) = object.get_mut("settings").and_then(|v| v.as_array_mut()) {
            settings.retain(|entry| {
                entry.get("key").and_then(|key| key.as_str()) != Some(keys::CONFIG_REVISION)
            });
        }
        Some(value)
    }
    match (strip(left), strip(right)) {
        (Some(left), Some(right)) => left == right,
        // 解析不了就当作「变了」：宁可多记一条，也不要漏掉一次真实变更
        _ => false,
    }
}

impl Store {
    /// 记录一次配置变更：递增版本号 + 落快照，返回新的 revision
    pub async fn record_config(&self, actor: &str, reason: &str) -> Result<i64> {
        retry_write(|| async {
            let mut tx = self.pool.begin().await?;
            let revision = self.record_config_on(&mut tx, actor, reason).await?;
            tx.commit().await?;
            Ok(revision)
        })
        .await
    }

    /// 事务内版本：调用方负责提交
    ///
    /// **内容没变就不记**。supervisor 在每次重启后的首轮对齐里都会 `broadcast`，
    /// 若照单全收，重启几次就能把 50 份保留额度刷满，用户真正想退回去的那条早被挤掉了。
    /// 判据是内容相等（忽略 `exported_at` 与 `config_revision` 自身），所以
    /// 「改了又改回去」也算一次新变更——那是事实，不该被合并掉。
    pub(super) async fn record_config_on(
        &self,
        conn: &mut SqliteConnection,
        actor: &str,
        reason: &str,
    ) -> Result<i64> {
        let stored: Option<String> =
            sqlx::query_scalar("SELECT value FROM settings WHERE key = 'config_revision'")
                .fetch_optional(&mut *conn)
                .await?;
        let current = stored
            .and_then(|value| value.trim().parse::<i64>().ok())
            .unwrap_or(0);
        let newest: i64 =
            sqlx::query_scalar("SELECT COALESCE(MAX(revision), 0) FROM config_snapshots")
                .fetch_one(&mut *conn)
                .await?;

        let bundle = export_config_on(conn).await?;
        let json = serde_json::to_string(&bundle).context("序列化配置快照失败")?;
        let latest: Option<String> = sqlx::query_scalar(
            "SELECT bundle_json FROM config_snapshots ORDER BY revision DESC LIMIT 1",
        )
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(latest) = latest
            && config_unchanged(&latest, &json)
        {
            return Ok(current.max(newest));
        }

        let next = current.max(newest) + 1;
        sqlx::query(
            "INSERT INTO settings (key, value) VALUES ('config_revision', ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(next.to_string())
        .execute(&mut *conn)
        .await?;

        // 写回 revision 后再导出一次：快照里的 config_revision 必须与行主键一致，
        // 否则回滚会把版本号一起退回去，下次取号就会撞已有快照
        let bundle = export_config_on(conn).await?;
        let json = serde_json::to_string(&bundle).context("序列化配置快照失败")?;
        sqlx::query(
            "INSERT INTO config_snapshots (revision, actor, reason, bundle_json, created_at)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(next)
        .bind(actor)
        .bind(reason)
        .bind(&json)
        .bind(now_ms())
        .execute(&mut *conn)
        .await?;
        Ok(next)
    }

    /// 快照列表（不含 bundle 正文）
    pub async fn config_snapshots(&self, limit: i64) -> Result<Vec<SnapshotMeta>> {
        let rows = sqlx::query_as::<_, SnapshotMeta>(
            "SELECT revision, actor, reason, created_at, length(bundle_json) AS bytes
             FROM config_snapshots ORDER BY revision DESC LIMIT ?",
        )
        .bind(limit.clamp(1, 500))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn config_snapshot(&self, revision: i64) -> Result<Option<SnapshotRow>> {
        let row = sqlx::query_as::<_, SnapshotRow>(
            "SELECT revision, actor, reason, created_at, bundle_json
             FROM config_snapshots WHERE revision = ?",
        )
        .bind(revision)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    /// 回滚到某条快照
    ///
    /// 语义是**精确恢复**：快照里没有的隧道会被删除（否则「退回去」只退了一半）。
    /// 客户端只做 upsert、不删除——删客户端会连带作废凭据，风险远大于收益，
    /// 这一点在 UI 与文档里都写明。
    pub async fn restore_config(&self, revision: i64, actor: &str) -> Result<RestoreReport> {
        retry_write(|| self.restore_config_once(revision, actor)).await
    }

    async fn restore_config_once(&self, revision: i64, actor: &str) -> Result<RestoreReport> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query_as::<_, SnapshotRow>(
            "SELECT revision, actor, reason, created_at, bundle_json
             FROM config_snapshots WHERE revision = ?",
        )
        .bind(revision)
        .fetch_optional(&mut *tx)
        .await?
        // 事务里返回错误即可：tx 未提交会自动回调，不会留下半截状态
        .ok_or_else(|| anyhow::anyhow!("快照不存在: revision {revision}"))?;
        let bundle: ConfigBundle =
            serde_json::from_str(&row.bundle_json).context("快照内容无法解析（数据已损坏）")?;

        // 先删「快照里没有」的隧道，再导入：否则新导入的隧道可能撞上待删隧道占着的端口
        let wanted: HashSet<(String, String)> = bundle
            .tunnels
            .iter()
            .map(|tunnel| (tunnel.client.clone(), tunnel.name.clone()))
            .collect();
        let current = sqlx::query_as::<_, (i64, String, String)>(
            "SELECT t.id, c.name, t.name FROM tunnels t JOIN clients c ON c.id = t.client_id",
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut deleted = Vec::new();
        for (id, client, name) in current {
            if wanted.contains(&(client.clone(), name.clone())) {
                continue;
            }
            sqlx::query("DELETE FROM tunnels WHERE id = ?")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            deleted.push(format!("{client}/{name}"));
        }

        // 设置项同理：快照里没有的键要删掉，否则「恢复」只是叠加，永远退不回当时的样子。
        // 但这两项**永不删除**——`config_revision` 由 record_config_on 自己写，
        // `admin_password_hash` 删了就把管理员锁在门外（回滚不该导致无法登录）。
        let keep_keys: HashSet<&str> = bundle.settings.iter().map(|s| s.key.as_str()).collect();
        let existing: Vec<String> = sqlx::query_scalar("SELECT key FROM settings")
            .fetch_all(&mut *tx)
            .await?;
        for key in existing {
            if PROTECTED_SETTINGS.contains(&key.as_str()) || keep_keys.contains(key.as_str()) {
                continue;
            }
            sqlx::query("DELETE FROM settings WHERE key = ?")
                .bind(&key)
                .execute(&mut *tx)
                .await?;
        }

        let report = import_config_on(&mut tx, &bundle).await?;
        let next = self
            .record_config_on(&mut tx, actor, &format!("rollback to {revision}"))
            .await?;
        tx.commit().await?;

        Ok(RestoreReport {
            revision: next,
            from: revision,
            settings: report.settings,
            endpoints: report.endpoints,
            clients: report.clients,
            tunnels: report.tunnels,
            deleted_tunnels: deleted,
            skipped: report.skipped,
        })
    }

    /// 批量写设置项 + 落快照（同一事务）
    ///
    /// 设置项也是配置的一部分：只写库不落快照，「把端口区间改回去」这件事就没有退路。
    pub async fn set_settings_recorded(
        &self,
        items: &[(String, String)],
        actor: &str,
        reason: &str,
    ) -> Result<i64> {
        retry_write(|| async {
            let mut tx = self.pool.begin().await?;
            for (key, value) in items {
                sqlx::query(
                    "INSERT INTO settings (key, value) VALUES (?, ?)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                )
                .bind(key)
                .bind(value)
                .execute(&mut *tx)
                .await?;
            }
            let revision = self.record_config_on(&mut tx, actor, reason).await?;
            tx.commit().await?;
            Ok(revision)
        })
        .await
    }

    /// 清理：先按时间删，再按份数删；返回实际删除条数
    pub async fn prune_config_snapshots(&self, keep: i64, before_ms: i64) -> Result<u64> {
        let by_age = sqlx::query("DELETE FROM config_snapshots WHERE created_at < ?")
            .bind(before_ms)
            .execute(&self.pool)
            .await?
            .rows_affected();
        let by_count = sqlx::query(
            "DELETE FROM config_snapshots WHERE revision NOT IN
                (SELECT revision FROM config_snapshots ORDER BY revision DESC LIMIT ?)",
        )
        .bind(keep.max(1))
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(by_age + by_count)
    }
}

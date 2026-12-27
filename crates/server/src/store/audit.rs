//! 审计日志写入、查询与清理。

use super::*;

impl Store {
    pub async fn insert_audit(&self, entry: &AuditEntry) -> Result<()> {
        let result = sqlx::query(
            "INSERT INTO audit_logs (at, actor, action, target, detail, ip)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(entry.at)
        .bind(&entry.actor)
        .bind(&entry.action)
        .bind(&entry.target)
        .bind(&entry.detail)
        .bind(&entry.ip)
        .execute(&self.pool)
        .await;
        if let Err(err) = result {
            crate::metrics::audit_write_failed_inc();
            return Err(err.into());
        }
        Ok(())
    }

    /// 最近的审计（新的在前）
    pub async fn recent_audit(&self, limit: i64) -> Result<Vec<AuditRow>> {
        let rows = sqlx::query_as::<_, AuditRow>(
            "SELECT id, at, actor, action, target, detail, ip
             FROM audit_logs ORDER BY at DESC, id DESC LIMIT ?",
        )
        .bind(limit.clamp(1, 1000))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// 按时间清理审计（保留期默认 180 天，M7 起定时调用）
    pub async fn prune_audit(&self, before_ms: i64) -> Result<u64> {
        let affected = sqlx::query("DELETE FROM audit_logs WHERE at < ?")
            .bind(before_ms)
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok(affected)
    }
}

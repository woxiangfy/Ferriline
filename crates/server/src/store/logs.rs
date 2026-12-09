//! 连接日志批量写入与清理。

use super::*;

impl Store {
    pub async fn insert_connection_logs(&self, entries: &[ConnLogEntry]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut builder = sqlx::QueryBuilder::new(
            "INSERT INTO connection_logs
                (tunnel_id, client_id, remote, started_at, ended_at, bytes_in, bytes_out, error) ",
        );
        builder.push_values(entries, |mut row, entry| {
            row.push_bind(entry.tunnel_id)
                .push_bind(entry.client_id)
                .push_bind(&entry.remote)
                .push_bind(entry.started_at)
                .push_bind(entry.ended_at)
                .push_bind(entry.bytes_in)
                .push_bind(entry.bytes_out)
                .push_bind(&entry.error);
        });
        builder.build().execute(&self.pool).await?;
        Ok(())
    }

    /// 最近的连接日志（新的在前）
    pub async fn recent_connection_logs(&self, limit: i64) -> Result<Vec<ConnLogRow>> {
        let rows = sqlx::query_as::<_, ConnLogRow>(
            "SELECT id, tunnel_id, client_id, remote, started_at, ended_at,
                    bytes_in, bytes_out, error
             FROM connection_logs ORDER BY started_at DESC, id DESC LIMIT ?",
        )
        .bind(limit.clamp(1, 1000))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// 按时间清理连接日志，返回删除条数
    pub async fn prune_connection_logs(&self, before_ms: i64) -> Result<u64> {
        let affected = sqlx::query("DELETE FROM connection_logs WHERE started_at < ?")
            .bind(before_ms)
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok(affected)
    }
}

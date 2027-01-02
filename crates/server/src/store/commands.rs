//! 命令通道持久化（`command_logs`）：下发记录、终态、迟到改判与保留期清理。

use super::*;

/// 一条命令记录（字段与 `command_logs` 对齐）
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct CommandRow {
    pub id: i64,
    pub client_id: i64,
    pub session_id: Option<i64>,
    pub argv: String,
    pub timeout_ms: i64,
    pub status: String,
    pub reason: Option<String>,
    pub exit_code: Option<i64>,
    pub signal: Option<i64>,
    pub duration_ms: Option<i64>,
    pub stdout: Option<String>,
    pub stderr: Option<String>,
    pub stdout_bytes: i64,
    pub stderr_bytes: i64,
    pub truncated: i64,
    pub omitted_bytes: i64,
    pub late: i64,
    pub actor: Option<String>,
    pub issued_at: i64,
    pub accepted_at: Option<i64>,
    pub finished_at: Option<i64>,
}

/// 终态写入字段集合（`complete_command` / `override_command_late` 共用）
#[derive(Debug, Clone)]
pub struct CommandFinish {
    pub status: String,
    pub reason: Option<String>,
    pub exit_code: Option<i64>,
    pub signal: Option<i64>,
    pub duration_ms: i64,
    pub stdout: Option<String>,
    pub stderr: Option<String>,
    pub stdout_bytes: i64,
    pub stderr_bytes: i64,
    pub truncated: bool,
    pub omitted_bytes: i64,
    pub finished_at: i64,
}

impl Store {
    /// 落库一条刚下发的命令（`status='sent'`），返回自增 id（即 wire id）
    pub async fn insert_command_log(
        &self,
        client_id: i64,
        session_id: i64,
        argv: &str,
        timeout_ms: i64,
        actor: &str,
        issued_at: i64,
    ) -> Result<i64> {
        let id = sqlx::query(
            "INSERT INTO command_logs (client_id, session_id, argv, timeout_ms, status, actor, issued_at)
             VALUES (?, ?, ?, ?, 'sent', ?, ?)",
        )
        .bind(client_id)
        .bind(session_id)
        .bind(argv)
        .bind(timeout_ms)
        .bind(actor)
        .bind(issued_at)
        .execute(&self.pool)
        .await?
        .last_insert_rowid();
        Ok(id)
    }

    /// `sent` → `running`（仅在仍为 `sent` 时生效；重复 Accepted 忽略）
    pub async fn mark_command_running(&self, id: i64, accepted_at: i64) -> Result<bool> {
        let affected = sqlx::query(
            "UPDATE command_logs SET status = 'running', accepted_at = ?
             WHERE id = ? AND status = 'sent'",
        )
        .bind(accepted_at)
        .bind(id)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(affected > 0)
    }

    /// 写终态（仅 `sent` / `running` 可转终态；其他终态后的重复结果忽略）
    pub async fn complete_command(&self, id: i64, finish: &CommandFinish) -> Result<bool> {
        let affected = sqlx::query(
            "UPDATE command_logs SET status = ?, reason = ?, exit_code = ?, signal = ?,
                    duration_ms = ?, stdout = ?, stderr = ?, stdout_bytes = ?, stderr_bytes = ?,
                    truncated = ?, omitted_bytes = ?, late = 0, finished_at = ?
             WHERE id = ? AND status IN ('sent','running')",
        )
        .bind(&finish.status)
        .bind(&finish.reason)
        .bind(finish.exit_code)
        .bind(finish.signal)
        .bind(finish.duration_ms)
        .bind(&finish.stdout)
        .bind(&finish.stderr)
        .bind(finish.stdout_bytes)
        .bind(finish.stderr_bytes)
        .bind(i64::from(finish.truncated))
        .bind(finish.omitted_bytes)
        .bind(finish.finished_at)
        .bind(id)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(affected > 0)
    }

    /// 30s 迟到改判：把看门狗写下的 `timeout` 覆盖为实际终态并置 `late=1`
    pub async fn override_command_late(&self, id: i64, finish: &CommandFinish) -> Result<bool> {
        let affected = sqlx::query(
            "UPDATE command_logs SET status = ?, reason = ?, exit_code = ?, signal = ?,
                    duration_ms = ?, stdout = ?, stderr = ?, stdout_bytes = ?, stderr_bytes = ?,
                    truncated = ?, omitted_bytes = ?, late = 1, finished_at = ?
             WHERE id = ? AND status = 'timeout' AND late = 0",
        )
        .bind(&finish.status)
        .bind(&finish.reason)
        .bind(finish.exit_code)
        .bind(finish.signal)
        .bind(finish.duration_ms)
        .bind(&finish.stdout)
        .bind(&finish.stderr)
        .bind(finish.stdout_bytes)
        .bind(finish.stderr_bytes)
        .bind(i64::from(finish.truncated))
        .bind(finish.omitted_bytes)
        .bind(finish.finished_at)
        .bind(id)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(affected > 0)
    }

    /// 置 `lost`（仅活动态可转；会话收尾 / 入队失败用）
    pub async fn mark_command_lost(&self, id: i64, finished_at: i64) -> Result<bool> {
        let affected = sqlx::query(
            "UPDATE command_logs SET status = 'lost', finished_at = ?
             WHERE id = ? AND status IN ('sent','running')",
        )
        .bind(finished_at)
        .bind(id)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(affected > 0)
    }

    /// 启动恢复：把库中所有 `sent` / `running` 批量置 `lost`（不补审计）
    pub async fn mark_active_commands_lost(&self, finished_at: i64) -> Result<u64> {
        let affected = sqlx::query(
            "UPDATE command_logs SET status = 'lost', finished_at = ?
             WHERE status IN ('sent','running')",
        )
        .bind(finished_at)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(affected)
    }

    pub async fn command_by_id(&self, id: i64) -> Result<Option<CommandRow>> {
        let row = sqlx::query_as::<_, CommandRow>(
            "SELECT id, client_id, session_id, argv, timeout_ms, status, reason, exit_code, signal,
                    duration_ms, stdout, stderr, stdout_bytes, stderr_bytes, truncated,
                    omitted_bytes, late, actor, issued_at, accepted_at, finished_at
             FROM command_logs WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    /// 某客户端的历史命令（按 id 倒序；不含输出文本由调用方裁剪）
    pub async fn list_commands(
        &self,
        client_id: i64,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<CommandRow>> {
        let rows = sqlx::query_as::<_, CommandRow>(
            "SELECT id, client_id, session_id, argv, timeout_ms, status, reason, exit_code, signal,
                    duration_ms, stdout, stderr, stdout_bytes, stderr_bytes, truncated,
                    omitted_bytes, late, actor, issued_at, accepted_at, finished_at
             FROM command_logs WHERE client_id = ? ORDER BY id DESC LIMIT ? OFFSET ?",
        )
        .bind(client_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// 清理过期命令记录（分批删除，避免长事务持有写锁）
    pub async fn prune_commands(&self, before_ms: i64) -> Result<u64> {
        let mut total = 0u64;
        loop {
            let affected = sqlx::query(
                "DELETE FROM command_logs WHERE id IN (
                     SELECT id FROM command_logs WHERE issued_at < ? LIMIT 1000
                 )",
            )
            .bind(before_ms)
            .execute(&self.pool)
            .await?
            .rows_affected();
            total += affected;
            if affected < 1000 {
                break;
            }
        }
        Ok(total)
    }
}

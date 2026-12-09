//! 隧道仓储：CRUD、状态回写与端口占用。

use super::*;

impl Store {
    pub async fn tunnels(&self) -> Result<Vec<TunnelRow>> {
        let rows = sqlx::query_as::<_, TunnelRow>(
            "SELECT id, client_id, name, kind, public_port, target_host, target_port, enabled,
                    state, last_error, created_at
             FROM tunnels ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// 某客户端的隧道
    pub async fn tunnels_for_client(&self, client_id: i64) -> Result<Vec<TunnelRow>> {
        let rows = sqlx::query_as::<_, TunnelRow>(
            "SELECT id, client_id, name, kind, public_port, target_host, target_port, enabled,
                    state, last_error, created_at
             FROM tunnels WHERE client_id = ? ORDER BY id",
        )
        .bind(client_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// 某客户端的隧道定义（下发给 客户端的全量快照，含已禁用的条目）
    pub async fn tunnel_defs(&self, client_id: i64) -> Result<Vec<frl_proto::msg::TunnelDef>> {
        Ok(self
            .tunnels_for_client(client_id)
            .await?
            .into_iter()
            .map(|row| frl_proto::msg::TunnelDef {
                id: row.id,
                kind: row.kind,
                target_host: row.target_host,
                target_port: row.target_port as u16,
                enabled: row.enabled != 0,
            })
            .collect())
    }

    /// 新增隧道
    ///
    /// 冲突（同协议同端口、同客户端同名）必须先显式检查并给出可辨识的错误：
    /// 交给 SQLite 唯一约束报错的话，调用方只能看到一句 SQL 错误，无法提示占用者。
    pub async fn add_tunnel(
        &self,
        client_id: i64,
        name: &str,
        kind: &str,
        public_port: u16,
        target_host: &str,
        target_port: u16,
    ) -> Result<i64> {
        if !frl_proto::stream::StreamKind::is_known(kind) {
            anyhow::bail!("隧道类型非法: {kind}（可选 tcp/udp）");
        }
        if let Some(owner) = sqlx::query_as::<_, (i64, String, String)>(
            "SELECT t.id, c.name, t.name FROM tunnels t JOIN clients c ON c.id = t.client_id
             WHERE t.kind = ? AND t.public_port = ? LIMIT 1",
        )
        .bind(kind)
        .bind(public_port as i64)
        .fetch_optional(&self.pool)
        .await?
        {
            return Err(anyhow::Error::new(TunnelConflict(format!(
                "对外端口 {}:{} 已被隧道 {}（客户端 {}）占用",
                kind, public_port, owner.2, owner.1
            ))));
        }
        let duplicated: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM tunnels WHERE client_id = ? AND name = ?")
                .bind(client_id)
                .bind(name)
                .fetch_one(&self.pool)
                .await?;
        if duplicated > 0 {
            return Err(anyhow::Error::new(TunnelConflict(format!(
                "该客户端已有同名隧道: {name}"
            ))));
        }

        let id = sqlx::query(
            "INSERT INTO tunnels
                (client_id, name, kind, public_port, target_host, target_port, enabled, state, created_at)
             VALUES (?, ?, ?, ?, ?, ?, 1, 'stopped', ?)",
        )
        .bind(client_id)
        .bind(name)
        .bind(kind)
        .bind(public_port as i64)
        .bind(target_host)
        .bind(target_port as i64)
        .bind(now_ms())
        .execute(&self.pool)
        .await
        .context("新增隧道失败")?
        .last_insert_rowid();
        Ok(id)
    }

    /// 启用/禁用隧道；返回是否命中
    pub async fn set_tunnel_enabled(
        &self,
        client_id: i64,
        name: &str,
        enabled: bool,
    ) -> Result<bool> {
        let affected =
            sqlx::query("UPDATE tunnels SET enabled = ? WHERE client_id = ? AND name = ?")
                .bind(if enabled { 1 } else { 0 })
                .bind(client_id)
                .bind(name)
                .execute(&self.pool)
                .await?
                .rows_affected();
        Ok(affected > 0)
    }

    /// 更新隧道运行状态（由隧道 supervisor 写入）
    pub async fn set_tunnel_state(
        &self,
        tunnel_id: i64,
        state: &str,
        last_error: Option<&str>,
    ) -> Result<()> {
        sqlx::query("UPDATE tunnels SET state = ?, last_error = ? WHERE id = ?")
            .bind(state)
            .bind(last_error)
            .bind(tunnel_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// 按 id 查隧道
    pub async fn tunnel_by_id(&self, id: i64) -> Result<Option<TunnelRow>> {
        let row = sqlx::query_as::<_, TunnelRow>(
            "SELECT id, client_id, name, kind, public_port, target_host, target_port, enabled,
                    state, last_error, created_at
             FROM tunnels WHERE id = ? LIMIT 1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    /// 更新隧道；只更新传入的字段（`None` 表示不变）
    ///
    /// 端口与名称的冲突**全部校验完**才写库，且最终只有一条 `UPDATE`：
    /// 先改 name 再校验端口会出现「返回 409 但 name 已经落库」的半更新。
    pub async fn update_tunnel(
        &self,
        id: i64,
        name: Option<&str>,
        public_port: Option<u16>,
        target_host: Option<&str>,
        target_port: Option<u16>,
        enabled: Option<bool>,
    ) -> Result<bool> {
        let Some(current) = self.tunnel_by_id(id).await? else {
            return Ok(false);
        };

        if let Some(name) = name {
            let duplicated: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM tunnels WHERE client_id = ? AND name = ? AND id <> ?",
            )
            .bind(current.client_id)
            .bind(name)
            .bind(id)
            .fetch_one(&self.pool)
            .await?;
            if duplicated > 0 {
                return Err(anyhow::Error::new(TunnelConflict(format!(
                    "该客户端已有同名隧道: {name}"
                ))));
            }
        }

        if let Some(port) = public_port
            && let Some(owner) = sqlx::query_as::<_, (String, String)>(
                "SELECT c.name, t.name FROM tunnels t JOIN clients c ON c.id = t.client_id
                 WHERE t.kind = ? AND t.public_port = ? AND t.id <> ? LIMIT 1",
            )
            .bind(&current.kind)
            .bind(port as i64)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
        {
            return Err(anyhow::Error::new(TunnelConflict(format!(
                "对外端口 {}:{} 已被隧道 {}（客户端 {}）占用",
                current.kind, port, owner.1, owner.0
            ))));
        }

        sqlx::query(
            "UPDATE tunnels SET
                 name        = COALESCE(?, name),
                 public_port = COALESCE(?, public_port),
                 target_host = COALESCE(?, target_host),
                 target_port = COALESCE(?, target_port),
                 enabled     = COALESCE(?, enabled)
             WHERE id = ?",
        )
        .bind(name)
        .bind(public_port.map(|port| port as i64))
        .bind(target_host)
        .bind(target_port.map(|port| port as i64))
        .bind(enabled.map(|flag| if flag { 1 } else { 0 }))
        .bind(id)
        .execute(&self.pool)
        .await?;

        Ok(true)
    }

    /// 删除隧道
    pub async fn delete_tunnel(&self, id: i64) -> Result<bool> {
        let affected = sqlx::query("DELETE FROM tunnels WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok(affected > 0)
    }

    /// 某协议已占用的公网端口（端口分配器跳过它们）
    pub async fn used_ports(&self, kind: &str) -> Result<Vec<u16>> {
        let rows = sqlx::query_scalar::<_, i64>(
            "SELECT public_port FROM tunnels WHERE kind = ? ORDER BY public_port",
        )
        .bind(kind)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(|port| u16::try_from(port).ok())
            .collect())
    }
}

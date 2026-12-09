//! 隧道仓储：CRUD、状态回写与端口占用。

use super::*;

/// 新建隧道的完整定义（`add_tunnel` 是它的简化外壳）
pub struct TunnelSpec<'a> {
    pub client_id: i64,
    pub name: &'a str,
    pub kind: &'a str,
    pub public_port: u16,
    pub sni_host: &'a str,
    pub target_host: &'a str,
    pub target_port: u16,
    pub allow_cidrs: &'a str,
    pub deny_cidrs: &'a str,
    pub rate_kbps: i64,
}

impl Store {
    pub async fn tunnels(&self) -> Result<Vec<TunnelRow>> {
        let rows = sqlx::query_as::<_, TunnelRow>(
            "SELECT id, client_id, name, kind, public_port, sni_host, target_host, target_port,
                    enabled, state, last_error, created_at, allow_cidrs, deny_cidrs, rate_kbps
             FROM tunnels ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// 某客户端的隧道
    pub async fn tunnels_for_client(&self, client_id: i64) -> Result<Vec<TunnelRow>> {
        let rows = sqlx::query_as::<_, TunnelRow>(
            "SELECT id, client_id, name, kind, public_port, sni_host, target_host, target_port,
                    enabled, state, last_error, created_at, allow_cidrs, deny_cidrs, rate_kbps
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

    /// 新增隧道的完整定义（`add_tunnel` 是它的简化外壳）
    pub async fn add_tunnel_full(&self, spec: TunnelSpec<'_>) -> Result<i64> {
        if !frl_proto::stream::is_tunnel_kind(spec.kind) {
            anyhow::bail!("隧道类型非法: {}（可选 tcp/udp/sni）", spec.kind);
        }
        if spec.kind == "sni" {
            if spec.sni_host.trim().is_empty() {
                anyhow::bail!("sni 隧道必须指定 sni_host（按它分流）");
            }
            if spec.sni_host.len() > 253 || spec.sni_host.contains('/') {
                anyhow::bail!("sni_host 不合法: {}", spec.sni_host);
            }
        } else if !spec.sni_host.is_empty() {
            anyhow::bail!("只有 sni 隧道能设置 sni_host");
        }
        // 规则写错要在建隧道时就报错，而不是等到第一条连接被莫名拒绝
        crate::acl::Acl::parse(spec.allow_cidrs, spec.deny_cidrs)
            .map_err(|err| anyhow::anyhow!("{err}"))?;

        // 冲突判定（按四层协议区分，这是最容易写错的一处）：
        // - tcp 与 udp 可以共用同一个端口号：不同协议，互不影响；
        // - tcp 与 sni 不能共用：两者都要 bind 同一个 TCP 端口；
        // - 两条 sni 只有在同一主机名上才冲突，不同域名本来就该共用 443。
        let conflict: Option<(String, String, String)> = match spec.kind {
            "udp" => {
                sqlx::query_as(
                    "SELECT t.kind, t.name, c.name
                       FROM tunnels t JOIN clients c ON c.id = t.client_id
                      WHERE t.public_port = ? AND t.kind = 'udp' LIMIT 1",
                )
                .bind(spec.public_port as i64)
                .fetch_optional(&self.pool)
                .await?
            }
            "sni" => {
                sqlx::query_as(
                    "SELECT t.kind, t.name, c.name
                       FROM tunnels t JOIN clients c ON c.id = t.client_id
                      WHERE t.public_port = ?
                        AND (t.kind = 'tcp' OR (t.kind = 'sni' AND t.sni_host = ?))
                      LIMIT 1",
                )
                .bind(spec.public_port as i64)
                .bind(spec.sni_host.trim())
                .fetch_optional(&self.pool)
                .await?
            }
            _ => {
                sqlx::query_as(
                    "SELECT t.kind, t.name, c.name
                       FROM tunnels t JOIN clients c ON c.id = t.client_id
                      WHERE t.public_port = ? AND t.kind IN ('tcp','sni') LIMIT 1",
                )
                .bind(spec.public_port as i64)
                .fetch_optional(&self.pool)
                .await?
            }
        };
        if let Some((kind, tunnel, client)) = conflict {
            return Err(anyhow::Error::new(TunnelConflict(format!(
                "对外端口 {}:{} 已被隧道 {}（类型 {}，客户端 {}）占用",
                spec.kind, spec.public_port, tunnel, kind, client
            ))));
        }
        let duplicated: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM tunnels WHERE client_id = ? AND name = ?")
                .bind(spec.client_id)
                .bind(spec.name)
                .fetch_one(&self.pool)
                .await?;
        if duplicated > 0 {
            return Err(anyhow::Error::new(TunnelConflict(format!(
                "该客户端已有同名隧道: {}",
                spec.name
            ))));
        }

        let id = sqlx::query(
            "INSERT INTO tunnels
                (client_id, name, kind, public_port, sni_host, target_host, target_port,
                 enabled, state, created_at, allow_cidrs, deny_cidrs, rate_kbps)
             VALUES (?, ?, ?, ?, ?, ?, ?, 1, 'stopped', ?, ?, ?, ?)",
        )
        .bind(spec.client_id)
        .bind(spec.name)
        .bind(spec.kind)
        .bind(spec.public_port as i64)
        .bind(spec.sni_host.trim())
        .bind(spec.target_host)
        .bind(spec.target_port as i64)
        .bind(now_ms())
        .bind(spec.allow_cidrs.trim())
        .bind(spec.deny_cidrs.trim())
        .bind(spec.rate_kbps.max(0))
        .execute(&self.pool)
        .await
        .context("新增隧道失败")?
        .last_insert_rowid();
        Ok(id)
    }

    /// 新增隧道（tcp/udp 的简化入口，主要供测试与内部调用）
    #[allow(dead_code)]
    ///
    /// 冲突（同端口、同客户端同名）必须先显式检查并给出可辨识的错误：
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
        self.add_tunnel_full(TunnelSpec {
            client_id,
            name,
            kind,
            public_port,
            sni_host: "",
            target_host,
            target_port,
            allow_cidrs: "",
            deny_cidrs: "",
            rate_kbps: 0,
        })
        .await
    }

    /// 更新来源规则与限速（与端口/名称校验无关，单独一条 UPDATE）
    pub async fn set_tunnel_net_policy(
        &self,
        id: i64,
        allow_cidrs: Option<&str>,
        deny_cidrs: Option<&str>,
        rate_kbps: Option<i64>,
    ) -> Result<bool> {
        let Some(current) = self.tunnel_by_id(id).await? else {
            return Ok(false);
        };
        let allow = allow_cidrs
            .unwrap_or(&current.allow_cidrs)
            .trim()
            .to_string();
        let deny = deny_cidrs.unwrap_or(&current.deny_cidrs).trim().to_string();
        crate::acl::Acl::parse(&allow, &deny).map_err(|err| anyhow::anyhow!("{err}"))?;
        let rate = rate_kbps.unwrap_or(current.rate_kbps).max(0);
        sqlx::query(
            "UPDATE tunnels SET allow_cidrs = ?, deny_cidrs = ?, rate_kbps = ? WHERE id = ?",
        )
        .bind(allow)
        .bind(deny)
        .bind(rate)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(true)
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
            "SELECT id, client_id, name, kind, public_port, sni_host, target_host, target_port,
                    enabled, state, last_error, created_at, allow_cidrs, deny_cidrs, rate_kbps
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
    ///
    /// `tcp` 要连带跳过 `sni`：两者抢同一个 TCP 端口，分配器看不见 sni 就会
    /// 分到一个已被 443 分流占用的端口，然后在 bind 时失败。
    pub async fn used_ports(&self, kind: &str) -> Result<Vec<u16>> {
        let rows = sqlx::query_scalar::<_, i64>(
            "SELECT public_port FROM tunnels
              WHERE kind = ? OR (kind = 'sni' AND ? = 'tcp')
              ORDER BY public_port",
        )
        .bind(kind)
        .bind(kind)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(|port| u16::try_from(port).ok())
            .collect())
    }
}

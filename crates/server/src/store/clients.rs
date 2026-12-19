//! 客户端仓储：凭据、有效期、在线状态与单客户端策略。

use super::*;

impl Store {
    /// 确保「服务端自身」这条内置记录存在（幂等）
    ///
    /// 它是一条真实 `clients` 行（`kind='local'`），这样隧道的 `client_id` 外键、
    /// 唯一键与全部现有查询都不用改；区别只在数据面：这类隧道不找会话，直接连目标。
    /// 部分唯一索引保证只会有一行；被删掉（外部改库、误操作）时下次启动自动补回。
    pub async fn ensure_local_client(&self) -> Result<i64> {
        let existing: Option<i64> =
            sqlx::query_scalar("SELECT id FROM clients WHERE kind = ? LIMIT 1")
                .bind(LOCAL_CLIENT_KIND)
                .fetch_optional(&self.pool)
                .await?;
        if let Some(id) = existing {
            return Ok(id);
        }
        // token_hash 是 NOT NULL：本机归属没有凭据，用空串占位，任何哈希都不会等于它
        sqlx::query(
            "INSERT OR IGNORE INTO clients (name, kind, token_hash, enabled, remark, created_at)
             VALUES (?, ?, '', 1, '服务端自身：隧道目标在服务端本机/本网段，不经过客户端', ?)",
        )
        .bind(LOCAL_CLIENT_NAME)
        .bind(LOCAL_CLIENT_KIND)
        .bind(now_ms())
        .execute(&self.pool)
        .await
        .with_context(|| format!("初始化内置客户端失败: {LOCAL_CLIENT_NAME}"))?;
        let id: i64 = sqlx::query_scalar("SELECT id FROM clients WHERE kind = ? LIMIT 1")
            .bind(LOCAL_CLIENT_KIND)
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| {
                // `INSERT OR IGNORE` 只会因为名称唯一键冲突而什么都没插入。此时库里
                // 有一条同名的普通客户端，内置归属就永远建不出来——不点明原因的话，
                // 启动只会在这一步报一句「no rows」，运维根本无从下手。
                anyhow::anyhow!(
                    "无法初始化内置客户端「服务端自身」：名称 {LOCAL_CLIENT_NAME} 已被其它客户端占用，\
                     请先改名或删除该客户端再启动"
                )
            })?;
        Ok(id)
    }

    /// 启动时把 DB 里的在线标记清零（内存注册表才是在线状态的真相源）
    pub async fn reset_online_all(&self) -> Result<()> {
        sqlx::query("UPDATE clients SET online = 0")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn add_client(
        &self,
        name: &str,
        enroll_expires_at: Option<i64>,
        token_expires_at: Option<i64>,
        remark: Option<&str>,
    ) -> Result<(i64, String)> {
        let token = crate::auth::random_secret();
        let token_hash = frl_proto::invite::token_hash_hex(&token);
        let id = sqlx::query(
            "INSERT INTO clients (name, kind, token_hash, enroll_expires_at, token_expires_at, remark, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(name)
        .bind(REMOTE_CLIENT_KIND)
        .bind(&token_hash)
        .bind(enroll_expires_at)
        .bind(token_expires_at)
        .bind(remark)
        .bind(now_ms())
        .execute(&self.pool)
        .await
        .with_context(|| format!("新增客户端失败（名称可能已存在）: {name}"))?
        .last_insert_rowid();
        Ok((id, token))
    }

    /// 全部客户端
    pub async fn clients(&self) -> Result<Vec<ClientRow>> {
        let rows = sqlx::query_as::<_, ClientRow>(
            "SELECT id, name, kind, token_hash, token_prev_hash, token_prev_at, enroll_expires_at,
                    enrolled_at, token_expires_at, policy_json, enabled, remark, client_version,
                    client_hostname, last_carrier, last_peer, online, last_seen_at, created_at
             FROM clients ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// 客户端总数（**不含**内置的「服务端自身」）
    ///
    /// 首页只需要数字，没必要拉全表（那会把所有 token 哈希读进内存）。
    /// 内置归属不是运维登记的对象：把它算进去会让「客户端总数 / 上限」虚高一位。
    pub async fn client_count(&self) -> Result<i64> {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clients WHERE kind = ?")
            .bind(REMOTE_CLIENT_KIND)
            .fetch_one(&self.pool)
            .await?;
        Ok(count)
    }

    /// 按 token 哈希查找（`grace_ms` 内还接受轮换前的旧哈希；0 表示不给宽限）
    pub async fn find_client_by_token_hash(
        &self,
        hash: &str,
        grace_ms: i64,
    ) -> Result<Option<ClientRow>> {
        // 0 = 完全不接受旧哈希。不要退化成 `now_ms() - 0`：轮换与查找落在同一毫秒时
        // `token_prev_at >= now` 仍成立，会让「不给宽限」偶发失效（CI 上真踩到过）。
        let deadline = if grace_ms > 0 {
            now_ms() - grace_ms
        } else {
            i64::MAX
        };
        let row = sqlx::query_as::<_, ClientRow>(
            "SELECT id, name, kind, token_hash, token_prev_hash, token_prev_at, enroll_expires_at,
                    enrolled_at, token_expires_at, policy_json, enabled, remark, client_version,
                    client_hostname, last_carrier, last_peer, online, last_seen_at, created_at
             FROM clients
             WHERE token_hash = ?
                OR (token_prev_hash = ? AND token_prev_at IS NOT NULL AND token_prev_at >= ?)
             LIMIT 1",
        )
        .bind(hash)
        .bind(hash)
        .bind(deadline)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    /// 首次接入时间（只在为空时写入，避免重复覆盖）
    pub async fn mark_enrolled(&self, client_id: i64) -> Result<()> {
        sqlx::query("UPDATE clients SET enrolled_at = ? WHERE id = ? AND enrolled_at IS NULL")
            .bind(now_ms())
            .bind(client_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// 更新在线状态与 客户端信息
    ///
    /// `peer` 只在成功接入时传入；断线写回时传 `None`，保留上一次的来源 IP。
    pub async fn set_online(
        &self,
        client_id: i64,
        online: bool,
        carrier: Option<&str>,
        client_version: Option<&str>,
        client_hostname: Option<&str>,
        peer: Option<&str>,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE clients
             SET online = ?, last_carrier = COALESCE(?, last_carrier),
                 client_version = COALESCE(?, client_version),
                 client_hostname = COALESCE(?, client_hostname),
                 last_peer = COALESCE(?, last_peer),
                 last_seen_at = ?
             WHERE id = ?",
        )
        .bind(if online { 1 } else { 0 })
        .bind(carrier)
        .bind(client_version)
        .bind(client_hostname)
        .bind(peer)
        .bind(now_ms())
        .bind(client_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// 刷新最后活跃时间
    pub async fn touch_client(&self, client_id: i64) -> Result<()> {
        sqlx::query("UPDATE clients SET last_seen_at = ? WHERE id = ?")
            .bind(now_ms())
            .bind(client_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn client_by_name(&self, name: &str) -> Result<Option<ClientRow>> {
        let row = sqlx::query_as::<_, ClientRow>(
            "SELECT id, name, kind, token_hash, token_prev_hash, token_prev_at, enroll_expires_at,
                    enrolled_at, token_expires_at, policy_json, enabled, remark, client_version,
                    client_hostname, last_carrier, last_peer, online, last_seen_at, created_at
             FROM clients WHERE name = ? LIMIT 1",
        )
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    /// 按 id 找客户端
    pub async fn client_by_id(&self, id: i64) -> Result<Option<ClientRow>> {
        let row = sqlx::query_as::<_, ClientRow>(
            "SELECT id, name, kind, token_hash, token_prev_hash, token_prev_at, enroll_expires_at,
                    enrolled_at, token_expires_at, policy_json, enabled, remark, client_version,
                    client_hostname, last_carrier, last_peer, online, last_seen_at, created_at
             FROM clients WHERE id = ? LIMIT 1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    /// 改名/启停/备注；只更新传入的字段
    pub async fn update_client(
        &self,
        id: i64,
        name: Option<&str>,
        enabled: Option<bool>,
        remark: Option<&str>,
    ) -> Result<bool> {
        if let Some(name) = name {
            let duplicated: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM clients WHERE name = ? AND id <> ?")
                    .bind(name)
                    .bind(id)
                    .fetch_one(&self.pool)
                    .await?;
            if duplicated > 0 {
                return Err(anyhow::Error::new(ColumnConflict(format!(
                    "客户端名称已被占用: {name}"
                ))));
            }
            sqlx::query("UPDATE clients SET name = ? WHERE id = ?")
                .bind(name)
                .bind(id)
                .execute(&self.pool)
                .await?;
        }
        if let Some(enabled) = enabled {
            sqlx::query("UPDATE clients SET enabled = ? WHERE id = ?")
                .bind(if enabled { 1 } else { 0 })
                .bind(id)
                .execute(&self.pool)
                .await?;
        }
        if let Some(remark) = remark {
            sqlx::query("UPDATE clients SET remark = ? WHERE id = ?")
                .bind(remark)
                .bind(id)
                .execute(&self.pool)
                .await?;
        }
        Ok(self.client_by_id(id).await?.is_some())
    }

    /// 删除客户端（隧道由外键级联删除）
    pub async fn delete_client(&self, id: i64) -> Result<bool> {
        let affected = sqlx::query("DELETE FROM clients WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok(affected > 0)
    }

    /// 重置客户端 token，返回新 token 明文（库中只存哈希，无法回读旧值）
    ///
    /// `grace_ms > 0` 时把旧哈希留在 `token_prev_hash`，在宽限期内旧接入码仍然可用，
    /// 便于「先发新码、再换客户端」的运维节奏；0 表示旧码立即失效。
    pub async fn reset_client_token(&self, id: i64, grace_ms: i64) -> Result<Option<String>> {
        let token = crate::auth::random_secret();
        let hash = frl_proto::invite::token_hash_hex(&token);
        let row =
            sqlx::query_as::<_, (Option<String>,)>("SELECT token_hash FROM clients WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?;
        let Some((old_hash,)) = row else {
            return Ok(None);
        };
        if grace_ms > 0 {
            sqlx::query(
                "UPDATE clients SET token_hash = ?, token_prev_hash = ?, token_prev_at = ? WHERE id = ?",
            )
            .bind(&hash)
            .bind(&old_hash)
            .bind(now_ms())
            .bind(id)
            .execute(&self.pool)
            .await?;
        } else {
            sqlx::query(
                "UPDATE clients SET token_hash = ?, token_prev_hash = NULL, token_prev_at = NULL WHERE id = ?",
            )
            .bind(&hash)
            .bind(id)
            .execute(&self.pool)
            .await?;
        }
        Ok(Some(token))
    }

    pub async fn update_client_policy(&self, id: i64, policy_json: &str) -> Result<bool> {
        let affected = sqlx::query("UPDATE clients SET policy_json = ? WHERE id = ?")
            .bind(policy_json)
            .bind(id)
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok(affected > 0)
    }

    /// 调整两道有效期（`None` = 清除，即不限）；管理面「延长/收紧」用
    pub async fn set_client_expiry(
        &self,
        id: i64,
        enroll_expires_at: Option<i64>,
        token_expires_at: Option<i64>,
    ) -> Result<bool> {
        let mut changed = false;
        if let Some(value) = enroll_expires_at {
            let affected = sqlx::query("UPDATE clients SET enroll_expires_at = ? WHERE id = ?")
                .bind(if value == 0 { None } else { Some(value) })
                .bind(id)
                .execute(&self.pool)
                .await?
                .rows_affected();
            changed |= affected > 0;
        }
        if let Some(value) = token_expires_at {
            let affected = sqlx::query("UPDATE clients SET token_expires_at = ? WHERE id = ?")
                .bind(if value == 0 { None } else { Some(value) })
                .bind(id)
                .execute(&self.pool)
                .await?
                .rows_affected();
            changed |= affected > 0;
        }
        Ok(changed)
    }

    /// 客户端总数（不含内置「服务端自身」，口径与 [`Store::client_count`] 一致）
    pub async fn count_clients(&self) -> Result<i64> {
        Ok(
            sqlx::query_scalar("SELECT COUNT(*) FROM clients WHERE kind = ?")
                .bind(REMOTE_CLIENT_KIND)
                .fetch_one(&self.pool)
                .await?,
        )
    }

    /// 某客户端的隧道数（用于 `max_tunnels_per_client` 限额）
    pub async fn count_tunnels_of_client(&self, client_id: i64) -> Result<i64> {
        Ok(
            sqlx::query_scalar("SELECT COUNT(*) FROM tunnels WHERE client_id = ?")
                .bind(client_id)
                .fetch_one(&self.pool)
                .await?,
        )
    }
}

//! API 令牌仓储（F4）：只存哈希，生命周期由 created_at / expires_at / revoked_at 表达。

use super::*;

/// API 令牌行（字段与 `api_tokens` 表对齐）
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ApiTokenRow {
    pub id: i64,
    pub name: String,
    /// JSON 数组字符串（已规范化的 scope 名）
    pub scopes: String,
    pub created_at: i64,
    pub created_by: String,
    pub expires_at: Option<i64>,
    pub last_used_at: Option<i64>,
    pub last_used_ip: Option<String>,
    pub revoked_at: Option<i64>,
}

/// 令牌名已被占用（Web 接口映射为 400）
#[derive(Debug)]
pub struct ApiTokenNameTaken(pub String);

impl std::fmt::Display for ApiTokenNameTaken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "令牌名称已存在: {}", self.0)
    }
}

impl std::error::Error for ApiTokenNameTaken {}

impl ApiTokenRow {
    /// 当前是否仍可用于鉴权（未吊销且未过期）
    pub fn is_active(&self, now: i64) -> bool {
        self.revoked_at.is_none() && self.expires_at.is_none_or(|at| at > now)
    }

    /// 展示状态：`active` / `expired` / `revoked`
    pub fn status(&self, now: i64) -> &'static str {
        if self.revoked_at.is_some() {
            "revoked"
        } else if self.expires_at.is_some_and(|at| at <= now) {
            "expired"
        } else {
            "active"
        }
    }
}

impl Store {
    /// 新建令牌，返回行 id
    ///
    /// 名称唯一冲突以 [`ApiTokenNameTaken`] 返回，调用方据此给 400 而不是 500。
    pub async fn create_api_token(
        &self,
        name: &str,
        token_hash: &str,
        scopes_json: &str,
        created_by: &str,
        expires_at: Option<i64>,
    ) -> Result<i64> {
        let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM api_tokens WHERE name = ?")
            .bind(name)
            .fetch_optional(&self.pool)
            .await?;
        if exists.is_some() {
            return Err(ApiTokenNameTaken(name.to_string()).into());
        }
        let result = sqlx::query(
            "INSERT INTO api_tokens (name, token_hash, scopes, created_at, created_by, expires_at)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(name)
        .bind(token_hash)
        .bind(scopes_json)
        .bind(now_ms())
        .bind(created_by)
        .bind(expires_at)
        .execute(&self.pool)
        .await;
        match result {
            Ok(done) => Ok(done.last_insert_rowid()),
            // 并发下预查可能漏掉同名插入：唯一约束仍然兜底，同样按名称冲突处理
            Err(err) if err.to_string().contains("UNIQUE") => {
                Err(ApiTokenNameTaken(name.to_string()).into())
            }
            Err(err) => Err(err.into()),
        }
    }

    /// 列出全部令牌（含已吊销/已过期，按 id 升序）
    pub async fn api_tokens(&self) -> Result<Vec<ApiTokenRow>> {
        let rows = sqlx::query_as::<_, ApiTokenRow>(
            "SELECT id, name, scopes, created_at, created_by, expires_at,
                    last_used_at, last_used_ip, revoked_at
             FROM api_tokens ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn api_token_by_id(&self, id: i64) -> Result<Option<ApiTokenRow>> {
        let row = sqlx::query_as::<_, ApiTokenRow>(
            "SELECT id, name, scopes, created_at, created_by, expires_at,
                    last_used_at, last_used_ip, revoked_at
             FROM api_tokens WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    pub async fn api_token_by_name(&self, name: &str) -> Result<Option<ApiTokenRow>> {
        let row = sqlx::query_as::<_, ApiTokenRow>(
            "SELECT id, name, scopes, created_at, created_by, expires_at,
                    last_used_at, last_used_ip, revoked_at
             FROM api_tokens WHERE name = ?",
        )
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    /// 按哈希查令牌（Bearer 鉴权路径；每次请求查库，吊销/新建立即生效）
    pub async fn api_token_by_hash(&self, token_hash: &str) -> Result<Option<ApiTokenRow>> {
        let row = sqlx::query_as::<_, ApiTokenRow>(
            "SELECT id, name, scopes, created_at, created_by, expires_at,
                    last_used_at, last_used_ip, revoked_at
             FROM api_tokens WHERE token_hash = ?",
        )
        .bind(token_hash)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    /// 吊销令牌（幂等：已吊销的不改时间），返回本次是否真的改了行
    pub async fn revoke_api_token(&self, id: i64, at: i64) -> Result<bool> {
        let affected =
            sqlx::query("UPDATE api_tokens SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL")
                .bind(at)
                .bind(id)
                .execute(&self.pool)
                .await?
                .rows_affected();
        Ok(affected > 0)
    }

    /// 记录最近一次使用（`last_used_at` / `last_used_ip`；调用方负责按令牌节流）
    pub async fn touch_api_token(&self, id: i64, at: i64, ip: Option<&str>) -> Result<()> {
        sqlx::query("UPDATE api_tokens SET last_used_at = ?, last_used_ip = ? WHERE id = ?")
            .bind(at)
            .bind(ip)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// 令牌 `last_used_*` 是否到了写库窗口（同一令牌 60 秒内只写一次）
    pub(crate) fn token_touch_due(&self, id: i64) -> bool {
        const TOUCH_INTERVAL: Duration = Duration::from_secs(60);
        let now = Instant::now();
        let mut map = self
            .token_touch
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        match map.get(&id) {
            Some(at) if now.duration_since(*at) < TOUCH_INTERVAL => false,
            _ => {
                map.insert(id, now);
                true
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn reset_token_touch_throttle(&self) {
        self.token_touch
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clear();
    }
}

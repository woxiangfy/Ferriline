//! 设置项仓储（key/value）与配置版本号。

use super::*;

impl Store {
    pub async fn setting(&self, key: &str) -> Result<Option<String>> {
        let row = sqlx::query("SELECT value FROM settings WHERE key = ?")
            .bind(key)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|row| row.get::<String, _>("value")))
    }

    /// 写设置项
    pub async fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO settings (key, value) VALUES (?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
        .bind(value)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// 接入码里的公网主机名：DB 设置优先，其次环境变量，最后退回 loopback
    pub async fn public_host(&self) -> Result<String> {
        if let Some(host) = self.setting("public_host").await? {
            return Ok(host);
        }
        Ok(std::env::var("FRL_PUBLIC_HOST").unwrap_or_else(|_| "127.0.0.1".to_string()))
    }

    pub async fn setting_i64(&self, key: &str, default: i64) -> Result<i64> {
        Ok(self
            .setting(key)
            .await?
            .and_then(|value| value.trim().parse::<i64>().ok())
            .unwrap_or(default))
    }

    /// 当前配置版本号（未写入过按 0 处理）
    pub async fn config_revision(&self) -> Result<i64> {
        Ok(self
            .setting("config_revision")
            .await?
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0))
    }
}

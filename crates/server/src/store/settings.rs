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

    /// 批量写设置项：全部成功或全部不写
    ///
    /// 管理面一次 PATCH 可能同时改起止端口，逐条写会出现「写了一半才发现组合非法」
    /// 的半更新；调用方必须先完成全部校验再调本方法。
    pub async fn set_settings(&self, items: &[(String, String)]) -> Result<()> {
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
        tx.commit().await?;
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

    /// 递增配置版本号并返回新值
    pub async fn bump_config_revision(&self) -> Result<i64> {
        let next = self.config_revision().await? + 1;
        self.set_setting("config_revision", &next.to_string())
            .await?;
        Ok(next)
    }
}

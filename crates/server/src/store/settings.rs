//! 设置项仓储（key/value）与配置版本号。

use super::*;

/// 允许人工修改的设置项白名单（管理面与 CLI 共用同一份）
///
/// 其余键（`bridge_path`、`config_revision`、`admin_password_hash` 等）由程序内部
/// 写入，不经由设置页 / `frl setting` 修改。这份清单必须只有一处：UI 能改、CLI 不能改
/// （或反过来）会让「页面上有的设置 CLI 说没有」变成谜。
pub const SETTING_KEYS: [&str; 12] = [
    "public_host",
    "port_range_start",
    "port_range_end",
    "port_range_reserved",
    "log_retention_days",
    // 0 表示不限制；与保留期一起构成存储硬边界
    "log_max_rows",
    "traffic_minute_days",
    "traffic_hour_days",
    "udp_session_idle_secs",
    "max_udp_sessions_per_tunnel",
    "admin_username",
    // 数据面选路：`primary_backup`（默认）| `round_robin`
    "data_plane",
];

/// 该键是否允许人工修改
pub fn is_editable_setting(key: &str) -> bool {
    SETTING_KEYS.contains(&key)
}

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

#[cfg(test)]
mod tests {
    use super::SETTING_KEYS;

    /// 白名单不得有重复键（重复项会让管理面 GET 覆盖、CLI 列表也重复一行），
    /// 且必须包含文档与 UI 明确暴露的那几项
    #[test]
    fn editable_keys_are_unique_and_cover_documented_ones() {
        let mut sorted: Vec<&str> = SETTING_KEYS.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), SETTING_KEYS.len(), "设置项白名单有重复键");
        for key in [
            "public_host",
            "port_range_start",
            "port_range_end",
            "log_retention_days",
            "udp_session_idle_secs",
            "data_plane",
        ] {
            assert!(super::is_editable_setting(key), "{key} 应可人工修改");
        }
        assert!(
            !super::is_editable_setting("bridge_path"),
            "握手路径只能由 rotate-path 轮换，不该随手改"
        );
    }
}

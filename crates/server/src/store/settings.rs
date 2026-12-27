//! 设置项仓储（key/value）与配置版本号。

use super::*;

/// 每客户端每传输族会话上限的全局设置键（握手直读 DB，不缓存）
pub const MAX_SESSIONS_KEY: &str = "max_sessions_per_client";

/// 允许人工修改的设置项白名单（管理面与 CLI 共用同一份）
///
/// 其余键（`bridge_path`、`config_revision`、`admin_password_hash` 等）由程序内部
/// 写入，不经由设置页 / `frl setting` 修改。这份清单必须只有一处：UI 能改、CLI 不能改
/// （或反过来）会让「页面上有的设置 CLI 说没有」变成谜。
pub const SETTING_KEYS: [&str; 16] = [
    "public_host",
    "port_range_start",
    "port_range_end",
    "port_range_reserved",
    "log_retention_days",
    // 0 表示不限制；与保留期一起构成存储硬边界
    "log_max_rows",
    // 被闸门拒绝的连接是否入表（0 关 / 1 开；隧道级另有 log_denied 三态覆盖）
    "log_denied_connections",
    "traffic_minute_days",
    "traffic_hour_days",
    // 日层保留期：日层是跨月/同比口径的唯一来源，不清会无限增长（默认 400 天）
    "traffic_day_days",
    "udp_session_idle_secs",
    "max_udp_sessions_per_tunnel",
    "admin_username",
    // 数据面选路：`primary_backup`（默认）| `round_robin`
    "data_plane",
    // 隧道定时开关全局暂停（0 暂停=默认 / 1 运行；17 册拍板 D6）
    "tunnel_schedule_enabled",
    // 每客户端每传输族会话上限（1..=16；未设置取 min(CPU 核数, 8)）
    MAX_SESSIONS_KEY,
];

/// 该键是否允许人工修改
pub fn is_editable_setting(key: &str) -> bool {
    SETTING_KEYS.contains(&key)
}

/// 解析 `max_sessions_per_client`：只接受 `1..=MAX_SESSIONS_PER_FAMILY` 的整数
pub fn parse_max_sessions(value: &str) -> Option<u8> {
    let parsed: i64 = value.trim().parse().ok()?;
    (1..=i64::from(frl_proto::msg::MAX_SESSIONS_PER_FAMILY))
        .contains(&parsed)
        .then_some(parsed as u8)
}

/// 未设置时的默认上限：按 CPU 核数取，封顶 8（0 核按 1 处理）
///
/// 默认封顶 8 与配置范围 1..=16 是两个独立约束：机器再强默认也不自动超过 8，
/// 只有运维显式写入更大的值才放开（硬顶仍由 [`frl_proto::msg::MAX_SESSIONS_PER_FAMILY`] 限制）。
pub fn max_sessions_default_for(cpus: usize) -> u8 {
    cpus.clamp(1, 8) as u8
}

/// 当前机器的默认上限（`min(available_parallelism, 8)`）
pub fn max_sessions_default() -> u8 {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    max_sessions_default_for(cpus)
}

/// 生效值：显式合法值优先，未设置或非法值回落默认（源码写错时握手仍放行 slot 0）
pub fn max_sessions_effective(stored: Option<&str>) -> u8 {
    stored
        .and_then(parse_max_sessions)
        .unwrap_or_else(max_sessions_default)
}

/// 单个设置项的取值校验（管理面与 CLI 共用同一套规则）
///
/// 返回 `Err(说明)` 时调用方不得写库。规则只在这里写一遍：早先范围校验只在管理面的
/// `PATCH /api/settings` 里，`frl setting set` 能把 0 / 越界值原样写进库，运行时再靠
/// 各读取处自己 clamp 兜底——「写进去的值」与「实际生效的值」不一致最难查。
///
/// 跨字段约束（端口区间 `start <= end`）不在这里：它要合并库里的现值，由调用方单独判。
pub fn validate_setting_value(key: &str, value: &str) -> std::result::Result<(), String> {
    let int = |key: &str| -> std::result::Result<i64, String> {
        value
            .trim()
            .parse::<i64>()
            .map_err(|_| format!("{key} 非法: {value}"))
    };
    match key {
        "port_range_start" | "port_range_end" => {
            let port: u16 = value
                .trim()
                .parse()
                .map_err(|_| format!("{key} 非法: {value}"))?;
            if port == 0 {
                return Err(format!("{key} 不能为 0"));
            }
        }
        "log_retention_days" => {
            let days = int(key)?;
            if !(1..=3650).contains(&days) {
                return Err("log_retention_days 必须在 1..=3650".to_string());
            }
        }
        "traffic_minute_days" | "traffic_hour_days" | "traffic_day_days" => {
            let days = int(key)?;
            if !(1..=3_650).contains(&days) {
                return Err(format!("{key} 必须在 1..=3650 天"));
            }
        }
        "log_max_rows" => {
            let rows = int(key)?;
            if !(0..=100_000_000).contains(&rows) {
                return Err("log_max_rows 必须在 0..=100000000（0 表示不限制）".to_string());
            }
        }
        "udp_session_idle_secs" => {
            let secs = int(key)?;
            if !(1..=3600).contains(&secs) {
                return Err("udp_session_idle_secs 必须在 1..=3600".to_string());
            }
        }
        "max_udp_sessions_per_tunnel" => {
            let limit = int(key)?;
            if !(1..=65_535).contains(&limit) {
                return Err("max_udp_sessions_per_tunnel 必须在 1..=65535".to_string());
            }
        }
        "max_sessions_per_client" if parse_max_sessions(value).is_none() => {
            return Err(format!(
                "max_sessions_per_client 必须在 1..={} 的整数: {value}",
                frl_proto::msg::MAX_SESSIONS_PER_FAMILY
            ));
        }
        "data_plane" if !matches!(value, "primary_backup" | "round_robin") => {
            return Err(format!(
                "data_plane 取值非法: {value}（可选 primary_backup / round_robin）"
            ));
        }
        // 只认 0/1：写入其它值时数据面与 UI 都只能靠猜（隧道级 log_denied 同理）
        "log_denied_connections" if !matches!(value, "0" | "1") => {
            return Err(format!(
                "log_denied_connections 取值非法: {value}（可选 0 关闭 / 1 开启）"
            ));
        }
        // 定时开关全局暂停：同样只认 0/1，0 = 暂停（默认）/ 1 = 运行（17 册拍板 D6）
        "tunnel_schedule_enabled" if !matches!(value, "0" | "1") => {
            return Err(format!(
                "tunnel_schedule_enabled 取值非法: {value}（可选 0 暂停 / 1 运行）"
            ));
        }
        _ => {}
    }
    Ok(())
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

    /// 公网主机名（管理面展示与接入码命令提示用）
    ///
    /// 只读 DB 设置，缺省退回 loopback；空串 / 纯空白按未设置处理。
    /// 不读任何环境变量：它是普通设置项，来源只能是 DB，快照 / 回滚 / 导出才看得到真实值。
    pub async fn public_host(&self) -> Result<String> {
        if let Some(host) = self.setting("public_host").await? {
            let host = host.trim();
            if !host.is_empty() {
                return Ok(host.to_string());
            }
        }
        Ok("127.0.0.1".to_string())
    }

    pub async fn setting_i64(&self, key: &str, default: i64) -> Result<i64> {
        Ok(self
            .setting(key)
            .await?
            .and_then(|value| value.trim().parse::<i64>().ok())
            .unwrap_or(default))
    }

    /// 每客户端每传输族会话上限：握手直读 DB，未设置取默认，非法值告警回落默认
    ///
    /// 不缓存：管理面 / `frl setting set` 改完下一次握手即生效，不需要跨进程失效通知。
    pub async fn max_sessions_per_client(&self) -> Result<u8> {
        let stored = self.setting(MAX_SESSIONS_KEY).await?;
        if let Some(text) = stored.as_deref()
            && parse_max_sessions(text).is_none()
        {
            tracing::warn!(
                key = MAX_SESSIONS_KEY,
                value = %text,
                "设置值非法，按默认上限处理"
            );
        }
        Ok(max_sessions_effective(stored.as_deref()))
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
    use super::*;
    use crate::store::Store;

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
            "log_denied_connections",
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

    /// 空串 / 纯空白是「恢复默认」的写法：写侧不能拦（清空公网主机名即提交
    /// `public_host: ""`，读侧归一为未设置后回落 `127.0.0.1`，与 `admin_username` 同套路）
    #[test]
    fn public_host_allows_blank_to_reset_default() {
        assert!(super::validate_setting_value("public_host", "ferriline.example.com").is_ok());
        for blank in ["", "   "] {
            assert!(
                super::validate_setting_value("public_host", blank).is_ok(),
                "{blank:?} 应被接受并按未设置处理"
            );
        }
    }

    /// 拒绝入表的开关只认 0/1：写进别的值只能靠猜，且会让数据面与 UI 口径分叉
    #[test]
    fn log_denied_setting_accepts_only_0_or_1() {
        assert!(super::validate_setting_value("log_denied_connections", "0").is_ok());
        assert!(super::validate_setting_value("log_denied_connections", "1").is_ok());
        for bad in ["2", "", "true", "-1"] {
            assert!(
                super::validate_setting_value("log_denied_connections", bad).is_err(),
                "{bad:?} 不该被接受"
            );
        }
    }

    /// 定时开关全局暂停同样只认 0/1（17 册拍板 D6：默认 0 = 升级后定时不跑）
    #[test]
    fn tunnel_schedule_enabled_accepts_only_0_or_1() {
        assert!(super::validate_setting_value("tunnel_schedule_enabled", "0").is_ok());
        assert!(super::validate_setting_value("tunnel_schedule_enabled", "1").is_ok());
        for bad in ["2", "", "true", "-1"] {
            assert!(
                super::validate_setting_value("tunnel_schedule_enabled", bad).is_err(),
                "{bad:?} 不该被接受"
            );
        }
        assert!(super::is_editable_setting("tunnel_schedule_enabled"));
    }

    /// 上限设置项：只接受 1..=16 的整数（拒绝 0 / 17 / 空串 / 非数字）
    #[test]
    fn max_sessions_setting_validation_and_defaults() {
        use super::{
            MAX_SESSIONS_KEY, max_sessions_default_for, max_sessions_effective, parse_max_sessions,
        };
        for ok in ["1", "3", "8", "10", "16", " 12 "] {
            assert!(parse_max_sessions(ok).is_some(), "{ok:?} 应被接受");
            assert!(
                super::validate_setting_value(MAX_SESSIONS_KEY, ok).is_ok(),
                "{ok:?} 应被接受"
            );
        }
        for bad in [
            "0",
            "17",
            "",
            "  ",
            "-1",
            "abc",
            "1.5",
            "999999999999999999999",
        ] {
            assert!(parse_max_sessions(bad).is_none(), "{bad:?} 应被拒绝");
            assert!(
                super::validate_setting_value(MAX_SESSIONS_KEY, bad).is_err(),
                "{bad:?} 应被拒绝"
            );
        }
        // 默认封顶 8 与配置范围 1..=16 独立
        assert_eq!(max_sessions_default_for(0), 1);
        assert_eq!(max_sessions_default_for(1), 1);
        assert_eq!(max_sessions_default_for(4), 4);
        assert_eq!(max_sessions_default_for(8), 8);
        assert_eq!(max_sessions_default_for(16), 8);
        assert_eq!(max_sessions_default_for(64), 8);
        // 生效值：显式合法值优先，未设置/非法值回落默认
        assert_eq!(max_sessions_effective(Some("10")), 10);
        assert_eq!(max_sessions_effective(Some("16")), 16);
        assert_eq!(
            max_sessions_effective(Some("0")),
            super::max_sessions_default()
        );
        assert_eq!(
            max_sessions_effective(Some("junk")),
            super::max_sessions_default()
        );
        assert_eq!(max_sessions_effective(None), super::max_sessions_default());
        assert!(super::is_editable_setting(MAX_SESSIONS_KEY));
    }

    /// 握手直读 DB：未设置取默认、显式值生效、改值下一次读取即变、坏值回落默认
    #[tokio::test]
    async fn max_sessions_per_client_reads_db_without_cache() {
        let dir = std::env::temp_dir().join(format!(
            "frl-settings-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let store = Store::open(&dir).await.expect("打开测试库");
        assert_eq!(
            store.max_sessions_per_client().await.unwrap(),
            super::max_sessions_default()
        );
        store.set_setting(MAX_SESSIONS_KEY, "10").await.unwrap();
        assert_eq!(store.max_sessions_per_client().await.unwrap(), 10);
        store.set_setting(MAX_SESSIONS_KEY, "3").await.unwrap();
        assert_eq!(store.max_sessions_per_client().await.unwrap(), 3);
        store.set_setting(MAX_SESSIONS_KEY, "99").await.unwrap();
        assert_eq!(
            store.max_sessions_per_client().await.unwrap(),
            super::max_sessions_default(),
            "非法值应回落默认"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

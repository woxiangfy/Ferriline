//! 最小化 TOML 配置（ADR-004）。
//!
//! 只保留 `data_dir`、`[admin] bind`、`[security]` 两个硬开关、`[log] level`；
//! 承载、端口区间、策略、限额等一律存 DB，可用环境变量覆盖前四项。

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// 默认配置文件路径
pub const DEFAULT_CONFIG_PATH: &str = "frl.toml";

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// 数据目录：DB、自签证书、后续的导入导出文件都放这里
    pub data_dir: PathBuf,
    pub admin: AdminConfig,
    pub security: SecurityConfig,
    pub log: LogConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AdminConfig {
    /// 管理面监听地址（默认只监听 loopback，不启用 TLS）
    pub bind: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SecurityConfig {
    /// 弱化安全的总开关，只能在 TOML 打开
    pub allow_insecure: bool,
    /// 是否允许明文承载携带 token（默认关闭）
    pub allow_plaintext_token: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LogConfig {
    /// trace | debug | info | warn | error
    pub level: String,
    /// text | json
    pub format: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from("./data"),
            admin: AdminConfig::default(),
            security: SecurityConfig::default(),
            log: LogConfig::default(),
        }
    }
}

impl Default for AdminConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:8080".to_string(),
        }
    }
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: "info".to_string(),
            format: "text".to_string(),
        }
    }
}

impl Config {
    /// 读取配置；文件不存在时使用内置默认值
    pub fn load(path: &Path) -> Result<Self> {
        let mut config = if path.exists() {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("读取配置文件失败: {}", path.display()))?;
            toml::from_str(&text)
                .with_context(|| format!("解析配置文件失败: {}", path.display()))?
        } else {
            tracing::warn!(path = %path.display(), "配置文件不存在，使用默认配置");
            Self::default()
        };
        config.apply_env();
        config.validate()?;
        Ok(config)
    }

    /// 环境变量覆盖（便于容器化部署，不写入 TOML）
    fn apply_env(&mut self) {
        if let Ok(value) = std::env::var("FRL_DATA_DIR") {
            self.data_dir = PathBuf::from(value);
        }
        if let Ok(value) = std::env::var("FRL_ADMIN_BIND") {
            self.admin.bind = value;
        }
        if let Ok(value) = std::env::var("FRL_LOG_LEVEL") {
            self.log.level = value;
        }
        if let Ok(value) = std::env::var("FRL_LOG_FORMAT") {
            self.log.format = value;
        }
        if let Ok(value) = std::env::var("FRL_ALLOW_PLAINTEXT_TOKEN") {
            self.security.allow_plaintext_token = matches!(value.as_str(), "1" | "true" | "yes");
        }
    }

    /// 启动自检
    pub fn validate(&self) -> Result<()> {
        if self.data_dir.as_os_str().is_empty() {
            bail!("data_dir 不能为空");
        }
        let _: SocketAddr =
            self.admin.bind.parse().with_context(|| {
                format!("[admin] bind 不是合法的 host:port: {}", self.admin.bind)
            })?;
        match self.log.level.as_str() {
            "trace" | "debug" | "info" | "warn" | "error" => {}
            other => bail!("[log] level 取值非法: {other}（可选 trace/debug/info/warn/error）"),
        }
        match self.log.format.as_str() {
            "text" | "json" => {}
            other => bail!("[log] format 取值非法: {other}（可选 text/json）"),
        }
        Ok(())
    }

    /// 管理面是否绑定了非 loopback 地址（此时不启用 TLS 会给出告警）
    pub fn admin_bind_is_public(&self) -> bool {
        self.admin
            .bind
            .parse::<SocketAddr>()
            .map(|addr| !addr.ip().is_loopback())
            .unwrap_or(false)
    }

    /// SQLite 文件路径
    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("frl.db")
    }

    /// 自签证书目录
    pub fn tls_dir(&self) -> PathBuf {
        self.data_dir.join("tls")
    }

    /// 供 `--check-config` 打印
    pub fn describe(&self) -> String {
        format!(
            "data_dir = {}\n[admin] bind = {}\n[security] allow_insecure = {}, allow_plaintext_token = {}\n[log] level = {}, format = {}\ndb = {}\ntls_dir = {}",
            self.data_dir.display(),
            self.admin.bind,
            self.security.allow_insecure,
            self.security.allow_plaintext_token,
            self.log.level,
            self.log.format,
            self.db_path().display(),
            self.tls_dir().display(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid() {
        let config = Config::default();
        assert!(config.validate().is_ok());
        assert!(!config.admin_bind_is_public());
    }

    #[test]
    fn reject_bad_toml_fields() {
        let err = toml::from_str::<Config>("data_dir = 1").unwrap_err();
        assert!(err.to_string().contains("data_dir"));
        assert!(toml::from_str::<Config>("unknown_key = true").is_err());
    }

    #[test]
    fn parse_full_file() {
        let text = r#"
data_dir = "/var/lib/frl"
[admin]
bind = "0.0.0.0:8080"
[security]
allow_plaintext_token = true
[log]
level = "debug"
"#;
        let config: Config = toml::from_str(text).unwrap();
        config.validate().unwrap();
        assert!(config.admin_bind_is_public());
        assert!(config.security.allow_plaintext_token);
        assert!(!config.security.allow_insecure);
        assert_eq!(config.log.format, "text");
    }
}

//! 最小化 TOML 配置（ADR-004）。
//!
//! 只保留 `data_dir`、`[admin]`（`bind` / `tls` / `tls_cert` / `tls_key` / `path`）、
//! `[security]` 两个硬开关、`[log]`（`level` / `format`）；
//! 接入点、端口区间、策略、限额等一律存 DB。`data_dir` / `admin.bind` / `log.*` /
//! `allow_plaintext_token` 可用 `FRL_*` 环境变量覆盖。

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// 配置文件名（默认与可执行文件放在同一目录）
pub const DEFAULT_CONFIG_FILE: &str = "frl.toml";

/// 默认配置文件路径：**可执行文件所在目录**下的 `frl.toml`
///
/// 取 exe 目录而不是当前工作目录：Windows 服务的工作目录是 System32、systemd 的
/// 工作目录也不一定是安装目录，只有 exe 目录是确定的。这样把 `frl.exe` 与
/// `frl.toml` 放在一起就能直接运行 / 注册服务，不必每次都写 `--config`。
/// 取不到 exe 路径时退回相对路径 `frl.toml`（与旧行为一致）。
pub fn default_config_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(DEFAULT_CONFIG_FILE)))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_FILE))
}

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
    /// 管理面监听地址（默认只监听 loopback）
    pub bind: String,
    /// 只提供 HTTPS（默认 false：保持现网明文行为）
    ///
    /// 打开后**不再监听明文**——不做 80→443 跳转，避免两套面、两套 Cookie 语义。
    pub tls: bool,
    /// 外部证书（PEM）；与 `tls_key` 必须成对出现
    pub tls_cert: Option<PathBuf>,
    /// 外部私钥（PEM）
    pub tls_key: Option<PathBuf>,
    /// 管理面入口路径：`"auto"`（默认，首启随机生成后固定）| `"/"`（全部路径都在根下）| 显式路径
    ///
    /// 与 `bind` 同属 bootstrap 层：它决定「怎么到达管理面」，不可能由管理面自己下发。
    /// `auto` 生成的值落在 `data_dir/admin.path`（0600），那是**状态**而不是第二个配置源，
    /// 显式路径永远优先。默认值选 `auto` 而不是 `/`：随机前缀几乎没有成本，
    /// 却能让「管理面被扫到」这件事不发生。
    pub path: String,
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
            tls: false,
            tls_cert: None,
            tls_key: None,
            path: "auto".to_string(),
        }
    }
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: frl_service::DEFAULT_LOG_LEVEL.to_string(),
            format: frl_service::DEFAULT_LOG_FORMAT.to_string(),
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
        // 证书必须成对：只给一半的配置在启动时就要报错，而不是等到第一次握手失败
        match (&self.admin.tls_cert, &self.admin.tls_key) {
            (Some(_), None) => bail!("[admin] 配了 tls_cert 却没有 tls_key"),
            (None, Some(_)) => bail!("[admin] 配了 tls_key 却没有 tls_cert"),
            (Some(cert), Some(key)) => {
                if !self.admin.tls {
                    bail!("[admin] 配了 tls_cert/tls_key 但 tls=false：请显式打开 tls");
                }
                if !cert.exists() {
                    bail!("[admin] tls_cert 不存在: {}", cert.display());
                }
                if !key.exists() {
                    bail!("[admin] tls_key 不存在: {}", key.display());
                }
            }
            (None, None) => {}
        }
        if self.admin.path.trim() != "/" && self.admin.path.trim() != "auto" {
            crate::admin_prefix::validate_prefix(&self.admin.path)
                .map_err(|err| anyhow::anyhow!("[admin] path 非法: {err}"))?;
        }
        // 取值集合与客户端共用一份定义（frl-service），避免两个二进制对同一份 TOML 各有一套口径
        frl_service::validate_log_level(&self.log.level)
            .map_err(|err| anyhow::anyhow!("[log] level {err}"))?;
        frl_service::validate_log_format(&self.log.format)
            .map_err(|err| anyhow::anyhow!("[log] format {err}"))?;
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

    /// 管理面自签证书目录（与数据面的 `tls/` 分开：换管理面证书不该影响接入码）
    pub fn admin_tls_dir(&self) -> PathBuf {
        self.data_dir.join("admin_tls")
    }

    /// SQLite 文件路径
    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("frl.db")
    }

    /// 自签证书目录
    pub fn tls_dir(&self) -> PathBuf {
        self.data_dir.join("tls")
    }

    /// GeoIP 库目录（运维放置 `country-v4.csv(.gz)` / `country-v6.csv(.gz)`）
    pub fn geoip_dir(&self) -> PathBuf {
        self.data_dir.join("geoip")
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
        // 默认走随机入口前缀：加固默认打开，而不是让用户记得去打开
        assert_eq!(config.admin.path, "auto");
    }

    #[test]
    fn reject_bad_toml_fields() {
        let err = toml::from_str::<Config>("data_dir = 1").unwrap_err();
        assert!(err.to_string().contains("data_dir"));
        assert!(toml::from_str::<Config>("unknown_key = true").is_err());
    }

    #[test]
    fn example_template_parses() {
        // 仓库根的模板列出全部可用键；它一旦与 Config 字段漂移（多写/少写/拼错），
        // 这里立刻失败，而不是等用户 cp 之后启动才报 deny_unknown_fields。
        let config: Config = toml::from_str(include_str!("../../../frl.toml.example")).unwrap();
        config.validate().unwrap();
    }

    #[test]
    fn ui_key_is_rejected() {
        // 经典单文件页已删除，`[admin] ui` 项也随之移除；旧配置写它即报未知字段
        let err = toml::from_str::<Config>("[admin]\nui = \"sdui\"\n").unwrap_err();
        assert!(err.to_string().contains("ui"), "报错应指向未知字段：{err}");
    }

    #[test]
    fn log_settings_use_shared_validation() {
        // 取值集合只在 frl-service 定义：server 必须整体接受它，并拒绝集合外的值
        for level in frl_service::LOG_LEVELS {
            let config: Config = toml::from_str(&format!("[log]\nlevel = \"{level}\"\n")).unwrap();
            config.validate().unwrap();
        }
        for format in frl_service::LOG_FORMATS {
            let config: Config =
                toml::from_str(&format!("[log]\nformat = \"{format}\"\n")).unwrap();
            config.validate().unwrap();
        }
        let config: Config = toml::from_str("[log]\nlevel = \"verbose\"\n").unwrap();
        let err = config.validate().unwrap_err();
        assert!(
            format!("{err:#}").contains("[log] level 取值非法: verbose"),
            "{err:#}"
        );
        let config: Config = toml::from_str("[log]\nformat = \"yaml\"\n").unwrap();
        let err = config.validate().unwrap_err();
        assert!(
            format!("{err:#}").contains("[log] format 取值非法: yaml"),
            "{err:#}"
        );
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

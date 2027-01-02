//! 客户端配置（`frlc.toml`）：只描述「怎么连服务端」。
//!
//! 隧道、目标端口、策略、限额全部由服务端下发的配置决定，这里**永远**不出现它们：
//! 客户端一旦能写映射，就会出现第二套策略面，与服务端 DB 打架（见 ADR-017）。
//!
//! 定位规则与服务端 `frl.toml` 同一套：`--config` 覆盖，缺省读**可执行文件目录**的
//! `frlc.toml`（不是当前工作目录：Windows 服务的工作目录是 System32，systemd 的
//! `WorkingDirectory` 也不一定是安装目录）；客户端多一层 `FRLC_CONFIG`。文件不存在不算
//! 错误——可能走的是命令行或 `FRL_TOKEN`，真正的「什么都没有」在 [`crate::cli`] 里报错，
//! 且文案会给出三条出路。
//!
//! 配置里的相对路径一律按**配置文件所在目录**解析（`token_file`），不按进程 cwd：
//! 服务模式下 cwd 与安装目录无关，按 cwd 解析会让同一份配置在前台能用、装成服务后失效。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// 默认配置文件名（与可执行文件放在同一目录）
pub const DEFAULT_CONFIG_FILE: &str = "frlc.toml";

/// 指定配置文件路径的环境变量（容器里常用，省一个参数）
pub const CONFIG_ENV: &str = "FRLC_CONFIG";

/// 默认配置文件路径：**可执行文件所在目录**下的 `frlc.toml`
///
/// 取 exe 目录而不是当前工作目录，理由与服务端 `frl.toml` 完全相同：只有 exe 目录
/// 是确定的。取不到 exe 路径时退回相对路径（与旧行为一致）。
pub fn default_config_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(DEFAULT_CONFIG_FILE)))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_FILE))
}

/// 配置文件所在目录（命令执行的默认工作目录：按配置文件位置，不按进程 cwd）
pub fn config_dir(config_path: &Path) -> PathBuf {
    std::path::absolute(config_path)
        .ok()
        .and_then(|path| path.parent().map(|dir| dir.to_path_buf()))
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(|dir| dir.to_path_buf()))
        })
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 配置文件内容
///
/// `deny_unknown_fields`：拼错键立刻启动失败。模板 `frlc.toml.example` 与这里的
/// 字段漂移由单测兜住（`example_template_parses`）。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClientConfig {
    pub log: LogConfig,
    /// 命令通道（ADR-018）：缺省关闭；开启后才执行服务端下发的 argv
    pub commands: CommandsConfig,
    /// 一台服务器一个条目：顺序即启动顺序，彼此独立、互不影响
    pub server: Vec<ServerEntry>,
}

/// `[commands]`：命令执行策略（对本进程连接的所有服务器生效）
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CommandsConfig {
    /// 总开关，缺省 false（关闭时对任何 Command 回 rejected{disabled}）
    pub enabled: bool,
    /// 允许的最大超时（毫秒）；合法 1..=3600000，缺省 300000
    pub max_timeout_ms: u32,
    /// 允许直接执行的 argv[0] 白名单（空 = 不限制，但仍受内置与安全约束）
    pub allow: Vec<String>,
}

impl Default for CommandsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_timeout_ms: frl_proto::msg::MAX_COMMAND_TIMEOUT_MS,
            allow: Vec::new(),
        }
    }
}

impl CommandsConfig {
    fn validate(&self) -> Result<()> {
        if !(1..=3_600_000).contains(&self.max_timeout_ms) {
            bail!(
                "[commands] max_timeout_ms 必须在 1..=3600000（当前 {}）",
                self.max_timeout_ms
            );
        }
        for item in &self.allow {
            if item.is_empty() {
                bail!("[commands] allow 里不能有空字符串");
            }
            if item.contains('\0') {
                bail!("[commands] allow 里不能包含 NUL");
            }
        }
        Ok(())
    }

    /// 某条 `argv[0]` 是否在白名单内：原文精确匹配，或路径的最终文件名精确匹配
    /// （区分大小写；空名单 = 不限制）
    pub fn allows(&self, program: &str) -> bool {
        if self.allow.is_empty() {
            return true;
        }
        let file_name = Path::new(program)
            .file_name()
            .and_then(|name| name.to_str());
        self.allow
            .iter()
            .any(|allowed| allowed == program || file_name == Some(allowed.as_str()))
    }
}

/// 一条服务器配置
///
/// 注意这里**没有** `#[serde(default)]`：缺字段必须能被校验发现（`token` 与
/// `token_file` 都缺、`addresses` 为空都要报错），而不是静默变成默认值。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerEntry {
    /// 日志标识；省略时用接入码里的名称，再不行用「服务器 N」
    pub name: Option<String>,
    /// 接入码 `frl1://...`，或裸 token（调试用，需配 `pin` / `carrier` / `path`）
    pub token: Option<String>,
    /// 从文件读取接入码（推荐：单独 0600 文件，配置文件本身可以 0644）
    ///
    /// 相对路径按**配置文件所在目录**解析（见 [`rebase_token_files`]），不是进程 cwd
    pub token_file: Option<PathBuf>,
    /// 有序故障切换地址：第一个优先，坏了才切下一个；每个元素必须是完整的 `host:port`
    #[serde(default)]
    pub addresses: Vec<String>,
    /// 临时摘除而不删配置
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 每传输族并行会话数（默认 1，范围 `1..=16`）
    ///
    /// 实际每族开 `min(sessions, HelloAck.max_sessions)` 条；服务端上限调到更低时
    /// 多出的槽位等待慢探测收敛，不报错。只有服务端 `data_plane = round_robin` 时
    /// 多会话才叠加吞吐，主备下只是热备。
    #[serde(default = "default_sessions")]
    pub sessions: u32,
    /// 调试用：证书 SPKI 指纹（仅裸 token 可用，接入码已自带）
    pub pin: Option<String>,
    /// 调试用：承载名（仅裸 token 可用，接入码已自带方式集合）
    pub carrier: Option<String>,
    /// 调试用：HTTP 族握手路径（仅裸 token 可用，接入码已自带）
    pub path: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_sessions() -> u32 {
    1
}

/// 日志配置（与服务端 `[log]` 同名同义）
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LogConfig {
    /// trace | debug | info | warn | error
    pub level: String,
    /// text | json
    pub format: String,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: frl_service::DEFAULT_LOG_LEVEL.to_string(),
            format: frl_service::DEFAULT_LOG_FORMAT.to_string(),
        }
    }
}

/// 读取结果：配置本体 + 文件是否真的存在（`--check-config` 要如实报告）
#[derive(Debug, Clone)]
pub struct Loaded {
    pub config: ClientConfig,
    pub existed: bool,
}

/// 读取并校验配置；文件不存在时返回内置默认值（`existed = false`）
///
/// 文件存在但语法 / 字段非法时**直接报错**，不静默忽略：忽略会让人以为配置生效了，
/// 实际跑的是默认值——这是最难查的一类问题。想临时绕开就把文件改名。
pub fn load(path: &Path) -> Result<Loaded> {
    if !path.exists() {
        return Ok(Loaded {
            config: ClientConfig::default(),
            existed: false,
        });
    }
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("读取客户端配置失败: {}", path.display()))?;
    let mut config: ClientConfig = toml::from_str(&text).with_context(|| {
        format!(
            "解析客户端配置失败: {}（这里只放客户端键：log / [[server]]；服务端配置请用 frl.toml）",
            path.display()
        )
    })?;
    rebase_token_files(&mut config, path);
    config.validate()?;
    Ok(Loaded {
        config,
        existed: true,
    })
}

/// 把 `token_file` 的相对路径改写成按**配置文件所在目录**解析的绝对路径
///
/// 相对路径按进程 cwd 解析在这里是陷阱：Windows 服务的 cwd 是 `System32`、systemd 的
/// cwd 是 `/`，同一个 `token_file = "client.token"` 前台能跑、装成服务后读到别处（或读不到），
/// 而报错只有一句「文件不存在」。改成立绝对路径后，`--check-config` 打印的也是真实位置。
fn rebase_token_files(config: &mut ClientConfig, config_path: &Path) {
    let base = std::path::absolute(config_path)
        .ok()
        .and_then(|path| path.parent().map(|dir| dir.to_path_buf()));
    let Some(base) = base else { return };
    for entry in &mut config.server {
        if let Some(file) = entry.token_file.take() {
            entry.token_file = Some(if file.is_relative() {
                base.join(file)
            } else {
                file
            });
        }
    }
}

impl ClientConfig {
    /// 启用的条目及其原始下标（下标只用于「服务器 N」这种兜底名字）
    pub fn enabled(&self) -> impl Iterator<Item = (usize, &ServerEntry)> {
        self.server
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.enabled)
    }

    /// 启动自检：任何一条不合法都在启动阶段报错，而不是等连不上再猜
    pub fn validate(&self) -> Result<()> {
        // 取值集合与服务端共用一份定义（frl-service）
        frl_service::validate_log_level(&self.log.level)
            .map_err(|err| anyhow::anyhow!("[log] level {err}"))?;
        frl_service::validate_log_format(&self.log.format)
            .map_err(|err| anyhow::anyhow!("[log] format {err}"))?;
        self.commands.validate()?;
        for (index, entry) in self.server.iter().enumerate() {
            entry
                .validate(index)
                .with_context(|| format!("[[server]] 第 {} 条", index + 1))?;
        }
        Ok(())
    }

    /// 供 `--check-config` 打印（token 一律掩码；不解析接入码，因此不依赖文件就位）
    pub fn describe(&self) -> String {
        let mut out = String::new();
        if self.server.is_empty() {
            out.push_str("（没有任何 [[server]] 条目）\n");
        }
        for (index, entry) in self.server.iter().enumerate() {
            let source = match (&entry.token, &entry.token_file) {
                (Some(token), _) => format!("token={}", mask_token(token.trim())),
                (None, Some(path)) => format!("token_file={}", path.display()),
                (None, None) => "token=（缺失）".to_string(),
            };
            out.push_str(&format!(
                "[server {}] {}  {}  sessions={}{}\n  地址 {}\n",
                index + 1,
                entry.label(index),
                source,
                entry.sessions,
                if entry.enabled {
                    ""
                } else {
                    "  （enabled = false，已停用）"
                },
                if entry.addresses.is_empty() {
                    "（空）".to_string()
                } else {
                    entry.addresses.join(", ")
                },
            ));
        }
        out.push_str(&format!(
            "[log] level={} format={}\n",
            self.log.level, self.log.format
        ));
        out.push_str(&format!(
            "[commands] enabled={} max_timeout_ms={} allow=[{}]",
            self.commands.enabled,
            self.commands.max_timeout_ms,
            self.commands.allow.join(", ")
        ));
        out
    }
}

impl ServerEntry {
    /// 日志标识：显式 `name` 优先，否则「服务器 N」（接入码里的名称在展开时再兜底）
    pub fn label(&self, index: usize) -> String {
        match self.name.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => name.to_string(),
            _ => format!("服务器 {}", index + 1),
        }
    }

    fn validate(&self, index: usize) -> Result<()> {
        let label = self.label(index);
        match (&self.token, &self.token_file) {
            (Some(_), Some(_)) => {
                bail!("{label}: token 与 token_file 只能写一个（推荐 token_file）")
            }
            (None, None) => bail!("{label}: 缺少 token 或 token_file（两者必填其一）"),
            _ => {}
        }
        if let Some(token) = &self.token
            && token.trim().is_empty()
        {
            bail!("{label}: token 为空");
        }
        if let Some(path) = &self.token_file
            && path.as_os_str().is_empty()
        {
            bail!("{label}: token_file 为空");
        }
        if self.addresses.is_empty() {
            bail!("{label}: addresses 不能为空（至少一个 host:port）");
        }
        let max_sessions = u32::from(frl_proto::msg::MAX_SESSIONS_PER_FAMILY);
        if !(1..=max_sessions).contains(&self.sessions) {
            bail!(
                "{label}: sessions 必须在 1..={max_sessions}（当前 {}）",
                self.sessions
            );
        }
        for addr in &self.addresses {
            validate_addr(addr)
                .with_context(|| format!("{label}: addresses 里的地址非法: {addr}"))?;
        }
        // 接入码已经带了证书指纹、握手路径与方式集合：再写一份必然是「以为覆盖了但没生效」
        if let Some(token) = &self.token
            && token.trim().starts_with(frl_proto::invite::SCHEME)
            && (self.pin.is_some() || self.carrier.is_some() || self.path.is_some())
        {
            bail!(
                "{label}: 接入码里已经带了证书指纹与握手路径，不要再写 pin / carrier / path（三项只用于裸 token 调试）"
            );
        }
        if let Some(carrier) = &self.carrier
            && frl_proto::carrier::get(carrier).is_none()
        {
            bail!("{label}: carrier 未知: {carrier}（见 frl_proto::carrier）");
        }
        Ok(())
    }
}

/// 校验配置文件里的一个地址：必须是完整的 `host:port`
///
/// 命令行 `--server` 支持「只写端口复用前一个 host」的简写（省字），配置文件里
/// **不支持**：同一个概念两套解析语义只会让人写错。写逗号也直接拒绝，让用户拆成多个元素。
fn validate_addr(addr: &str) -> Result<()> {
    let addr = addr.trim();
    if addr.is_empty() {
        bail!("地址为空");
    }
    if addr.contains(',') {
        bail!("不要用逗号分隔，请拆成 addresses 里的多个元素");
    }
    if addr.chars().all(|ch| ch.is_ascii_digit()) {
        bail!("必须写全 host:port（配置文件里没有「复用上一个 host」的简写）");
    }
    split_host_port(addr)?;
    Ok(())
}

/// 校验并拆分 `host:port`（命令行与配置文件共用同一份规则）
pub(crate) fn split_host_port(addr: &str) -> Result<(&str, u16)> {
    let (host, port) = addr
        .rsplit_once(':')
        .with_context(|| format!("地址必须是 host:port: {addr}"))?;
    if host.is_empty() {
        bail!("地址缺少主机名: {addr}");
    }
    let port: u16 = port.parse().with_context(|| format!("端口非法: {addr}"))?;
    Ok((host, port))
}

/// token 掩码：`--check-config` 与安装前自检都要能贴日志、贴工单
pub(crate) fn mask_token(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    if chars.len() <= 16 {
        return "*".repeat(chars.len());
    }
    let head: String = chars[..9].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<ClientConfig> {
        let config: ClientConfig = toml::from_str(text)?;
        config.validate()?;
        Ok(config)
    }

    /// 仓库根的模板列出全部可用键；一旦与结构漂移（多写/少写/拼错），这里立刻失败，
    /// 而不是等用户 `cp` 之后启动才报 `deny_unknown_fields`（与 server 同一条防线）。
    #[test]
    fn example_template_parses() {
        let config: ClientConfig = toml::from_str(include_str!("../../../frlc.toml.example"))
            .expect("frlc.toml.example 必须能被解析");
        config.validate().unwrap();
        assert_eq!(config.enabled().count(), 1, "模板里恰好一条启用的服务器");
    }

    #[test]
    fn minimal_entry_is_valid() {
        let config = parse(
            r#"
[[server]]
token = "frl1://abc"
addresses = ["1.2.3.4:8024"]
"#,
        )
        .unwrap();
        assert_eq!(config.enabled().count(), 1);
        assert_eq!(config.log.level, "info");
        assert_eq!(config.log.format, "text");
    }

    #[test]
    fn log_settings_use_shared_validation() {
        // 取值集合只在 frl-service 定义：client 必须整体接受它，并拒绝集合外的值
        for level in frl_service::LOG_LEVELS {
            parse(&format!("[log]\nlevel = \"{level}\"\n")).unwrap();
        }
        for format in frl_service::LOG_FORMATS {
            parse(&format!("[log]\nformat = \"{format}\"\n")).unwrap();
        }
        let err = parse("[log]\nlevel = \"verbose\"\n").unwrap_err();
        assert!(
            format!("{err:#}").contains("[log] level 取值非法: verbose"),
            "{err:#}"
        );
        let err = parse("[log]\nformat = \"yaml\"\n").unwrap_err();
        assert!(
            format!("{err:#}").contains("[log] format 取值非法: yaml"),
            "{err:#}"
        );
    }

    #[test]
    fn unknown_keys_are_rejected() {
        assert!(parse("unknown_key = true").is_err());
        assert!(
            parse(
                r#"
[[server]]
token = "x"
addresses = ["1.2.3.4:8024"]
tunnels = []
"#
            )
            .is_err(),
            "配置文件不得承载映射定义"
        );
    }

    #[test]
    fn token_and_token_file_are_exclusive() {
        let err = parse(
            r#"
[[server]]
token = "x"
token_file = "/etc/frlc/client.token"
addresses = ["1.2.3.4:8024"]
"#,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("只能写一个"), "{err:#}");
    }

    #[test]
    fn entry_needs_a_token_source() {
        let err = parse(
            r#"
[[server]]
addresses = ["1.2.3.4:8024"]
"#,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("缺少 token"), "{err:#}");
    }

    #[test]
    fn addresses_must_be_full_host_port() {
        // 只写端口：命令行允许（复用前一个 host），配置文件不允许
        let err = parse(
            r#"
[[server]]
token = "x"
addresses = ["8025"]
"#,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("必须写全"), "{err:#}");
        // 逗号：要求拆成多个元素
        let err = parse(
            r#"
[[server]]
token = "x"
addresses = ["1.2.3.4:8024,8025"]
"#,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("拆成"), "{err:#}");
    }

    #[test]
    fn invite_forbids_debug_overrides() {
        let err = parse(
            r#"
[[server]]
token = "frl1://abc"
path = "/ws/x"
addresses = ["1.2.3.4:8024"]
"#,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("不要再写"), "{err:#}");
    }

    #[test]
    fn disabled_entries_are_skipped() {
        let config = parse(
            r#"
[[server]]
token = "a"
addresses = ["1.2.3.4:8024"]
[[server]]
token = "b"
addresses = ["5.6.7.8:8024"]
enabled = false
"#,
        )
        .unwrap();
        assert_eq!(config.server.len(), 2);
        let labels: Vec<String> = config.enabled().map(|(i, e)| e.label(i)).collect();
        assert_eq!(labels, vec!["服务器 1"]);
    }

    #[test]
    fn describe_masks_the_token() {
        let config = parse(
            r#"
[[server]]
name = "home"
token = "frl1://eyJ2IjozLCJ0Ijoic2VjcmV0LXRva2VuLXZhbHVlIn0"
addresses = ["1.2.3.4:8024"]
"#,
        )
        .unwrap();
        let text = config.describe();
        assert!(text.contains("home"), "{text}");
        assert!(
            !text.contains("secret-token-value"),
            "token 必须掩码: {text}"
        );
        assert!(text.contains("…"), "{text}");
    }

    #[test]
    fn mask_keeps_short_tokens_opaque() {
        assert_eq!(mask_token("abc"), "***");
        assert_eq!(mask_token(""), "");
        let masked = mask_token("frl1://0123456789abcdef");
        assert!(masked.starts_with("frl1://01"), "{masked}");
        assert!(masked.ends_with("cdef"), "{masked}");
    }

    /// `token_file` 的相对路径必须按配置文件目录解析，不能按进程 cwd
    ///
    /// 服务模式下 cwd 是 System32 / `/`：按 cwd 解析会让「前台能跑」的配置装成服务后失效。
    #[test]
    fn relative_token_file_is_resolved_against_the_config_dir() {
        let dir = std::env::temp_dir().join(format!("frlc-tokenbase-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("frlc.toml");
        std::fs::write(
            &path,
            r#"
[[server]]
token_file = "client.token"
addresses = ["1.2.3.4:8024"]
"#,
        )
        .unwrap();
        let loaded = load(&path).unwrap();
        let file = loaded.config.server[0].token_file.clone().unwrap();
        assert!(file.is_absolute(), "必须落成绝对路径: {file:?}");
        assert_eq!(file.file_name().unwrap(), "client.token");
        assert_eq!(
            std::fs::canonicalize(file.parent().unwrap()).unwrap(),
            std::fs::canonicalize(&dir).unwrap()
        );
        // 绝对路径原样保留。注意用 TOML 字面量字符串（单引号）：Windows 路径里的反斜杠
        // 在基本字符串里是转义符
        let absolute = std::env::temp_dir().join("elsewhere.token");
        std::fs::write(
            &path,
            format!(
                r#"
[[server]]
token_file = '{}'
addresses = ["1.2.3.4:8024"]
"#,
                absolute.display()
            ),
        )
        .unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(
            loaded.config.server[0].token_file.as_ref().unwrap(),
            &absolute
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn missing_file_is_not_an_error() {
        let path = std::env::temp_dir().join("frlc-config-does-not-exist.toml");
        let loaded = load(&path).unwrap();
        assert!(!loaded.existed);
        assert!(loaded.config.server.is_empty());
        // 空配置本身合法；「一条都没有」由 cli 在装配连接计划时报错
        loaded.config.validate().unwrap();
    }

    /// 多会话配置：缺省 1、合法 1..=16（含 10/16）、越界拒绝；模板已带键
    #[test]
    fn sessions_defaults_and_bounds() {
        let base = |sessions_line: &str| {
            format!(
                r#"
[[server]]
token = "x"
addresses = ["1.2.3.4:8024"]
{sessions_line}
"#
            )
        };
        let config = parse(&base("")).unwrap();
        assert_eq!(config.server[0].sessions, 1, "缺省必须为 1（零行为变化）");
        for ok in [1u32, 2, 8, 10, 16] {
            let config = parse(&base(&format!("sessions = {ok}"))).unwrap();
            assert_eq!(config.server[0].sessions, ok);
        }
        for bad in [0u32, 17, 100] {
            let err = parse(&base(&format!("sessions = {bad}"))).unwrap_err();
            let text = format!("{err:#}");
            assert!(text.contains("sessions 必须在 1..=16"), "{text}");
        }
        assert!(parse(&base("sessions = -1")).is_err());
        assert!(parse(&base("sessions = true")).is_err());
    }

    #[test]
    fn describe_reports_sessions() {
        let config = parse(
            r#"
[[server]]
name = "home"
token = "frl1://eyJ2IjozLCJ0Ijoic2VjcmV0LXRva2VuLXZhbHVlIn0"
addresses = ["1.2.3.4:8024"]
sessions = 4
"#,
        )
        .unwrap();
        let text = config.describe();
        assert!(text.contains("sessions=4"), "{text}");
    }

    #[test]
    fn commands_defaults_to_disabled_and_parses_policy() {
        let config = parse("").unwrap();
        assert!(!config.commands.enabled);
        assert_eq!(
            config.commands.max_timeout_ms,
            frl_proto::msg::MAX_COMMAND_TIMEOUT_MS
        );
        assert!(config.commands.allow.is_empty());
        assert!(config.describe().contains("[commands] enabled=false"));

        let config = parse(
            r#"
[commands]
enabled = true
max_timeout_ms = 1500
allow = ["/usr/bin/echo", "printf"]
"#,
        )
        .unwrap();
        assert!(config.commands.enabled);
        assert_eq!(config.commands.max_timeout_ms, 1500);
        assert!(config.commands.allows("/usr/bin/echo"));
        assert!(!config.commands.allows("/bin/echo"));
        assert!(config.commands.allows("printf"));
        assert!(config.commands.allows("/bin/printf"));
        assert!(!config.commands.allows("/bin/ECHO"));
        assert!(!config.commands.allows("/bin/cat"));
        assert!(config.describe().contains("[commands] enabled=true"));
    }

    #[test]
    fn commands_bounds_are_validated() {
        assert!(parse("[commands]\nmax_timeout_ms = 0\n").is_err());
        assert!(parse("[commands]\nmax_timeout_ms = 3600001\n").is_err());
        assert!(parse("[commands]\nmax_timeout_ms = 3600000\n").is_ok());
        assert!(parse("[commands]\nmax_timeout_ms = 1\n").is_ok());
        assert!(parse("[commands]\nallow = [\"\"]\n").is_err());
        assert!(parse("[commands]\nunknown = 1\n").is_err());
        // 空白名单 = 不限制
        let open = parse("[commands]\nallow = []\n").unwrap();
        assert!(open.commands.allows("anything"));
    }
}

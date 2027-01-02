//! 命令行入口与连接计划解析。
//!
//! 这里做三件事：把「一台服务器」抽象成来源无关的 [`ServerSpec`]（命令行 / 环境变量 /
//! `frlc.toml` 三种来源），把 `ServerSpec` 展开成「有序候选地址 + 每个地址上的传输族」，
//! 以及按生效配置初始化日志。**运行时行为**（重连、退避、地址切换）在 [`crate::supervisor`]，
//! 两者互不依赖，便于分别测试。
//!
//! 来源选择是**整块**的（[`plan_specs`]）：只要接入码来自命令行或 `FRL_TOKEN`，就完全
//! 忽略 `frlc.toml` 里的 `[[server]]`。逐字段合并会造出「token 来自 A、地址来自 B」这种
//! 组合，排障成本远高于在命令行里多打一个参数。

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use crate::config::{self, ClientConfig};
use crate::session::{SessionConfig, Target};

/// `--version` 输出：`frlc <版本> (<短 commit>)`，commit 由 `build.rs` 编入
pub(crate) const VERSION: &str =
    concat!(env!("CARGO_PKG_VERSION"), " (", env!("FRL_GIT_COMMIT"), ")");

#[derive(Debug, Parser)]
#[command(
    name = "frlc",
    version = VERSION,
    about = "ferriline 客户端：读 frlc.toml 或命令行参数，出站连接到服务端",
    after_help = "零参数启动：把 frlc.toml 放在 frlc 可执行文件旁边（模板见 frlc.toml.example）。\n临时调试仍可用命令行：frlc --token \"frl1://...\" --server 1.2.3.4:8024"
)]
pub(crate) struct Cli {
    /// 配置文件路径（默认：可执行文件所在目录的 frlc.toml；也读 FRLC_CONFIG）
    #[arg(long, global = true)]
    pub(crate) config: Option<PathBuf>,

    /// 只做配置与自检，不建立连接（不打印 token 原文）
    #[arg(long)]
    pub(crate) check_config: bool,

    /// 接入码 `frl1://...`，可重复（每个对应一台服务器）；也可用环境变量 FRL_TOKEN
    ///
    /// 裸 token 走 base64url，可能以 `-` 开头；不允许 hyphen 会被当成命令行开关而报
    /// 「unexpected argument」。调试路径本来就要贴 token，这里直接放开。
    #[arg(long, allow_hyphen_values = true)]
    token: Vec<String>,

    /// 从文件读取接入码（单条，配合单个 --server）
    #[arg(long)]
    token_file: Option<PathBuf>,

    /// 服务端地址 `host:port`；同一台服务器可用逗号给多个候选地址
    ///
    /// `--server 1.2.3.4:8024,8443`（后续只写端口则复用前一个 host）。客户端只用第一个，
    /// 故障时才切下一个；多台服务器时重复 `--token` 一一配对。
    #[arg(long)]
    server: Vec<String>,

    /// 调试用：服务端证书 SPKI 指纹 `sha256:...`（裸 token 模式）
    #[arg(long)]
    pin: Option<String>,

    /// 调试用：承载（tls / wss / httpupgrade / quic / ws / tcp，裸 token 模式）
    #[arg(long, default_value = "tls")]
    carrier: String,

    /// 调试用：wss/ws/httpupgrade 的握手路径（裸 token 模式）
    #[arg(long)]
    path: Option<String>,

    /// 日志级别：trace | debug | info | warn | error（省略时取 frlc.toml 的 [log] level）
    #[arg(long, value_name = "LEVEL")]
    log_level: Option<String>,

    /// 日志格式：text | json（省略时取 frlc.toml 的 [log] format）
    #[arg(long, value_name = "FORMAT")]
    log_format: Option<String>,

    /// 由 Windows 服务控制器拉起时使用（`service install` 会写进服务命令行）
    #[arg(long, hide = true)]
    pub(crate) run_as_service: bool,

    #[command(subcommand)]
    pub(crate) command: Option<Command>,
}

impl Cli {
    /// 生效的配置文件路径：`--config` → `FRLC_CONFIG` → 可执行文件目录的 `frlc.toml`
    pub(crate) fn config_path(&self) -> PathBuf {
        self.config
            .clone()
            .or_else(|| std::env::var_os(config::CONFIG_ENV).map(PathBuf::from))
            .unwrap_or_else(config::default_config_path)
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// 系统服务：注册 / 卸载 / 启停 / 状态（Windows SCM 与 Linux systemd 同一套命令）
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub(crate) enum ServiceAction {
    /// 注册为系统服务（读配置文件；已存在时原地更新启动参数，不删除重建）
    Install {
        /// 启动类型：auto | manual | disabled（首次安装默认 auto；已安装时不指定则保持现状）
        #[arg(long, value_parser = ["auto", "manual", "disabled"])]
        start_type: Option<String>,
    },
    /// 卸载服务（先停止再删除）
    Uninstall,
    /// 启动服务
    Start,
    /// 停止服务
    Stop,
    /// 重启服务
    Restart,
    /// 查看服务状态与启动类型
    Status,
}

/// 接入码的来源：内联字符串，或指向一个文件（文件里只放一条码）
#[derive(Debug, Clone)]
pub(crate) enum TokenSource {
    Inline(String),
    File(PathBuf),
}

impl TokenSource {
    /// 取出 token 原文：文件在展开连接计划时才读，`--check-config` 因此能只做结构自检
    fn read(&self) -> Result<String> {
        match self {
            Self::Inline(token) => Ok(token.clone()),
            Self::File(path) => {
                let text = std::fs::read_to_string(path).with_context(|| {
                    format!(
                        "读取接入码文件失败: {}（服务会持续重试，直到文件就位）",
                        path.display()
                    )
                })?;
                let text = text.trim().to_string();
                if text.is_empty() {
                    bail!("接入码文件为空: {}", path.display());
                }
                Ok(text)
            }
        }
    }
}

/// 一条服务器：来源无关的连接描述（命令行 / `FRL_TOKEN` / `frlc.toml` 都归一到它）
#[derive(Debug)]
pub(crate) struct ServerSpec {
    /// 日志标识（配置文件里的 `name`；命令行来源为 None）
    pub(crate) label: Option<String>,
    /// 在配置文件里的原始下标：`enabled = false` 的条目会被跳过，用它保住
    /// `--check-config` 与 `service install` 打印的「服务器 N」编号一致（命令行来源为 None）
    pub(crate) index: Option<usize>,
    pub(crate) token: TokenSource,
    /// 有序候选地址：同一时刻只用第一个可用的，故障才切下一个
    pub(crate) addresses: Vec<String>,
    pub(crate) pin: Option<String>,
    pub(crate) carrier: String,
    pub(crate) path: Option<String>,
    /// 每传输族并行会话数（1..=16）；命令行 / 环境变量来源恒 1，配置文件来源透传
    pub(crate) sessions: u32,
    /// `[commands]` 策略（顶层配置，对所有服务器生效）
    pub(crate) commands: config::CommandsConfig,
    /// 命令执行默认工作目录（配置文件所在目录）
    pub(crate) work_dir: PathBuf,
}

impl ServerSpec {
    /// 自检输出里的标签：配置里的 name 优先，否则按序号称呼
    fn name_hint(&self, index: usize) -> String {
        match self.label.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => name.to_string(),
            _ => format!("服务器 {}", self.index.unwrap_or(index) + 1),
        }
    }
}

/// 本次连接信息的来源：自检要如实报告「到底用了哪一份」
#[derive(Debug, Clone)]
pub(crate) enum Origin {
    CommandLine,
    Environment,
    File(PathBuf),
}

impl Origin {
    pub(crate) fn label(&self) -> String {
        match self {
            Self::CommandLine => {
                "命令行（--token / --server，已忽略 frlc.toml 的 [[server]]）".to_string()
            }
            Self::Environment => "环境变量 FRL_TOKEN（已忽略 frlc.toml 的 [[server]]）".to_string(),
            Self::File(path) => format!("配置文件 {}", path.display()),
        }
    }
}

/// 一个服务端（一条码）的连接计划
#[derive(Debug)]
pub(crate) struct ServerPlan {
    pub(crate) config: SessionConfig,
    /// 有序候选地址：同一时刻只用第一个可用的，故障才切下一个
    pub(crate) addresses: Vec<AddressPlan>,
    /// 日志标识：配置文件里的 name、接入码里的名称，或「裸 token」
    pub(crate) label: String,
    /// 每传输族并行会话数（1..=16；命令行来源恒 1）
    pub(crate) sessions: u32,
}

/// 一个地址上的连接方式：按传输族分组，族内按接入码顺序尝试，族间并行
#[derive(Debug)]
pub(crate) struct AddressPlan {
    pub(crate) addr: String,
    /// 每个元素是一组候选（同一传输族）
    pub(crate) families: Vec<Vec<Target>>,
}

/// 解析全部服务器的连接计划
pub(crate) fn resolve(cli: &Cli, config: &ClientConfig) -> Result<Vec<ServerPlan>> {
    let (_, specs) = plan_specs(cli, config)?;
    specs.iter().map(build_plan).collect()
}

/// 选出本次生效的全部服务器（整块来源选择，见模块注释）
pub(crate) fn plan_specs(cli: &Cli, config: &ClientConfig) -> Result<(Origin, Vec<ServerSpec>)> {
    let (origin, tokens) = cli_tokens(cli);
    if !tokens.is_empty() {
        if cli.server.is_empty() {
            bail!(
                "缺少服务端地址：接入码来自{}，请同时给 --server host:port（多个候选地址用逗号分隔）；\
                 也可以把整条连接信息写进 frlc.toml 后不带任何参数启动",
                origin.label()
            );
        }
        return Ok((origin, pair(tokens, cli, config)?));
    }
    // 接入码不在命令行 / 环境变量里：此时只给 --server 没有任何东西可以配对
    if !cli.server.is_empty() {
        bail!(
            "给了 --server 但没有接入码来源：frlc.toml 里的服务器不会与单个 --server 配对。\
             要么同时给 --token，要么直接改 frlc.toml 里对应条目的 addresses"
        );
    }

    let path = cli.config_path();
    let specs: Vec<ServerSpec> = config
        .enabled()
        .map(|(index, entry)| ServerSpec {
            label: Some(entry.name.clone().unwrap_or_default()),
            index: Some(index),
            token: match (&entry.token, &entry.token_file) {
                (Some(token), _) => TokenSource::Inline(token.trim().to_string()),
                (None, Some(file)) => TokenSource::File(file.clone()),
                // config::ServerEntry::validate 已经挡掉，这里只是让类型完备
                (None, None) => TokenSource::Inline(String::new()),
            },
            addresses: entry.addresses.clone(),
            pin: entry.pin.clone(),
            carrier: entry.carrier.clone().unwrap_or_else(|| "tls".to_string()),
            path: entry.path.clone(),
            sessions: entry.sessions,
            commands: config.commands.clone(),
            work_dir: config::config_dir(&path),
        })
        .collect();
    if specs.is_empty() {
        bail!(
            "没有可用的服务器：{}里没有启用的 [[server]] 条目。\
             写一份配置（模板见 frlc.toml.example），或用 --token/--server 直接在命令行给",
            if path.exists() {
                format!("配置文件 {} ", path.display())
            } else {
                format!("配置文件 {}（不存在）", path.display())
            }
        );
    }
    Ok((Origin::File(path), specs))
}

/// 命令行 / 环境变量里的接入码（`--token` → `--token-file` → `FRL_TOKEN`）
fn cli_tokens(cli: &Cli) -> (Origin, Vec<TokenSource>) {
    let inline: Vec<TokenSource> = cli
        .token
        .iter()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(TokenSource::Inline)
        .collect();
    if !inline.is_empty() {
        return (Origin::CommandLine, inline);
    }
    if let Some(path) = &cli.token_file {
        return (Origin::CommandLine, vec![TokenSource::File(path.clone())]);
    }
    match std::env::var("FRL_TOKEN") {
        Ok(value) if !value.trim().is_empty() => (
            Origin::Environment,
            vec![TokenSource::Inline(value.trim().to_string())],
        ),
        _ => (Origin::CommandLine, Vec::new()),
    }
}

/// 把接入码与 `--server` 一一配对：一条码一台服务器，同一参数里的逗号是候选地址
fn pair(tokens: Vec<TokenSource>, cli: &Cli, config: &ClientConfig) -> Result<Vec<ServerSpec>> {
    let groups: Vec<Vec<String>> = if tokens.len() == 1 {
        // 单条码：所有 --server（含逗号展平）都属于同一台服务器
        vec![parse_servers(&cli.server)?]
    } else {
        if cli.server.len() != tokens.len() {
            bail!(
                "--token 与 --server 数量不一致：{} 条接入码，{} 个地址参数（多个服务器请按顺序一一配对）",
                tokens.len(),
                cli.server.len()
            );
        }
        cli.server
            .iter()
            .map(|value| parse_servers(std::slice::from_ref(value)))
            .collect::<Result<Vec<_>>>()?
    };
    Ok(tokens
        .into_iter()
        .zip(groups)
        .map(|(token, addresses)| ServerSpec {
            label: None,
            index: None,
            token,
            addresses,
            pin: cli.pin.clone(),
            carrier: cli.carrier.clone(),
            path: cli.path.clone(),
            // 命令行 / 环境变量来源不提供会话数开关：恒 1（要 N 条写 frlc.toml）
            sessions: 1,
            commands: config.commands.clone(),
            work_dir: config::config_dir(&cli.config_path()),
        })
        .collect())
}

/// 解析 `--server`：支持逗号分隔，以及「只写端口复用前一个 host」
///
/// 这只是命令行的省字技巧；`frlc.toml` 里的 `addresses` 必须写全 `host:port`
/// （见 [`crate::config::ServerEntry`] 的校验）。
fn parse_servers(values: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut host: Option<String> = None;
    for value in values {
        for item in value.split(',') {
            let item = item.trim();
            if item.is_empty() {
                continue;
            }
            let addr = if item.chars().all(|ch| ch.is_ascii_digit()) {
                let host = host
                    .as_deref()
                    .context("地址列表的第一个必须是 host:port，不能只写端口")?;
                format!("{host}:{item}")
            } else {
                item.to_string()
            };
            let (parsed_host, _) = config::split_host_port(&addr)?;
            host = Some(parsed_host.to_string());
            out.push(addr);
        }
    }
    if out.is_empty() {
        bail!("--server 地址为空");
    }
    Ok(out)
}

/// 按传输族把方式列表展开成地址计划
fn families_for(methods: &[String], path: &Option<String>, addr: &str) -> Vec<Vec<Target>> {
    let mut families = Vec::new();
    // tcp 族在前、udp 族在后；族内保持接入码给出的方式顺序
    for udp in [false, true] {
        let targets: Vec<Target> = methods
            .iter()
            .filter(|name| frl_proto::carrier::is_udp(name) == udp)
            .map(|carrier| Target {
                carrier: carrier.clone(),
                addr: addr.to_string(),
                path: path.clone(),
            })
            .collect();
        if !targets.is_empty() {
            families.push(targets);
        }
    }
    families
}

/// 把一个 [`ServerSpec`] 展开成连接计划
fn build_plan(spec: &ServerSpec) -> Result<ServerPlan> {
    let token = spec.token.read()?;
    if token.starts_with(frl_proto::invite::SCHEME) {
        let invite = frl_proto::invite::Invite::parse(&token)
            .context("接入码格式非法（请向服务端重新索取）")?;
        let pin = invite.pin_bytes().context("接入码中的证书指纹非法")?;
        let methods = frl_proto::carrier::normalize(&invite.methods);
        if methods.is_empty() {
            bail!("接入码里没有可用的连接方式（方式列表为空或均未实现）");
        }
        let path = Some(invite.path.clone());
        let addresses = spec
            .addresses
            .iter()
            .map(|addr| AddressPlan {
                families: families_for(&methods, &path, addr),
                addr: addr.clone(),
            })
            .collect();
        let label = spec
            .label
            .clone()
            .filter(|name| !name.trim().is_empty())
            .or_else(|| invite.name.clone())
            .unwrap_or_else(|| "接入码".to_string());
        return Ok(ServerPlan {
            config: SessionConfig {
                token: invite.token.clone(),
                pin: Some(pin),
                name: invite.name.clone(),
                commands: spec.commands.clone(),
                work_dir: spec.work_dir.clone(),
            },
            addresses,
            label,
            sessions: spec.sessions,
        });
    }

    // 调试模式：裸 token + pin / carrier / path
    let pin = match spec.pin.as_deref() {
        Some(text) => Some(frl_proto::invite::parse_pin(text).context("证书指纹格式非法")?),
        None => None,
    };
    if spec.carrier == "tls" && pin.is_none() {
        bail!(
            "tls 承载必须提供证书指纹 sha256:...（命令行 --pin 或配置里的 pin；也可以直接用接入码启动）"
        );
    }
    // ws 族必须显式给握手路径：历史固定路径 `/__frl/bridge` 本身就是指纹，早已不再使用
    if matches!(spec.carrier.as_str(), "ws" | "wss" | "httpupgrade") && spec.path.is_none() {
        bail!(
            "{} 承载必须提供握手路径（命令行 --path 或配置里的 path；路径随接入码下发）",
            spec.carrier
        );
    }
    let methods = vec![spec.carrier.clone()];
    let addresses = spec
        .addresses
        .iter()
        .map(|addr| AddressPlan {
            families: families_for(&methods, &spec.path, addr),
            addr: addr.clone(),
        })
        .collect();
    Ok(ServerPlan {
        config: SessionConfig {
            token,
            pin,
            name: None,
            commands: spec.commands.clone(),
            work_dir: spec.work_dir.clone(),
        },
        addresses,
        label: spec
            .label
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| "裸 token".to_string()),
        sessions: spec.sessions,
    })
}

/// 一个地址上的承载展开，供 `--check-config` / 安装前自检打印
pub(crate) fn describe_families(address: &AddressPlan) -> String {
    address
        .families
        .iter()
        .map(|family| {
            let names: Vec<&str> = family
                .iter()
                .map(|target| target.carrier.as_str())
                .collect();
            let udp = family
                .first()
                .is_some_and(|target| frl_proto::carrier::is_udp(&target.carrier));
            format!("{}[{}]", if udp { "udp" } else { "tcp" }, names.join(", "))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// 生效的日志级别与格式：命令行按字段覆盖配置文件
///
/// 取值写错直接报错而不是静默退回 info——静默退回会让人以为过滤没生效。
pub(crate) fn effective_log(cli: &Cli, config: &ClientConfig) -> Result<(String, String)> {
    let level = cli
        .log_level
        .clone()
        .unwrap_or_else(|| config.log.level.clone());
    let format = cli
        .log_format
        .clone()
        .unwrap_or_else(|| config.log.format.clone());
    // 与配置校验同一个取值集合（frl-service），只是错误前缀指向命令行来源
    frl_service::validate_log_level(&level).map_err(|err| anyhow::anyhow!("--log-level {err}"))?;
    frl_service::validate_log_format(&format)
        .map_err(|err| anyhow::anyhow!("--log-format {err}"))?;
    Ok((level, format))
}

/// `--check-config`：把「实际会怎么连」摊开，一个字节都不发出去
///
/// 比服务端那份多一层价值：接入码解析出来的承载集合平时只能从启动日志看到一半
/// （只打印第一个地址），这里把每个地址的 `tcp[...] udp[...]` 全列出来。
pub(crate) fn check_config(cli: &Cli, loaded: &config::Loaded) -> Result<()> {
    let path = cli.config_path();
    println!(
        "配置文件: {}{}",
        path.display(),
        if loaded.existed {
            ""
        } else {
            "（不存在）"
        }
    );
    let (origin, specs) = plan_specs(cli, &loaded.config)?;
    println!("连接来源: {}", origin.label());
    for (index, spec) in specs.iter().enumerate() {
        let token = match &spec.token {
            TokenSource::Inline(token) => format!("token={}", config::mask_token(token)),
            TokenSource::File(path) => format!("token_file={}", path.display()),
        };
        println!(
            "[server {}] {}  {}  sessions={}",
            index + 1,
            spec.name_hint(index),
            token,
            spec.sessions
        );
        println!("  地址 {}", spec.addresses.join(", "));
        // 接入码文件可能还没就位（先装服务、后放凭据）：只告警，不算配置非法
        match build_plan(spec) {
            Ok(plan) => {
                for address in &plan.addresses {
                    println!("  {} → {}", address.addr, describe_families(address));
                }
            }
            Err(err) => println!("  [WARNING] 暂时无法展开承载（配置结构本身合法）: {err:#}"),
        }
    }
    let (level, format) = effective_log(cli, &loaded.config)?;
    println!("[log] level={level} format={format}");
    println!(
        "[commands] enabled={} max_timeout_ms={} allow=[{}]",
        loaded.config.commands.enabled,
        loaded.config.commands.max_timeout_ms,
        loaded.config.commands.allow.join(", ")
    );
    println!("配置检查通过");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use frl_proto::invite::{Invite, format_pin};

    fn cli_parts(tokens: Vec<&str>, servers: Vec<&str>) -> Cli {
        Cli {
            config: None,
            check_config: false,
            token: tokens.into_iter().map(str::to_string).collect(),
            token_file: None,
            server: servers.into_iter().map(str::to_string).collect(),
            pin: None,
            carrier: "tls".into(),
            path: None,
            log_level: None,
            log_format: None,
            run_as_service: false,
            command: None,
        }
    }

    fn empty_config() -> ClientConfig {
        ClientConfig::default()
    }

    fn invite_code(token: &str, methods: &[&str]) -> String {
        Invite::new(
            token,
            "/ws/server",
            methods.iter().map(|name| name.to_string()).collect(),
            format_pin(&[1u8; 32]),
        )
        .encode()
    }

    fn spec(token: &str, addresses: &[&str]) -> ServerSpec {
        ServerSpec {
            label: None,
            index: None,
            token: TokenSource::Inline(token.to_string()),
            addresses: addresses.iter().map(|addr| addr.to_string()).collect(),
            pin: None,
            carrier: "tls".into(),
            path: None,
            sessions: 1,
            commands: config::CommandsConfig::default(),
            work_dir: std::env::temp_dir(),
        }
    }

    #[test]
    fn effective_log_overrides_and_uses_shared_validation() {
        let cli = cli_parts(vec![], vec![]);
        assert_eq!(
            effective_log(&cli, &empty_config()).unwrap(),
            ("info".to_string(), "text".to_string())
        );

        let mut cli = cli_parts(vec![], vec![]);
        cli.log_level = Some("debug".into());
        cli.log_format = Some("json".into());
        assert_eq!(
            effective_log(&cli, &empty_config()).unwrap(),
            ("debug".to_string(), "json".to_string())
        );

        // 命令行覆盖值非法 → 报错文案指向参数来源
        let mut cli = cli_parts(vec![], vec![]);
        cli.log_level = Some("verbose".into());
        let err = effective_log(&cli, &empty_config()).unwrap_err();
        assert!(
            format!("{err:#}").contains("--log-level 取值非法: verbose"),
            "{err:#}"
        );
        let mut cli = cli_parts(vec![], vec![]);
        cli.log_format = Some("yaml".into());
        let err = effective_log(&cli, &empty_config()).unwrap_err();
        assert!(
            format!("{err:#}").contains("--log-format 取值非法: yaml"),
            "{err:#}"
        );

        // 配置文件里的非法值同样被拦住（即使命令行没有覆盖）
        let mut config = empty_config();
        config.log.format = "yaml".into();
        let err = effective_log(&cli_parts(vec![], vec![]), &config).unwrap_err();
        assert!(
            format!("{err:#}").contains("--log-format 取值非法: yaml"),
            "{err:#}"
        );
    }

    #[test]
    fn parse_servers_supports_port_shorthand() {
        let list = parse_servers(&["1.2.3.4:8024,8025,6.7.8.9:8443".to_string()]).unwrap();
        assert_eq!(list, vec!["1.2.3.4:8024", "1.2.3.4:8025", "6.7.8.9:8443"]);
        let ipv6 = parse_servers(&["[::1]:8024,8025".to_string()]).unwrap();
        assert_eq!(ipv6, vec!["[::1]:8024", "[::1]:8025"]);
    }

    #[test]
    fn parse_servers_rejects_bare_port_first() {
        assert!(parse_servers(&["8025".to_string()]).is_err());
    }

    #[test]
    fn invite_expands_into_tcp_and_udp_families() {
        let code = invite_code("tok", &["wss", "httpupgrade", "quic"]);
        let plan = build_plan(&spec(&code, &["1.2.3.4:8024"])).unwrap();
        assert_eq!(plan.addresses.len(), 1);
        let address = &plan.addresses[0];
        assert_eq!(address.addr, "1.2.3.4:8024");
        assert_eq!(address.families.len(), 2);
        let tcp: Vec<&str> = address.families[0]
            .iter()
            .map(|target| target.carrier.as_str())
            .collect();
        assert_eq!(tcp, vec!["wss", "httpupgrade"]);
        let udp: Vec<&str> = address.families[1]
            .iter()
            .map(|target| target.carrier.as_str())
            .collect();
        assert_eq!(udp, vec!["quic"]);
        assert_eq!(address.families[0][0].path.as_deref(), Some("/ws/server"));
        assert_eq!(plan.config.token, "tok");
        assert_eq!(plan.label, "接入码");
    }

    #[test]
    fn addresses_are_ordered_failover_candidates() {
        let code = invite_code("tok", &["wss", "quic"]);
        let plan = build_plan(&spec(&code, &["1.2.3.4:8024", "1.2.3.4:8443"])).unwrap();
        // 两个地址共用同一份方式/路径，只是地址不同
        assert_eq!(plan.addresses.len(), 2);
        assert_eq!(plan.addresses[0].addr, "1.2.3.4:8024");
        assert_eq!(plan.addresses[1].addr, "1.2.3.4:8443");
        for address in &plan.addresses {
            assert_eq!(address.families.len(), 2);
            assert_eq!(address.families[0][0].carrier, "wss");
            assert_eq!(address.families[1][0].carrier, "quic");
            assert_eq!(address.families[0][0].path.as_deref(), Some("/ws/server"));
        }
    }

    /// 配置文件里的 `name` 优先于接入码里的名称：运维按机器的叫法排障
    #[test]
    fn config_label_wins_over_invite_name() {
        let mut invite = Invite::new(
            "tok",
            "/ws/server",
            vec!["wss".to_string()],
            format_pin(&[1u8; 32]),
        );
        invite.name = Some("invite-name".to_string());
        let code = invite.encode();
        let labelled = ServerSpec {
            label: Some("home-nas".into()),
            ..spec(&code, &["1.2.3.4:8024"])
        };
        assert_eq!(build_plan(&labelled).unwrap().label, "home-nas");
        // 没有配置名时退回接入码里的名称
        let plain = spec(&code, &["1.2.3.4:8024"]);
        assert_eq!(build_plan(&plain).unwrap().label, "invite-name");
    }

    #[test]
    fn debug_mode_uses_single_carrier_and_path() {
        let mut spec = spec("raw-token", &["1.2.3.4:8024"]);
        spec.pin = Some(format_pin(&[2u8; 32]));
        spec.carrier = "tls".into();
        spec.path = Some("/ws/debug".into());
        let plan = build_plan(&spec).unwrap();
        assert_eq!(plan.addresses.len(), 1);
        assert_eq!(plan.addresses[0].families.len(), 1, "调试模式只展开一个族");
        let target = &plan.addresses[0].families[0][0];
        assert_eq!(target.carrier, "tls");
        assert_eq!(target.addr, "1.2.3.4:8024");
        assert_eq!(target.path.as_deref(), Some("/ws/debug"));
        assert_eq!(plan.config.token, "raw-token");
        assert_eq!(plan.label, "裸 token");
    }

    #[test]
    fn debug_mode_requires_pin_for_tls() {
        assert!(build_plan(&spec("raw-token", &["1.2.3.4:8024"])).is_err());
    }

    /// 回归：裸 token + ws 族必须显式给路径
    ///
    /// 历史固定路径 `/__frl/bridge` 本身就是指纹，ADR-016 起不再作为兜底；没有路径时
    /// 必须在启动阶段报错，而不是连上去才被握手拒绝。
    #[test]
    fn debug_mode_requires_path_for_http_carriers() {
        for carrier in ["ws", "wss", "httpupgrade"] {
            let mut spec = spec("raw-token", &["1.2.3.4:8024"]);
            spec.pin = Some(format_pin(&[2u8; 32]));
            spec.carrier = carrier.into();
            let err = build_plan(&spec).unwrap_err();
            assert!(err.to_string().contains("握手路径"), "{carrier}: {err}");
        }
        // 不走 HTTP 升级的方式不需要路径
        for carrier in ["tls", "quic", "tcp"] {
            let mut spec = spec("raw-token", &["1.2.3.4:8024"]);
            spec.pin = Some(format_pin(&[2u8; 32]));
            spec.carrier = carrier.into();
            assert!(build_plan(&spec).is_ok(), "{carrier} 不该要求握手路径");
        }
    }

    #[test]
    fn multiple_tokens_pair_with_servers_in_order() {
        let a = invite_code("a", &["wss"]);
        let b = invite_code("b", &["wss"]);
        let plans = resolve(
            &cli_parts(vec![&a, &b], vec!["1.1.1.1:8024,8025", "2.2.2.2:8443"]),
            &empty_config(),
        )
        .unwrap();
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[0].config.token, "a");
        assert_eq!(plans[0].addresses.len(), 2);
        assert_eq!(plans[0].addresses[0].addr, "1.1.1.1:8024");
        assert_eq!(plans[0].addresses[1].addr, "1.1.1.1:8025");
        assert_eq!(plans[1].config.token, "b");
        assert_eq!(plans[1].addresses.len(), 1);
        assert_eq!(plans[1].addresses[0].addr, "2.2.2.2:8443");
    }

    #[test]
    fn token_server_count_mismatch_is_rejected() {
        let a = invite_code("a", &["wss"]);
        let b = invite_code("b", &["wss"]);
        let err = resolve(
            &cli_parts(vec![&a, &b], vec!["1.1.1.1:8024"]),
            &empty_config(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("数量不一致"));
    }

    // ---- 配置来源 ----

    fn file_config() -> ClientConfig {
        let code = invite_code("from-file", &["wss", "quic"]);
        toml::from_str(&format!(
            r#"
[log]
level = "debug"

[[server]]
name = "home-nas"
token = "{code}"
addresses = ["203.0.113.5:8024", "198.51.100.7:8443"]

[[server]]
name = "off"
token = "x"
addresses = ["10.0.0.9:8024"]
enabled = false
"#
        ))
        .unwrap()
    }

    #[test]
    fn file_source_builds_plans_and_skips_disabled() {
        let config = file_config();
        let (origin, specs) = plan_specs(&cli_parts(vec![], vec![]), &config).unwrap();
        assert!(matches!(origin, Origin::File(_)));
        assert_eq!(specs.len(), 1, "enabled = false 的条目不该参与");
        let plans = resolve(&cli_parts(vec![], vec![]), &config).unwrap();
        assert_eq!(plans[0].label, "home-nas");
        assert_eq!(plans[0].addresses.len(), 2);
        assert_eq!(plans[0].config.token, "from-file");
        assert_eq!(plans[0].addresses[0].families.len(), 2, "tcp + udp 两族");
    }

    /// 命令行来源是**整块**覆盖：配置文件里有两台，命令行只给一台就只连一台
    #[test]
    fn cli_source_replaces_the_file_wholesale() {
        let config = file_config();
        let code = invite_code("cli-token", &["wss"]);
        let plans = resolve(&cli_parts(vec![&code], vec!["1.1.1.1:8024"]), &config).unwrap();
        assert_eq!(plans.len(), 1, "不得把配置文件里的服务器混进来");
        assert_eq!(plans[0].config.token, "cli-token");
        assert_eq!(plans[0].label, "接入码");
    }

    /// 跳过停用条目后，「服务器 N」仍按配置文件里的**原始序号**报，不重新编号
    ///
    /// 否则 `--check-config`（只说启用的）与 `service install`（`describe` 列全部条目）
    /// 会对同一条配置报出两个不同的编号，排障时对不上。
    #[test]
    fn labels_keep_the_original_file_index() {
        let code = invite_code("second", &["wss"]);
        let config: ClientConfig = toml::from_str(&format!(
            r#"
[[server]]
name = "off"
token = "x"
addresses = ["10.0.0.1:8024"]
enabled = false

[[server]]
token = "{code}"
addresses = ["10.0.0.2:8024"]
"#
        ))
        .unwrap();
        let (_, specs) = plan_specs(&cli_parts(vec![], vec![]), &config).unwrap();
        assert_eq!(specs.len(), 1, "停用的条目不该参与连接");
        assert_eq!(specs[0].index, Some(1));
        assert_eq!(specs[0].name_hint(0), "服务器 2", "编号必须跟配置文件一致");
    }

    #[test]
    fn server_without_token_source_is_rejected() {
        let err =
            plan_specs(&cli_parts(vec![], vec!["1.1.1.1:8024"]), &empty_config()).unwrap_err();
        assert!(err.to_string().contains("没有接入码来源"), "{err}");
    }

    /// 什么都没有时的报错必须同时给出「配置文件」这条路，否则用户只会看到旧文案
    #[test]
    fn missing_everything_points_at_the_config_file() {
        let config = ClientConfig::default();
        let cli = cli_parts(vec![], vec![]);
        match plan_specs(&cli, &config) {
            Err(err) => {
                let text = format!("{err:#}");
                assert!(text.contains("frlc.toml"), "{text}");
            }
            // 本机若恰好设置了 FRL_TOKEN，会走到「缺少服务端地址」分支，同样合法
            Ok((_origin, specs)) => assert!(!specs.is_empty()),
        }
    }

    #[test]
    fn config_path_defaults_to_next_to_the_exe() {
        let cli = cli_parts(vec![], vec![]);
        let resolved = cli.config_path();
        assert!(resolved.is_absolute(), "默认路径必须绝对: {resolved:?}");
        assert!(resolved.ends_with("frlc.toml"));
        let exe_dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        assert_eq!(resolved.parent().unwrap().to_path_buf(), exe_dir);
    }

    #[test]
    fn explicit_config_wins() {
        let mut cli = cli_parts(vec![], vec![]);
        cli.config = Some(PathBuf::from("/etc/frlc/frlc.toml"));
        assert_eq!(cli.config_path(), PathBuf::from("/etc/frlc/frlc.toml"));
    }

    /// 服务子命令共享 global `--config`，不再接受 token / 地址参数
    #[test]
    fn service_subcommand_parses() {
        assert!(Cli::try_parse_from(["frlc", "service", "status"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "frlc",
                "--config",
                "/etc/frlc/frlc.toml",
                "service",
                "install"
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from([
                "frlc",
                "service",
                "install",
                "--token-file",
                "client.token",
                "--server",
                "1.2.3.4:8024",
            ])
            .is_err(),
            "连接信息已移到 frlc.toml，安装不再接受 token / 地址"
        );
        assert!(
            Cli::try_parse_from(["frlc", "service", "install", "--start-type", "always"]).is_err()
        );
    }

    /// `--version` 必须带上包版本与构建时的短 commit（发布现场据此对上提交）
    #[test]
    fn version_includes_package_version_and_short_commit() {
        use clap::CommandFactory;
        let rendered = Cli::command().render_version();
        assert!(
            rendered.starts_with(&format!("frlc {}", env!("CARGO_PKG_VERSION"))),
            "{rendered}"
        );
        assert!(rendered.contains(env!("FRL_GIT_COMMIT")), "{rendered}");
    }

    /// 配置文件里的 sessions 透传到连接计划；命令行 / 环境变量来源恒 1
    #[test]
    fn sessions_flow_from_file_and_default_to_one_from_cli() {
        let code = invite_code("file-token", &["wss"]);
        let config: ClientConfig = toml::from_str(&format!(
            r#"
[[server]]
token = "{code}"
addresses = ["1.2.3.4:8024"]
sessions = 4
"#
        ))
        .unwrap();
        let plans = resolve(&cli_parts(vec![], vec![]), &config).unwrap();
        assert_eq!(plans[0].sessions, 4, "配置文件 sessions 应透传到计划");

        let cli_plans = resolve(
            &cli_parts(vec![code.as_str()], vec!["1.2.3.4:8024"]),
            &config,
        )
        .unwrap();
        assert_eq!(cli_plans[0].sessions, 1, "命令行来源恒 1");

        let debug = build_plan(&{
            let mut spec = spec("raw-token", &["1.2.3.4:8024"]);
            spec.pin = Some(format_pin(&[2u8; 32]));
            spec.sessions = 2;
            spec
        })
        .unwrap();
        assert_eq!(debug.sessions, 2, "调试模式下 sessions 同样透传");
    }
}

//! 命令行入口与连接计划解析。
//!
//! 这里只做两件事：把 `--token` / `--server` 解析成「一台服务器 → 一组有序候选地址 →
//! 每个地址上的传输族」，以及根据参数初始化日志。**运行时行为**（重连、退避、地址
//! 切换）在 [`crate::supervisor`]，两者互不依赖，便于分别测试。

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use crate::session::{SessionConfig, Target};

#[derive(Debug, Parser)]
#[command(name = "frl-client", version, about = "ferriline 客户端")]
pub(crate) struct Cli {
    /// 接入码 `frl1://...`，可重复（每个对应一台服务器）；也可用环境变量 FRL_TOKEN
    ///
    /// 裸 token 走 base64url，可能以 `-` 开头；不允许 hyphen 会被当成命令行开关而报
    /// 「unexpected argument」。调试路径本来就要贴 token，这里直接放开。
    #[arg(long, allow_hyphen_values = true)]
    token: Vec<String>,

    /// 从文件读取接入码（单条，配合单个 --server）
    #[arg(long)]
    token_file: Option<PathBuf>,

    /// 服务端地址 `host:port`，必填
    ///
    /// 同一台服务器可给多个候选地址，用逗号分隔并按优先级排列：
    /// `--server 1.2.3.4:8024,8443`（后续只写端口则复用前一个 host）。
    /// 客户端只用第一个，故障时才切下一个；多台服务器时重复 `--token` 一一配对。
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

    /// 日志级别：trace | debug | info | warn | error
    #[arg(long, default_value = "info")]
    log_level: String,

    /// 日志格式：text | json
    #[arg(long, default_value = "text")]
    log_format: String,

    /// 由 Windows 服务控制器拉起时使用（`service install` 会写进服务命令行）
    #[arg(long, hide = true)]
    pub(crate) run_as_service: bool,

    #[command(subcommand)]
    pub(crate) command: Option<Command>,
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
    /// 注册为系统服务（已存在时原地更新启动参数，不删除重建）
    Install {
        /// 接入码文件（绝对路径；接入码等同凭据，不要放进服务启动参数）
        #[arg(long = "token-file")]
        token_file: PathBuf,
        /// 服务端地址，与前台运行一致（可用逗号分隔多个候选地址）
        #[arg(long)]
        server: String,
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

/// 一个服务端（一条码）的连接计划
#[derive(Debug)]
pub(crate) struct ServerPlan {
    pub(crate) config: SessionConfig,
    /// 有序候选地址：同一时刻只用第一个可用的，故障才切下一个
    pub(crate) addresses: Vec<AddressPlan>,
    /// 日志标识：接入码里的名称，或裸 token 模式
    pub(crate) label: String,
}

/// 一个地址上的连接方式：按传输族分组，族内按接入码顺序尝试，族间并行
#[derive(Debug)]
pub(crate) struct AddressPlan {
    pub(crate) addr: String,
    /// 每个元素是一组候选（同一传输族）
    pub(crate) families: Vec<Vec<Target>>,
}

/// 解析接入码与地址参数
///
/// 规则：一条码对应一台服务器。`--server` 的值按出现顺序与 `--token` 一一配对；
/// 同一个 `--server` 参数里的逗号列表是该服务器的**有序故障切换地址**。
pub(crate) fn resolve(cli: &Cli) -> Result<Vec<ServerPlan>> {
    let mut tokens: Vec<String> = cli
        .token
        .iter()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .collect();
    if tokens.is_empty() {
        if let Some(path) = &cli.token_file {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("读取接入码文件失败: {}", path.display()))?
                .trim()
                .to_string();
            if !text.is_empty() {
                tokens.push(text);
            }
        } else {
            let value = std::env::var("FRL_TOKEN").unwrap_or_default();
            if !value.trim().is_empty() {
                tokens.push(value.trim().to_string());
            }
        }
    }
    if tokens.is_empty() {
        bail!("缺少接入码：请用 --token、--token-file 或环境变量 FRL_TOKEN 提供");
    }
    if cli.server.is_empty() {
        bail!("缺少服务端地址：请用 --server host:port 指定（可用逗号分隔多个候选地址）");
    }

    if tokens.len() == 1 {
        let servers = parse_servers(&cli.server)?;
        return Ok(vec![build_plan(&tokens[0], servers, cli)?]);
    }
    if cli.server.len() != tokens.len() {
        bail!(
            "--token 与 --server 数量不一致：{} 条接入码，{} 个地址参数（多个服务器请按顺序一一配对）",
            tokens.len(),
            cli.server.len()
        );
    }
    tokens
        .iter()
        .zip(cli.server.iter())
        .map(|(token, server)| {
            let servers = parse_servers(std::slice::from_ref(server))?;
            build_plan(token, servers, cli)
        })
        .collect()
}

/// 解析 `--server`：支持逗号分隔，以及「只写端口复用前一个 host」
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
            let (parsed_host, _) = split_host_port(&addr)?;
            host = Some(parsed_host.to_string());
            out.push(addr);
        }
    }
    if out.is_empty() {
        bail!("--server 地址为空");
    }
    Ok(out)
}

/// 校验并拆分 `host:port`
fn split_host_port(addr: &str) -> Result<(&str, u16)> {
    let (host, port) = addr
        .rsplit_once(':')
        .with_context(|| format!("地址必须是 host:port: {addr}"))?;
    if host.is_empty() {
        bail!("地址缺少主机名: {addr}");
    }
    let port: u16 = port.parse().with_context(|| format!("端口非法: {addr}"))?;
    Ok((host, port))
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

/// 把一条 token（接入码或裸 token）与地址列表展开成连接计划
fn build_plan(token: &str, servers: Vec<String>, cli: &Cli) -> Result<ServerPlan> {
    if token.starts_with(frl_proto::invite::SCHEME) {
        let invite = frl_proto::invite::Invite::parse(token)
            .context("接入码格式非法（请向服务端重新索取）")?;
        let pin = invite.pin_bytes().context("接入码中的证书指纹非法")?;
        let methods = frl_proto::carrier::normalize(&invite.methods);
        if methods.is_empty() {
            bail!("接入码里没有可用的连接方式（方式列表为空或均未实现）");
        }
        let path = Some(invite.path.clone());
        let addresses = servers
            .into_iter()
            .map(|addr| AddressPlan {
                families: families_for(&methods, &path, &addr),
                addr,
            })
            .collect();
        let label = invite.name.clone().unwrap_or_else(|| "接入码".to_string());
        return Ok(ServerPlan {
            config: SessionConfig {
                token: invite.token.clone(),
                pin: Some(pin),
                name: invite.name.clone(),
            },
            addresses,
            label,
        });
    }

    // 调试模式：裸 token + --pin / --carrier / --path
    let pin = match cli.pin.as_deref() {
        Some(text) => Some(frl_proto::invite::parse_pin(text).context("--pin 格式非法")?),
        None => None,
    };
    if cli.carrier == "tls" && pin.is_none() {
        bail!("tls 承载必须提供 --pin sha256:...（或用接入码启动）");
    }
    // ws 族必须显式给握手路径：历史固定路径 `/__frl/bridge` 本身就是指纹，早已不再使用
    if matches!(cli.carrier.as_str(), "ws" | "wss" | "httpupgrade") && cli.path.is_none() {
        bail!(
            "{} 承载必须提供 --path（握手路径随接入码下发；裸 token 调试模式请显式指定）",
            cli.carrier
        );
    }
    let methods = vec![cli.carrier.clone()];
    let addresses = servers
        .into_iter()
        .map(|addr| AddressPlan {
            families: families_for(&methods, &cli.path, &addr),
            addr,
        })
        .collect();
    Ok(ServerPlan {
        config: SessionConfig {
            token: token.to_string(),
            pin,
            name: None,
        },
        addresses,
        label: "裸 token".to_string(),
    })
}

/// 初始化日志：级别与格式都只接受已知取值，写错直接报错而不是静默退回 info
///
/// 真正的初始化在 [`frl_service::init_tracing`]（服务端用同一份），`service_mode = true`
/// （Windows 服务）时 stdout 没有接收方，日志改写到 `<exe 目录>/logs/<service_name>.log`。
pub(crate) fn init_tracing(cli: &Cli, service_name: &str, service_mode: bool) -> Result<()> {
    match cli.log_level.as_str() {
        "trace" | "debug" | "info" | "warn" | "error" => {}
        other => bail!("--log-level 取值非法: {other}"),
    }
    match cli.log_format.as_str() {
        "text" | "json" => {}
        other => bail!("--log-format 取值非法: {other}（可选 text/json）"),
    }
    frl_service::init_tracing(
        &cli.log_level,
        cli.log_format == "json",
        service_name,
        service_mode,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use frl_proto::invite::{Invite, format_pin};

    fn cli_parts(tokens: Vec<&str>, servers: Vec<&str>) -> Cli {
        Cli {
            token: tokens.into_iter().map(str::to_string).collect(),
            token_file: None,
            server: servers.into_iter().map(str::to_string).collect(),
            pin: None,
            carrier: "tls".into(),
            path: None,
            log_level: "info".into(),
            log_format: "text".into(),
            run_as_service: false,
            command: None,
        }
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
        let plan = build_plan(
            &code,
            vec!["1.2.3.4:8024".into()],
            &cli_parts(vec![], vec![]),
        )
        .unwrap();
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
    }

    #[test]
    fn addresses_are_ordered_failover_candidates() {
        let code = invite_code("tok", &["wss", "quic"]);
        let plan = build_plan(
            &code,
            vec!["1.2.3.4:8024".into(), "1.2.3.4:8443".into()],
            &cli_parts(vec![], vec![]),
        )
        .unwrap();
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

    #[test]
    fn debug_mode_uses_single_carrier_and_path() {
        let mut cli = cli_parts(vec![], vec![]);
        cli.pin = Some(format_pin(&[2u8; 32]));
        cli.carrier = "tls".into();
        cli.path = Some("/ws/debug".into());
        let plan = build_plan("raw-token", vec!["1.2.3.4:8024".into()], &cli).unwrap();
        assert_eq!(plan.addresses.len(), 1);
        assert_eq!(plan.addresses[0].families.len(), 1, "调试模式只展开一个族");
        let target = &plan.addresses[0].families[0][0];
        assert_eq!(target.carrier, "tls");
        assert_eq!(target.addr, "1.2.3.4:8024");
        assert_eq!(target.path.as_deref(), Some("/ws/debug"));
        assert_eq!(plan.config.token, "raw-token");
    }

    #[test]
    fn debug_mode_requires_pin_for_tls() {
        let mut cli = cli_parts(vec![], vec![]);
        cli.carrier = "tls".into();
        assert!(build_plan("raw-token", vec!["1.2.3.4:8024".into()], &cli).is_err());
    }

    /// 回归：裸 token + ws 族必须显式给 `--path`
    ///
    /// 历史固定路径 `/__frl/bridge` 本身就是指纹，ADR-016 起不再作为兜底；没有路径时
    /// 必须在启动阶段报错，而不是连上去才被握手拒绝。
    #[test]
    fn debug_mode_requires_path_for_http_carriers() {
        for carrier in ["ws", "wss", "httpupgrade"] {
            let mut cli = cli_parts(vec![], vec![]);
            cli.pin = Some(format_pin(&[2u8; 32]));
            cli.carrier = carrier.into();
            let err = build_plan("raw-token", vec!["1.2.3.4:8024".into()], &cli).unwrap_err();
            assert!(err.to_string().contains("--path"), "{carrier}: {err}");
        }
        // 不走 HTTP 升级的方式不需要路径
        for carrier in ["tls", "quic", "tcp"] {
            let mut cli = cli_parts(vec![], vec![]);
            cli.pin = Some(format_pin(&[2u8; 32]));
            cli.carrier = carrier.into();
            assert!(
                build_plan("raw-token", vec!["1.2.3.4:8024".into()], &cli).is_ok(),
                "{carrier} 不该要求 --path"
            );
        }
    }

    #[test]
    fn multiple_tokens_pair_with_servers_in_order() {
        let a = invite_code("a", &["wss"]);
        let b = invite_code("b", &["wss"]);
        let plans = resolve(&cli_parts(
            vec![&a, &b],
            vec!["1.1.1.1:8024,8025", "2.2.2.2:8443"],
        ))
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
        let err = resolve(&cli_parts(vec![&a, &b], vec!["1.1.1.1:8024"])).unwrap_err();
        assert!(err.to_string().contains("数量不一致"));
    }

    /// 服务子命令自带 `--token-file` / `--server`，不经过连接计划解析（安装时还没有 token）
    #[test]
    fn service_subcommand_parses() {
        assert!(Cli::try_parse_from(["frl-client", "service", "status"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "frl-client",
                "service",
                "install",
                "--token-file",
                "client.token",
                "--server",
                "1.2.3.4:8024",
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from([
                "frl-client",
                "service",
                "install",
                "--token-file",
                "client.token",
                "--server",
                "1.2.3.4:8024",
                "--start-type",
                "always",
            ])
            .is_err()
        );
    }
}

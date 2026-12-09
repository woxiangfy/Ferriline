//! `frl-client`：零配置客户端，唯一必需输入是一条接入码。
//!
//! 可覆盖的只有日志相关参数；隧道与策略全部由服务端下发（ADR-010）。

#![forbid(unsafe_code)]

mod session;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Parser;
use session::{Outcome, SessionConfig, Target};

/// 单次承载建连超时
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(frl_proto::CONNECT_TIMEOUT_SECS);

/// 网络类重连退避上限
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// 鉴权失败退避起步
const UNAUTHORIZED_BACKOFF_START: Duration = Duration::from_secs(60);
/// 鉴权失败退避上限
const UNAUTHORIZED_BACKOFF_MAX: Duration = Duration::from_secs(30 * 60);
/// 会话持续超过该时长即视为稳定，重连退避回到最短
const STABLE_SESSION: Duration = Duration::from_secs(10 * 60);

/// 协议版本不兼容时的重连间隔
///
/// 这既不是网络抖动也不是凭据问题：同一份二进制重试一万次也不会成功。用 30s
/// 的常规退避会变成「每半分钟一条错误日志 + 一次服务端拒绝计数」，看起来像
/// 服务端在挨打。所以固定 5 分钟重试，只在二进制被换掉之后才会恢复。
const INCOMPATIBLE_BACKOFF: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Parser)]
#[command(name = "frl-client", version, about = "ferriline 客户端（零配置）")]
struct Cli {
    /// 接入码 `frl1://...`；也可用环境变量 FRL_TOKEN
    #[arg(long)]
    token: Option<String>,

    /// 从文件读取接入码（systemd EnvironmentFile 更省事）
    #[arg(long)]
    token_file: Option<PathBuf>,

    /// 调试用：直接给服务端地址（需同时给 --token 裸 token）
    #[arg(long)]
    server: Option<String>,

    /// 调试用：服务端证书 SPKI 指纹 `sha256:...`
    #[arg(long)]
    pin: Option<String>,

    /// 调试用：承载（tls / tcp）
    #[arg(long, default_value = "tls")]
    carrier: String,

    /// 日志级别：trace | debug | info | warn | error
    #[arg(long, default_value = "info")]
    log_level: String,

    /// 日志格式：text | json
    #[arg(long, default_value = "text")]
    log_format: String,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    init_tracing(&cli)?;
    // 显式安装加密后端，不依赖 rustls 的隐式自动安装
    frl_transport::tls::install_crypto_provider();

    let (config, targets) = resolve(&cli)?;
    for target in &targets {
        tracing::info!(carrier = %target.carrier, addr = %target.addr, "候选端点");
    }

    run(config, targets).await
}

/// 解析接入码或调试参数
fn resolve(cli: &Cli) -> Result<(SessionConfig, Vec<Target>)> {
    let raw = match (&cli.token, &cli.token_file) {
        (Some(token), _) => token.clone(),
        (None, Some(path)) => std::fs::read_to_string(path)
            .with_context(|| format!("读取接入码文件失败: {}", path.display()))?
            .trim()
            .to_string(),
        (None, None) => std::env::var("FRL_TOKEN").unwrap_or_default(),
    };

    if raw.is_empty() {
        bail!("缺少接入码：请用 --token、--token-file 或环境变量 FRL_TOKEN 提供");
    }

    if raw.starts_with(frl_proto::invite::SCHEME) {
        let invite = frl_proto::invite::Invite::parse(&raw)
            .context("接入码格式非法（请向服务端重新索取）")?;
        let pin = invite.pin_bytes().context("接入码中的证书指纹非法")?;
        let targets = invite
            .endpoints
            .iter()
            .map(|endpoint| Target {
                carrier: endpoint.carrier.clone(),
                addr: endpoint.addr.clone(),
                path: endpoint.path.clone(),
            })
            .collect();
        let config = SessionConfig {
            token: invite.token.clone(),
            pin: Some(pin),
            name: invite.name.clone(),
        };
        Ok((config, targets))
    } else {
        let server = cli
            .server
            .clone()
            .context("使用裸 token 时必须提供 --server <host:port>")?;
        let pin = match cli.pin.as_deref() {
            Some(text) => Some(frl_proto::invite::parse_pin(text).context("--pin 格式非法")?),
            None => None,
        };
        if cli.carrier == "tls" && pin.is_none() {
            bail!("tls 承载必须提供 --pin sha256:...（或用接入码启动）");
        }
        let config = SessionConfig {
            token: raw,
            pin,
            name: None,
        };
        Ok((
            config,
            vec![Target {
                carrier: cli.carrier.clone(),
                addr: server,
                path: None,
            }],
        ))
    }
}

async fn run(config: SessionConfig, targets: Vec<Target>) -> Result<()> {
    let mut index = 0usize;
    let mut failures = 0u32;
    let mut backoff = Duration::from_secs(1);
    let mut unauthorized_backoff = UNAUTHORIZED_BACKOFF_START;

    loop {
        let target = &targets[index];
        tracing::info!(carrier = %target.carrier, addr = %target.addr, "正在连接");

        let attempt = tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("收到退出信号，停止重连");
                return Ok(());
            }
            result = session::connect_once(&config, target) => result,
        };

        match attempt {
            Ok(Outcome::Disconnected { uptime }) => {
                // 会话曾建立：这是网络抖动，不该切换端点或累加失败次数
                failures = 0;
                if uptime >= STABLE_SESSION {
                    // 稳定过一段时间，退避回到最短，避免服务端短暂重启后长时间空窗
                    backoff = Duration::from_secs(1);
                    tracing::info!(secs = uptime.as_secs(), "会话稳定后断开，按最短退避重连");
                } else {
                    tracing::info!(secs = uptime.as_secs(), "会话断开，准备重连");
                }
                sleep_with_jitter(backoff).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
            Ok(Outcome::Unauthorized { reason, message }) => {
                tracing::error!(
                    reason = reason.map(|r| r.as_str()).unwrap_or("-"),
                    "接入被拒绝: {message}"
                );
                tracing::warn!(
                    secs = unauthorized_backoff.as_secs(),
                    "鉴权失败将长退避，请先修正接入码或联系管理员"
                );
                tokio::time::sleep(unauthorized_backoff).await;
                unauthorized_backoff = (unauthorized_backoff * 2).min(UNAUTHORIZED_BACKOFF_MAX);
            }
            Ok(Outcome::RetryLater { after, reason }) => {
                tracing::warn!(secs = after.as_secs(), "服务端要求稍后重试: {reason}");
                tokio::time::sleep(after).await;
            }
            Ok(Outcome::Incompatible { message }) => {
                tracing::error!(
                    secs = INCOMPATIBLE_BACKOFF.as_secs(),
                    "协议版本与当前服务端不兼容，本机客户端需要升级: {message}"
                );
                tracing::error!(
                    "重试不会自愈（不是网络或凭据问题）；请把 frl-client 换成与服务端同一大版本后重启"
                );
                tokio::time::sleep(INCOMPATIBLE_BACKOFF).await;
            }
            Err(err) => {
                failures += 1;
                tracing::warn!(error = %err, "连接失败（第 {failures} 次）");
                if failures >= 3 && targets.len() > 1 {
                    failures = 0;
                    index = (index + 1) % targets.len();
                    tracing::info!(next = %targets[index].addr, "连续失败，切换到下一个端点");
                }
                sleep_with_jitter(backoff).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }
}

/// 带 ±20% 抖动的休眠，避免大量 客户端同时重连
async fn sleep_with_jitter(base: Duration) {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0) as u64;
    let span = base.as_millis() as u64 * 40 / 100;
    let offset = if span == 0 { 0 } else { nanos % (span + 1) };
    let millis = (base.as_millis() as u64)
        .saturating_sub(span / 2)
        .saturating_add(offset);
    tokio::time::sleep(Duration::from_millis(millis)).await;
}

/// 客户端主机名：仅用于服务端展示，取不到就返回 None
pub fn hostname() -> Option<String> {
    for key in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(value) = std::env::var(key)
            && !value.trim().is_empty()
        {
            return Some(value);
        }
    }
    None
}

fn init_tracing(cli: &Cli) -> Result<()> {
    use std::io::IsTerminal;
    use tracing_subscriber::EnvFilter;
    match cli.log_level.as_str() {
        "trace" | "debug" | "info" | "warn" | "error" => {}
        other => bail!("--log-level 取值非法: {other}"),
    }
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(&cli.log_level));
    // 重定向到文件/管道时不写 ANSI 颜色码：否则日志里混着控制字符，无法检索
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(std::io::stdout().is_terminal());
    match cli.log_format.as_str() {
        "json" => {
            builder.json().init();
        }
        "text" => builder.init(),
        other => bail!("--log-format 取值非法: {other}（可选 text/json）"),
    }
    Ok(())
}

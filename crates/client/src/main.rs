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
    ///
    /// 裸 token 走 base64url，可能以 `-` 开头；不允许 hyphen 会被当成命令行开关而报
    /// 「unexpected argument」。调试路径本来就要贴 token，这里直接放开。
    #[arg(long, allow_hyphen_values = true)]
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

    /// 调试用：wss/ws/httpupgrade 的握手路径（--server 模式拿不到接入码里的路径时用；
    /// 缺省回退旧固定路径 /__frl/bridge，新接入点的路径是随机的，一般都要显式给）
    #[arg(long)]
    path: Option<String>,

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

    let (config, groups) = resolve(&cli)?;
    for group in &groups {
        let addrs: Vec<&str> = group.iter().map(|target| target.addr.as_str()).collect();
        let carriers: Vec<&str> = group.iter().map(|target| target.carrier.as_str()).collect();
        tracing::info!(addr = ?addrs, carriers = ?carriers, "接入点候选");
    }

    run(config, groups).await
}

/// 解析接入码或调试参数
///
/// 返回「按接入点分组」的候选：一组 = 一个管理员定义的接入点（一个端口 / 一个传输族）。
/// 组内是按优先级排好的承载（族内择优），组间并行——ADR-014 要求客户端把管理员开放的
/// 接入点全部用起来，而不是一条断了才换下一条。
fn resolve(cli: &Cli) -> Result<(SessionConfig, Vec<Vec<Target>>)> {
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
        let mut groups = Vec::new();
        for endpoint in &invite.endpoints {
            let group = expand_endpoint(endpoint);
            if !group.is_empty() {
                groups.push(group);
            }
        }
        if groups.is_empty() {
            bail!("接入码里没有可用的连接方式（接入点传输族非法）");
        }
        let config = SessionConfig {
            token: invite.token.clone(),
            pin: Some(pin),
            name: invite.name.clone(),
        };
        Ok((config, groups))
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
            vec![vec![Target {
                carrier: cli.carrier.clone(),
                addr: server,
                path: cli.path.clone(),
            }]],
        ))
    }
}

/// 把接入码里的一个端点展开成「一组」可尝试的候选（族内择优）
///
/// 返回值是一组而不是一条：同一族里哪个承载能走通要试过才知道（服务端可能只启用其中一种），
/// 但一个接入点最终只保留一条会话——组内是回退链，组间才是并行。
///
/// v1（`c` 指定承载）原样一条；v2（`x` 指定传输族）按该族的承载顺序展开——`udp` 族只有
/// `quic`，`tcp` 族按 `frl_proto::carrier::rank` 依次试（服务端在接入点内按连接内容判定，
/// 客户端只是决定「这次先说哪种话」）。
fn expand_endpoint(endpoint: &frl_proto::invite::InviteEndpoint) -> Vec<Target> {
    if let Some(carrier) = endpoint.carrier.clone() {
        return vec![Target {
            carrier,
            addr: endpoint.addr.clone(),
            path: endpoint.path.clone(),
        }];
    }
    let udp_family = match endpoint.transport.as_deref() {
        Some("udp") => true,
        Some("tcp") => false,
        _ => return Vec::new(),
    };
    // 接入码带了「这个端口允许哪些方式」就照它走：不再白试端口并不支持的方式。
    // 没有这个字段说明是旧接入码，退回「族内全部已实现方式依次试」的旧行为。
    let mut carriers: Vec<String> = match endpoint.methods.as_deref() {
        Some(methods) if !methods.is_empty() => methods
            .iter()
            .filter(|name| {
                frl_proto::carrier::implemented(name)
                    && frl_proto::carrier::is_udp(name) == udp_family
            })
            .cloned()
            .collect(),
        _ => frl_proto::carrier::CARRIERS
            .iter()
            .filter(|meta| meta.implemented && frl_proto::carrier::is_udp(meta.name) == udp_family)
            .map(|meta| meta.name.to_string())
            .collect(),
    };
    carriers.sort_by_key(|name| frl_proto::carrier::rank(name));
    carriers.dedup();
    carriers
        .into_iter()
        .map(|carrier| Target {
            carrier,
            addr: endpoint.addr.clone(),
            path: endpoint.path.clone(),
        })
        .collect()
}

/// 判断一次失败是不是「接入点拒绝了这个承载」
///
/// 与网络故障的区别：这类失败在建连/握手阶段就确定，重试同一种承载一定还是同样结果。
/// 只有握手类错误算，连接被拒/超时仍按「连续 3 次」处理（那多半是网络问题，值得再试）。
fn is_carrier_rejected(err: &anyhow::Error) -> bool {
    let Some(transport) = err.downcast_ref::<frl_transport::Error>() else {
        return false;
    };
    // 握手阶段的失败一律算「这个承载在这条路上走不通」：接入点没启用它时，服务端不回应
    // 任何协议错误，客户端这边看到的就是 TLS/WS/HTTP 握手失败，无法再细分。
    // 真·网络故障（连接被拒、超时、读失败）不在此列，那些仍按「连续 3 次」重试。
    matches!(
        transport,
        frl_transport::Error::CarrierRejected(_)
            | frl_transport::Error::WebSocket(_)
            | frl_transport::Error::HttpUpgrade(_)
            | frl_transport::Error::TlsHandshake(_)
    )
}

/// 启动所有接入点的会话监督任务
///
/// 每个接入点一个任务、并行持有（ADR-014 第 4 条）：同一客户端可以同时用 tcp 族与 udp 族
/// 接入，服务端按 `data_plane` 策略选路。一个接入点整轮握手失败不影响另一个——
/// 这正是「一条路被墙掉，另一条还在」的意义所在。
async fn run(config: SessionConfig, groups: Vec<Vec<Target>>) -> Result<()> {
    let mut set = tokio::task::JoinSet::new();
    for group in groups {
        let config = config.clone();
        set.spawn(async move { run_endpoint(config, group).await });
    }

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("收到退出信号，停止重连");
                set.abort_all();
                return Ok(());
            }
            joined = set.join_next() => match joined {
                None => return Ok(()),
                Some(Ok(Ok(()))) => {
                    tracing::warn!("某个接入点的会话任务已退出");
                }
                Some(Ok(Err(err))) => {
                    tracing::warn!(error = %err, "某个接入点的会话任务失败");
                }
                Some(Err(err)) => {
                    tracing::warn!(error = %err, "某个接入点的会话任务异常终止");
                }
            },
        }
    }
}

/// 单个接入点的重连循环：失败换承载、连续失败换候选、鉴权失败长退避
///
/// 只负责「这一个接入点」——不跨接入点切换，跨接入点的并行由 [`run`] 负责。
async fn run_endpoint(config: SessionConfig, targets: Vec<Target>) -> Result<()> {
    let mut index = 0usize;
    let mut failures = 0u32;
    // 一轮里「承载被拒」的计数：用来区分「换一种握手」与「网络故障」
    let mut rejected = 0u32;
    let mut backoff = Duration::from_secs(1);
    let mut unauthorized_backoff = UNAUTHORIZED_BACKOFF_START;

    loop {
        let target = &targets[index];
        tracing::info!(carrier = %target.carrier, addr = %target.addr, "正在连接");

        let attempt = session::connect_once(&config, target).await;

        match attempt {
            Ok(Outcome::Disconnected { uptime }) => {
                // 会话曾建立：这是网络抖动，不该切换端点或累加失败次数
                failures = 0;
                rejected = 0;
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
                // 凭据类失败与网络无关：换承载、换接入点都不会成功，只做长退避等人工修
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
                // 同一接入点上的承载「被拒」是确定性的（服务端没启用该承载 / ALPN 不匹配），
                // 换一种握手方式立刻重试即可，不必像网络故障那样等「连续 3 次」。
                // 但这不能变成死循环：一轮候选全被拒后仍按指数退避。
                if is_carrier_rejected(&err) {
                    rejected += 1;
                    if (rejected as usize) < targets.len() {
                        index = (index + 1) % targets.len();
                        tracing::info!(
                            error = %err,
                            next = %targets[index].carrier,
                            "该承载被接入点拒绝，换下一个候选"
                        );
                        sleep_with_jitter(Duration::from_millis(200)).await;
                    } else {
                        rejected = 0;
                        tracing::warn!(
                            error = %err,
                            "本接入点的全部候选握手均被拒绝（服务端未启用任何对应承载？），退避后重试"
                        );
                        sleep_with_jitter(backoff).await;
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                    }
                    continue;
                }
                failures += 1;
                tracing::warn!(error = %err, "连接失败（第 {failures} 次）");
                if failures >= 3 && targets.len() > 1 {
                    failures = 0;
                    index = (index + 1) % targets.len();
                    tracing::info!(next = %targets[index].addr, "连续失败，切换到下一个候选");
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

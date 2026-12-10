//! `frl-client`：接入码 + 服务端地址启动，隧道与策略全部由服务端下发。
//!
//! 一条接入码对应一台服务器；地址不进接入码，由 `--server` 显式提供。同一台服务器可以
//! **固定顺序给出多个地址**（`--server host:8024,8443`），客户端同一时刻只用一个：
//! 当前地址稳定就继续用，只有它故障 / 不稳定时才切下一个，切走之后不主动切回。
//!
//! 同一地址内 TCP 族（wss / httpupgrade）与 UDP 族（quic）并行持有会话；族内按接入码里的
//! 方式顺序尝试。要同时接入多台独立服务器时，重复 `--token` / `--server` 按顺序配对。

#![forbid(unsafe_code)]

mod session;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Parser;
use session::{Outcome, SessionConfig, Target};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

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

/// 一个地址在这么长时间内没建立过任何会话，就判定不可用并切下一个
const CONNECT_GRACE: Duration = Duration::from_secs(8);
/// 统计「不稳定断开」的时间窗
const DISCONNECT_WINDOW: Duration = Duration::from_secs(60);
/// 时间窗内断开达到该次数就切换地址
const DISCONNECT_LIMIT: usize = 3;
/// 连续建连失败达到该次数就切换地址
const FAILURE_LIMIT: u32 = 3;
/// 策略轮询间隔（要小于 [`CONNECT_GRACE`]，否则切换会明显迟滞）
const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// 协议版本不兼容时的重连间隔
///
/// 这既不是网络抖动也不是凭据问题：同一份二进制重试一万次也不会成功。用 30s
/// 的常规退避会变成「每半分钟一条错误日志 + 一次服务端拒绝计数」，看起来像
/// 服务端在挨打。所以固定 5 分钟重试，只在二进制被换掉之后才会恢复。
const INCOMPATIBLE_BACKOFF: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Parser)]
#[command(name = "frl-client", version, about = "ferriline 客户端")]
struct Cli {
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
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    init_tracing(&cli)?;
    // 显式安装加密后端，不依赖 rustls 的隐式自动安装
    frl_transport::tls::install_crypto_provider();

    let plans = resolve(&cli)?;
    for plan in &plans {
        let addrs: Vec<&str> = plan
            .addresses
            .iter()
            .map(|address| address.addr.as_str())
            .collect();
        let carriers: Vec<&str> = plan
            .addresses
            .first()
            .map(|address| {
                address
                    .families
                    .iter()
                    .flatten()
                    .map(|target| target.carrier.as_str())
                    .collect()
            })
            .unwrap_or_default();
        tracing::info!(server = %plan.label, addr = ?addrs, carriers = ?carriers, "接入地址与候选承载");
    }

    run(plans).await
}

/// 一个服务端（一条码）的连接计划
#[derive(Debug)]
struct ServerPlan {
    config: SessionConfig,
    /// 有序候选地址：同一时刻只用第一个可用的，故障才切下一个
    addresses: Vec<AddressPlan>,
    /// 日志标识：接入码里的名称，或裸 token 模式
    label: String,
}

/// 一个地址上的连接方式：按传输族分组，族内按接入码顺序尝试，族间并行
#[derive(Debug)]
struct AddressPlan {
    addr: String,
    /// 每个元素是一组候选（同一传输族）
    families: Vec<Vec<Target>>,
}

/// 解析接入码与地址参数
///
/// 规则：一条码对应一台服务器。`--server` 的值按出现顺序与 `--token` 一一配对；
/// 同一个 `--server` 参数里的逗号列表是该服务器的**有序故障切换地址**。
fn resolve(cli: &Cli) -> Result<Vec<ServerPlan>> {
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

/// 启动所有服务器的监督任务
async fn run(plans: Vec<ServerPlan>) -> Result<()> {
    let mut set = tokio::task::JoinSet::new();
    for plan in plans {
        set.spawn(run_server(plan));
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
                Some(Ok(Ok(()))) => tracing::warn!("某个服务端的会话任务已退出"),
                Some(Ok(Err(err))) => tracing::warn!(error = %err, "某个服务端的会话任务失败"),
                Some(Err(err)) => tracing::warn!(error = %err, "某个服务端的会话任务异常终止"),
            },
        }
    }
}

/// 一台服务器的地址监督器：按顺序使用地址，故障才切下一个
///
/// 当前地址稳定就一直用它；切到后面的地址后不主动切回。所有地址都失败才退避，
/// 然后从第一个重新开始——这对应「整台服务器暂时不可达」，而不是某一个地址坏了。
async fn run_server(plan: ServerPlan) -> Result<()> {
    let mut index = 0usize;
    let mut backoff = Duration::from_secs(1);
    loop {
        let address = &plan.addresses[index];
        tracing::info!(server = %plan.label, addr = %address.addr, "开始使用该地址");
        run_address(&plan.config, address, &plan.label).await;

        index += 1;
        if index >= plan.addresses.len() {
            index = 0;
            tracing::warn!(
                server = %plan.label,
                secs = backoff.as_secs(),
                "所有服务端地址均不可用，退避后从第一个地址重试"
            );
            sleep_with_jitter(backoff).await;
            backoff = (backoff * 2).min(MAX_BACKOFF);
        } else {
            tracing::warn!(
                server = %plan.label,
                next = %plan.addresses[index].addr,
                "当前地址不可用，切换到下一个地址"
            );
        }
    }
}

/// 在一个地址上并行持有各传输族，直到判定该地址不可用
async fn run_address(config: &SessionConfig, address: &AddressPlan, label: &str) {
    if address.families.is_empty() {
        return;
    }
    let (tx, mut rx) = mpsc::unbounded_channel::<Event>();
    let cancel = CancellationToken::new();
    let mut tasks = tokio::task::JoinSet::new();
    for (family, targets) in address.families.iter().enumerate() {
        let config = config.clone();
        let targets = targets.clone();
        let label = label.to_string();
        let tx = tx.clone();
        let cancel = cancel.clone();
        tasks.spawn(async move {
            family_loop(config, targets, family, label, tx, cancel).await;
        });
    }
    // 只保留各族的发送端：全部退出时 rx 会关闭
    drop(tx);

    let mut policy = AddressPolicy::new(address.families.len(), Instant::now());
    let mut ticker = tokio::time::interval(POLL_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            event = rx.recv() => match event {
                Some(event) => {
                    if policy.on_event(event, Instant::now()).is_switch() {
                        break;
                    }
                }
                None => break,
            },
            _ = ticker.tick() => {
                if policy.tick(Instant::now()).is_switch() {
                    break;
                }
            }
        }
    }

    cancel.cancel();
    let drain = async { while tasks.join_next().await.is_some() {} };
    if tokio::time::timeout(Duration::from_secs(2), drain)
        .await
        .is_err()
    {
        tasks.abort_all();
    }
    tracing::warn!(server = %label, addr = %address.addr, "该地址判定为不可用");
}

/// 单个（地址，传输族）的重连循环：族内换承载、连续失败换候选、鉴权失败长退避
async fn family_loop(
    config: SessionConfig,
    targets: Vec<Target>,
    family: usize,
    label: String,
    tx: mpsc::UnboundedSender<Event>,
    cancel: CancellationToken,
) {
    let mut index = 0usize;
    let mut failures = 0u32;
    // 一轮里「承载被拒」的计数：用来区分「换一种握手」与「网络故障」
    let mut rejected = 0u32;
    let mut backoff = Duration::from_secs(1);
    let mut unauthorized_backoff = UNAUTHORIZED_BACKOFF_START;

    loop {
        if cancel.is_cancelled() {
            return;
        }
        let target = &targets[index];
        tracing::info!(
            server = %label,
            carrier = %target.carrier,
            addr = %target.addr,
            "正在连接"
        );

        let started = Instant::now();
        let established = Arc::new(AtomicBool::new(false));
        let ready = tx.clone();
        let flag = Arc::clone(&established);
        let attempt = tokio::select! {
            _ = cancel.cancelled() => return,
            result = session::connect_once(&config, target, move || {
                flag.store(true, Ordering::Relaxed);
                let _ = ready.send(Event::Established { family });
            }) => result,
        };
        if cancel.is_cancelled() {
            return;
        }
        // 握手成功后仍可能以 RetryLater / Err 结束（GoAway、控制流解析失败等）：
        // 这些路径不走下面的 `Disconnected` 分支，必须补一条断开事件，
        // 否则策略里的在线会话数会泄漏，导致该地址再也不切走。
        if established.load(Ordering::Relaxed)
            && !matches!(&attempt, Ok(Outcome::Disconnected { .. }))
        {
            let _ = tx.send(Event::Disconnected {
                uptime: started.elapsed(),
            });
        }

        match attempt {
            Ok(Outcome::Disconnected { uptime }) => {
                // 会话曾建立：这是网络抖动，不该累加失败次数
                failures = 0;
                rejected = 0;
                let _ = tx.send(Event::Disconnected { uptime });
                if uptime >= STABLE_SESSION {
                    // 稳定过一段时间，退避回到最短，避免服务端短暂重启后长时间空窗
                    backoff = Duration::from_secs(1);
                    tracing::info!(secs = uptime.as_secs(), "会话稳定后断开，按最短退避重连");
                } else {
                    tracing::info!(secs = uptime.as_secs(), "会话断开，准备重连");
                }
                sleep_cancellable(backoff, &cancel).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
            Ok(Outcome::Unauthorized { reason, message }) => {
                tracing::error!(
                    reason = reason.map(|r| r.as_str()).unwrap_or("-"),
                    "接入被拒绝: {message}"
                );
                let _ = tx.send(Event::Unauthorized);
                // 凭据类失败与网络无关：换承载、换接入点都不会成功，只做长退避等人工修
                tracing::warn!(
                    secs = unauthorized_backoff.as_secs(),
                    "鉴权失败将长退避，请先修正接入码或联系管理员"
                );
                sleep_cancellable(unauthorized_backoff, &cancel).await;
                unauthorized_backoff = (unauthorized_backoff * 2).min(UNAUTHORIZED_BACKOFF_MAX);
            }
            Ok(Outcome::RetryLater { after, reason }) => {
                tracing::warn!(secs = after.as_secs(), "服务端要求稍后重试: {reason}");
                sleep_cancellable(after, &cancel).await;
            }
            Ok(Outcome::Incompatible { message }) => {
                let _ = tx.send(Event::Incompatible);
                tracing::error!(
                    secs = INCOMPATIBLE_BACKOFF.as_secs(),
                    "协议版本与当前服务端不兼容，本机客户端需要升级: {message}"
                );
                tracing::error!(
                    "重试不会自愈（不是网络或凭据问题）；请把 frl-client 换成与服务端同一大版本后重启"
                );
                sleep_cancellable(INCOMPATIBLE_BACKOFF, &cancel).await;
            }
            Err(err) => {
                // 同一地址上的承载「被拒」是确定性的（服务端没启用该承载 / ALPN 不匹配），
                // 换一种握手方式立刻重试即可，不必像网络故障那样等「连续 3 次」。
                // 但这不能变成死循环：一轮候选全被拒后仍按指数退避。
                if is_carrier_rejected(&err) {
                    let _ = tx.send(Event::CarrierRejected);
                    rejected += 1;
                    if (rejected as usize) < targets.len() {
                        index = (index + 1) % targets.len();
                        tracing::info!(
                            error = %err,
                            next = %targets[index].carrier,
                            "该承载被接入点拒绝，换下一个候选"
                        );
                        sleep_cancellable(Duration::from_millis(200), &cancel).await;
                    } else {
                        rejected = 0;
                        let _ = tx.send(Event::AllRejected { family });
                        tracing::warn!(
                            error = %err,
                            "本族全部候选握手均被拒绝（服务端未启用任何对应承载？），退避后重试"
                        );
                        sleep_cancellable(backoff, &cancel).await;
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                    }
                    continue;
                }
                failures += 1;
                let _ = tx.send(Event::NetworkFailure);
                tracing::warn!(error = %err, "连接失败（第 {failures} 次）");
                if failures >= FAILURE_LIMIT && targets.len() > 1 {
                    failures = 0;
                    index = (index + 1) % targets.len();
                    tracing::info!(next = %targets[index].carrier, "连续失败，换下一个候选");
                }
                sleep_cancellable(backoff, &cancel).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }
}

/// 地址级决策：什么时候放弃当前地址、切到下一个
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decision {
    Keep,
    Switch,
}

impl Decision {
    fn is_switch(self) -> bool {
        matches!(self, Decision::Switch)
    }
}

/// 传输族上报的事件
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Event {
    /// 握手完成、会话进入 Ready（用于压住「地址无会话」的切换判定）
    Established {
        family: usize,
    },
    Disconnected {
        uptime: Duration,
    },
    NetworkFailure,
    /// 单个承载被拒（只影响族内换候选，不影响地址）
    CarrierRejected,
    /// 某族一轮候选全部被拒
    AllRejected {
        family: usize,
    },
    Unauthorized,
    Incompatible,
}

/// 地址切换策略（纯状态机，便于单测）
#[derive(Debug)]
struct AddressPolicy {
    started: Instant,
    ever_established: bool,
    /// 当前在线（Ready）的会话数，按族各一条
    sessions_up: usize,
    consecutive_failures: u32,
    disconnects: Vec<Instant>,
    rejected_families: Vec<bool>,
    /// 凭据或协议层面的阻塞：换地址/换承载都不会自愈，压住超时切换
    blocked: bool,
}

impl AddressPolicy {
    fn new(families: usize, now: Instant) -> Self {
        Self {
            started: now,
            ever_established: false,
            sessions_up: 0,
            consecutive_failures: 0,
            disconnects: Vec::new(),
            rejected_families: vec![false; families],
            blocked: false,
        }
    }

    fn on_event(&mut self, event: Event, now: Instant) -> Decision {
        match event {
            Event::Established { family } => {
                self.ever_established = true;
                self.sessions_up += 1;
                self.consecutive_failures = 0;
                self.blocked = false;
                // 该族恢复了：清掉「全部被拒」标记，避免后来另一族被拒时误判整地址不可用
                if let Some(flag) = self.rejected_families.get_mut(family) {
                    *flag = false;
                }
                Decision::Keep
            }
            Event::Disconnected { uptime: _ } => {
                self.ever_established = true;
                self.sessions_up = self.sessions_up.saturating_sub(1);
                self.consecutive_failures = 0;
                self.disconnects.push(now);
                self.disconnects
                    .retain(|at| now.duration_since(*at) <= DISCONNECT_WINDOW);
                if self.disconnects.len() >= DISCONNECT_LIMIT {
                    Decision::Switch
                } else {
                    Decision::Keep
                }
            }
            Event::NetworkFailure => {
                // 凭据/协议问题换地址也不会好，别把错误刷到每个地址上
                if self.blocked {
                    return Decision::Keep;
                }
                // 只要这个地址上还有活着的会话，就别因为另一族的重连失败而切走：
                // 「UDP 被拦、wss 正常」不应该把正常的 wss 会话一起丢掉。
                if self.sessions_up == 0 {
                    self.consecutive_failures += 1;
                    if self.consecutive_failures >= FAILURE_LIMIT {
                        return Decision::Switch;
                    }
                } else {
                    self.consecutive_failures = 0;
                }
                Decision::Keep
            }
            Event::CarrierRejected => Decision::Keep,
            Event::AllRejected { family } => {
                if let Some(flag) = self.rejected_families.get_mut(family) {
                    *flag = true;
                }
                if self.rejected_families.iter().all(|flag| *flag) {
                    Decision::Switch
                } else {
                    Decision::Keep
                }
            }
            Event::Unauthorized => {
                self.blocked = true;
                Decision::Keep
            }
            Event::Incompatible => {
                self.blocked = true;
                Decision::Keep
            }
        }
    }

    fn tick(&mut self, now: Instant) -> Decision {
        // 鉴权/协议不兼容与地址无关：换地址只会把同一条错误再打一遍，等人工处理
        if self.blocked {
            return Decision::Keep;
        }
        if !self.ever_established && now.duration_since(self.started) >= CONNECT_GRACE {
            Decision::Switch
        } else {
            Decision::Keep
        }
    }
}

/// 带 ±20% 抖动的休眠，避免大量客户端同时重连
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

/// 可被取消的退避休眠：切地址时要立刻停掉旧地址上的重连循环
async fn sleep_cancellable(base: Duration, cancel: &CancellationToken) {
    tokio::select! {
        _ = cancel.cancelled() => {}
        _ = sleep_with_jitter(base) => {}
    }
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

    fn policy_with(families: usize, start: Instant) -> AddressPolicy {
        AddressPolicy::new(families, start)
    }

    #[test]
    fn switches_when_no_session_within_grace() {
        let start = Instant::now();
        let mut policy = policy_with(1, start);
        assert_eq!(policy.tick(start + Duration::from_secs(7)), Decision::Keep);
        assert_eq!(
            policy.tick(start + Duration::from_secs(8)),
            Decision::Switch
        );
    }

    #[test]
    fn established_session_suppresses_grace_timeout() {
        let start = Instant::now();
        let mut policy = policy_with(1, start);
        assert_eq!(
            policy.on_event(
                Event::Established { family: 0 },
                start + Duration::from_secs(1)
            ),
            Decision::Keep
        );
        assert_eq!(policy.tick(start + Duration::from_secs(60)), Decision::Keep);
    }

    #[test]
    fn three_disconnects_within_window_switch_address() {
        let start = Instant::now();
        let mut policy = policy_with(1, start);
        for seconds in [1, 10] {
            assert_eq!(
                policy.on_event(
                    Event::Disconnected {
                        uptime: Duration::from_secs(2)
                    },
                    start + Duration::from_secs(seconds)
                ),
                Decision::Keep
            );
        }
        assert_eq!(
            policy.on_event(
                Event::Disconnected {
                    uptime: Duration::from_secs(2)
                },
                start + Duration::from_secs(20)
            ),
            Decision::Switch
        );
    }

    #[test]
    fn disconnects_outside_window_do_not_accumulate() {
        let start = Instant::now();
        let mut policy = policy_with(1, start);
        for seconds in [1, 70, 140] {
            assert_eq!(
                policy.on_event(
                    Event::Disconnected {
                        uptime: Duration::from_secs(2)
                    },
                    start + Duration::from_secs(seconds)
                ),
                Decision::Keep,
                "相隔超过 60s 的断开不应累计"
            );
        }
    }

    #[test]
    fn three_consecutive_failures_switch_address() {
        let start = Instant::now();
        let mut policy = policy_with(1, start);
        assert_eq!(
            policy.on_event(Event::NetworkFailure, start),
            Decision::Keep
        );
        assert_eq!(
            policy.on_event(Event::NetworkFailure, start),
            Decision::Keep
        );
        // 建立过会话后失败计数清零；会话断开后重新从 1 开始累计
        assert_eq!(
            policy.on_event(Event::Established { family: 0 }, start),
            Decision::Keep
        );
        assert_eq!(
            policy.on_event(
                Event::Disconnected {
                    uptime: Duration::from_secs(2)
                },
                start + Duration::from_secs(1)
            ),
            Decision::Keep
        );
        assert_eq!(
            policy.on_event(Event::NetworkFailure, start + Duration::from_secs(1)),
            Decision::Keep
        );
        assert_eq!(
            policy.on_event(Event::NetworkFailure, start + Duration::from_secs(1)),
            Decision::Keep
        );
        assert_eq!(
            policy.on_event(Event::NetworkFailure, start + Duration::from_secs(1)),
            Decision::Switch
        );
    }

    #[test]
    fn failures_do_not_switch_while_another_family_is_online() {
        let start = Instant::now();
        let mut policy = policy_with(2, start);
        assert_eq!(
            policy.on_event(Event::Established { family: 0 }, start),
            Decision::Keep
        );
        for _ in 0..5 {
            assert_eq!(
                policy.on_event(Event::NetworkFailure, start + Duration::from_secs(1)),
                Decision::Keep,
                "还有会话在线时，另一族重连失败不应切地址"
            );
        }
    }

    #[test]
    fn unauthorized_never_switches_by_timeout() {
        let start = Instant::now();
        let mut policy = policy_with(1, start);
        assert_eq!(policy.on_event(Event::Unauthorized, start), Decision::Keep);
        assert_eq!(
            policy.tick(start + Duration::from_secs(600)),
            Decision::Keep
        );
    }

    #[test]
    fn all_families_rejected_switch_but_one_is_kept() {
        let start = Instant::now();
        let mut policy = policy_with(2, start);
        assert_eq!(
            policy.on_event(Event::AllRejected { family: 0 }, start),
            Decision::Keep,
            "还有另一个族可用时不应切地址"
        );
        assert_eq!(
            policy.on_event(Event::AllRejected { family: 1 }, start),
            Decision::Switch
        );
    }

    #[test]
    fn recovered_family_clears_its_rejected_flag() {
        let start = Instant::now();
        let mut policy = policy_with(2, start);
        assert_eq!(
            policy.on_event(Event::AllRejected { family: 0 }, start),
            Decision::Keep
        );
        // 该族后来恢复：清除自己的「全部被拒」标记
        assert_eq!(
            policy.on_event(Event::Established { family: 0 }, start),
            Decision::Keep
        );
        // 另一族现在被拒，不应因此切走（第一族已经恢复）
        assert_eq!(
            policy.on_event(Event::AllRejected { family: 1 }, start),
            Decision::Keep
        );
    }

    #[test]
    fn incompatible_never_switches_by_timeout_or_failures() {
        let start = Instant::now();
        let mut policy = policy_with(1, start);
        assert_eq!(policy.on_event(Event::Incompatible, start), Decision::Keep);
        assert_eq!(
            policy.tick(start + Duration::from_secs(600)),
            Decision::Keep,
            "协议不兼容换地址也不会好"
        );
        for _ in 0..5 {
            assert_eq!(
                policy.on_event(Event::NetworkFailure, start + Duration::from_secs(1)),
                Decision::Keep
            );
        }
    }
}

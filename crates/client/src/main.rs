//! `frlc`：读 `frlc.toml`（或命令行参数）接入服务端，隧道与策略全部由服务端下发。
//!
//! 连接信息有三种来源，**整块**选择（见 [`cli`]）：命令行（`--token` / `--server`）>
//! 环境变量 `FRL_TOKEN` > 可执行文件旁的 `frlc.toml`。配置文件是「持久默认」，命令行是
//! 「本次覆盖」，两者都保留：装机与开机自启靠后者，端到端脚本与临时排查靠前者。
//!
//! 一条接入码对应一台服务器；地址不进接入码，由配置里的 `addresses`（或 `--server`）给。
//! 同一台服务器可以**固定顺序给出多个地址**，客户端同一时刻只用一个：当前地址稳定就
//! 继续用，只有它故障 / 不稳定时才切下一个，切走之后不主动切回。同一地址内 TCP 族
//! （wss / httpupgrade）与 UDP 族（quic）并行持有会话；族内按接入码里的方式顺序尝试。
//!
//! 本文件只做装配：配置与连接计划在 [`config`] / [`cli`]，重连 / 切换 / 退避在
//! [`supervisor`]，单次会话的握手与转发在 [`session`]。

#![forbid(unsafe_code)]

mod cli;
mod config;
mod session;
mod supervisor;

use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Parser;

/// 单次承载建连超时
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(frl_proto::CONNECT_TIMEOUT_SECS);

/// 服务身份：SCM 服务名 / systemd unit 名都是 `frlc`
const SERVICE: frl_service::ServiceSpec = frl_service::ServiceSpec {
    name: "frlc",
    display_name: "ferriline 客户端",
    description: "ferriline 客户端：读 frlc.toml，出站连接到服务端",
};

fn main() -> Result<()> {
    let cli = cli::Cli::parse();

    // 服务管理既不解析接入码也不建连：只把配置文件路径写进服务参数
    if let Some(cli::Command::Service { action }) = &cli.command {
        return service_command(&cli, action);
    }

    if cli.run_as_service {
        #[cfg(windows)]
        {
            return run_as_windows_service(cli);
        }
        #[cfg(not(windows))]
        {
            anyhow::bail!(
                "--run-as-service 只用于 Windows 服务；Linux 由 systemd 直接拉起，执行 frlc service install"
            );
        }
    }

    // 显式建运行时：服务模式下 main 要直接进入 SCM dispatcher（它会阻塞到服务停止）
    let runtime = tokio::runtime::Runtime::new().context("创建 Tokio 运行时失败")?;
    runtime.block_on(async_main(cli, None))
}

/// Windows 服务入口：SCM 拉起后由 dispatcher 在后台线程调用，直到服务停止才返回
#[cfg(windows)]
fn run_as_windows_service(cli: cli::Cli) -> Result<()> {
    frl_service::run_as_service(&SERVICE, move |ctx| async move {
        async_main(cli, Some(ctx)).await
    })
}

/// 主体逻辑；`service` 为 `Some` 表示当前进程由 Windows 服务控制器拉起
async fn async_main(cli: cli::Cli, service: Option<frl_service::ServiceContext>) -> Result<()> {
    // 与服务端同一顺序：先读配置（日志级别就在里面），再自检，最后才建连
    let config_path = cli.config_path();
    let loaded = config::load(&config_path)?;

    if cli.check_config {
        return cli::check_config(&cli, &loaded);
    }

    let (level, format) = cli::effective_log(&cli, &loaded.config)?;
    frl_service::init_tracing(&level, format == "json", SERVICE.name, service.is_some());
    // 配置文件可能不在当前目录（默认在 exe 目录），第一条日志就把来源钉死
    tracing::info!(
        path = %config_path.display(),
        existed = loaded.existed,
        "客户端配置已加载"
    );
    // 显式安装加密后端，不依赖 rustls 的隐式自动安装
    frl_transport::tls::install_crypto_provider();

    let plans = cli::resolve(&cli, &loaded.config)?;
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

    supervisor::run(plans, service).await
}

/// `frlc service`：注册 / 卸载 / 启停 / 状态
///
/// 安装不再需要 token / 地址：它们都在配置文件里，服务参数只留 `--config`。
/// 安装前先解析一遍配置——否则会得到一个「装好了但每次启动都失败」的服务，
/// 而 Windows 服务的失败在 services.msc 里只有一句「进程意外终止」。
fn service_command(cli: &cli::Cli, action: &cli::ServiceAction) -> Result<()> {
    let action = match action {
        cli::ServiceAction::Install { start_type } => {
            // 未指定就不改启动类型：重复 install 只改配置时不该把手动服务改回自启
            let start_type = start_type
                .as_deref()
                .map(frl_service::StartType::parse)
                .transpose()?;
            // 服务的工作目录与安装者的当前目录不同，路径必须先落成绝对路径
            let config_path = frl_service::absolute_path(&cli.config_path())?;
            if !config_path.exists() {
                bail!(
                    "配置文件不存在: {}（先 cp frlc.toml.example frlc.toml 填好接入码，或用 --config 指定别的路径）",
                    config_path.display()
                );
            }
            let loaded = config::load(&config_path)?;
            if loaded.config.enabled().count() == 0 {
                bail!(
                    "配置文件里没有启用的服务器: {}（[[server]] 为空或全部 enabled = false）",
                    config_path.display()
                );
            }
            println!("服务使用的配置: {}", config_path.display());
            println!("{}", loaded.config.describe());
            frl_service::Action::Install {
                // 凭据只存在配置文件里（或它指向的 token 文件），不进服务参数
                args: vec![
                    "--config".to_string(),
                    config_path.to_string_lossy().into_owned(),
                ],
                start_type,
            }
        }
        cli::ServiceAction::Uninstall => frl_service::Action::Uninstall,
        cli::ServiceAction::Start => frl_service::Action::Start,
        cli::ServiceAction::Stop => frl_service::Action::Stop,
        cli::ServiceAction::Restart => frl_service::Action::Restart,
        cli::ServiceAction::Status => frl_service::Action::Status,
    };
    frl_service::run(action, &SERVICE)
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

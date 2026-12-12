//! `frl-client`：接入码 + 服务端地址启动，隧道与策略全部由服务端下发。
//!
//! 一条接入码对应一台服务器；地址不进接入码，由 `--server` 显式提供。同一台服务器可以
//! **固定顺序给出多个地址**（`--server host:8024,8443`），客户端同一时刻只用一个：
//! 当前地址稳定就继续用，只有它故障 / 不稳定时才切下一个，切走之后不主动切回。
//!
//! 同一地址内 TCP 族（wss / httpupgrade）与 UDP 族（quic）并行持有会话；族内按接入码里的
//! 方式顺序尝试。要同时接入多台独立服务器时，重复 `--token` / `--server` 按顺序配对。
//!
//! 本文件只做装配：参数解析与连接计划在 [`cli`]，重连 / 切换 / 退避在 [`supervisor`]，
//! 单次会话的握手与转发在 [`session`]。

#![forbid(unsafe_code)]

mod cli;
mod session;
mod supervisor;

use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;

/// 单次承载建连超时
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(frl_proto::CONNECT_TIMEOUT_SECS);

/// 服务身份：SCM 服务名 / systemd unit 名都是 `frl-client`
const SERVICE: frl_service::ServiceSpec = frl_service::ServiceSpec {
    name: "frl-client",
    display_name: "ferriline 客户端",
    description: "ferriline 客户端：零配置接入码，出站连接到服务端",
};

fn main() -> Result<()> {
    let cli = cli::Cli::parse();

    // 服务管理既不解析接入码也不建连：安装时只把已有的 token 文件与地址写进服务参数
    if let Some(cli::Command::Service { action }) = &cli.command {
        return service_command(action);
    }

    if cli.run_as_service {
        #[cfg(windows)]
        {
            return run_as_windows_service(cli);
        }
        #[cfg(not(windows))]
        {
            anyhow::bail!(
                "--run-as-service 只用于 Windows 服务；Linux 由 systemd 直接拉起，执行 frl-client service install"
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
    cli::init_tracing(&cli, SERVICE.name, service.is_some())?;
    // 显式安装加密后端，不依赖 rustls 的隐式自动安装
    frl_transport::tls::install_crypto_provider();

    let plans = cli::resolve(&cli)?;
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

/// `frl-client service`：注册 / 卸载 / 启停 / 状态
fn service_command(action: &cli::ServiceAction) -> Result<()> {
    let action = match action {
        cli::ServiceAction::Install {
            token_file,
            server,
            start_type,
        } => {
            // 未指定就不改启动类型：重复 install 只改配置时不该把手动服务改回自启
            let start_type = start_type
                .as_deref()
                .map(frl_service::StartType::parse)
                .transpose()?;
            let token_file = frl_service::absolute_path(token_file)?;
            if !token_file.exists() {
                eprintln!(
                    "[WARNING] 接入码文件不存在: {}（服务启动后会反复重试直到文件就位）",
                    token_file.display()
                );
            }
            println!("服务使用接入码文件: {}", token_file.display());
            println!("服务端地址: {server}");
            frl_service::Action::Install {
                // 接入码不进命令行（SCM 服务参数 / /proc 都能看到），只写文件路径
                args: vec![
                    "--token-file".to_string(),
                    token_file.to_string_lossy().into_owned(),
                    "--server".to_string(),
                    server.clone(),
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

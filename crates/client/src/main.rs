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

use anyhow::Result;
use clap::Parser;

/// 单次承载建连超时
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(frl_proto::CONNECT_TIMEOUT_SECS);

#[tokio::main]
async fn main() -> Result<()> {
    let cli = cli::Cli::parse();
    cli::init_tracing(&cli)?;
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

    supervisor::run(plans).await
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

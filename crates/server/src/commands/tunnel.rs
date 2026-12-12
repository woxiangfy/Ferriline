//! `frl tunnel`：隧道列表与启停。
//!
//! 新增只在管理面（策略闸门、端口分配与审计都在那里）；CLI 只读本地库与改开关，
//! 省得为「同一件事」维护两套语义。

use anyhow::{Result, bail};

use crate::cli::TunnelAction;
use crate::store::{ClientRow, Store, TunnelRow};

pub(crate) async fn tunnel_command(store: &Store, action: TunnelAction) -> Result<()> {
    match action {
        TunnelAction::List => {
            let clients = store.clients().await?;
            print_tunnels(&store.tunnels().await?, &clients);
            Ok(())
        }
        TunnelAction::Enable { client, name } => set_tunnel(store, &client, &name, true).await,
        TunnelAction::Disable { client, name } => set_tunnel(store, &client, &name, false).await,
    }
}

async fn set_tunnel(store: &Store, client: &str, name: &str, enabled: bool) -> Result<()> {
    let Some(owner) = store.client_by_name(client).await? else {
        bail!("客户端不存在: {client}");
    };
    if !store.set_tunnel_enabled(owner.id, name, enabled).await? {
        bail!("隧道不存在: {client}/{name}");
    }
    println!(
        "已{}隧道 {client}/{name}（服务端 3s 内生效）",
        if enabled { "启用" } else { "禁用" }
    );
    Ok(())
}

fn print_tunnels(tunnels: &[TunnelRow], clients: &[ClientRow]) {
    if tunnels.is_empty() {
        println!("暂无隧道");
        return;
    }
    let names: std::collections::HashMap<i64, &str> = clients
        .iter()
        .map(|client| (client.id, client.name.as_str()))
        .collect();
    println!(
        "{:<4} {:<12} {:<12} {:<5} {:<8} {:<22} {:<6} {:<8} 最近错误",
        "ID", "客户端", "名称", "类型", "对外", "目标", "启用", "状态"
    );
    for tunnel in tunnels {
        println!(
            "{:<4} {:<12} {:<12} {:<5} {:<8} {:<22} {:<6} {:<8} {}",
            tunnel.id,
            names.get(&tunnel.client_id).copied().unwrap_or("-"),
            tunnel.name,
            tunnel.kind,
            tunnel.public_port,
            format!("{}:{}", tunnel.target_host, tunnel.target_port),
            if tunnel.enabled != 0 { "是" } else { "否" },
            tunnel.state,
            tunnel.last_error.clone().unwrap_or_else(|| "-".to_string())
        );
        if !tunnel.allow_countries.is_empty() || !tunnel.deny_countries.is_empty() {
            println!(
                "     来源国家  allow={} deny={}",
                if tunnel.allow_countries.is_empty() {
                    "-"
                } else {
                    &tunnel.allow_countries
                },
                if tunnel.deny_countries.is_empty() {
                    "-"
                } else {
                    &tunnel.deny_countries
                }
            );
        }
        if tunnel.proxy_proto != "none" && !tunnel.proxy_proto.is_empty() {
            println!("     PROXY protocol  {}", tunnel.proxy_proto);
        }
    }
}

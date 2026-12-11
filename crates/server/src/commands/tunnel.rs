//! `frl tunnel`：隧道增删改查与端口分配。

use anyhow::{Context, Result, bail};

use crate::allocator;
use crate::cli::TunnelAction;
use crate::config::Config;
use crate::store::{ClientRow, Store, TunnelRow};

pub(crate) async fn tunnel_command(
    config: &Config,
    store: &Store,
    action: TunnelAction,
) -> Result<()> {
    match action {
        TunnelAction::Add {
            client,
            name,
            kind,
            port,
            target,
            sni_host,
            allow_cidrs,
            deny_cidrs,
            allow_countries,
            deny_countries,
            rate_kbps,
            proxy_proto,
        } => {
            let Some(owner) = store.client_by_name(&client).await? else {
                bail!("客户端不存在: {client}");
            };
            if !frl_proto::stream::is_tunnel_kind(kind.as_str()) {
                bail!("隧道类型非法: {kind}（可选 tcp/udp/sni）");
            }
            let (host, target_port) = parse_target(&target)?;
            // 值域在 CLI 先挡一次，store 还会再校验（REST 与手工改库都走同一套）
            let proxy = frl_proto::stream::ProxyMode::parse(&proxy_proto).with_context(|| {
                format!("proxy_proto 非法: {proxy_proto}（可选 none / v1 / v2）")
            })?;
            if kind == "udp" && proxy != frl_proto::stream::ProxyMode::None {
                bail!("UDP 隧道不支持 PROXY protocol，请用 --proxy-proto none");
            }
            let proxy_proto = proxy.as_str();
            // 先归一化（小写 / 空格 / 重复项），后面判断「是否为空」与展示都用同一份值
            let allow_countries =
                crate::geo::normalize_list(allow_countries.as_deref().unwrap_or(""))?;
            let deny_countries =
                crate::geo::normalize_list(deny_countries.as_deref().unwrap_or(""))?;
            // 库不可用时不落库：否则会建出一条「永远拒绝一切来源」的隧道
            if !allow_countries.is_empty() || !deny_countries.is_empty() {
                crate::geo::GeoStore::new(config.geoip_dir())
                    .load()
                    .with_context(|| {
                        format!(
                            "GeoIP 库不可用（{}），无法配置国家名单",
                            config.geoip_dir().display()
                        )
                    })?;
            }
            let (id, port) = allocator::TunnelWriter::default()
                .create(
                    store,
                    allocator::NewTunnel {
                        client_id: owner.id,
                        name: &name,
                        kind: &kind,
                        public_port: port,
                        sni_host: sni_host.as_deref().unwrap_or("").trim(),
                        target_host: &host,
                        target_port,
                        allow_cidrs: allow_cidrs.as_deref().unwrap_or("").trim(),
                        deny_cidrs: deny_cidrs.as_deref().unwrap_or("").trim(),
                        allow_countries: &allow_countries,
                        deny_countries: &deny_countries,
                        rate_kbps,
                        proxy_proto,
                    },
                )
                .await?;
            println!("已新增隧道 #{id} {name}（客户端 {client}）");
            println!("  类型  {kind}");
            println!("  对外  0.0.0.0:{port}");
            println!("  目标  {host}:{target_port}");
            if proxy != frl_proto::stream::ProxyMode::None {
                println!(
                    "  PROXY {}（目标监听需开启 proxy_protocol 才会生效）",
                    proxy.as_str()
                );
            }
            if !allow_countries.is_empty() || !deny_countries.is_empty() {
                println!(
                    "  国家  allow={} deny={}",
                    if allow_countries.is_empty() {
                        "-"
                    } else {
                        allow_countries.as_str()
                    },
                    if deny_countries.is_empty() {
                        "-"
                    } else {
                        deny_countries.as_str()
                    }
                );
            }
            println!("服务端 3s 内自动生效（轮询兜底；CLI 与服务端不是同一进程，无法即时通知）");
            Ok(())
        }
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

/// 解析 `host:port`（IPv6 需自行加方括号，M1 不处理）
pub(crate) fn parse_target(target: &str) -> Result<(String, u16)> {
    let (host, port) = target
        .rsplit_once(':')
        .with_context(|| format!("目标地址格式应为 host:port: {target}"))?;
    if host.is_empty() {
        bail!("目标主机不能为空");
    }
    let port: u16 = port
        .parse()
        .with_context(|| format!("目标端口非法: {port}"))?;
    if port == 0 {
        bail!("目标端口不能为 0");
    }
    Ok((host.to_string(), port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_parsing() {
        assert_eq!(
            parse_target("127.0.0.1:22").unwrap(),
            ("127.0.0.1".to_string(), 22)
        );
        assert!(parse_target("127.0.0.1").is_err());
        assert!(parse_target(":22").is_err());
        assert!(parse_target("host:0").is_err());
        assert!(parse_target("host:70000").is_err());
    }
}

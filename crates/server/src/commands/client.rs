//! `frl client`：客户端登记与接入码签发。

use anyhow::Result;

use crate::cli::ClientAction;
use crate::config::Config;
use crate::store::{Store, now_ms};
use crate::timefmt::format_ms;
use crate::{cert, enroll};

pub(crate) async fn client_command(
    config: &Config,
    store: &Store,
    action: ClientAction,
) -> Result<()> {
    match action {
        ClientAction::Add {
            name,
            enroll_ttl_hours,
            token_ttl_days,
            remark,
        } => {
            let now = now_ms();
            let enroll_expires_at =
                (enroll_ttl_hours > 0).then(|| now + (enroll_ttl_hours as i64) * 3600 * 1000);
            let token_expires_at =
                (token_ttl_days > 0).then(|| now + (token_ttl_days as i64) * 86_400 * 1000);

            let endpoints = store.bridge_endpoints().await?;
            let methods = enroll::invite_methods(&endpoints);
            if methods.is_empty() {
                anyhow::bail!(
                    "没有可用的接入点：请先启用至少一个接入点，并勾选 wss / httpupgrade / quic 之一"
                );
            }

            let (id, token) = store
                .add_client(
                    &name,
                    enroll_expires_at,
                    token_expires_at,
                    remark.as_deref(),
                )
                .await?;

            let server_cert = cert::ensure_cert(&config.tls_dir())?;
            if server_cert.generated {
                println!("提示：本次新建了自签证书，旧接入码将全部失效");
            }
            let public_host = store.public_host().await?;
            let path = store.bridge_path().await?;
            let invite = enroll::build_invite(&path, &methods, &server_cert.pin, &token, &name);

            println!("已创建客户端 #{id} {name}");
            println!("接入码（只展示一次，请立即保存）:");
            println!();
            println!("{invite}");
            println!();
            match enroll::port_hint(&endpoints, &public_host) {
                Some(hint) => {
                    let count = enroll::enabled_endpoints(&endpoints)
                        .into_iter()
                        .filter(|row| enroll::listen_port(&row.listen).is_some())
                        .count();
                    if count > 1 {
                        println!(
                            "提示：服务器有 {count} 个接入点；客户端按顺序尝试，只在当前地址故障时才切下一个"
                        );
                    }
                    println!("客户端启动命令（地址按实际公网 IP / 端口映射调整）:");
                    println!("  frl-client --token \"{invite}\" --server {hint}");
                }
                None => {
                    println!("警告：没有可用的接入点，客户端无法连接；请先添加并启用接入点");
                    println!("客户端启动命令:");
                    println!("  frl-client --token \"{invite}\" --server <服务器地址>:<端口>");
                }
            }
            Ok(())
        }
        ClientAction::List => {
            let clients = store.clients().await?;
            if clients.is_empty() {
                println!("暂无客户端");
                return Ok(());
            }
            println!(
                "{:<4} {:<20} {:<6} {:<10} {:<10} 凭据到期",
                "ID", "名称", "启用", "在线", "接入时间"
            );
            for client in clients {
                println!(
                    "{:<4} {:<20} {:<6} {:<10} {:<10} {}",
                    client.id,
                    client.name,
                    if client.enabled != 0 { "是" } else { "否" },
                    if client.online != 0 { "是" } else { "否" },
                    client
                        .enrolled_at
                        .map(format_ms)
                        .unwrap_or_else(|| "未接入".to_string()),
                    client
                        .token_expires_at
                        .map(format_ms)
                        .unwrap_or_else(|| "不限".to_string()),
                );
            }
            Ok(())
        }
    }
}

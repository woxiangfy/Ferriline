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
            let endpoints = store.bridge_endpoints().await?;
            let public_host = store.public_host().await?;
            let invite =
                enroll::build_invite(&public_host, &endpoints, &server_cert.pin, &token, &name);

            println!("已创建客户端 #{id} {name}");
            println!("接入码（只展示一次，请立即保存）:");
            println!();
            println!("{invite}");
            println!();
            println!("客户端启动命令:");
            println!("  frl-client --token \"{invite}\"");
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

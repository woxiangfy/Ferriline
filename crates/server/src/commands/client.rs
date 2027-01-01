//! `frl client`：客户端列表。
//!
//! 登记与发码只在管理面（那里才有安全策略闸门与审计）；CLI 只读本地库，方便排障。

use anyhow::Result;

use crate::cli::ClientAction;
use crate::store::Store;
use crate::timefmt::format_utc_ms;

pub(crate) async fn client_command(store: &Store, action: ClientAction) -> Result<()> {
    match action {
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
                        .map(format_utc_ms)
                        .unwrap_or_else(|| "未接入".to_string()),
                    client
                        .token_expires_at
                        .map(format_utc_ms)
                        .unwrap_or_else(|| "不限".to_string()),
                );
            }
            Ok(())
        }
    }
}

//! `frl config`：配置导出/导入（DB 备份与迁移）。

use anyhow::{Context, Result};

use crate::cli::ConfigAction;
use crate::store::{self, Store};

pub(crate) async fn config_command(store: &Store, action: ConfigAction) -> Result<()> {
    match action {
        ConfigAction::Export { out } => {
            let bundle = store.export_config().await?;
            let text = serde_json::to_string_pretty(&bundle).context("序列化配置失败")?;
            if let Some(parent) = out.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("创建目录失败: {}", parent.display()))?;
            }
            std::fs::write(&out, text).with_context(|| format!("写入失败: {}", out.display()))?;
            println!(
                "已导出到 {}：设置 {}、接入点 {}、客户端 {}、隧道 {}",
                out.display(),
                bundle.settings.len(),
                bundle.endpoints.len(),
                bundle.clients.len(),
                bundle.tunnels.len()
            );
            println!("注意：文件含 token 哈希（等同凭据），请按密钥保管");
            Ok(())
        }
        ConfigAction::Import { input, dry_run } => {
            let text = std::fs::read_to_string(&input)
                .with_context(|| format!("读取失败: {}", input.display()))?;
            let bundle: store::ConfigBundle =
                serde_json::from_str(&text).context("解析配置 JSON 失败")?;
            if dry_run {
                println!(
                    "dry-run：将导入 设置 {}、接入点 {}、客户端 {}、隧道 {}",
                    bundle.settings.len(),
                    bundle.endpoints.len(),
                    bundle.clients.len(),
                    bundle.tunnels.len()
                );
                return Ok(());
            }
            let report = store.import_config(&bundle).await?;
            println!(
                "导入完成：设置 {}、接入点 {}、客户端 {}、隧道 {}；跳过 {} 条",
                report.settings,
                report.endpoints,
                report.clients,
                report.tunnels,
                report.skipped.len()
            );
            for skipped in &report.skipped {
                println!("  跳过: {skipped}");
            }
            println!(
                "接入点与方式变更需要重启服务端（或用管理面「重载监听」）才生效；在线客户端会在下次对齐时拿到新配置"
            );
            Ok(())
        }
    }
}

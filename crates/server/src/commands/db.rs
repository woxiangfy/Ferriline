//! `frl db`：数据库快照（备份 / 恢复 / 校验）。

use anyhow::Result;

use crate::cli::DbAction;
use crate::config::Config;
use crate::store::{self, Store};

/// 数据库快照：备份 / 恢复 / 校验
///
/// 与其它子命令的区别是「不打开服务端」：恢复要在服务端停止时进行，若先
/// `Store::open` 再覆盖文件，进程手里还握着旧句柄，磁盘与内存会各说各话。
pub(crate) async fn db_command(config: &Config, action: DbAction) -> Result<()> {
    match action {
        DbAction::Backup { out } => {
            let dir = out.unwrap_or_else(|| config.data_dir.join("backups"));
            let store = Store::open(&config.data_dir).await?;
            let path = store.backup_to(&dir).await?;
            println!("已备份：{}", path.display());
        }
        DbAction::Check { path } => {
            let path = path.unwrap_or_else(|| config.data_dir.join("frl.db"));
            let conclusion = store::backup::integrity_of(&path).await?;
            let version = store::backup::schema_version_of(&path).await?;
            let builtin = store::backup::builtin_schema_version();
            println!("文件：{}", path.display());
            println!("完整性：{conclusion}");
            println!("schema 版本：{version}（本二进制支持到 {builtin}）");
            if version > builtin {
                println!("注意：该文件来自更新的版本，旧二进制无法安全打开");
            }
            if !conclusion.eq_ignore_ascii_case("ok") {
                anyhow::bail!("完整性检查未通过：{conclusion}");
            }
        }
        DbAction::Restore { input, force } => {
            let target = store::backup::restore_from(&input, &config.data_dir, force).await?;
            println!("已恢复到：{}", target.display());
            println!("提示：请确认服务端已停止，再启动它以按需补齐迁移");
        }
    }
    Ok(())
}

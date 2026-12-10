//! `frl setting`：设置项读写。

use anyhow::{Result, bail};

use crate::cli::SettingAction;
use crate::registry::Selection;
use crate::store::Store;

pub(crate) async fn setting_command(store: &Store, action: SettingAction) -> Result<()> {
    match action {
        SettingAction::List => {
            for key in ["public_host", Selection::KEY] {
                let value = store.setting(key).await?;
                let shown = match (key, value) {
                    (_, Some(value)) => value,
                    (Selection::KEY, None) => "primary_backup（默认）".to_string(),
                    _ => "（未设置）".to_string(),
                };
                println!("{key} = {shown}");
            }
            Ok(())
        }
        SettingAction::Set { key, value } => {
            // 选路策略是枚举值：写错一个词不报错、静默退回主备，比直接拒绝更难查
            if key == Selection::KEY && !matches!(value.as_str(), "primary_backup" | "round_robin")
            {
                bail!("data_plane 取值非法: {value}（可选 primary_backup / round_robin）");
            }
            store.set_setting(&key, &value).await?;
            if key == Selection::KEY {
                // 运行中的服务端把它缓存在内存里；CLI 只写库，热生效走管理面
                println!("已写入 {key} = {value}（运行中的服务端请用管理面改，可热生效）");
            } else {
                println!("已写入 {key} = {value}");
            }
            Ok(())
        }
    }
}

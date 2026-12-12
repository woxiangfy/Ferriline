//! `frl setting`：设置项读写。
//!
//! 可改的键与管理面共用同一份白名单（[`crate::store::SETTING_KEYS`]）：两边各记一份
//! 就会出现「页面能改、CLI 说没有这个键」，而且拼错的键会静默写进库、永远不生效。

use anyhow::{Result, bail};

use crate::cli::SettingAction;
use crate::registry::Selection;
use crate::store::{SETTING_KEYS, Store, is_editable_setting};

pub(crate) async fn setting_command(store: &Store, action: SettingAction) -> Result<()> {
    match action {
        SettingAction::List => {
            for key in SETTING_KEYS {
                let shown = match (store.setting(key).await?, key) {
                    (Some(value), _) => value,
                    (None, Selection::KEY) => {
                        format!("{}（默认）", Selection::parse(None).as_str())
                    }
                    (None, _) => "（未设置，使用默认值）".to_string(),
                };
                println!("{key} = {shown}");
            }
            Ok(())
        }
        SettingAction::Set { key, value } => {
            if !is_editable_setting(&key) {
                bail!("不支持的设置项: {key}（可用：{}）", SETTING_KEYS.join(", "));
            }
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

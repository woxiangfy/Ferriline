//! `frl setting`：设置项读写。
//!
//! 可改的键与管理面共用同一份白名单（[`crate::store::SETTING_KEYS`]）：两边各记一份
//! 就会出现「页面能改、CLI 说没有这个键」，而且拼错的键会静默写进库、永远不生效。

use anyhow::{Result, bail};

use crate::cli::SettingAction;
use crate::registry::Selection;
use crate::store::settings::keys;
use crate::store::{
    SETTING_KEYS, Store, is_editable_setting, max_sessions_default, validate_setting_value,
};

pub(crate) async fn setting_command(store: &Store, action: SettingAction) -> Result<()> {
    match action {
        SettingAction::List => {
            for key in SETTING_KEYS {
                let shown = match (store.setting(key).await?, key) {
                    (Some(value), _) => value,
                    (None, keys::DATA_PLANE) => {
                        format!("{}（默认）", Selection::parse(None).as_str())
                    }
                    (None, keys::MAX_SESSIONS_PER_CLIENT) => {
                        format!("{}（默认，CPU 核数 ≤8）", max_sessions_default())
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
            // 取值范围与枚举校验与管理面共用同一套（store 层）：CLI 只写库，写错一个词
            // 不报错的话，库里会留下永远不生效的值
            validate_setting_value(&key, &value).map_err(anyhow::Error::msg)?;
            store.set_setting(&key, &value).await?;
            if key == keys::DATA_PLANE {
                // 运行中的服务端把它缓存在内存里；CLI 只写库，热生效走管理面
                println!("已写入 {key} = {value}（运行中的服务端请用管理面改，可热生效）");
            } else if key == keys::LOG_DENIED_CONNECTIONS {
                // CLI 是另一个进程，唤不醒服务端里的 supervisor，只能等兜底轮询重算
                println!("已写入 {key} = {value}（运行中的服务端最迟 15s 生效；急用请走管理面）");
            } else {
                println!("已写入 {key} = {value}");
            }
            Ok(())
        }
    }
}

//! 服务身份与动作描述（平台无关）。

use anyhow::{Result, bail};

/// 一个二进制的服务身份
#[derive(Debug, Clone, Copy)]
pub struct ServiceSpec {
    /// SCM 内部服务名 / systemd unit 名（也是卸载、启停时用的标识）
    pub name: &'static str,
    /// services.msc 的「名称」列
    pub display_name: &'static str,
    /// 服务描述：services.msc 的「描述」列 / systemd 的 `Description=`
    pub description: &'static str,
}

/// 服务启动类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartType {
    /// 开机自启（Windows AutoStart / systemd enable）
    Auto,
    /// 手动启动（Windows OnDemand / systemd 不 enable）
    Manual,
    /// 禁用（Windows Disabled / systemd 不 enable，并取消已有的 enable）
    Disabled,
}

impl StartType {
    /// 解析 `--start-type` 的取值
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "auto" => Ok(Self::Auto),
            "manual" => Ok(Self::Manual),
            "disabled" => Ok(Self::Disabled),
            other => bail!("--start-type 取值非法: {other}（可选 auto/manual/disabled）"),
        }
    }

    /// 供输出使用的中文标签
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "自动",
            Self::Manual => "手动",
            Self::Disabled => "已禁用",
        }
    }
}

/// 对服务执行的动作
#[derive(Debug, Clone)]
pub enum Action {
    /// 注册服务：`args` 是服务启动时附加给可执行文件的完整参数（不含 `--run-as-service`）
    ///
    /// `start_type` 为 `None` 表示「不改启动类型」：首次安装按自动处理，重复安装时保留
    /// 服务当前的启动类型（否则只改一次配置就会把手工设成手动的服务悄悄改回自启）。
    Install {
        args: Vec<String>,
        start_type: Option<StartType>,
    },
    /// 卸载服务（先停止）
    Uninstall,
    /// 启动服务
    Start,
    /// 停止服务（优雅退出）
    Stop,
    /// 重启服务
    Restart,
    /// 查看服务状态
    Status,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_type_parses_known_values_only() {
        assert_eq!(StartType::parse("auto").unwrap(), StartType::Auto);
        assert_eq!(StartType::parse("manual").unwrap(), StartType::Manual);
        assert_eq!(StartType::parse("disabled").unwrap(), StartType::Disabled);
        assert!(StartType::parse("Auto").is_err(), "取值必须小写精确匹配");
        assert!(StartType::parse("").is_err());
    }

    #[test]
    fn start_type_labels_are_stable() {
        assert_eq!(StartType::Auto.label(), "自动");
        assert_eq!(StartType::Manual.label(), "手动");
        assert_eq!(StartType::Disabled.label(), "已禁用");
    }
}

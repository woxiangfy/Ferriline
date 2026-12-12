//! `frl service`：注册 / 卸载 / 启停 / 状态（Windows SCM 与 Linux systemd 同一套命令）。
//!
//! 只做「把服务身份和启动参数翻译给 [`frl_service`]」：注册细节、SCM 上报、systemd
//! unit 生成都在那个 crate 里，两个二进制共用，避免各写一套后漂移。

use anyhow::Result;

use crate::SERVICE;
use crate::cli::{Cli, ServiceAction};

pub(crate) fn service_command(cli: &Cli, action: ServiceAction) -> Result<()> {
    let action = match action {
        ServiceAction::Install { start_type } => {
            // 未指定就不改启动类型：重复 install 只改配置时不该把手动服务改回自启
            let start_type = start_type
                .as_deref()
                .map(frl_service::StartType::parse)
                .transpose()?;
            // 服务的工作目录是固定的（Windows 是 exe 目录，systemd 是 WorkingDirectory），
            // 与执行安装时的当前目录不同：路径必须先落成绝对路径。
            // 默认值已经是 exe 目录下的 frl.toml（绝对路径），显式相对路径按安装时的 cwd 解析。
            let config = frl_service::absolute_path(&cli.config_path())?;
            if !config.exists() {
                eprintln!(
                    "[WARNING] 配置文件不存在: {}（服务启动时会退回默认配置）",
                    config.display()
                );
            }
            println!("服务使用配置文件: {}", config.display());
            frl_service::Action::Install {
                args: vec![
                    "--config".to_string(),
                    config.to_string_lossy().into_owned(),
                    "server".to_string(),
                ],
                start_type,
            }
        }
        ServiceAction::Uninstall => frl_service::Action::Uninstall,
        ServiceAction::Start => frl_service::Action::Start,
        ServiceAction::Stop => frl_service::Action::Stop,
        ServiceAction::Restart => frl_service::Action::Restart,
        ServiceAction::Status => frl_service::Action::Status,
    };
    frl_service::run(action, &SERVICE)
}

//! 服务注册与管理（Windows SCM / Linux systemd）。
//!
//! 两个二进制共用这一层：`frl` 与 `frl-client` 只提供「服务名 + 启动参数」，注册、
//! 启停、状态查询与 Windows 服务入口的细节都收在这里，避免两边各写一套后漂移。
//!
//! - **Windows**：注册为 SCM 服务。进程内实现 service dispatcher（`--run-as-service`），
//!   由 SCM 拉起，按 StartPending → Running → StopPending → Stopped 上报状态；
//! - **Linux**：生成 systemd unit（`/etc/systemd/system/<name>.service`）并调用 systemctl。
//!
//! unsafe 只出现在 Windows 服务入口一处（`define_windows_service!` 宏展开内含 unsafe
//! 块），注册与管理全部走 `windows-service` 的安全封装；其余平台没有 unsafe。

#![deny(unsafe_code)]

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

mod spec;

pub use spec::{Action, ServiceSpec, StartType};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{ServiceContext, run_as_service};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::ServiceContext;

/// 把路径解析成绝对路径（相对路径以「执行安装时的当前目录」为基准）
///
/// 服务的工作目录是固定的（Windows 是 exe 所在目录，systemd 是 `WorkingDirectory`），
/// 与安装者的当前目录不同，所以写进服务参数的路径必须先落成绝对路径。
pub fn absolute_path(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let cwd = std::env::current_dir().context("无法获取当前工作目录")?;
    Ok(cwd.join(path))
}

/// 注册 / 启停 / 状态查询
pub fn run(action: Action, spec: &ServiceSpec) -> Result<()> {
    #[cfg(windows)]
    {
        windows::run(action, spec)
    }
    #[cfg(unix)]
    {
        unix::run(action, spec)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (action, spec);
        anyhow::bail!("当前平台不支持服务注册（仅 Windows / Linux）")
    }
}

/// 服务模式下 tracing 的输出文件：`<exe 目录>/logs/<服务名>.log`
///
/// Windows 服务的 stdout 没有接收方（Session 0 没有控制台），日志必须落文件；路径
/// 与旧的 NSSM 方案（`packaging/windows-service.ps1`）一致，升级后不用换地方看日志。
pub fn log_file_path(name: &str) -> Result<PathBuf> {
    let exe = std::env::current_exe().context("无法获取当前可执行文件路径")?;
    let dir = exe.parent().context("无法获取可执行文件所在目录")?;
    Ok(dir.join("logs").join(format!("{name}.log")))
}

/// 打开（必要时创建目录与文件）服务模式日志文件，追加写
pub fn open_log_file(name: &str) -> Result<std::fs::File> {
    let path = log_file_path(name)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("创建日志目录失败: {}", dir.display()))?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("打开日志文件失败: {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_path_keeps_absolute_input() {
        let path = std::env::current_dir().unwrap().join("frl.toml");
        assert_eq!(absolute_path(&path).unwrap(), path);
    }

    #[test]
    fn absolute_path_resolves_relative_against_cwd() {
        let cwd = std::env::current_dir().unwrap();
        let resolved = absolute_path(Path::new("frl.toml")).unwrap();
        assert!(resolved.is_absolute());
        assert_eq!(resolved, cwd.join("frl.toml"));
    }

    #[test]
    fn log_file_path_sits_next_to_the_exe() {
        let path = log_file_path("frl").unwrap();
        assert!(path.ends_with(Path::new("logs").join("frl.log")));
        assert!(path.is_absolute(), "服务日志必须落在确定位置");
    }
}

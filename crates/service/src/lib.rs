//! 服务注册与管理（Windows SCM / Linux systemd）。
//!
//! 两个二进制共用这一层：`frl` 与 `frlc` 只提供「服务名 + 启动参数」，注册、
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

mod log_config;
mod logfile;
mod spec;

pub use log_config::{
    DEFAULT_LOG_FORMAT, DEFAULT_LOG_LEVEL, LOG_FORMATS, LOG_LEVELS, validate_log_format,
    validate_log_level,
};
pub use logfile::{DEFAULT_KEEP, DEFAULT_MAX_BYTES, RotatingWriter};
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

/// 打开（必要时创建目录与文件）服务模式日志文件，按大小自动轮转
///
/// 纯追加写法在长期运行的服务上会写满系统盘——写满之后不只是服务挂，整机都受影响。
/// 轮转策略见 [`logfile`]：单文件 32 MiB、保留 5 份，最坏占用约 192 MiB。
pub fn open_log_file(name: &str) -> Result<RotatingWriter> {
    let path = log_file_path(name)?;
    RotatingWriter::open(&path, DEFAULT_MAX_BYTES, DEFAULT_KEEP)
        .with_context(|| format!("打开日志文件失败: {}", path.display()))
}

/// 初始化 tracing（两个二进制共用，避免各写一份后漂移）
///
/// `service_mode = true`（Windows 服务）时 stdout 没有接收方（Session 0 没有控制台），
/// 日志改写到 `<exe 目录>/logs/<service_name>.log`（按大小轮转，见 [`open_log_file`]），
/// 格式与前台运行保持一致。
/// 打不开日志文件不算致命：退回 stdout 并告警，免得服务因为日志路径起不来。
///
/// `level` 是 `RUST_LOG` 未设置时的默认级别；`json` 决定是否输出 JSON 行。
///
/// 时间戳用**进程本地时区**（默认 timer 打 UTC，与运维看日志的直觉不符）：
/// `2026-12-14 17:55:33.123`。文本与 JSON 两种格式都生效；JSON 行的 `timestamp`
/// 字段因此从 RFC3339 UTC 变为本地时区的字符串。
pub fn init_tracing(level: &str, json: bool, service_name: &str, service_mode: bool) {
    use std::io::IsTerminal;
    use tracing_subscriber::EnvFilter;
    use tracing_subscriber::fmt::writer::BoxMakeWriter;

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));
    // 重定向到文件/管道时不写 ANSI 颜色码：否则日志里混着控制字符，无法检索
    let (writer, ansi) = if service_mode {
        match open_log_file(service_name) {
            Ok(writer) => (BoxMakeWriter::new(writer), false),
            Err(err) => {
                eprintln!(
                    "[WARNING] 打开服务日志文件失败（日志会写 stdout，服务下将丢失）: {err:#}"
                );
                (BoxMakeWriter::new(std::io::stdout), false)
            }
        }
    } else {
        (
            BoxMakeWriter::new(std::io::stdout),
            std::io::stdout().is_terminal(),
        )
    };
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(ansi)
        .with_writer(writer)
        .with_timer(LocalTimer);
    if json {
        builder.json().init();
    } else {
        builder.init();
    }
    // 服务模式的 stderr 同样没有接收方：默认 panic hook 往 stderr 打的堆栈直接丢失，
    // 后台任务 panic 只剩下「功能静默失效」。前台 / systemd 保留原生 hook（stderr
    // 本来就被终端或 journald 收走），避免和 tracing 的 stdout 重复一行。
    if service_mode {
        install_panic_hook();
    }
}

/// 把 panic 也写进服务日志文件
///
/// 走 tracing 而不是自己拼文件：与服务日志同一去向、同一时间戳与格式，`json` 模式
/// 下仍是合法 JSON 行，`RUST_BACKTRACE` 打开时附带堆栈。panic 发生在持有日志锁的
/// 路径上概率极低（写文件失败只会返回 `Err`，不会 panic），且轮转写入器的锁已做
/// 毒化兜底，不会因 panic 二次死锁。
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let message = panic_payload_message(info.payload());
        let location = info
            .location()
            .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
            .unwrap_or_else(|| "<未知>".to_string());
        let thread = std::thread::current();
        let thread = thread.name().unwrap_or("<未命名>");
        let backtrace = std::backtrace::Backtrace::capture();
        if backtrace.status() == std::backtrace::BacktraceStatus::Captured {
            tracing::error!(%location, thread, backtrace = %backtrace, "线程 panic: {message}");
        } else {
            tracing::error!(%location, thread, "线程 panic: {message}");
        }
    }));
}

/// panic 负载转文本（`panic!("…")` 是 `&str`，带格式化的 `panic!` 是 `String`）
fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "<非字符串 panic 负载>".to_string()
    }
}

/// 本地时区日志时间戳：`%Y-%m-%d %H:%M:%S%.3f`（毫秒精度）
struct LocalTimer;

use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::FormatTime;

impl FormatTime for LocalTimer {
    fn format_time(&self, w: &mut Writer<'_>) -> std::fmt::Result {
        write!(
            w,
            "{}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 双端 build.rs 靠复制保持一致（尚无 build-dependency crate）：单边改动会让
    /// `frl --version` 与 `frlc --version` 的 commit 注入逻辑漂移，这里直接拦住。
    #[test]
    fn server_and_client_build_rs_stay_identical() {
        assert_eq!(
            include_str!("../../server/build.rs"),
            include_str!("../../client/build.rs"),
            "crates/server/build.rs 与 crates/client/build.rs 必须同步修改"
        );
    }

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

    #[test]
    fn panic_payload_message_handles_str_and_string() {
        let literal: &str = "静态消息";
        let owned = "越界: index 3".to_string();
        assert_eq!(
            panic_payload_message(&literal as &(dyn std::any::Any + Send)),
            "静态消息"
        );
        assert_eq!(
            panic_payload_message(&owned as &(dyn std::any::Any + Send)),
            "越界: index 3"
        );
        assert_eq!(
            panic_payload_message(&42u32 as &(dyn std::any::Any + Send)),
            "<非字符串 panic 负载>"
        );
    }
}

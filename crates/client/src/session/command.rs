//! 客户端命令通道：校验、内置命令、子进程执行与有界输出截断（14-command-channel.md）。
//!
//! 安全边界：argv 直接 exec 不经 shell；输出每流仅保留头 16 KiB + 尾 16 KiB（合计 ≤32 KiB）；
//! 超时先 TERM 后 KILL 并回 `timeout`；控制流断开即取消并终止子进程。

use std::collections::VecDeque;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use frl_proto::msg::{
    Command, CommandResult, CommandStatus, effective_command_timeout_ms, fail_reason,
    reject_reason, validate_argv,
};
use tokio_util::sync::CancellationToken;

use crate::config::CommandsConfig;

/// 每流头部保留字节数
const HEAD_CAP: usize = 16 * 1024;
/// 每流尾部保留字节数（头尾合计 32 KiB）
const TAIL_CAP: usize = 16 * 1024;
/// 子进程退出后等待管道读尽的窗口（孙进程可能仍持有写端）
const DRAIN_WINDOW: Duration = Duration::from_millis(500);
/// 超时先发 TERM 后等待退出的宽限
#[cfg(unix)]
const TERM_GRACE: Duration = Duration::from_secs(2);

/// 内置命令
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BuiltinKind {
    Restart,
    Reboot,
}

/// 一次命令的校验结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Prepared {
    Reject(&'static str),
    Builtin(BuiltinKind),
    Spawn(SpawnRequest),
}

/// 待执行的子进程命令
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SpawnRequest {
    pub(super) id: u64,
    pub(super) argv: Vec<String>,
    /// 已按服务端请求与本地 `max_timeout_ms` 取 min
    pub(super) timeout_ms: u32,
}

/// 命令执行上下文（随会话配置传入）
#[derive(Debug, Clone)]
pub(super) struct CommandContext {
    pub(super) config: CommandsConfig,
    pub(super) work_dir: PathBuf,
    pub(super) secure: bool,
}

/// 校验顺序固定：insecure → disabled → busy → 参数/内置（invalid_args / unknown_builtin）→ not_allowed
pub(super) fn evaluate(ctx: &CommandContext, command: &Command, busy: bool) -> Prepared {
    if !ctx.secure {
        return Prepared::Reject(reject_reason::INSECURE);
    }
    if !ctx.config.enabled {
        return Prepared::Reject(reject_reason::DISABLED);
    }
    if busy {
        return Prepared::Reject(reject_reason::BUSY);
    }
    if validate_argv(&command.argv).is_err() {
        return Prepared::Reject(reject_reason::INVALID_ARGS);
    }
    let timeout_ms = match effective_command_timeout_ms(Some(command.timeout_ms)) {
        Ok(value) => value,
        Err(_) => return Prepared::Reject(reject_reason::INVALID_ARGS),
    };
    let program = &command.argv[0];
    if program.starts_with('@') {
        let kind = match program.as_str() {
            "@restart" => BuiltinKind::Restart,
            "@reboot" => BuiltinKind::Reboot,
            _ => return Prepared::Reject(reject_reason::UNKNOWN_BUILTIN),
        };
        if command.argv.len() != 1 {
            return Prepared::Reject(reject_reason::INVALID_ARGS);
        }
        return Prepared::Builtin(kind);
    }
    if !ctx.config.allows(program) {
        return Prepared::Reject(reject_reason::NOT_ALLOWED);
    }
    Prepared::Spawn(SpawnRequest {
        id: command.id,
        argv: command.argv.clone(),
        timeout_ms: timeout_ms.min(ctx.config.max_timeout_ms),
    })
}

/// 有界输出采集：头 16 KiB + 尾 16 KiB 环形缓冲
#[derive(Debug, Clone, Default)]
struct Capture {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total: u64,
}

impl Capture {
    fn push(&mut self, chunk: &[u8]) {
        self.total += chunk.len() as u64;
        let mut data = chunk;
        if self.head.len() < HEAD_CAP {
            let take = (HEAD_CAP - self.head.len()).min(data.len());
            self.head.extend_from_slice(&data[..take]);
            data = &data[take..];
        }
        if data.is_empty() {
            return;
        }
        if data.len() >= TAIL_CAP {
            self.tail.clear();
            self.tail.extend(&data[data.len() - TAIL_CAP..]);
            return;
        }
        let overflow = (self.tail.len() + data.len()).saturating_sub(TAIL_CAP);
        if overflow > 0 {
            self.tail.drain(..overflow);
        }
        self.tail.extend(data);
    }
}

/// 单流快照（用于组装 `CommandResult`）
#[derive(Debug, Clone)]
struct StreamSnapshot {
    text: Option<String>,
    total: u64,
    truncated: bool,
    omitted: u64,
}

fn utf8_expected_len(byte: u8) -> usize {
    if byte < 0x80 {
        1
    } else if byte >> 5 == 0b110 {
        2
    } else if byte >> 4 == 0b1110 {
        3
    } else if byte >> 3 == 0b11110 {
        4
    } else {
        0
    }
}

/// 头部截断点落在多字节字符中间：向前收缩到字符边界
fn trim_incomplete_utf8_end(bytes: &[u8]) -> &[u8] {
    if bytes.is_empty() {
        return bytes;
    }
    let max_back = 3.min(bytes.len());
    for back in 0..max_back {
        let idx = bytes.len() - 1 - back;
        let byte = bytes[idx];
        if byte & 0xC0 == 0x80 {
            continue;
        }
        let expected = utf8_expected_len(byte);
        if expected == 0 {
            return bytes;
        }
        if expected > bytes.len() - idx {
            return &bytes[..idx];
        }
        return bytes;
    }
    bytes
}

/// 尾部截断点落在多字节字符中间：向后收缩跳过续字节
fn skip_utf8_continuations(bytes: &[u8]) -> &[u8] {
    let mut idx = 0;
    while idx < bytes.len() && bytes[idx] & 0xC0 == 0x80 {
        idx += 1;
    }
    &bytes[idx..]
}

impl Capture {
    fn snapshot(&self) -> StreamSnapshot {
        if self.total == 0 {
            return StreamSnapshot {
                text: None,
                total: 0,
                truncated: false,
                omitted: 0,
            };
        }
        let total = self.total as usize;
        let truncated = total > HEAD_CAP + TAIL_CAP;
        let (text, omitted) = if !truncated {
            let mut all = self.head.clone();
            all.extend(self.tail.iter().copied());
            (String::from_utf8_lossy(&all).into_owned(), 0usize)
        } else {
            let head = trim_incomplete_utf8_end(&self.head);
            let tail_raw: Vec<u8> = self.tail.iter().copied().collect();
            let tail = skip_utf8_continuations(&tail_raw);
            let mut text = String::from_utf8_lossy(head).into_owned();
            text.push_str(&String::from_utf8_lossy(tail));
            (text, total - HEAD_CAP - TAIL_CAP)
        };
        StreamSnapshot {
            text: if text.is_empty() { None } else { Some(text) },
            total: self.total,
            truncated,
            omitted: omitted as u64,
        }
    }
}

pub(super) struct CancelOnDrop(pub(super) CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// 同步执行一条子进程命令（由 `spawn_blocking` 调用）
pub(super) fn run_spawn_blocking(
    request: SpawnRequest,
    work_dir: PathBuf,
    cancel: CancellationToken,
) -> CommandResult {
    let started = Instant::now();
    let elapsed = || started.elapsed().as_millis() as u64;
    let id = request.id;
    let mut command = std::process::Command::new(&request.argv[0]);
    command
        .args(&request.argv[1..])
        .current_dir(&work_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            tracing::warn!(command_id = id, program = %request.argv[0], error = %err, "命令启动失败");
            return failed_result(id, fail_reason::SPAWN_FAILED, elapsed());
        }
    };

    let out_cap = Arc::new(Mutex::new(Capture::default()));
    let err_cap = Arc::new(Mutex::new(Capture::default()));
    let out_done = Arc::new(AtomicBool::new(false));
    let err_done = Arc::new(AtomicBool::new(false));
    let _out_reader = child
        .stdout
        .take()
        .map(|reader| spawn_reader(reader, Arc::clone(&out_cap), Arc::clone(&out_done)));
    let _err_reader = child
        .stderr
        .take()
        .map(|reader| spawn_reader(reader, Arc::clone(&err_cap), Arc::clone(&err_done)));

    let deadline = started + Duration::from_millis(u64::from(request.timeout_ms));
    let mut exit_status = None;
    let mut timed_out = false;
    let mut wait_failed = false;
    let mut cancelled = false;
    loop {
        if cancel.is_cancelled() {
            cancelled = true;
            terminate(&mut child);
            break;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_status = Some(status);
                break;
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(command_id = id, error = %err, "等待命令退出失败");
                wait_failed = true;
                let _ = child.kill();
                break;
            }
        }
        if Instant::now() >= deadline {
            timed_out = true;
            terminate(&mut child);
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    // 子进程已退出/被杀：有界等待管道读尽（孙进程可能仍持有写端）
    let drain_deadline = Instant::now() + DRAIN_WINDOW;
    while Instant::now() < drain_deadline
        && !(out_done.load(Ordering::Relaxed) && err_done.load(Ordering::Relaxed))
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    // 读线程可能仍在写，取快照（克隆）后不再等它们
    let out_snap = out_cap
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .snapshot();
    let err_snap = err_cap
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .snapshot();

    let duration_ms = elapsed();
    let truncated = out_snap.truncated || err_snap.truncated;
    let omitted_bytes = out_snap.omitted + err_snap.omitted;

    let (status, reason, exit_code, signal) = if cancelled {
        (
            CommandStatus::Failed,
            Some(fail_reason::INTERNAL),
            None,
            None,
        )
    } else if timed_out {
        (CommandStatus::Timeout, None, None, None)
    } else if wait_failed {
        (
            CommandStatus::Failed,
            Some(fail_reason::WAIT_FAILED),
            None,
            None,
        )
    } else if let Some(exit) = exit_status {
        exit_outcome(&exit)
    } else {
        (
            CommandStatus::Failed,
            Some(fail_reason::INTERNAL),
            None,
            None,
        )
    };

    CommandResult {
        id,
        status,
        duration_ms,
        stdout_bytes: out_snap.total,
        stderr_bytes: err_snap.total,
        reason: reason.map(str::to_string),
        exit_code,
        signal,
        stdout: out_snap.text,
        stderr: err_snap.text,
        truncated,
        omitted_bytes,
    }
}

fn exit_outcome(
    status: &std::process::ExitStatus,
) -> (
    CommandStatus,
    Option<&'static str>,
    Option<i64>,
    Option<u32>,
) {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(code) = status.code() {
            if code == 0 {
                (CommandStatus::Ok, None, Some(0), None)
            } else {
                (CommandStatus::Failed, None, Some(i64::from(code)), None)
            }
        } else if let Some(signal) = status.signal() {
            (CommandStatus::Failed, None, None, Some(signal as u32))
        } else {
            (
                CommandStatus::Failed,
                Some(fail_reason::INTERNAL),
                None,
                None,
            )
        }
    }
    #[cfg(not(unix))]
    {
        match status.code() {
            Some(0) => (CommandStatus::Ok, None, Some(0), None),
            Some(code) => (CommandStatus::Failed, None, Some(i64::from(code)), None),
            None => (
                CommandStatus::Failed,
                Some(fail_reason::INTERNAL),
                None,
                None,
            ),
        }
    }
}

fn spawn_reader<R: Read + Send + 'static>(
    mut reader: R,
    capture: Arc<Mutex<Capture>>,
    done: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    capture
                        .lock()
                        .unwrap_or_else(|err| err.into_inner())
                        .push(&buf[..n]);
                }
                Err(_) => break,
            }
        }
        done.store(true, Ordering::Relaxed);
    })
}

/// 终止子进程：Unix 先发 TERM 等 2s 再强杀；其他平台直接强杀
fn terminate(child: &mut Child) {
    #[cfg(unix)]
    {
        // 不引入 unsafe/libc：用系统 kill 发 TERM；拿不到就退化为直接强杀
        let pid = child.id().to_string();
        let _ = std::process::Command::new("kill")
            .arg("-TERM")
            .arg(&pid)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let grace = Instant::now() + TERM_GRACE;
        while Instant::now() < grace {
            if let Ok(Some(_)) = child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn failed_result(id: u64, reason: &str, duration_ms: u64) -> CommandResult {
    CommandResult {
        id,
        status: CommandStatus::Failed,
        duration_ms,
        stdout_bytes: 0,
        stderr_bytes: 0,
        reason: Some(reason.to_string()),
        exit_code: None,
        signal: None,
        stdout: None,
        stderr: None,
        truncated: false,
        omitted_bytes: 0,
    }
}

/// 构造 `ok` 结果（内置命令用）
pub(super) fn ok_result(id: u64, duration_ms: u64) -> CommandResult {
    CommandResult {
        id,
        status: CommandStatus::Ok,
        duration_ms,
        stdout_bytes: 0,
        stderr_bytes: 0,
        reason: None,
        exit_code: Some(0),
        signal: None,
        stdout: None,
        stderr: None,
        truncated: false,
        omitted_bytes: 0,
    }
}

/// 构造 `failed{reason}` 结果（内置命令用）
pub(super) fn failed_builtin(id: u64, reason: &str, duration_ms: u64) -> CommandResult {
    failed_result(id, reason, duration_ms)
}

/// 提交系统重启请求：`Ok(())` 表示已受理，`Err(reason)` 为 `unsupported` / `permission_denied`
pub(super) fn reboot_request() -> Result<(), &'static str> {
    #[cfg(windows)]
    {
        match std::process::Command::new("shutdown")
            .args(["/r", "/t", "0"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            Ok(status) if status.success() => Ok(()),
            Ok(_) => Err(fail_reason::PERMISSION_DENIED),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err(fail_reason::UNSUPPORTED),
            Err(_) => Err(fail_reason::PERMISSION_DENIED),
        }
    }
    #[cfg(unix)]
    {
        let attempts: [(&str, &[&str]); 2] =
            [("shutdown", &["-r", "now"]), ("systemctl", &["reboot"])];
        for (program, args) in attempts {
            match std::process::Command::new(program)
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
            {
                Ok(status) if status.success() => return Ok(()),
                Ok(_) => return Err(fail_reason::PERMISSION_DENIED),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return Err(fail_reason::PERMISSION_DENIED),
            }
        }
        Err(fail_reason::UNSUPPORTED)
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err(fail_reason::UNSUPPORTED)
    }
}

/// 重新执行自身（Unix `exec` 保留 PID；Windows 启动新进程后退出当前进程）
pub(super) fn restart_process() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|err| format!("定位可执行文件失败: {err}"))?;
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = std::process::Command::new(exe).args(args).exec();
        Err(format!("重新执行自身失败: {err}"))
    }
    #[cfg(windows)]
    {
        std::process::Command::new(exe)
            .args(args)
            .spawn()
            .map_err(|err| format!("启动新进程失败: {err}"))?;
        std::process::exit(0);
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (exe, args);
        Err("当前平台不支持进程重启".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(enabled: bool, secure: bool, allow: Vec<&str>) -> CommandContext {
        CommandContext {
            config: CommandsConfig {
                enabled,
                max_timeout_ms: 300_000,
                allow: allow.into_iter().map(str::to_string).collect(),
            },
            work_dir: std::env::temp_dir(),
            secure,
        }
    }

    fn command(argv: &[&str]) -> Command {
        Command {
            id: 1,
            argv: argv.iter().map(|item| item.to_string()).collect(),
            timeout_ms: frl_proto::msg::DEFAULT_COMMAND_TIMEOUT_MS,
            issued_at: 0,
        }
    }

    #[test]
    fn evaluation_order_is_fixed() {
        let cmd = command(&["echo", "hi"]);
        assert_eq!(
            evaluate(&ctx(true, false, vec![]), &cmd, true),
            Prepared::Reject(reject_reason::INSECURE)
        );
        assert_eq!(
            evaluate(&ctx(false, true, vec![]), &cmd, true),
            Prepared::Reject(reject_reason::DISABLED)
        );
        assert_eq!(
            evaluate(&ctx(true, true, vec![]), &cmd, true),
            Prepared::Reject(reject_reason::BUSY)
        );
        let invalid = command(&["echo", "a\0b"]);
        assert_eq!(
            evaluate(&ctx(true, true, vec![]), &invalid, false),
            Prepared::Reject(reject_reason::INVALID_ARGS)
        );
    }

    #[test]
    fn builtins_and_allowlist() {
        let context = ctx(true, true, vec!["/usr/bin/echo", "printf"]);
        assert_eq!(
            evaluate(&context, &command(&["@restart"]), false),
            Prepared::Builtin(BuiltinKind::Restart)
        );
        assert_eq!(
            evaluate(&context, &command(&["@reboot"]), false),
            Prepared::Builtin(BuiltinKind::Reboot)
        );
        assert_eq!(
            evaluate(&context, &command(&["@restart", "now"]), false),
            Prepared::Reject(reject_reason::INVALID_ARGS)
        );
        assert_eq!(
            evaluate(&context, &command(&["@unknown"]), false),
            Prepared::Reject(reject_reason::UNKNOWN_BUILTIN)
        );
        // 白名单：原文或最终路径文件名精确匹配，区分大小写；内置不受白名单约束
        assert!(matches!(
            evaluate(&context, &command(&["/usr/bin/echo", "hi"]), false),
            Prepared::Spawn(_)
        ));
        assert!(matches!(
            evaluate(&context, &command(&["/bin/printf", "x"]), false),
            Prepared::Spawn(_)
        ));
        assert_eq!(
            evaluate(&context, &command(&["/bin/cat", "x"]), false),
            Prepared::Reject(reject_reason::NOT_ALLOWED)
        );
        assert_eq!(
            evaluate(&context, &command(&["/bin/ECHO", "x"]), false),
            Prepared::Reject(reject_reason::NOT_ALLOWED)
        );
        let open = ctx(true, true, vec![]);
        assert!(matches!(
            evaluate(&open, &command(&["anything"]), false),
            Prepared::Spawn(_)
        ));
    }

    #[test]
    fn timeout_is_capped_by_local_max() {
        let mut context = ctx(true, true, vec![]);
        context.config.max_timeout_ms = 500;
        let mut cmd = command(&["echo"]);
        cmd.timeout_ms = 2000;
        match evaluate(&context, &cmd, false) {
            Prepared::Spawn(request) => assert_eq!(request.timeout_ms, 500),
            other => panic!("应 spawn: {other:?}"),
        }
        cmd.timeout_ms = 0;
        assert_eq!(
            evaluate(&context, &cmd, false),
            Prepared::Reject(reject_reason::INVALID_ARGS)
        );
    }

    #[test]
    fn capture_keeps_head_and_tail_with_exact_omitted() {
        let mut capture = Capture::default();
        let data: Vec<u8> = (0..40_000u32).map(|n| b'a' + (n % 26) as u8).collect();
        for chunk in data.chunks(777) {
            capture.push(chunk);
        }
        let snap = capture.snapshot();
        assert!(snap.truncated);
        assert_eq!(snap.total, 40_000);
        assert_eq!(snap.omitted, 40_000 - 32_768);
        let text = snap.text.unwrap();
        assert_eq!(text.len(), 32_768);
        assert_eq!(&text.as_bytes()[..HEAD_CAP], &data[..HEAD_CAP]);
        assert_eq!(&text.as_bytes()[HEAD_CAP..], &data[data.len() - TAIL_CAP..]);
    }

    #[test]
    fn capture_small_output_is_complete() {
        let mut capture = Capture::default();
        capture.push(b"hello ");
        capture.push(b"world\n");
        let snap = capture.snapshot();
        assert!(!snap.truncated);
        assert_eq!(snap.omitted, 0);
        assert_eq!(snap.text.as_deref(), Some("hello world\n"));
        assert_eq!(snap.total, 12);
        assert!(Capture::default().snapshot().text.is_none());
    }

    #[test]
    fn capture_trims_utf8_boundaries_and_counts_bytes() {
        // 每个汉字 3 字节：构造头部与尾部边界都落在字符中间的数据
        let unit = "汉".as_bytes();
        let mut data = Vec::new();
        while data.len() < 33_000 {
            data.extend_from_slice(unit);
        }
        let mut capture = Capture::default();
        capture.push(&data);
        let snap = capture.snapshot();
        assert!(snap.truncated);
        assert_eq!(snap.total, data.len() as u64);
        assert_eq!(snap.omitted, data.len() as u64 - 32_768);
        let text = snap.text.unwrap();
        assert!(
            text.chars().all(|ch| ch == '汉'),
            "不得出现替换字符: {text:?}"
        );
        // 边界收缩后长度是 3 的倍数
        assert_eq!(text.len() % 3, 0);
        assert!(text.len() <= 32_768);
    }

    #[test]
    fn capture_invalid_bytes_use_replacement_without_panicking() {
        let mut capture = Capture::default();
        capture.push(&[0xff, 0xfe, b'o', b'k']);
        let snap = capture.snapshot();
        assert_eq!(snap.total, 4);
        let text = snap.text.unwrap();
        assert!(text.contains("ok"));
        assert!(text.contains('\u{fffd}'));
    }

    #[test]
    fn spawn_missing_binary_reports_spawn_failed() {
        let request = SpawnRequest {
            id: 9,
            argv: vec!["frl-command-does-not-exist-xyz".to_string()],
            timeout_ms: 1000,
        };
        let result = run_spawn_blocking(request, std::env::temp_dir(), CancellationToken::new());
        assert_eq!(result.status, CommandStatus::Failed);
        assert_eq!(result.reason.as_deref(), Some(fail_reason::SPAWN_FAILED));
        assert!(result.stdout.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn spawn_exit_code_and_output_are_reported() {
        let request = SpawnRequest {
            id: 3,
            argv: vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "printf out; printf err >&2; exit 7".to_string(),
            ],
            timeout_ms: 5000,
        };
        let result = run_spawn_blocking(request, std::env::temp_dir(), CancellationToken::new());
        assert_eq!(result.status, CommandStatus::Failed);
        assert_eq!(result.exit_code, Some(7));
        assert_eq!(result.stdout.as_deref(), Some("out"));
        assert_eq!(result.stderr.as_deref(), Some("err"));
        assert_eq!(result.stdout_bytes, 3);
        assert_eq!(result.stderr_bytes, 3);
        assert!(result.validate().is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn spawn_timeout_returns_partial_output_and_timeout_status() {
        let request = SpawnRequest {
            id: 4,
            argv: vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "printf started; sleep 30".to_string(),
            ],
            timeout_ms: 200,
        };
        let started = Instant::now();
        let result = run_spawn_blocking(request, std::env::temp_dir(), CancellationToken::new());
        assert_eq!(result.status, CommandStatus::Timeout);
        assert_eq!(result.reason, None);
        assert_eq!(result.exit_code, None);
        assert_eq!(result.signal, None);
        assert!(result.stdout.as_deref().unwrap_or("").contains("started"));
        assert!(started.elapsed() < Duration::from_secs(6));
        assert!(result.validate().is_ok());
    }
}

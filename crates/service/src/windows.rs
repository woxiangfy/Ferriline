//! Windows SCM 适配层：服务注册/管理（安全封装）+ 进程内 service dispatcher。
//!
//! 管理动作全部走 `windows-service` 的安全 API（`ServiceManager` / `Service`），本文件
//! **没有**手写 Win32 调用；唯一的 unsafe 来自 `define_windows_service!` 宏展开，因此只
//! 在本模块放开 unsafe 检查。

#![cfg(windows)]
#![allow(unsafe_code)]

use std::ffi::{OsStr, OsString};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use tokio_util::sync::CancellationToken;
use windows_service::service::{
    Service, ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept,
    ServiceErrorControl, ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod,
    ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{
    self, ServiceControlHandlerResult, ServiceStatusHandle,
};
use windows_service::service_dispatcher;
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{Error as WindowsError, define_windows_service};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_EXISTS,
};

use crate::spec::{Action, ServiceSpec, StartType};

/// StartPending 阶段告知 SCM 的预计启动上限：配置加载 / 取库 / 起监听都是短操作，
/// 30 秒足以覆盖磁盘繁忙与杀毒扫描
const START_WAIT_HINT_SECS: u64 = 30;
/// StopPending 阶段告知 SCM 的预计停止上限：服务端要等会话收尾（上限 5s）+ 刷盘
const STOP_WAIT_HINT_SECS: u64 = 30;
/// 停机期间上报 StopPending 的间隔
const STOP_REPORT_INTERVAL_MS: u64 = 2_000;
/// 停止标记的轮询粒度（停机很快结束时不必等满一个上报间隔）
const STOP_FLAG_POLL_MS: u64 = 50;
/// 启停命令等待服务进入终态的上限
///
/// 必须大于服务端的会话收尾预算（`SHUTDOWN_GRACE` = 5s），并留出刷盘与 SCM 记账时间；
/// 卡在 6s 只会让「即将停好」的服务被报成失败。
const SERVICE_STOP_TIMEOUT: Duration = Duration::from_secs(15);
/// 启停命令轮询服务状态的间隔
const SERVICE_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// 失败恢复：故障计数 1 天清零，连续失败按 5s / 10s / 30s 重启
const FAILURE_RESET_SECS: u64 = 86_400;
const FAILURE_RESTART_DELAYS: [u64; 3] = [5, 10, 30];

// ---------------------------------------------------------------------------
// 服务运行时（进程内 dispatcher）
// ---------------------------------------------------------------------------

type BoxFuture = std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>;
type ServeFn = Box<dyn FnOnce(ServiceContext) -> BoxFuture + Send>;

static SERVE: Mutex<Option<ServeFn>> = Mutex::new(None);
static SPEC: OnceLock<&'static ServiceSpec> = OnceLock::new();
static STATUS: OnceLock<ServiceStatusHandle> = OnceLock::new();
static SHUTDOWN: OnceLock<CancellationToken> = OnceLock::new();
static STOP_REPORTER: Mutex<Option<StopReporter>> = Mutex::new(None);

define_windows_service!(ffi_service_main, service_main);

/// 服务运行上下文：上报 SCM 状态 + 等待停止/关机请求
pub struct ServiceContext {
    status: ServiceStatusHandle,
    shutdown: CancellationToken,
}

impl ServiceContext {
    /// 上报 StartPending 进度
    ///
    /// checkpoint 必须**非零且随阶段递增**（1→2→3），SCM 据此重置 wait_hint 计时，
    /// 才能把「正在启动」与「进程静默挂死」区分开。
    pub fn report_progress(&self, checkpoint: u32) -> Result<()> {
        self.status
            .set_service_status(ServiceStatus {
                service_type: ServiceType::OWN_PROCESS,
                current_state: ServiceState::StartPending,
                controls_accepted: ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
                exit_code: ServiceExitCode::Win32(0),
                checkpoint,
                wait_hint: Duration::from_secs(START_WAIT_HINT_SECS),
                process_id: None,
            })
            .map_err(|err| {
                anyhow!(
                    "上报 StartPending(checkpoint={checkpoint}) 失败: {}",
                    describe(&err)
                )
            })
    }

    /// 上报 Running：只有启动流程全部成功后才调用
    pub fn report_ready(&self) -> Result<()> {
        self.status
            .set_service_status(ServiceStatus {
                service_type: ServiceType::OWN_PROCESS,
                current_state: ServiceState::Running,
                controls_accepted: ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
                exit_code: ServiceExitCode::Win32(0),
                checkpoint: 0,
                wait_hint: Duration::default(),
                process_id: None,
            })
            .map_err(|err| anyhow!("上报 Running 失败: {}", describe(&err)))
    }

    /// 等待 SCM 的停止/关机请求（可重复调用：`CancellationToken` 是幂等的）
    pub async fn wait_shutdown(&self) {
        self.shutdown.cancelled().await;
    }
}

/// 以 Windows 服务方式运行：阻塞当前线程，直到 SCM 停止服务
///
/// 调用方在 `main` 里判断 `--run-as-service` 后调用本函数；`serve` 在自己的 Tokio
/// 运行时里执行，收到 [`ServiceContext::wait_shutdown`] 后应完成优雅退出并返回。
pub fn run_as_service<F, Fut>(spec: &'static ServiceSpec, serve: F) -> Result<()>
where
    F: FnOnce(ServiceContext) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<()>> + Send + 'static,
{
    {
        let mut slot = SERVE.lock().unwrap_or_else(|err| err.into_inner());
        *slot = Some(Box::new(move |ctx| Box::pin(serve(ctx))));
    }
    SPEC.set(spec).ok();
    service_dispatcher::start(spec.name, ffi_service_main).map_err(|err| {
        anyhow!(
            "启动服务调度器失败: {}（该进程不是由服务控制器启动的，请用 `service start`）",
            describe(&err)
        )
    })
}

/// `windows-service` 的 Display 只有一句「IO error in winapi call」，把底层 OS 错误带出来
fn describe(err: &WindowsError) -> String {
    match err {
        WindowsError::Winapi(io) => match io.raw_os_error() {
            Some(code) => format!("{io} (code: {code})"),
            None => io.to_string(),
        },
        other => other.to_string(),
    }
}

fn service_main(_arguments: Vec<OsString>) {
    if let Err(err) = run_service() {
        // Session 0 没有控制台，stderr 无人接收；日志文件是唯一出口
        let message = format!("服务运行失败: {err:#}");
        eprintln!("{message}");
        append_failure_log(&message);
    }
}

/// 启动失败时把原因落到服务日志文件（tracing 可能还没初始化完）
fn append_failure_log(message: &str) {
    use std::io::Write;
    let name = SPEC.get().map(|spec| spec.name).unwrap_or("frl");
    let Ok(file) = crate::open_log_file(name) else {
        return;
    };
    let mut file = file;
    let _ = writeln!(file, "[service] {message}");
}

fn run_service() -> Result<()> {
    let spec = SPEC.get().copied().context("服务名未初始化")?;
    let serve = {
        let mut slot = SERVE.lock().unwrap_or_else(|err| err.into_inner());
        slot.take().context("服务入口已被调用（SCM 重复拉起？）")?
    };

    // SCM 拉起时的工作目录是 C:\Windows\System32：切到 exe 所在目录，让 --config
    // 与 data_dir 的相对路径与前台运行保持一致（否则数据会静默落到 System32 下）
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let _ = std::env::set_current_dir(dir);
    }

    // 先放好停机令牌再注册处理器：否则注册成功到 set 之间的 STOP 会丢，
    // 表现为服务收到停止请求却一直不退出
    let shutdown = CancellationToken::new();
    SHUTDOWN.set(shutdown.clone()).ok();
    let status = service_control_handler::register(spec.name, handle_control)
        .map_err(|err| anyhow!("注册服务控制处理器失败: {}", describe(&err)))?;
    STATUS.set(status).ok();

    let ctx = ServiceContext { status, shutdown };
    // checkpoint 1：控制处理器已注册，进入启动流程
    ctx.report_progress(1)?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("创建 Tokio 运行时失败")?;
    let outcome = runtime.block_on(serve(ctx));

    // 必须在最终 Stopped 之前停掉上报线程，否则可能出现「Stopped 之后又 StopPending」
    stop_reporter();

    match &outcome {
        Ok(()) => {
            let _ = status.set_service_status(stopped_status(ServiceExitCode::Win32(0)));
            Ok(())
        }
        Err(_) => {
            // 非零退出码让 SCM / 事件查看器明确呈现「服务启动失败」，
            // 而不是只看到 Running 一闪而过的进程静默死亡
            let code = windows_sys::Win32::Foundation::ERROR_EXCEPTION_IN_SERVICE;
            let _ = status.set_service_status(stopped_status(ServiceExitCode::Win32(code)));
            outcome
        }
    }
}

fn stopped_status(exit_code: ServiceExitCode) -> ServiceStatus {
    ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Stopped,
        controls_accepted: ServiceControlAccept::empty(),
        exit_code,
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    }
}

fn handle_control(control: ServiceControl) -> ServiceControlHandlerResult {
    match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            // 先起 StopPending 上报线程：等收尾期间 SCM 的 wait_hint 全靠它续期，
            // 否则到期就强杀，正在收尾的会话失去 GoAway 机会
            start_stop_reporter();
            if let Some(token) = SHUTDOWN.get() {
                token.cancel();
            }
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    }
}

/// 停机期间的 checkpoint 上报线程
struct StopReporter {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl StopReporter {
    fn start(status: ServiceStatusHandle) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let mut checkpoint = 0u32;
            loop {
                checkpoint = next_checkpoint(checkpoint);
                let _ = status.set_service_status(stop_pending_status(checkpoint));
                let mut waited = 0u64;
                while waited < STOP_REPORT_INTERVAL_MS {
                    if flag.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(STOP_FLAG_POLL_MS));
                    waited += STOP_FLAG_POLL_MS;
                }
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }

    fn finish(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn start_stop_reporter() {
    let Some(status) = STATUS.get().copied() else {
        return;
    };
    let mut slot = STOP_REPORTER.lock().unwrap_or_else(|err| err.into_inner());
    if slot.is_some() {
        return;
    }
    *slot = Some(StopReporter::start(status));
}

fn stop_reporter() {
    let mut slot = STOP_REPORTER.lock().unwrap_or_else(|err| err.into_inner());
    if let Some(mut reporter) = slot.take() {
        reporter.finish();
    }
}

/// StopPending 状态快照（纯函数，便于单测字段）
fn stop_pending_status(checkpoint: u32) -> ServiceStatus {
    ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::StopPending,
        // 已经收到 STOP，不再接受 STOP，但关机可能在此之前发生
        controls_accepted: ServiceControlAccept::SHUTDOWN,
        exit_code: ServiceExitCode::Win32(0),
        checkpoint,
        wait_hint: Duration::from_secs(STOP_WAIT_HINT_SECS),
        process_id: None,
    }
}

/// checkpoint 递增：跳过 0（0 表示「不使用 checkpoint」），溢出后回到 1
fn next_checkpoint(current: u32) -> u32 {
    current.wrapping_add(1).max(1)
}

// ---------------------------------------------------------------------------
// 服务管理（注册 / 卸载 / 启停 / 状态）
// ---------------------------------------------------------------------------

pub(crate) fn run(action: Action, spec: &ServiceSpec) -> Result<()> {
    match action {
        Action::Install { args, start_type } => install(spec, &args, start_type),
        Action::Uninstall => uninstall(spec),
        Action::Start => start(spec),
        Action::Stop => stop(spec),
        Action::Restart => restart(spec),
        Action::Status => status(spec),
    }
}

fn connect(access: ServiceManagerAccess) -> Result<ServiceManager> {
    ServiceManager::local_computer(None::<&str>, access).map_err(|err| {
        anyhow!(
            "连接服务控制器失败: {}（注册/卸载服务需要管理员权限，请用管理员 PowerShell）",
            describe(&err)
        )
    })
}

/// 打开服务；服务不存在时返回 `None`，其余错误上抛
fn open(
    manager: &ServiceManager,
    spec: &ServiceSpec,
    access: ServiceAccess,
) -> Result<Option<Service>> {
    match manager.open_service(spec.name, access) {
        Ok(service) => Ok(Some(service)),
        Err(WindowsError::Winapi(err))
            if err.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) =>
        {
            Ok(None)
        }
        Err(err) => Err(open_error(spec, err)),
    }
}

fn open_error(spec: &ServiceSpec, err: WindowsError) -> anyhow::Error {
    if is_access_denied(&err) {
        anyhow!(
            "打开服务 {} 失败: {}（需要管理员权限，请用管理员 PowerShell）",
            spec.name,
            describe(&err)
        )
    } else {
        anyhow!("打开服务 {} 失败: {}", spec.name, describe(&err))
    }
}

fn is_access_denied(err: &WindowsError) -> bool {
    matches!(err, WindowsError::Winapi(io) if io.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32))
}

fn service_info(
    spec: &ServiceSpec,
    exe: std::path::PathBuf,
    launch_arguments: Vec<OsString>,
    start_type: StartType,
) -> ServiceInfo {
    ServiceInfo {
        name: OsString::from(spec.name),
        display_name: OsString::from(spec.display_name),
        service_type: ServiceType::OWN_PROCESS,
        start_type: match start_type {
            StartType::Auto => ServiceStartType::AutoStart,
            StartType::Manual => ServiceStartType::OnDemand,
            StartType::Disabled => ServiceStartType::Disabled,
        },
        error_control: ServiceErrorControl::Normal,
        executable_path: exe,
        launch_arguments,
        dependencies: Vec::new(),
        account_name: None,
        account_password: None,
    }
}

/// 组装 SCM 服务信息（可执行文件绝对路径 + `--run-as-service` + 业务参数）
fn build_info(spec: &ServiceSpec, args: &[String], start_type: StartType) -> Result<ServiceInfo> {
    let exe = std::env::current_exe().context("无法获取当前可执行文件路径")?;
    // SCM 只接受绝对路径：相对路径会按服务的工作目录（System32）解析
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let mut launch_arguments: Vec<OsString> = vec![OsString::from("--run-as-service")];
    launch_arguments.extend(args.iter().map(OsString::from));
    Ok(service_info(spec, exe, launch_arguments, start_type))
}

/// SCM 的启动类型映射回命令行的三档（重复安装未指定 `--start-type` 时沿用）
fn start_type_of(start_type: ServiceStartType) -> StartType {
    match start_type {
        ServiceStartType::AutoStart => StartType::Auto,
        ServiceStartType::Disabled => StartType::Disabled,
        _ => StartType::Manual,
    }
}

fn install(spec: &ServiceSpec, args: &[String], start_type: Option<StartType>) -> Result<()> {
    let manager = connect(ServiceManagerAccess::CREATE_SERVICE)?;
    // 首次安装按 auto；已存在且未指定时保留服务当前的启动类型
    let effective = start_type.unwrap_or(StartType::Auto);
    let info = build_info(spec, args, effective)?;

    match manager.create_service(&info, ServiceAccess::ALL_ACCESS) {
        Ok(service) => {
            apply_extended(&service, spec, effective);
            println!("服务已安装: {}", spec.name);
            print_footer(spec, &info, effective);
            Ok(())
        }
        // 已存在：原地更新（不删除重建——中间失败会留下无服务窗口，且会丢描述等配置）
        Err(WindowsError::Winapi(err))
            if err.raw_os_error() == Some(ERROR_SERVICE_EXISTS as i32) =>
        {
            println!("[INFO] 服务已存在，正在原地更新启动参数（不删除服务）...");
            let service = manager
                .open_service(spec.name, ServiceAccess::ALL_ACCESS)
                .map_err(|err| anyhow!("打开已存在的服务失败: {}", describe(&err)))?;
            let snapshot = service
                .query_status()
                .map_err(|err| anyhow!("查询已存在服务的状态失败: {}", describe(&err)))?;
            let existing = service
                .query_config()
                .map_err(|err| anyhow!("查询已存在服务的配置失败: {}", describe(&err)))?;
            let effective = start_type.unwrap_or_else(|| start_type_of(existing.start_type));
            let info = build_info(spec, args, effective)?;
            // StartPending 也视为「应运行」：更新后一并恢复
            let was_active = matches!(
                snapshot.current_state,
                ServiceState::Running | ServiceState::StartPending
            );
            if was_active {
                println!("[INFO] 服务正在运行，先停止以应用新参数...");
                stop_and_wait(&service)?;
            }
            service
                .change_config(&info)
                .map_err(|err| anyhow!("原地更新服务配置失败: {}", describe(&err)))?;
            apply_extended(&service, spec, effective);
            if was_active {
                println!("[INFO] 启动参数已更新，重新启动服务...");
                service.start(&[] as &[&OsStr]).map_err(|err| {
                    anyhow!(
                        "服务参数已更新，但自动重新启动失败（请手动启动）: {}",
                        describe(&err)
                    )
                })?;
            }
            println!("服务已更新: {}", spec.name);
            print_footer(spec, &info, effective);
            Ok(())
        }
        Err(err) => Err(anyhow!("创建服务失败: {}", describe(&err))),
    }
}

fn print_footer(spec: &ServiceSpec, info: &ServiceInfo, start_type: StartType) {
    println!("启动类型: {}", start_type.label());
    println!("服务名: {}", spec.name);
    println!("命令行: {}", info.executable_path.display());
    println!(
        "启动: Start-Service {}（或 {} service start）",
        spec.name,
        info.executable_path.display()
    );
}

/// 描述 / 失败恢复 / 延迟自动启动：单项失败只告警，不影响服务主体可用
fn apply_extended(service: &Service, spec: &ServiceSpec, start_type: StartType) {
    if let Err(err) = service.set_description(spec.description) {
        eprintln!("[WARNING] 写入服务描述失败: {}", describe(&err));
    }

    let actions = ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(FAILURE_RESET_SECS)),
        reboot_msg: None,
        command: None,
        actions: Some(
            FAILURE_RESTART_DELAYS
                .iter()
                .map(|secs| ServiceAction {
                    action_type: ServiceActionType::Restart,
                    delay: Duration::from_secs(*secs),
                })
                .collect(),
        ),
    };
    if let Err(err) = service.update_failure_actions(actions) {
        eprintln!("[WARNING] 写入失败恢复动作失败: {}", describe(&err));
    }

    // 延迟自动启动：开机时不与系统服务抢启动窗口（仅 auto 有意义）
    if start_type == StartType::Auto
        && let Err(err) = service.set_delayed_auto_start(true)
    {
        eprintln!("[WARNING] 打开延迟自动启动失败: {}", describe(&err));
    }
}

fn uninstall(spec: &ServiceSpec) -> Result<()> {
    let manager = connect(ServiceManagerAccess::CONNECT)?;
    let Some(service) = open(&manager, spec, ServiceAccess::ALL_ACCESS)? else {
        println!("服务未安装: {}", spec.name);
        return Ok(());
    };
    println!("[INFO] 正在停止服务...");
    if let Err(err) = stop_and_wait(&service) {
        eprintln!("[WARNING] {err}，仍然尝试删除服务");
    }
    service.delete().map_err(|err| {
        anyhow!(
            "删除服务失败: {}（请确认以管理员身份运行、且服务已停止）",
            describe(&err)
        )
    })?;
    println!("服务已卸载: {}", spec.name);
    Ok(())
}

fn start(spec: &ServiceSpec) -> Result<()> {
    let manager = connect(ServiceManagerAccess::CONNECT)?;
    let Some(service) = open(&manager, spec, ServiceAccess::START)? else {
        bail!("服务未安装: {}", spec.name);
    };
    service
        .start(&[] as &[&OsStr])
        .map_err(|err| anyhow!("启动服务失败: {}", describe(&err)))?;
    println!("服务已启动: {}", spec.name);
    Ok(())
}

fn stop(spec: &ServiceSpec) -> Result<()> {
    let manager = connect(ServiceManagerAccess::CONNECT)?;
    let Some(service) = open(
        &manager,
        spec,
        ServiceAccess::STOP | ServiceAccess::QUERY_STATUS,
    )?
    else {
        bail!("服务未安装: {}", spec.name);
    };
    stop_and_wait(&service).map_err(|err| anyhow!("停止服务失败: {err}"))?;
    println!("服务已停止: {}", spec.name);
    Ok(())
}

fn restart(spec: &ServiceSpec) -> Result<()> {
    let manager = connect(ServiceManagerAccess::CONNECT)?;
    let Some(service) = open(&manager, spec, ServiceAccess::ALL_ACCESS)? else {
        bail!("服务未安装: {}", spec.name);
    };
    let snapshot = service
        .query_status()
        .map_err(|err| anyhow!("查询服务状态失败: {}", describe(&err)))?;
    // 已经停着的服务没有「重启」可言：再发停止指令 SCM 会回 1052（服务未运行）
    if snapshot.current_state == ServiceState::Stopped {
        println!("[INFO] 服务已停止，直接启动");
    } else {
        stop_and_wait(&service).map_err(|err| anyhow!("停止服务失败: {err}"))?;
    }
    service
        .start(&[] as &[&OsStr])
        .map_err(|err| anyhow!("启动服务失败: {}", describe(&err)))?;
    println!("服务已重启: {}", spec.name);
    Ok(())
}

fn status(spec: &ServiceSpec) -> Result<()> {
    let manager = connect(ServiceManagerAccess::CONNECT)?;
    // 启动类型来自 `QueryServiceConfig`，它校验的是**句柄**上的 SERVICE_QUERY_CONFIG
    // 权限——句柄开好之后再补是无效的。默认服务安全描述符对已认证用户
    // （INTERACTIVE / SERVICE）本来就开放了这一位，所以非提权用户读得到启动类型；
    // 原先句柄只按 QUERY_STATUS 打开，等于把这项能力白丢了。
    let (service, config_readable) = open_for_status(&manager, spec)?;
    let Some(service) = service else {
        println!("服务状态: 未安装");
        return Ok(());
    };
    let snapshot = service
        .query_status()
        .map_err(|err| anyhow!("查询服务状态失败: {}", describe(&err)))?;
    let config = match config_readable.then(|| service.query_config()) {
        Some(Ok(config)) => Some(config),
        // 只有安全描述符被收紧到「仅 QUERY_STATUS」才会走到这里：不当成命令失败
        Some(Err(err)) => {
            eprintln!("[WARN] 读取服务配置失败: {}", describe(&err));
            None
        }
        None => None,
    };
    println!("服务名称: {}", spec.name);
    println!(
        "显示名称: {}",
        match &config {
            Some(config) => config.display_name.to_string_lossy().into_owned(),
            None => spec.display_name.to_string(),
        }
    );
    println!("服务状态: {}", state_label(snapshot.current_state));
    match config {
        Some(config) => println!("启动类型: {}", start_type_label(config.start_type)),
        None => println!(
            "启动类型: 未知（该服务的安全描述符只对管理员开放配置读取；用管理员 PowerShell 执行可看到）"
        ),
    }
    Ok(())
}

/// 打开服务供 `status` 使用：返回 `(服务, 是否有权读配置)`
///
/// 未安装返回 `(None, _)`；安全描述符被收紧到只授 `QUERY_STATUS` 时降级为
/// `(Some(_), false)`——状态照常显示，只有启动类型标成未知。
fn open_for_status(
    manager: &ServiceManager,
    spec: &ServiceSpec,
) -> Result<(Option<Service>, bool)> {
    let wanted = ServiceAccess::QUERY_STATUS | ServiceAccess::QUERY_CONFIG;
    match manager.open_service(spec.name, wanted) {
        Ok(service) => Ok((Some(service), true)),
        Err(WindowsError::Winapi(err))
            if err.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) =>
        {
            Ok((None, false))
        }
        Err(err) if is_access_denied(&err) => {
            match manager.open_service(spec.name, ServiceAccess::QUERY_STATUS) {
                Ok(service) => Ok((Some(service), false)),
                Err(err) => Err(open_error(spec, err)),
            }
        }
        Err(err) => Err(open_error(spec, err)),
    }
}

/// 停止并轮询等待到 STOPPED
///
/// 对 StartPending 会持续重试停止控制（服务刚启动时 SCM 可能回
/// ERROR_SERVICE_CANNOT_ACCEPT_CTRL），StopPending 只等待，已停止立即返回。
fn stop_and_wait(service: &Service) -> Result<()> {
    let deadline = Instant::now() + SERVICE_STOP_TIMEOUT;
    loop {
        let snapshot = service
            .query_status()
            .map_err(|err| anyhow!("查询服务状态失败: {}", describe(&err)))?;
        match snapshot.current_state {
            ServiceState::Stopped => return Ok(()),
            ServiceState::StopPending => {}
            _ => {
                // 失败（尚未接受控制 / 刚好已退出）下一轮继续
                let _ = service.stop();
            }
        }
        if Instant::now() >= deadline {
            bail!(
                "服务未在 {} 秒内进入停止状态",
                SERVICE_STOP_TIMEOUT.as_secs()
            );
        }
        std::thread::sleep(SERVICE_POLL_INTERVAL);
    }
}

fn state_label(state: ServiceState) -> &'static str {
    match state {
        ServiceState::Stopped => "已停止",
        ServiceState::StartPending => "启动中",
        ServiceState::StopPending => "停止中",
        ServiceState::Running => "运行中",
        ServiceState::ContinuePending => "恢复中",
        ServiceState::PausePending => "暂停中",
        ServiceState::Paused => "已暂停",
    }
}

fn start_type_label(start_type: ServiceStartType) -> &'static str {
    match start_type {
        ServiceStartType::AutoStart => "自动",
        ServiceStartType::OnDemand => "手动",
        ServiceStartType::Disabled => "已禁用",
        _ => "未知",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_pending_status_carries_increasing_checkpoint() {
        // SCM 的判据：StopPending 必须带非零 checkpoint 且单调递增，
        // 否则 wait_hint 只被读一次，到期就强杀进程
        let first = stop_pending_status(next_checkpoint(0));
        assert_eq!(first.current_state, ServiceState::StopPending);
        assert_eq!(first.checkpoint, 1, "首次上报必须是 checkpoint 1 而非 0");
        assert_eq!(
            first.wait_hint,
            Duration::from_secs(STOP_WAIT_HINT_SECS),
            "wait_hint 必须覆盖会话收尾窗口"
        );
        assert!(!first.controls_accepted.contains(ServiceControlAccept::STOP));
        assert!(
            first
                .controls_accepted
                .contains(ServiceControlAccept::SHUTDOWN)
        );

        let mut checkpoint = 1u32;
        for expected in 2..=5 {
            checkpoint = next_checkpoint(checkpoint);
            assert_eq!(checkpoint, expected, "checkpoint 必须严格递增");
        }
    }

    #[test]
    fn next_checkpoint_skips_zero_after_overflow() {
        assert_eq!(next_checkpoint(0), 1);
        assert_eq!(next_checkpoint(u32::MAX), 1);
        assert_eq!(next_checkpoint(1), 2);
    }

    #[test]
    fn service_info_maps_start_types() {
        let spec = ServiceSpec {
            name: "frl",
            display_name: "ferriline 服务端",
            description: "测试",
        };
        let info = service_info(
            &spec,
            std::path::PathBuf::from(r"C:\frl\frl.exe"),
            vec![OsString::from("--run-as-service")],
            StartType::Auto,
        );
        assert_eq!(info.start_type, ServiceStartType::AutoStart);
        assert_eq!(info.service_type, ServiceType::OWN_PROCESS);
        assert_eq!(
            info.launch_arguments,
            vec![OsString::from("--run-as-service")]
        );
        assert_eq!(start_type_label(info.start_type), "自动");
        assert_eq!(
            service_info(
                &spec,
                std::path::PathBuf::from(r"C:\frl\frl.exe"),
                Vec::new(),
                StartType::Manual
            )
            .start_type,
            ServiceStartType::OnDemand
        );
        assert_eq!(
            service_info(
                &spec,
                std::path::PathBuf::from(r"C:\frl\frl.exe"),
                Vec::new(),
                StartType::Disabled
            )
            .start_type,
            ServiceStartType::Disabled
        );
    }

    #[test]
    fn state_and_start_type_labels_cover_all_variants() {
        assert_eq!(state_label(ServiceState::Running), "运行中");
        assert_eq!(state_label(ServiceState::Stopped), "已停止");
        assert_eq!(state_label(ServiceState::StopPending), "停止中");
        assert_eq!(start_type_label(ServiceStartType::Disabled), "已禁用");
        assert_eq!(start_type_label(ServiceStartType::OnDemand), "手动");
    }
}

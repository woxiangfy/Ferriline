//! `ferriline` 服务端入口：引导顺序 读 TOML → 打开 DB → 生成/加载自签证书 → 监听接入点 → 管理面。

#![forbid(unsafe_code)]

mod acl;
mod admin;
mod admin_prefix;
mod allocator;
mod api_token;
mod auth;
mod bind;
mod bridge;
mod cert;
mod cli;
mod client_policy;
mod command_hub;
mod commands;
mod config;
mod confighub;
mod connlog;
mod enroll;
mod geo;
mod maintenance;
mod metrics;
mod registry;
mod schedule;
mod security;
mod stats;
mod store;
mod timefmt;
mod tools;
mod traffic;
mod tunnel;
mod udp;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Parser;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::connlog::ConnLogger;
use crate::registry::Registry;
use crate::stats::StatsHub;
use crate::store::Store;
use crate::store::settings::keys;

/// 优雅退出时等待会话收尾的上限
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

use cli::*;
use commands::*;
use tools::*;

/// 服务身份：SCM 服务名 / systemd unit 名都是 `frl`
pub(crate) const SERVICE: frl_service::ServiceSpec = frl_service::ServiceSpec {
    name: "frl",
    display_name: "ferriline 服务端",
    description: "ferriline 反向代理 / 端口映射服务端",
};

fn main() -> Result<()> {
    let cli = Cli::parse();

    // 服务管理既不读配置也不开库：安装服务时配置与数据库可能都还没就绪
    if let Some(Command::Service { action }) = &cli.command {
        return service_command(&cli, action.clone());
    }

    if cli.run_as_service {
        #[cfg(windows)]
        {
            return run_as_windows_service(cli);
        }
        #[cfg(not(windows))]
        {
            anyhow::bail!(
                "--run-as-service 只用于 Windows 服务；Linux 由 systemd 直接拉起，执行 frl service install"
            );
        }
    }

    // 显式建运行时：服务模式下 main 要直接进入 SCM dispatcher（它会阻塞到服务停止）
    let runtime = tokio::runtime::Runtime::new().context("创建 Tokio 运行时失败")?;
    runtime.block_on(async_main(cli, None))
}

/// Windows 服务入口：SCM 拉起后由 dispatcher 在后台线程调用，直到服务停止才返回
#[cfg(windows)]
fn run_as_windows_service(cli: Cli) -> Result<()> {
    frl_service::run_as_service(&SERVICE, move |ctx| async move {
        async_main(cli, Some(ctx)).await
    })
}

/// 主体逻辑；`service` 为 `Some` 表示当前进程由 Windows 服务控制器拉起
async fn async_main(cli: Cli, service: Option<frl_service::ServiceContext>) -> Result<()> {
    let config_path = cli.config_path();
    let config = Config::load(&config_path)?;

    if cli.check_config {
        // 默认路径在 exe 目录，先把「到底读了哪个文件」打出来，免得排障时猜
        println!(
            "配置文件: {}{}",
            config_path.display(),
            if config_path.exists() {
                ""
            } else {
                "（不存在，使用默认配置）"
            }
        );
        println!("{}", config.describe());
        println!("配置检查通过");
        return Ok(());
    }

    frl_service::init_tracing(
        &config.log.level,
        config.log.format == "json",
        "frl",
        service.is_some(),
    );
    // 配置文件可能不在当前目录（默认在 exe 目录），开机第一条日志就把来源钉死
    tracing::info!(path = %config_path.display(), "配置已加载");

    if config.admin_bind_is_public() && !config.admin.tls {
        tracing::warn!(
            bind = %config.admin.bind,
            "管理面绑定了非 loopback 地址且不启用 TLS，请用 SSH 隧道、前置反代，或设置 [admin] tls = true"
        );
    }

    // 内置自测工具不依赖配置与数据库：数据目录不可写时也应可用
    match &cli.command {
        Some(Command::Echo { listen, udp }) => {
            return if *udp {
                udp_echo_server(listen).await
            } else {
                echo_server(listen).await
            };
        }
        Some(Command::UdpBench {
            addr,
            count,
            size,
            sessions,
        }) => return udp_bench(addr, *count, *size, *sessions).await,
        Some(Command::Bench {
            addr,
            bytes,
            conns,
            chunk,
        }) => return bench(addr, *bytes, *conns, *chunk).await,
        // 数据库维护既不该受配置约束，也不能先打开库：恢复要覆盖的正是它
        Some(Command::Db { action }) => {
            return db_command(&config, action.clone()).await;
        }
        _ => {}
    }

    let store = Store::open(&config.data_dir).await?;

    match cli.command.unwrap_or(Command::Server) {
        Command::Echo { .. } | Command::UdpBench { .. } | Command::Bench { .. } => {
            unreachable!("内置工具已在打开数据库前处理")
        }
        Command::Server => run_server(config, store, service).await,
        Command::Client { action } => client_command(&store, action).await,
        Command::Endpoint { action } => endpoint_command(&store, action).await,
        Command::Setting { action } => setting_command(&store, action).await,
        Command::Tunnel { action } => tunnel_command(&store, action).await,
        Command::Schedule { action } => schedule_command(&store, action).await,
        Command::Admin { action } => admin_command(&config, &store, action).await,
        Command::ApiToken { action } => api_token_command(&store, action).await,
        Command::Config { action } => config_command(&store, action).await,
        Command::Stats { action } => stats_command(&store, action).await,
        Command::Geoip { action } => geoip_command(&config, &store, action).await,
        Command::Db { .. } => unreachable!("数据库子命令已在打开数据库前处理"),
        Command::Service { .. } => unreachable!("服务管理已在启动前处理"),
    }
}

async fn run_server(
    config: Config,
    store: Store,
    mut service: Option<frl_service::ServiceContext>,
) -> Result<()> {
    // checkpoint 2：进入服务端启动流程（1 已由服务入口上报）
    if let Some(ctx) = &service {
        ctx.report_progress(2)?;
    }
    // DB 是唯一真相：损坏就立刻停，继续运行只会把坏页写散、把备份也弄脏
    let conclusion = store.integrity_check().await?;
    if !conclusion.eq_ignore_ascii_case("ok") {
        anyhow::bail!(
            "数据库完整性检查未通过: {conclusion}（可从 {}/backups 恢复，或执行 frl config import）",
            config.data_dir.display()
        );
    }
    tracing::info!("数据库完整性检查通过");
    // 只有服务端进程才代表「内存里没有任何会话」。放在各子命令之前会让
    // `frl tunnel list` 这类只读命令把正在运行的客户端标成离线。
    store.reset_online_all().await?;

    // 显式安装加密后端：不依赖 rustls「只启用一个 provider 时自动安装」的隐式行为
    frl_transport::tls::install_crypto_provider();
    let server_cert = cert::ensure_cert(&config.tls_dir())?;
    if server_cert.generated {
        tracing::warn!(
            pin = %server_cert.pin,
            "首次启动已生成自签证书；换证书或换机器需重新发放接入码"
        );
    }
    tracing::info!(pin = %server_cert.pin, "服务端证书指纹");

    let cancel = CancellationToken::new();
    // 每日备份：DB 唯一真相，没有备份就是单点数据丢失
    tokio::spawn(store::backup::run(
        store.clone(),
        config.data_dir.join("backups"),
        cancel.clone(),
    ));
    let ready = Arc::new(AtomicBool::new(false));
    // 数据面选路策略进 DB（ADR-014 第 4 条）：默认主备，管理面改完热生效
    let registry = Registry::new().with_selection(crate::registry::Selection::parse(
        store.setting(keys::DATA_PLANE).await?.as_deref(),
    ));
    tracing::info!(
        data_plane = registry.selection().as_str(),
        "数据面选路策略已加载"
    );
    let stats = StatsHub::new();
    let connlog = ConnLogger::start(store.clone(), cancel.clone());
    // 命令通道服务：启动先把上次进程遗留的 sent/running 批量置 lost（不补审计）
    let commands = command_hub::CommandHub::new(store.clone(), registry.clone());
    commands.startup_recover().await?;

    // 安全策略：预设 + DB 覆盖，TOML 两个硬开关只读
    let security = Arc::new(
        security::Security::load(
            &store,
            config.security.allow_insecure,
            config.security.allow_plaintext_token,
        )
        .await?,
    );
    {
        let loaded = security.current();
        tracing::info!(
            preset = loaded.preset.as_str(),
            max_streams_per_client = loaded.settings.max_streams_per_client,
            ip_allowlist_enabled = loaded.settings.ip_allowlist_enabled,
            decoy = loaded.settings.decoy_response.as_str(),
            "安全策略已加载"
        );
        // 只要有接入点勾了明文方式就告警：strict 下是「不会生效」，其它预设下是
        // 「流量不加密」。后者过去只在 strict 分支里检查，导致 balanced 勾了 tcp/ws
        // 时静默运行（F11）。
        for row in store.bridge_endpoints().await? {
            if row.enabled == 0 {
                continue;
            }
            for method in row.method_list() {
                if frl_proto::carrier::get(&method).is_none_or(|meta| meta.secure) {
                    continue;
                }
                if loaded.preset.requires_secure_carrier() {
                    tracing::warn!(
                        endpoint = %row.name,
                        %method,
                        "strict 预设下明文方式不会接受接入（接入点已勾选也不生效）"
                    );
                } else {
                    tracing::warn!(
                        endpoint = %row.name,
                        %method,
                        "接入点勾了明文方式：该方式上的流量不加密（建议内网使用或前置反代）"
                    );
                }
            }
        }
        if loaded.allow_insecure {
            tracing::warn!("allow_insecure = true：已放宽安全约束（只能在 TOML 修改）");
        }
    }

    // 管理面认证：会话 TTL 与登录名都以 DB 设置项为准
    let ttl_hours = store
        .setting_i64(keys::ADMIN_SESSION_TTL_HOURS, 12)
        .await?
        .clamp(1, 720);
    let admin_user = store
        .setting(keys::ADMIN_USERNAME)
        .await?
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "admin".to_string());
    let auth = Arc::new(auth::Auth::new(std::time::Duration::from_secs(
        ttl_hours as u64 * 3600,
    )));
    let password_set = store
        .setting(keys::ADMIN_PASSWORD_HASH)
        .await?
        .is_some_and(|hash| !hash.trim().is_empty());
    if !password_set {
        tracing::warn!("管理面尚未设置管理员口令：执行 frl admin set-password 后即可登录 UI");
    }

    // 数据面国家黑白名单：本地库，只在「全局或任一隧道配了名单」时强制可用
    let geo = Arc::new(geo::GeoStore::new(config.geoip_dir()));
    // 用**原始字符串**判断，不看编译结果：非法名单会被编译成 deny_all，
    // 那时反而更需要库，按编译结果判会得到「不拦」的反向结论
    let global_allow = {
        let loaded = security.current();
        loaded.settings.allow_countries.clone()
    };
    let global_deny = {
        let loaded = security.current();
        loaded.settings.deny_countries.clone()
    };
    if !global_allow.trim().is_empty() || !global_deny.trim().is_empty() {
        tracing::info!(
            allow = %global_allow,
            deny = %global_deny,
            "全局来源国家名单已启用（隧道名单只能在此基础上收窄）"
        );
    }
    let geo_configured = !global_allow.trim().is_empty()
        || !global_deny.trim().is_empty()
        || store
            .tunnels()
            .await?
            .iter()
            .any(|row| !row.allow_countries.is_empty() || !row.deny_countries.is_empty());
    let geo_load = {
        let geo = Arc::clone(&geo);
        tokio::task::spawn_blocking(move || geo.load())
            .await
            .context("GeoIP 加载任务失败")?
    };
    match geo_load {
        Ok(status) => tracing::info!(
            v4_rows = status.v4_rows,
            v6_rows = status.v6_rows,
            stale = status.stale,
            dir = %config.geoip_dir().display(),
            "GeoIP 库已加载"
        ),
        // 已配置 = 库是功能的一部分，缺失就不能带着「永远拒绝一切」的规则启动
        Err(err) if geo_configured => {
            return Err(err).context(format!(
                "GeoIP 库不可用（{}），但已有隧道配置了国家名单，无法启动",
                config.geoip_dir().display()
            ));
        }
        // 未配置：能力默认关闭，库缺失不影响转发，也不该刷告警
        Err(err) => tracing::debug!(
            error = %format!("{err:#}"),
            dir = %config.geoip_dir().display(),
            "GeoIP 库未加载（未配置国家名单，不影响转发）"
        ),
    }
    geo.spawn_watch(cancel.clone());

    // 先构造，等承载监听起来后再对齐（隧道转发依赖已接入的会话）
    let tunnels = Arc::new(tunnel::Supervisor::new(
        store.clone(),
        registry.clone(),
        connlog,
        Arc::clone(&security),
        Arc::clone(&geo),
        cancel.clone(),
    ));

    // 隧道定时开关调度器（17 册）：句柄先进管理面（写规则后立即重排）；任务本体
    // 在 tunnels.start() 之后才启动——首轮只重算 next_run_at（错过不补），
    // 进程对外可服务时隧道状态与重启前一致
    let (scheduler, schedule_handle) =
        schedule::Scheduler::new(store.clone(), Arc::clone(&tunnels), cancel.clone());

    // 管理面 TLS 材料：外部证书优先，否则用 data_dir/admin_tls 下的自签证书
    // （与数据面证书分开：换管理面证书不该让所有接入码失效）
    let admin_tls = if config.admin.tls {
        let (cert_pem, key_pem, generated) = match (&config.admin.tls_cert, &config.admin.tls_key) {
            (Some(cert_path), Some(key_path)) => {
                let cert_pem = std::fs::read_to_string(cert_path)
                    .with_context(|| format!("读取管理面证书失败: {}", cert_path.display()))?;
                let key_pem = std::fs::read_to_string(key_path)
                    .with_context(|| format!("读取管理面私钥失败: {}", key_path.display()))?;
                (cert_pem, key_pem, false)
            }
            _ => {
                let cert = cert::ensure_cert(&config.admin_tls_dir())?;
                (cert.cert_pem, cert.key_pem, cert.generated)
            }
        };
        let fingerprint = cert::der_fingerprint(&cert_pem)?;
        if generated {
            tracing::info!(
                dir = %config.admin_tls_dir().display(),
                "已生成管理面自签证书（首次使用请核对下方的 SHA-256 指纹）"
            );
        }
        Some(admin::AdminTls {
            cert_pem,
            key_pem,
            fingerprint,
        })
    } else {
        None
    };
    let admin_fingerprint = admin_tls.as_ref().map(|tls| tls.fingerprint.clone());

    // 管理面入口前缀：`[admin] path` 决定，`auto` 时读/生成 data_dir/admin.path
    let admin_prefix = admin_prefix::resolve_prefix(&config.data_dir, &config.admin.path)?;

    // 接入点监管器必须先于管理面建立：管理面改接入点时直接调它的 `reload`，
    // 而 `reload` 依赖已构造好的会话上下文
    let bridge = bridge::start(
        store.clone(),
        registry.clone(),
        stats.clone(),
        commands.clone(),
        Arc::clone(&security),
        config.security.allow_plaintext_token,
        &server_cert.cert_pem,
        &server_cert.key_pem,
        Arc::clone(&tunnels),
        cancel.clone(),
    )
    .await?;

    let admin_addr = admin::serve(
        &config.admin.bind,
        admin::AdminState {
            store: store.clone(),
            registry: registry.clone(),
            started_at: std::time::Instant::now(),
            ready: Arc::clone(&ready),
            tunnels: Arc::clone(&tunnels),
            stats: stats.clone(),
            pin: server_cert.pin.clone(),
            writer: Default::default(),
            config: confighub::ConfigHub::new(
                store.clone(),
                registry.clone(),
                Arc::clone(&security),
            ),
            auth,
            admin_user,
            security: Arc::clone(&security),
            bridge: Arc::clone(&bridge),
            schedule: schedule_handle,
            commands,
            secure_cookie: config.admin.tls,
            sdui_shell: admin::render_sdui_shell(&admin_prefix),
            ui_base: admin_prefix.clone(),
            cookie_path: admin::cookie_path(&admin_prefix),
        },
        admin_tls,
        &admin_prefix,
        cancel.clone(),
    )
    .await?;
    // 入口必须打进日志：前缀是随机的，这是唯一的「去哪找」渠道
    let scheme = if config.admin.tls { "https" } else { "http" };
    let entry = format!("{scheme}://{admin_addr}{admin_prefix}/");
    match admin_fingerprint {
        Some(fingerprint) => tracing::info!(
            entry = %entry,
            %fingerprint,
            "管理面已启动（HTTPS；入口含随机前缀，指纹应与 `openssl x509 -fingerprint -sha256` 一致）"
        ),
        None => tracing::info!(
            entry = %entry,
            "管理面已启动（入口含随机前缀；前缀之外直接断连，`frl admin path` 可随时取回）"
        ),
    }

    for live in bridge.running().await {
        tracing::info!(
            endpoint = %live.name,
            listen = %live.listen,
            "接入点已就绪"
        );
    }

    tunnels.start().await?;
    // 定时开关调度器：启停监听走 tunnels 的既有链路，必须在它对齐之后再启动
    scheduler.start().await?;
    // 流量聚合：每分钟采样一次计数器，写分钟 / 小时 / 天三档
    traffic::start(store.clone(), Arc::clone(&tunnels), cancel.clone());
    // 后台维护：流量聚合 / 连接日志 / 滥用状态清理，单任务串行（首轮延后 180s）
    maintenance::start(store.clone(), Arc::clone(&security), cancel.clone());
    ready.store(true, Ordering::SeqCst);
    // 启动流程全部成功：服务模式下这时才向 SCM 报 Running
    if let Some(ctx) = &service {
        ctx.report_ready()?;
    }

    wait_for_shutdown(service.as_mut()).await?;
    tracing::info!("收到退出信号，开始优雅退出");
    // 先置 not-ready，让负载均衡/健康检查停止派流量
    ready.store(false, Ordering::SeqCst);
    cancel.cancel();

    // 等在途会话收尾：bridge 会给每个会话写 GoAway 后断开
    let deadline = std::time::Instant::now() + SHUTDOWN_GRACE;
    while registry.len().await > 0 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let remaining = registry.len().await;
    if remaining > 0 {
        // 先取值再打日志：把字段值和 await 塞进同一个宏会让整个 future 不再是 Send
        tracing::warn!(remaining, "优雅退出超时，仍有会话未收尾，强制退出");
    }
    // 连接日志是批量落盘：退出前给它一个刷盘窗口
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    tracing::info!("已退出");
    Ok(())
}

/// 退出信号：服务模式下等 SCM 的停止请求；前台运行时等 Ctrl-C / SIGTERM
async fn wait_for_shutdown(service: Option<&mut frl_service::ServiceContext>) -> Result<()> {
    if let Some(ctx) = service {
        ctx.wait_shutdown().await;
        return Ok(());
    }
    wait_os_signal().await
}

/// 前台运行的退出信号：Ctrl-C；Unix 下同时处理 SIGTERM（systemd/docker stop 发的是它）
async fn wait_os_signal() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).context("监听 SIGTERM 失败")?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result.context("监听 Ctrl-C 失败")?,
            _ = term.recv() => {}
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await.context("监听 Ctrl-C 失败")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;

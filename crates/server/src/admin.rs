//! 管理面（REST + 内嵌 UI）。
//!
//! 默认只监听 loopback、不启用 TLS（ADR-011）；`[admin] tls = true` 时只提供 HTTPS，
//! `[admin] path = "auto"` 时全部路由挂到随机前缀下（探针与 `/metrics` 也不例外）。
//! 认证为单管理员 + Argon2id 口令，会话 Cookie 只存内存，写操作要求 `X-CSRF-Token`
//! （见 [`crate::auth`]）。`/healthz`、`/readyz`、`/metrics` 不鉴权：它们供本机探针与
//! Prometheus 抓取。

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::allocator::PortRange;
use crate::auth::{self, Auth, LoginError, SessionInfo};
use crate::policy::ClientPolicy;
use crate::registry::Registry;
use crate::security::{self, Security};
use crate::stats::StatsHub;
use crate::store::{
    AuditEntry, ClientRow, ColumnConflict, Store, TunnelConflict, TunnelInvalid, TunnelRow, now_ms,
};

/// 内嵌管理页（零构建，单文件）
const SHELL_HTML: &str = include_str!("ui/index.html");

/// 随机入口前缀落盘的文件名（相对 `data_dir`）
pub const ADMIN_PATH_FILE: &str = "admin.path";

/// 前缀长度：22 个 base64url 字符 = 132 bit，扫描到它不现实
const PREFIX_CHARS: usize = 22;

/// 校验显式配置的前缀（不含前导 `/`）
///
/// 拒绝 `..`、`%`、`/`、`\` 是为了避免编码歧义——管理面的路径一旦能被 `..` 穿越，
/// 「前缀」就成了摆设；拒绝常见端点的名字，是为了排障时人能一眼看出这不是标准路径。
pub fn validate_prefix(raw: &str) -> Result<()> {
    let token = raw.trim().trim_matches('/');
    if token.len() < 8 {
        anyhow::bail!("至少 8 个字符（越长越好，建议用 `auto` 生成）");
    }
    if token.len() > 64 {
        anyhow::bail!("最长 64 个字符");
    }
    if !token
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        anyhow::bail!("只允许字母、数字、`-`、`_`（不要 `/`、`..`、`%`）");
    }
    if token.starts_with('-') {
        anyhow::bail!("不能以 `-` 开头");
    }
    for reserved in ["api", "healthz", "readyz", "metrics", "favicon"] {
        if token.starts_with(reserved) {
            anyhow::bail!("不能以 `{reserved}` 开头（容易与标准路径混淆）");
        }
    }
    Ok(())
}

/// 解析实际使用的入口前缀：`""` 表示根路径，否则形如 `/k7m2p9x4q1`
///
/// `auto` 时读 `data_dir/admin.path`；文件不存在就生成并落盘（0600），之后只读文件。
/// **读失败就报错**，不静默回落 `/`——静默回落等于加固悄悄失效，是这类能力最坏的失败方式。
pub fn resolve_prefix(config: &crate::config::Config) -> Result<String> {
    let raw = config.admin.path.trim();
    if raw.is_empty() || raw == "/" {
        return Ok(String::new());
    }
    if raw != "auto" {
        validate_prefix(raw)?;
        return Ok(format!("/{}", raw.trim_matches('/')));
    }

    let file = config.data_dir.join(ADMIN_PATH_FILE);
    match std::fs::read_to_string(&file) {
        Ok(text) => {
            let token = text.trim();
            if token.is_empty() {
                anyhow::bail!(
                    "{} 是空的；删掉它（或执行 `frl admin path --reset`）重新生成",
                    file.display()
                );
            }
            validate_prefix(token).with_context(|| format!("{} 里的前缀不合法", file.display()))?;
            Ok(format!("/{token}"))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let token = generate_prefix();
            std::fs::create_dir_all(&config.data_dir)
                .with_context(|| format!("创建数据目录失败: {}", config.data_dir.display()))?;
            std::fs::write(&file, &token)
                .with_context(|| format!("写入入口路径失败: {}", file.display()))?;
            restrict_permissions(&file)?;
            Ok(format!("/{token}"))
        }
        Err(err) => Err(err).with_context(|| {
            format!(
                "读取入口路径失败: {}（可执行 `frl admin path --reset` 重新生成）",
                file.display()
            )
        }),
    }
}

/// 生成 22 字符的随机前缀（base64url，天然满足 [`validate_prefix`] 的字符集）
fn generate_prefix() -> String {
    auth::random_secret().chars().take(PREFIX_CHARS).collect()
}

fn restrict_permissions(path: &std::path::Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("设置文件权限失败: {}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// 管理页注入前缀后的 HTML
pub fn render_shell(prefix: &str) -> Arc<String> {
    Arc::new(SHELL_HTML.replace("__FRL_BASE__", prefix))
}

/// 会话 Cookie 的 `Path`：有前缀时必须缩到前缀下
///
/// 缩到前缀下有两个作用：同域反代的其它服务读不到 sid；浏览器也不会把 Cookie
/// 发到前缀之外的路径上去（那里全是 404，发了也没用，还多一次暴露面）。
pub fn cookie_path(prefix: &str) -> String {
    if prefix.is_empty() {
        "/".to_string()
    } else {
        format!("{prefix}/")
    }
}

/// 内嵌图标：页面已用 data URI，这里给旧客户端和直接敲 /favicon.ico 的人一个真实响应
/// 副本来自 `assets/brand/favicon.ico`（改图标时两处同步，换来 crate 自包含）
const FAVICON_ICO: &[u8] = include_bytes!("ui/favicon.ico");

/// 设置项白名单（UI 可改，且都能热生效或只需重启承载）
const SETTING_KEYS: [&str; 12] = [
    "public_host",
    "port_range_start",
    "port_range_end",
    "port_range_reserved",
    "log_retention_days",
    // 0 表示不限制；与保留期一起构成存储硬边界
    "log_max_rows",
    "traffic_minute_days",
    "traffic_hour_days",
    "udp_session_idle_secs",
    "max_udp_sessions_per_tunnel",
    "admin_username",
    // 数据面选路：`primary_backup`（默认）| `round_robin`
    "data_plane",
];

/// 管理面 TLS 材料
///
/// 指纹用 DER 的 SHA-256（冒号分隔、大写），与 `openssl x509 -fingerprint -sha256` 同格式：
/// 自签证书唯一可行的信任锚就是「用户自己核对这串指纹」，格式不同等于让他手动换算。
pub struct AdminTls {
    pub cert_pem: String,
    pub key_pem: String,
    pub fingerprint: String,
}

/// 管理面共享状态
#[derive(Clone)]
pub struct AdminState {
    pub store: Store,
    pub registry: Registry,
    pub started_at: Instant,
    pub ready: Arc<AtomicBool>,
    pub tunnels: Arc<crate::tunnel::Supervisor>,
    pub stats: StatsHub,
    /// 服务端证书 SPKI 指纹（接入码必须内嵌，生成时直接复用启动时算好的值）
    pub pin: String,
    /// 端口分配 + 插入必须串行：并发请求否则会拿到同一个空闲端口
    pub writer: crate::allocator::TunnelWriter,
    /// 配置版本与下发（策略变更走它）
    pub config: crate::confighub::ConfigHub,
    /// 管理面会话
    pub auth: Arc<Auth>,
    /// 启动时使用的登录名（改过之后以设置项为准，这里仅作兜底）
    pub admin_user: String,
    /// 安全策略（UI 可改，热生效）
    pub security: Arc<Security>,
    /// 接入点监管器：改接入点/承载后调 `reload` 立即生效（ADR-014，不需重启）
    pub bridge: Arc<crate::bridge::Bridge>,
    /// 管理面是否走 TLS（决定会话 Cookie 要不要带 `Secure`）
    pub secure_cookie: bool,
    /// 注入过入口前缀的管理页 HTML（启动时渲染一次，不每请求替换上百 KB）
    pub shell: Arc<String>,
    /// 会话 Cookie 的 `Path`（有前缀时缩到前缀下）
    pub cookie_path: String,
}

/// 启动管理面；返回实际绑定的地址
///
/// `tls` 为 `Some` 时**只**监听 HTTPS：不做 HTTP→HTTPS 跳转，也不在明文端口上留任何入口
/// ——两套面意味着两套 Cookie 语义，且明文那套会绕过所有 TLS 加固。
pub async fn serve(
    bind: &str,
    state: AdminState,
    tls: Option<AdminTls>,
    prefix: &str,
    cancel: CancellationToken,
) -> Result<SocketAddr> {
    // 登录接口单独挂载：它自己不需要会话，但要走同一套限流
    let public_api = Router::new().route("/api/auth/login", post(login));

    let guarded = Router::new()
        .route("/api/auth/logout", post(logout))
        .route("/api/auth/me", get(me))
        .route("/api/auth/password", post(change_password))
        .route("/api/overview", get(overview))
        .route("/api/sessions", get(list_sessions))
        .route("/api/clients", get(list_clients).post(create_client))
        .route(
            "/api/clients/{id}",
            patch(update_client).delete(delete_client),
        )
        .route("/api/clients/{id}/enroll", get(reenroll_client))
        .route("/api/clients/{id}/token", post(rotate_token))
        .route("/api/clients/{id}/kick", post(kick_client))
        .route("/api/tunnels", get(list_tunnels).post(create_tunnel))
        .route(
            "/api/tunnels/{id}",
            patch(update_tunnel).delete(delete_tunnel),
        )
        .route("/api/tunnels/{id}/stats", get(tunnel_stats))
        .route(
            "/api/endpoints",
            get(list_endpoints)
                .post(create_endpoint)
                .put(update_endpoints),
        )
        // 手动重载：DB 被 CLI 改过、或上次重载有失败项时用（不重启进程）
        .route("/api/endpoints/reload", post(reload_endpoints))
        .route(
            "/api/endpoints/{id}",
            axum::routing::delete(delete_endpoint),
        )
        // 换服务器级握手路径：路径被扫到时的应急手段（会让已发出的接入码失效）
        .route("/api/endpoints/rotate-path", post(rotate_bridge_path))
        .route("/api/settings", get(get_settings).patch(patch_settings))
        .route("/api/security", get(get_security).patch(patch_security))
        .route(
            "/api/clients/{id}/policy",
            get(get_client_policy).put(put_client_policy),
        )
        .route("/api/config/snapshots", get(list_snapshots))
        .route("/api/config/snapshots/{revision}", get(get_snapshot))
        .route("/api/config/current", get(current_config))
        .route("/api/config/rollback", post(rollback))
        .route("/api/audit", get(list_audit))
        .route("/api/metrics", get(metrics_json))
        .route("/api/stats/traffic", get(traffic_series))
        .route("/api/logs/connections", get(connection_logs))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_auth));

    let app = Router::new()
        .route("/", get(shell))
        .route("/favicon.ico", get(favicon))
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
        .merge(public_api)
        .merge(guarded)
        // §8.7 口径：管理面请求体上限 1 MiB（axum 默认 2 MiB，多一倍没必要）
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .with_state(state.clone());

    // 全部路由挂到前缀下，前缀之外一律 404：没有任何例外（探针与 /metrics 也在里面）。
    // fallback 内外各挂一次：内层管「前缀内的未知路径」，外层管「前缀本身不对」——
    // 只挂外层的话，前缀内打错一个字会拿到 axum 的纯文本 404，与我们的 JSON 不一致。
    let app = app.fallback(not_found);
    let app = if prefix.is_empty() {
        app
    } else {
        // `nest` 把 `/abc` 映射到内部 `/`，但 `/abc/` 映射到内部 ``（空），不匹配 `/` 路由。
        // 所以「带尾斜杠的入口」要单独挂一次，否则用户手敲地址时页面 404、而探针正常。
        let entry = Router::new()
            .route(&format!("{prefix}/"), get(shell))
            .with_state(state);
        entry.nest(prefix, app).fallback(not_found)
    };

    let addr: SocketAddr = bind.parse().context("管理面地址非法")?;
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("管理面绑定失败: {bind}"))?;
    let local = listener.local_addr()?;

    match tls {
        Some(tls) => {
            let acceptor = tls_acceptor(&tls)?;
            tokio::spawn(async move {
                loop {
                    let accepted = tokio::select! {
                        _ = cancel.cancelled() => break,
                        result = listener.accept() => result,
                    };
                    let (stream, peer) = match accepted {
                        Ok(pair) => pair,
                        Err(err) => {
                            tracing::warn!(error = %err, "管理面 accept 失败");
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                            continue;
                        }
                    };
                    let acceptor = acceptor.clone();
                    let app = app.clone();
                    tokio::spawn(async move {
                        // 握手也要有上限：不设的话，一个只连不握手的连接能一直占着任务
                        let stream = match tokio::time::timeout(
                            Duration::from_secs(10),
                            acceptor.accept(stream),
                        )
                        .await
                        {
                            Ok(Ok(stream)) => stream,
                            Ok(Err(err)) => {
                                tracing::debug!(%peer, error = %err, "管理面 TLS 握手失败");
                                return;
                            }
                            Err(_) => {
                                tracing::debug!(%peer, "管理面 TLS 握手超时");
                                return;
                            }
                        };
                        // 手写 accept 循环就丢了 `into_make_service_with_connect_info`，
                        // 而登录限流与审计都依赖真实来源 IP，所以每连接注入一次 ConnectInfo
                        let service = app.layer(middleware::from_fn(
                            move |mut req: Request, next: Next| async move {
                                req.extensions_mut().insert(ConnectInfo(peer));
                                next.run(req).await
                            },
                        ));
                        if let Err(err) = hyper::server::conn::http1::Builder::new()
                            .serve_connection(
                                hyper_util::rt::TokioIo::new(stream),
                                hyper_util::service::TowerToHyperService::new(service),
                            )
                            .await
                        {
                            tracing::debug!(%peer, error = %err, "管理面连接结束");
                        }
                    });
                }
                tracing::info!("管理面（TLS）已停止接受连接");
            });
        }
        None => {
            tokio::spawn(async move {
                let result = axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .with_graceful_shutdown(async move { cancel.cancelled().await })
                .await;
                if let Err(err) = result {
                    tracing::warn!(error = %err, "管理面退出异常");
                }
            });
        }
    }

    Ok(local)
}

/// 用 PEM 构造管理面的 rustls 接收器（只跑 HTTP/1.1）
fn tls_acceptor(tls: &AdminTls) -> Result<tokio_rustls::TlsAcceptor> {
    let certs = frl_transport::tls::certs_from_pem(&tls.cert_pem)
        .context("管理面证书解析失败，可删除 data_dir/admin_tls 后重新生成")?;
    let key = frl_transport::tls::key_from_pem(&tls.key_pem).context("管理面私钥解析失败")?;
    let mut config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("管理面 TLS 配置失败（证书与私钥不匹配？）")?;
    // 管理面只需要 HTTP/1.1：开 h2 会让请求走另一条 body 路径，收益为零、风险不为零
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(config)))
}

/// 鉴权中间件：Cookie 会话 + 写操作 CSRF
async fn require_auth(State(state): State<AdminState>, mut req: Request, next: Next) -> Response {
    let Some(session_id) = req
        .headers()
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| auth::cookie_value(value, auth::SESSION_COOKIE))
        .map(str::to_string)
    else {
        return ApiError::Unauthorized("未登录".to_string()).into_response();
    };
    let Some(session) = state.auth.session(&session_id) else {
        return ApiError::Unauthorized("会话已过期，请重新登录".to_string()).into_response();
    };

    // 写操作必须带 CSRF 头：跨站表单无法自定义请求头
    let method = req.method();
    if !(method == axum::http::Method::GET
        || method == axum::http::Method::HEAD
        || method == axum::http::Method::OPTIONS)
    {
        let token = req
            .headers()
            .get("x-csrf-token")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if token != session.csrf {
            return ApiError::Forbidden("CSRF 校验失败".to_string()).into_response();
        }
    }

    req.extensions_mut().insert(session);
    next.run(req).await
}

/// 内嵌管理页（前缀已在启动时注入 `BASE`）
async fn shell(State(state): State<AdminState>) -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        state.shell.to_string(),
    )
}

/// 前缀之外的一切：统一 404，与「路径本来就不存在」逐字相同
///
/// 不 301（`Location` 会把前缀写进响应头）、不 401/403（等于告诉扫描器「这里有东西」）。
/// 也**不记 path**：扫描器会把 payload 塞进 URL，原样记下来就是往日志里灌脏数据。
async fn not_found() -> impl IntoResponse {
    crate::metrics::admin_miss_inc();
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "code": "not_found", "message": "not found" })),
    )
}

/// 内嵌图标（ICO 内含 16/32/48 三档）
async fn favicon() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "image/x-icon"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        FAVICON_ICO,
    )
}

mod audit;
mod clients;
mod endpoints;
mod error;
mod health;
mod login;
mod logs;
mod overview;
mod policy_api;
mod settings;
mod snapshots;
mod traffic;
mod tunnels;

use self::audit::*;
use self::clients::*;
use self::endpoints::*;
use self::error::*;
use self::health::*;
use self::login::*;
use self::logs::*;
use self::overview::*;
use self::policy_api::*;
use self::settings::*;
use self::snapshots::*;
use self::traffic::*;
use self::tunnels::*;

//! 管理面（REST + 内嵌 UI）。
//!
//! 不启用 TLS，默认只监听 loopback（ADR-011）。认证为单管理员 + Argon2id 口令，
//! 会话 Cookie 只存内存，写操作要求 `X-CSRF-Token`（见 [`crate::auth`]）。
//! `/healthz`、`/readyz`、`/metrics` 不鉴权：它们供本机探针与 Prometheus 抓取。

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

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
    AuditEntry, ClientRow, ColumnConflict, Store, TunnelConflict, TunnelRow, now_ms,
};

/// 内嵌管理页（零构建，单文件）
const SHELL_HTML: &str = include_str!("ui/index.html");

/// 内嵌图标：页面已用 data URI，这里给旧客户端和直接敲 /favicon.ico 的人一个真实响应
/// 副本来自 `assets/brand/favicon.ico`（改图标时两处同步，换来 crate 自包含）
const FAVICON_ICO: &[u8] = include_bytes!("ui/favicon.ico");

/// 设置项白名单（UI 可改，且都能热生效或只需重启承载）
const SETTING_KEYS: [&str; 8] = [
    "public_host",
    "port_range_start",
    "port_range_end",
    "port_range_reserved",
    "log_retention_days",
    "udp_session_idle_secs",
    "max_udp_sessions_per_tunnel",
    "admin_username",
];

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
}

/// 启动管理面；返回实际绑定的地址
pub async fn serve(bind: &str, state: AdminState, cancel: CancellationToken) -> Result<SocketAddr> {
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
        .route("/api/carriers", get(list_carriers).put(update_carriers))
        .route("/api/settings", get(get_settings).patch(patch_settings))
        .route("/api/security", get(get_security).patch(patch_security))
        .route(
            "/api/clients/{id}/policy",
            get(get_client_policy).put(put_client_policy),
        )
        .route("/api/audit", get(list_audit))
        .route("/api/metrics", get(metrics_json))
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
        .with_state(state);

    let addr: SocketAddr = bind.parse().context("管理面地址非法")?;
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("管理面绑定失败: {bind}"))?;
    let local = listener.local_addr()?;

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

    Ok(local)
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

/// 内嵌管理页
async fn shell() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        SHELL_HTML,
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
mod carriers;
mod clients;
mod error;
mod health;
mod login;
mod logs;
mod overview;
mod policy_api;
mod settings;
mod tunnels;

use self::audit::*;
use self::carriers::*;
use self::clients::*;
use self::error::*;
use self::health::*;
use self::login::*;
use self::logs::*;
use self::overview::*;
use self::policy_api::*;
use self::settings::*;
use self::tunnels::*;

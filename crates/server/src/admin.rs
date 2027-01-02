//! 管理面（REST + 内嵌 UI）。
//!
//! 默认只监听 loopback、不启用 TLS（ADR-011）；`[admin] tls = true` 时只提供 HTTPS，
//! `[admin] path = "auto"` 时全部路由挂到随机前缀下（含 `/v1/*` 探针与指标）。
//! 认证为单管理员 + Argon2id 口令，会话 Cookie 只存内存，写操作要求 `X-CSRF-Token`
//! （见 [`crate::auth`]）。Web 管理端只用 Cookie；对外接口 `<prefix>/v1/*` 只用 Bearer
//! API 令牌（见 `admin/api_tokens.rs` 与 20 册），两套命名空间与中间件完全分开。
//! 旧的免鉴权 `/healthz`、`/readyz`、`/metrics` 已移除，分别迁到 `/v1/healthz`、
//! `/v1/readyz`、`/v1/metrics`。

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{BoxError, Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use crate::allocator::PortRange;
use crate::auth::{self, Auth, LoginError, SessionInfo};
use crate::client_policy::ClientPolicy;
use crate::registry::Registry;
use crate::security::{self, Security};
use crate::stats::StatsHub;
use crate::store::settings::keys;
use crate::store::{
    AuditEntry, ClientRow, ColumnConflict, SETTING_KEYS, Store, TunnelConflict, TunnelInvalid,
    TunnelRow, now_ms,
};

/// Schema 驱动外壳（`/` 入口；页面结构全部由 `/api/ui/*` 下发）
const SDUI_SHELL_HTML: &str = include_str!("ui/shell.html");

/// 慢请求阈值：超过它的请求打 `warn`（「页面卡」的唯一现场证据）
const SLOW_REQUEST: Duration = Duration::from_secs(1);

/// 渲染 Schema 驱动外壳（注入入口前缀与 Budding 产物缓存键）
///
/// 脚本与图标样式显式带 `?v=<VENDOR_CACHE_KEY>`：`/ui/vendor/*` 是 `immutable` 长缓存，
/// 换版本或同版本热修时引用必须跟着变；Budding 1.9.10 起内核还会从脚本 query 提取 `v`，
/// 自动给默认 `budding.css` 与相对 Pack 地址追加同一版本号（外壳不再手拼这两处地址）。
pub fn render_sdui_shell(prefix: &str) -> Arc<String> {
    Arc::new(
        SDUI_SHELL_HTML
            .replace("__FRL_BASE__", prefix)
            .replace("__FRL_VENDOR_CACHE_KEY__", ui::VENDOR_CACHE_KEY),
    )
}

/// 会话 Cookie 的 `Path`：有前缀时必须缩到前缀下
///
/// 缩到前缀下有两个作用：同域反代的其它服务读不到 sid；浏览器也不会把 Cookie
/// 发到前缀之外的路径上去（那里连响应都没有，发了也没用，还多一次暴露面）。
pub fn cookie_path(prefix: &str) -> String {
    if prefix.is_empty() {
        "/".to_string()
    } else {
        format!("{prefix}/")
    }
}

/// 请求路径是否落在入口前缀下（`prefix` 为 `""` 即 `path = "/"` 部署，一律算前缀内）
///
/// 边界必须按「整段匹配」判：`/abc` 与 `/abc/...` 算前缀内，`/abcd` **不算**——
/// 只做 `starts_with` 会让 `/abcd` 这类邻居路径绕过拦截。
fn inside_prefix(prefix: &str, path: &str) -> bool {
    if prefix.is_empty() {
        return true;
    }
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// 前缀之外：一个字节都不回，直接断开连接
///
/// 「统一 404」只统一了状态码，`Content-Type: application/json` 与 `code`/`message`
/// 的响应体依然等于声明「这个端口后面是一个 JSON API」——与前缀机制「扫不到」的目标相反。
/// 所以前缀之外不进路由，而是在 hyper 的 service 层返回错误：hyper 拿到 service 错误
/// 就不再写响应（`proto::h1::dispatch` 在 `write_head` 之前 `?`），连接原地关掉。
#[derive(Debug)]
struct OutsidePrefix;

impl std::fmt::Display for OutsidePrefix {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("前缀之外的请求：直接断开")
    }
}

impl std::error::Error for OutsidePrefix {}

/// 管理面的 hyper service：前缀内交给 Router，前缀外断连
///
/// 不用 axum 中间件是因为它（以及 `Router` 本身）的错误类型是 `Infallible`，
/// 表达不了「这条连接我不要了」；hyper 的 `service_fn` 又拿不到 `Router` 的 tower 入口，
/// 所以这里手写一个薄 `Service`，具体实现只有三行。
/// 管理面外壳 HTML 的内联脚本 nonce 占位符（每请求随机替换，见 [`CspNonce`]）
const CSP_NONCE_PLACEHOLDER: &str = "__FRL_CSP_NONCE__";

/// 每次请求生成的 CSP nonce：外壳内联脚本带 `nonce="..."`，响应头按同一值放行
#[derive(Debug, Clone)]
struct CspNonce(String);

struct GuardedService {
    app: Router,
    prefix: Arc<str>,
    peer: SocketAddr,
    /// 管理面是否走 TLS（决定是否下发 HSTS）
    secure: bool,
}

impl hyper::service::Service<Request<hyper::body::Incoming>> for GuardedService {
    type Response = Response;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Response, BoxError>> + Send>>;

    fn call(&self, mut req: Request<hyper::body::Incoming>) -> Self::Future {
        let app = self.app.clone();
        let prefix = self.prefix.clone();
        let peer = self.peer;
        let secure = self.secure;
        Box::pin(async move {
            let path = req.uri().path().to_string();
            if !inside_prefix(&prefix, &path) {
                // 计数照旧：这是「有人在扫」的唯一信号，接 fail2ban 也靠它
                crate::metrics::admin_miss_inc();
                return Err(Box::new(OutsidePrefix) as BoxError);
            }
            // 手写 accept 循环就丢了 `into_make_service_with_connect_info`，
            // 而登录限流与审计都依赖真实来源 IP，所以每连接注入一次 ConnectInfo
            req.extensions_mut().insert(ConnectInfo(peer));
            let nonce = auth::random_secret();
            req.extensions_mut().insert(CspNonce(nonce.clone()));
            // `Router` 的错误类型是 `Infallible`，只能空 match 掉
            let mut response = app
                .oneshot(req)
                .await
                .map_err(|never: std::convert::Infallible| match never {})?;
            // 前缀已由 nest 剥掉一次的是 Router 内部路径；这里看到的是原始路径，手工剥前缀
            let inner = if prefix.is_empty() {
                path.as_str()
            } else {
                path.strip_prefix(prefix.as_ref()).unwrap_or(path.as_str())
            };
            let is_api = inner == "/api"
                || inner.starts_with("/api/")
                || inner == "/v1"
                || inner.starts_with("/v1/");
            apply_security_headers(&mut response, &nonce, secure, is_api);
            Ok(response)
        })
    }
}

/// 管理面统一安全响应头（全部响应，包含 404 / 静态产物 / API）
///
/// - `CSP`：自托管，脚本只认同源与本次请求的 nonce（外壳内联脚本），样式允许内联
///   （Budding / Vuetify 会注入 `<style>` 与内联 style 属性）；
/// - `X-Content-Type-Options` / `X-Frame-Options` / `Referrer-Policy` 兜底 MIME 嗅探、
///   点击劫持与 Referer 泄露；
/// - TLS 下追加 HSTS；
/// - `/api/*` 与 `/v1/*` 若处理函数没显式声明缓存（如 Schema 的 `no-cache`），默认
///   `no-store`，避免会话内数据被浏览器或中间缓存落盘。
fn apply_security_headers(response: &mut Response, nonce: &str, secure: bool, is_api: bool) {
    let csp = format!(
        "default-src 'self'; script-src 'self' 'nonce-{nonce}'; \
         style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; \
         font-src 'self' data:; connect-src 'self'; object-src 'none'; \
         base-uri 'self'; form-action 'self'; frame-ancestors 'none'"
    );
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&csp) {
        headers.insert(header::CONTENT_SECURITY_POLICY, value);
    }
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    if secure {
        headers.insert(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static("max-age=31536000"),
        );
    }
    if is_api && !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
}

/// 内嵌图标：页面已用 data URI，这里给旧客户端和直接敲 /favicon.ico 的人一个真实响应
/// 副本来自 `assets/brand/favicon.ico`（改图标时两处同步，换来 crate 自包含）
const FAVICON_ICO: &[u8] = include_bytes!("ui/favicon.ico");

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
    /// 隧道定时开关调度器句柄（17 册）：写完规则后 `wake()` 立即重排，不必等兜底睡眠
    pub schedule: crate::schedule::Handle,
    /// 命令通道服务（下发、在途与历史查询）
    pub commands: crate::command_hub::CommandHub,
    /// 管理面是否走 TLS（决定会话 Cookie 要不要带 `Secure`）
    pub secure_cookie: bool,
    /// 注入过入口前缀的管理页外壳 HTML（启动时渲染一次，不每请求替换）
    pub sdui_shell: Arc<String>,
    /// 入口前缀（`""` 或 `/abc`）：Schema 生成与静态产物链接都要用
    pub ui_base: String,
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
    let public_api = Router::new()
        .route("/api/auth/login", post(login))
        .merge(ui::public_router());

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
        .route(
            "/api/clients/{id}/commands",
            get(list_client_commands).post(post_command),
        )
        .route("/api/commands/{id}", get(get_command))
        .route("/api/tunnels", get(list_tunnels).post(create_tunnel))
        .route(
            "/api/tunnels/{id}",
            patch(update_tunnel).delete(delete_tunnel),
        )
        .route("/api/tunnels/{id}/stats", get(tunnel_stats))
        .route(
            "/api/tunnels/{id}/schedules",
            get(list_tunnel_schedules).post(create_schedule),
        )
        .route(
            "/api/schedules/{id}",
            patch(patch_schedule).delete(delete_schedule),
        )
        .route("/api/schedules/{id}/run", post(run_schedule))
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
            patch(update_endpoint).delete(delete_endpoint),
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
        // 回滚预览：服务端算好差异行（`target` = 快照、`current` = 当前）
        .route("/api/config/snapshots/{revision}/diff", get(snapshot_diff))
        .route("/api/config/current", get(current_config))
        .route("/api/config/rollback", post(rollback))
        .route("/api/audit", get(list_audit))
        .route("/api/metrics", get(metrics_json))
        .route("/api/stats/traffic", get(traffic_series))
        .route("/api/logs/connections", get(connection_logs))
        .route(
            "/api/api-tokens",
            get(list_api_tokens).post(create_api_token),
        )
        .route("/api/api-tokens/{id}/revoke", post(revoke_api_token))
        .merge(ui::api_router())
        .route_layer(middleware::from_fn_with_state(
            state.auth.clone(),
            require_auth,
        ));

    // 对外接口：只认 Bearer API 令牌，独立 Router / 独立中间件（Web 路由不读 Authorization，
    // 这里也不读 Cookie / 不校验 CSRF / 不写 Cookie）。全部路由与 fallback 都在中间件之后。
    let v1 = v1_router(&state);

    let secure = state.secure_cookie;
    let app = Router::new()
        .route("/", get(sdui_page))
        .merge(ui::asset_router())
        .route("/favicon.ico", get(favicon))
        .merge(public_api)
        .merge(guarded)
        .merge(v1)
        // §8.7 口径：管理面请求体上限 1 MiB（axum 默认 2 MiB，多一倍没必要）
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .with_state(state.clone());

    // 全部路由挂到前缀下，没有任何例外（探针与 /metrics 也在里面）。
    // 前缀之外**不进路由**：由 [`GuardedService`] 在 hyper 层直接断连。回 404（哪怕是空体）
    // 仍等于承认「这个端口后面有服务」，`application/json` 的 404 更进一步声明「后面是
    // JSON API」。内层 fallback 只服务「前缀内的未知路径」——走到那儿的人已经知道前缀了，
    // 再给一个可读的错误不构成额外泄露，前端的报错体验也保住。
    let app = app.fallback(not_found);
    // 访问日志放最外层（含 fallback）：鉴权失败、404、慢响应都要被记到，
    // 否则「某个 API 偶发 500」「页面卡」只能靠猜
    let app = app.layer(middleware::from_fn(access_log));
    let prefix: Arc<str> = Arc::from(prefix);
    let app = if prefix.is_empty() {
        app
    } else {
        // `nest` 把 `/abc` 映射到内部 `/`，但 `/abc/` 映射到内部 ``（空），不匹配 `/` 路由。
        // 所以「带尾斜杠的入口」要单独挂一次，否则用户手敲地址时页面 404、而探针正常。
        let entry = Router::new()
            .route(&format!("{prefix}/"), get(sdui_page))
            .with_state(state);
        entry.nest(&prefix, app)
    };

    let addr: SocketAddr = bind.parse().context("管理面地址非法")?;
    let listener = crate::bind::tcp_listener(addr, crate::bind::SERVICE_BACKLOG)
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
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            continue;
                        }
                    };
                    let acceptor = acceptor.clone();
                    let service = GuardedService {
                        app: app.clone(),
                        prefix: prefix.clone(),
                        peer,
                        secure,
                    };
                    let cancel = cancel.clone();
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
                        serve_conn(stream, service, cancel, peer).await;
                    });
                }
                tracing::info!("管理面（TLS）已停止接受连接");
            });
        }
        // 明文分支也手写 accept 循环：`axum::serve` 拿不到「按路径断连」的入口，
        // 而这里必须与 TLS 分支共用同一个 [`GuardedService`]，否则两条路径的伪装行为会分叉
        None => {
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
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            continue;
                        }
                    };
                    let service = GuardedService {
                        app: app.clone(),
                        prefix: prefix.clone(),
                        peer,
                        secure,
                    };
                    let cancel = cancel.clone();
                    tokio::spawn(async move {
                        serve_conn(stream, service, cancel, peer).await;
                    });
                }
                tracing::info!("管理面已停止接受连接");
            });
        }
    }

    Ok(local)
}

/// 服务一条管理面连接，并在停机时先让在途响应写完
///
/// 等价于 `axum::serve` 的优雅停机：手写 accept 循环后没人替我们做这一步，
/// 而配置写操作被打断会留下「界面报错、其实已经生效」的假象。
async fn serve_conn<S>(
    stream: S,
    service: GuardedService,
    cancel: CancellationToken,
    peer: SocketAddr,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let conn = hyper::server::conn::http1::Builder::new()
        .serve_connection(hyper_util::rt::TokioIo::new(stream), service);
    tokio::pin!(conn);
    let result = tokio::select! {
        result = conn.as_mut() => result,
        _ = cancel.cancelled() => {
            conn.as_mut().graceful_shutdown();
            conn.as_mut().await
        }
    };
    if let Err(err) = result {
        // 前缀之外的断连是「预期内的拒绝」，端口被扫描时会很密集：进 trace，别在 debug 刷屏
        if err.is_user() {
            tracing::trace!(%peer, "管理面连接已按伪装策略断开");
        } else {
            tracing::debug!(%peer, error = %err, "管理面连接结束");
        }
    }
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

/// 管理面访问日志：method + 路径前缀 + 状态 + 耗时
///
/// 只记「前缀」而不是完整路径：`/api/tunnels/12` 归一成 `/api/tunnels`，既保留
/// 「哪个接口慢」的定位能力，又不会把 URL 里可能出现的任意输入（扫描 payload、
/// 未来可能加的查询参数）原样灌进日志。耗时超过 [`SLOW_REQUEST`] 或 5xx 时用
/// `warn`，其余走 `debug`——正常请求量级是「每次页面操作几条」，`info` 会淹没事件。
async fn access_log(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let route = route_label(req.uri().path());
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.to_string());
    let started = Instant::now();
    let response = next.run(req).await;
    let status = response.status();
    let elapsed = started.elapsed();
    // 认证身份由鉴权中间件写进响应扩展：admin:<user> 或 token:<name>#<id>（不含凭据原文）
    let auth = response
        .extensions()
        .get::<AuthIdentity>()
        .map(|identity| identity.0.as_str())
        .unwrap_or("-");
    if status.is_server_error() || elapsed >= SLOW_REQUEST {
        tracing::warn!(
            %method,
            route,
            auth,
            status = status.as_u16(),
            ms = elapsed.as_millis() as u64,
            peer = peer.as_deref().unwrap_or("-"),
            "管理面请求慢或失败"
        );
    } else {
        tracing::debug!(
            %method,
            route,
            auth,
            status = status.as_u16(),
            ms = elapsed.as_millis() as u64,
            peer = peer.as_deref().unwrap_or("-"),
            "管理面请求"
        );
    }
    response
}

/// 路径归一化成「接口前缀」：`/api/tunnels/12` → `/api/tunnels`
///
/// 非 `/api` 的路径只有内嵌页面、图标与四个探针/指标端点，逐个列出即可；其余一律
/// 归到 `/other`——前端静态资源若将来从外部反代进来，也不该让日志里出现任意路径。
fn route_label(path: &str) -> String {
    match path {
        "/" | "/favicon.ico" => return path.to_string(),
        _ => {}
    }
    let mut segments = path.split('/').filter(|segment| !segment.is_empty());
    match (segments.next(), segments.next()) {
        (Some("api"), Some(resource)) => format!("/api/{resource}"),
        (Some("api"), None) => "/api".to_string(),
        (Some("v1"), Some(resource)) => format!("/v1/{resource}"),
        (Some("v1"), None) => "/v1".to_string(),
        _ => "/other".to_string(),
    }
}

/// 鉴权中间件：Cookie 会话 + 写操作 CSRF
async fn require_auth(State(auth): State<Arc<Auth>>, mut req: Request, next: Next) -> Response {
    let Some(session_id) = req
        .headers()
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| auth::cookie_value(value, auth::SESSION_COOKIE))
        .map(str::to_string)
    else {
        return ApiError::Unauthorized("未登录".to_string()).into_response();
    };
    let Some(session) = auth.session(&session_id) else {
        return ApiError::Unauthorized("会话已过期，请重新登录".to_string()).into_response();
    };

    // 写操作必须通过 CSRF 校验：优先级是「自定义头 > 同值 Cookie」
    //
    // 头是首选（跨站表单无法自定义头）；Cookie 回退是给 Schema 驱动的管理面用的——
    // 那里的请求由内核发出，加不了头。双提交的安全性等价：攻击者既读不到 Cookie，
    // 也设不了 Cookie，更设不了头；`SameSite=Lax` 进一步拦住跨站携带。
    // 登录接口与 `/api/auth/*` 不在这个中间件后面，不受影响。
    let method = req.method();
    if !(method == axum::http::Method::GET
        || method == axum::http::Method::HEAD
        || method == axum::http::Method::OPTIONS)
    {
        let header_token = req
            .headers()
            .get("x-csrf-token")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        let presented = if header_token.is_empty() {
            req.headers()
                .get(header::COOKIE)
                .and_then(|value| value.to_str().ok())
                .and_then(|raw| auth::cookie_value(raw, auth::CSRF_COOKIE))
                .unwrap_or_default()
        } else {
            header_token
        };
        if presented != session.csrf {
            return ApiError::Forbidden("CSRF 校验失败".to_string()).into_response();
        }
    }

    let identity = AuthIdentity(format!("admin:{}", session.user));
    req.extensions_mut().insert(session);
    let mut response = next.run(req).await;
    response.extensions_mut().insert(identity);
    response
}

/// Schema 驱动界面（外壳不含任何页面结构，结构全部走 `/api/ui/*`）
async fn sdui_page(
    State(state): State<AdminState>,
    axum::Extension(CspNonce(nonce)): axum::Extension<CspNonce>,
) -> Response {
    // 每次请求换一个 nonce：外壳是静态模板，替换占位符后与本响应头里的 CSP 对齐
    let html = state.sdui_shell.replace(CSP_NONCE_PLACEHOLDER, &nonce);
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            // 外壳也可能随版本变化（embed 参数、helper），一律协商缓存
            (header::CACHE_CONTROL, "no-cache"),
        ],
        html,
    )
        .into_response()
}

/// 前缀**内**的未知路径：统一 404，与「这个路径本来就不存在」逐字相同
///
/// 不 301（`Location` 会把前缀写进响应头）、不 401/403（等于告诉扫描器「这里有东西」）。
/// 也**不记 path**：扫描器会把 payload 塞进 URL，原样记下来就是往日志里灌脏数据。
/// 前缀之外根本不走到这里——那些请求在 [`GuardedService`] 里就被断连了。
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

mod api_tokens;
mod audit;
mod clients;
mod commands;
mod endpoints;
mod error;
mod health;
mod login;
mod logs;
mod overview;
mod policy_api;
mod schedules;
mod settings;
mod snapshots;
mod traffic;
mod tunnels;
mod ui;
mod v1;

use self::api_tokens::*;
use self::audit::*;
use self::clients::*;
use self::commands::*;
use self::endpoints::*;
use self::error::*;
use self::health::*;
use self::login::*;
use self::logs::*;
use self::overview::*;
use self::policy_api::*;
use self::schedules::*;
use self::settings::*;
use self::snapshots::*;
use self::traffic::*;
use self::tunnels::*;

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::clients::token_fingerprint;
    use super::*;

    /// 访问日志只记接口前缀：既要能定位「哪个接口慢」，又不能把任意路径灌进日志
    #[test]
    fn access_log_keeps_only_the_route_prefix() {
        assert_eq!(route_label("/api/tunnels/12"), "/api/tunnels");
        assert_eq!(route_label("/api/clients"), "/api/clients");
        assert_eq!(route_label("/api"), "/api");
        assert_eq!(route_label("/"), "/");
        assert_eq!(route_label("/v1/metrics"), "/v1/metrics");
        assert_eq!(route_label("/v1"), "/v1");
        // 旧的免鉴权探针路径已移除：归一成 /other
        assert_eq!(route_label("/metrics"), "/other");
        assert_eq!(route_label("/healthz"), "/other");
        // 未知路径（扫描 payload / 未来的静态资源）一律归一，不落原文
        assert_eq!(route_label("/wp-admin/setup.php"), "/other");
        assert_eq!(route_label("/api/../secret"), "/api/..");
    }

    /// 外壳里直接写死的 Budding 产物引用（脚本 / 图标样式）必须带 `?v=<VENDOR_CACHE_KEY>`；
    /// 默认样式与相对 Pack 由内核从脚本 `?v=` 自动继承（1.9.10），不再手拼也不带旧查询串
    #[test]
    fn sdui_shell_vendor_refs_are_versioned() {
        let html = render_sdui_shell("/p");
        assert!(!html.contains("__FRL_BASE__"));
        assert!(!html.contains("__FRL_VENDOR_CACHE_KEY__"));
        assert!(!html.contains("__FRL_VENDOR_VERSION__"));
        let suffix = format!("?v={}", ui::VENDOR_CACHE_KEY);
        for path in ["budding.js", "budding-icons.css"] {
            let expected = format!("/ui/vendor/{path}{suffix}");
            assert!(
                html.contains(&expected),
                "外壳缺少带版本号的引用：{expected}"
            );
        }
        // Pack 是相对地址，由内核按脚本 query 补版本号：外壳不写 `?v=`，也不显式覆盖 css
        assert!(html.contains(r#"url: base + "/ui/vendor/packs/echarts.mjs""#));
        assert!(!html.contains("echarts.mjs?v="));
        assert!(!html.contains("budding.css?v="));
        // 不能漏掉任何一处写死的 `/ui/vendor/` 引用
        for (start, _) in html.match_indices("/ui/vendor/") {
            let tail = &html[start..];
            let end = tail.find(['"', '\'']).unwrap_or(tail.len());
            let url = &tail[..end];
            if url.ends_with("packs/echarts.mjs") {
                assert!(!url.contains("?v="), "Pack 相对地址不应手拼版本：{url}");
            } else {
                assert!(url.contains(&suffix), "外壳引用没带版本号：{url}");
            }
        }
    }

    #[test]
    fn prefix_boundary_matches_whole_segment_only() {
        // 根路径部署：全部算前缀内，行为与引入前缀前一致
        assert!(inside_prefix("", "/"));
        assert!(inside_prefix("", "/api/clients"));
        // 前缀本身、带尾斜杠的入口、前缀下的路径都算前缀内
        assert!(inside_prefix("/abc", "/abc"));
        assert!(inside_prefix("/abc", "/abc/"));
        assert!(inside_prefix("/abc", "/abc/api/clients"));
        // 邻居路径不能因为字符串前缀相同就被放行
        assert!(!inside_prefix("/abc", "/abcd"));
        assert!(!inside_prefix("/abc", "/abcd/healthz"));
        assert!(!inside_prefix("/abc", "/"));
        assert!(!inside_prefix("/abc", "/api/clients"));
    }

    /// 前缀之外的请求：连接被关掉，读到的字节必须是 0
    ///
    /// 这条用例钉的是「前端看到的东西」——回 404（尤其 JSON 404）等于承认这里有服务。
    #[tokio::test]
    async fn outside_prefix_closes_without_writing_bytes() {
        let app = Router::new()
            .route("/", get(|| async { "ok" }))
            .fallback(not_found);
        let (addr, _task) = serve_once(app, "/abc").await;

        let mut client = TcpStream::connect(addr).await.expect("连接管理面");
        client
            .write_all(b"GET /api/clients HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .expect("发送请求");
        let mut buf = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut buf))
            .await
            .expect("等待断连超时")
            .expect("读取响应");
        assert_eq!(read, 0, "前缀之外不应回任何字节，实际: {buf:?}");
    }

    /// 前缀之内：未知路径仍是可读的 404（前端与排障依赖它）
    #[tokio::test]
    async fn inside_prefix_keeps_json_not_found() {
        let app = Router::new()
            .route("/", get(|| async { "ok" }))
            .fallback(not_found);
        let (addr, _task) = serve_once(app, "/abc").await;

        let mut client = TcpStream::connect(addr).await.expect("连接管理面");
        // 必须带 `Connection: close`：否则 keep-alive 会一直挂着，读不到 EOF
        client
            .write_all(b"GET /abc/api/nope HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .expect("发送请求");
        let mut buf = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut buf))
            .await
            .expect("读取响应超时")
            .expect("读取响应");
        let text = String::from_utf8_lossy(&buf);
        assert!(text.starts_with("HTTP/1.1 404"), "实际响应: {text}");
        assert!(text.contains("not_found"), "实际响应: {text}");
    }

    /// 起一个只服务一条连接的 [`GuardedService`]，返回监听地址与后台任务
    async fn serve_once(app: Router, prefix: &str) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定临时端口");
        let addr = listener.local_addr().expect("取本地地址");
        let prefix = Arc::from(prefix);
        let task = tokio::spawn(async move {
            let (socket, peer) = listener.accept().await.expect("接受连接");
            let service = GuardedService {
                app,
                prefix,
                peer,
                secure: false,
            };
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(hyper_util::rt::TokioIo::new(socket), service)
                .await;
        });
        (addr, task)
    }

    /// 凭据指纹只是哈希前缀：够用来指认某一份凭据，不够用来当凭据用
    #[test]
    fn token_fingerprint_is_hash_prefix_only() {
        let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert_eq!(token_fingerprint(hash).as_deref(), Some("01234567"));
        // 「服务端自身」的哈希是空串：没有凭据就不能凭空造一个指纹
        assert_eq!(token_fingerprint(""), None);
        // 短于 8 位的哈希（外部改库之类的异常数据）同样不给指纹
        assert_eq!(token_fingerprint("abc"), None);
        // 指纹必须是哈希的子串，不能是某种「加压」后的新值
        assert!(hash.starts_with(token_fingerprint(hash).unwrap().as_str()));
    }

    /// 外壳内联脚本必须带 CSP nonce 占位符，由 `sdui_page` 每请求替换
    #[test]
    fn shell_script_carries_csp_nonce_placeholder() {
        let html = render_sdui_shell("/p");
        assert!(
            html.contains(&format!("nonce=\"{CSP_NONCE_PLACEHOLDER}\"")),
            "外壳内联脚本缺少 nonce 占位"
        );
    }

    /// 管理面统一安全头：CSP / 防嗅探 / 防点击劫持 / Referrer / HSTS / API 默认 no-store
    #[test]
    fn security_headers_cover_csp_framing_and_api_cache() {
        let mut plain = (StatusCode::OK, "ok").into_response();
        apply_security_headers(&mut plain, "NONCE123", false, false);
        assert_eq!(plain.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(plain.headers()[header::X_FRAME_OPTIONS], "DENY");
        assert_eq!(plain.headers()[header::REFERRER_POLICY], "no-referrer");
        let csp = plain.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap();
        assert!(csp.contains("script-src 'self' 'nonce-NONCE123'"), "{csp}");
        assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
        assert!(csp.contains("object-src 'none'"), "{csp}");
        assert!(
            !plain
                .headers()
                .contains_key(header::STRICT_TRANSPORT_SECURITY)
        );
        assert!(!plain.headers().contains_key(header::CACHE_CONTROL));

        let mut tls_api = (StatusCode::OK, "ok").into_response();
        apply_security_headers(&mut tls_api, "N", true, true);
        assert_eq!(
            tls_api.headers()[header::STRICT_TRANSPORT_SECURITY],
            "max-age=31536000"
        );
        assert_eq!(tls_api.headers()[header::CACHE_CONTROL], "no-store");

        // 处理函数已声明的缓存头（Schema 的 no-cache）不被覆盖
        let mut schema = (StatusCode::OK, "{}").into_response();
        schema
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        apply_security_headers(&mut schema, "N", false, true);
        assert_eq!(schema.headers()[header::CACHE_CONTROL], "no-cache");
    }
}

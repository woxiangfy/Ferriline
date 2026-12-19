//! 自动化 API 令牌（F4）：Bearer 鉴权、scope 提取器、v1 路由与 Web 端令牌管理接口。
//!
//! 与 Web 会话鉴权**完全隔离**（20 册 D3/D4）：
//! - `require_bearer` 只认 `Authorization: Bearer frl_api_...`，不读 Cookie、不校验 CSRF、
//!   不设置任何 Cookie；
//! - `require_auth`（`admin.rs`）只认 Cookie 会话，忽略 `Authorization` 头；
//! - v1 与 Web 各自一个 Router、各自 `route_layer`，在顶层合并后统一挂到入口前缀下。

use std::marker::PhantomData;

use axum::extract::FromRequestParts;
use axum::http::HeaderMap;
use axum::http::header::HeaderValue;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::{Json, Router, middleware};
use serde_json::{Value, json};

use super::*;
use crate::api_token::{self, Scope};
use crate::store::{ApiTokenNameTaken, ApiTokenRow};

/// 访问日志里的认证身份（`admin:<user>` 或 `token:<name>#<id>`）
///
/// 由两个鉴权中间件写进响应扩展，最外层 `access_log` 读取；不含任何凭据原文。
#[derive(Debug, Clone)]
pub(super) struct AuthIdentity(pub String);

/// Bearer 鉴权得到的令牌身份（放进请求扩展，供 [`Scoped`] 提取器判权限）
#[derive(Debug, Clone)]
pub(super) struct V1Principal {
    pub id: i64,
    pub name: String,
    pub scopes: Vec<Scope>,
}

impl V1Principal {
    fn has(&self, scope: Scope) -> bool {
        self.scopes.contains(&scope)
    }

    /// 审计与配置快照使用的身份（与访问日志一致，不含任何凭据原文）
    pub(super) fn actor(&self) -> String {
        format!("token:{}#{}", self.name, self.id)
    }
}

/// v1 接口错误：400/401/403/404/409/422/429/500
///
/// 与 Web 端 [`ApiError`] 分开，确保 v1 响应始终 `Cache-Control: no-store` 且 401 带
/// `WWW-Authenticate: Bearer`。鉴权失败统一用 [`V1Error::Unauthorized`]，scope 不足用
/// [`V1Error::InsufficientScope`]；其余业务错误经 `From<ApiError>` 转换保持与 Web 相同的
/// `{code, message}` 约定。
#[derive(Debug)]
pub(super) enum V1Error {
    BadRequest(String),
    Unauthorized,
    InsufficientScope(Scope),
    Forbidden(String),
    NotFound(String),
    Conflict(String),
    Unprocessable(String),
    TooManyAttempts(String),
    Internal,
}

impl IntoResponse for V1Error {
    fn into_response(self) -> Response {
        let (status, code, message) = match self {
            Self::BadRequest(message) => (StatusCode::BAD_REQUEST, "bad_request", message),
            Self::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "无效或缺失的 API 令牌".to_string(),
            ),
            Self::InsufficientScope(scope) => (
                StatusCode::FORBIDDEN,
                "insufficient_scope",
                format!("令牌权限不足：需要 {}", scope.as_str()),
            ),
            Self::Forbidden(message) => (StatusCode::FORBIDDEN, "forbidden", message),
            Self::NotFound(message) => (StatusCode::NOT_FOUND, "not_found", message),
            Self::Conflict(message) => (StatusCode::CONFLICT, "conflict", message),
            Self::Unprocessable(message) => {
                (StatusCode::UNPROCESSABLE_ENTITY, "unprocessable", message)
            }
            Self::TooManyAttempts(message) => {
                (StatusCode::TOO_MANY_REQUESTS, "too_many_attempts", message)
            }
            Self::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "服务端内部错误".to_string(),
            ),
        };
        if status.is_server_error() {
            tracing::error!(code, "v1 接口请求失败");
        }
        let mut response =
            (status, Json(json!({ "code": code, "message": message }))).into_response();
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        if status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}

impl From<ApiError> for V1Error {
    fn from(err: ApiError) -> Self {
        match err {
            ApiError::BadRequest(message) => Self::BadRequest(message),
            ApiError::Unauthorized(_) => Self::Unauthorized,
            ApiError::Forbidden(message) => Self::Forbidden(message),
            ApiError::NotFound(message) => Self::NotFound(message),
            ApiError::Conflict(message) => Self::Conflict(message),
            ApiError::Unprocessable(message) => Self::Unprocessable(message),
            ApiError::TooManyAttempts(message) => Self::TooManyAttempts(message),
            ApiError::Internal(message) => {
                tracing::error!(error = %message, "v1 接口内部错误");
                Self::Internal
            }
        }
    }
}

impl From<anyhow::Error> for V1Error {
    fn from(err: anyhow::Error) -> Self {
        if let Some(conflict) = err.downcast_ref::<TunnelConflict>() {
            return Self::Conflict(conflict.0.clone());
        }
        if let Some(port) = err.downcast_ref::<crate::allocator::PortUnavailable>() {
            return Self::Conflict(port.0.clone());
        }
        if let Some(conflict) = err.downcast_ref::<ColumnConflict>() {
            return Self::Conflict(conflict.0.clone());
        }
        if let Some(invalid) = err.downcast_ref::<TunnelInvalid>() {
            return Self::Unprocessable(invalid.0.clone());
        }
        tracing::error!(error = %err, "v1 接口内部错误");
        Self::Internal
    }
}

/// 路由所需 scope 的编译期声明：handler 必须显式提取对应标记，漏写 scope 过不了编译
pub(super) trait RequiredScope {
    const SCOPE: Scope;
}

macro_rules! required_scopes {
    ($($marker:ident => $scope:ident),+ $(,)?) => {
        $(
            pub(super) struct $marker;
            impl RequiredScope for $marker {
                const SCOPE: Scope = Scope::$scope;
            }
        )+
    };
}

required_scopes!(
    HealthRead => HealthRead,
    MetricsRead => MetricsRead,
    TunnelsRead => TunnelsRead,
    TunnelsWrite => TunnelsWrite,
    LogsRead => LogsRead,
    AuditRead => AuditRead,
    SecurityRead => SecurityRead,
    SecurityWrite => SecurityWrite,
);

/// 已鉴权且具备 `S` 权限的证明；handler 参数里出现它即声明了所需 scope
pub(super) struct Scoped<S> {
    _marker: PhantomData<S>,
}

impl<S, St> FromRequestParts<St> for Scoped<S>
where
    S: RequiredScope + Send + Sync,
    St: Send + Sync,
{
    type Rejection = V1Error;

    async fn from_request_parts(parts: &mut Parts, _state: &St) -> Result<Self, Self::Rejection> {
        let Some(principal) = parts.extensions.get::<V1Principal>() else {
            // 正常路径不会走到这里（中间件先跑）；缺身份按未鉴权处理，默认拒绝
            return Err(V1Error::Unauthorized);
        };
        if principal.has(S::SCOPE) {
            Ok(Self {
                _marker: PhantomData,
            })
        } else {
            Err(V1Error::InsufficientScope(S::SCOPE))
        }
    }
}

/// 从请求头解析 Bearer 令牌：恰好一个 `Authorization` 头、scheme 大小写不敏感、形状合法
fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let value = values.next()?;
    // 多个 Authorization 头含义不明，一律拒绝
    if values.next().is_some() {
        return None;
    }
    let text = value.to_str().ok()?.trim();
    let (scheme, rest) = text.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = rest.trim();
    api_token::token_shape_ok(token).then_some(token)
}

/// Bearer 鉴权中间件（只挂在 v1 Router 上）
///
/// 每次请求查库：新建/吊销/过期立即生效，不依赖重启或缓存失效。失败统一 401，不区分
/// 「格式错 / 不存在 / 已吊销 / 已过期」。
pub(super) async fn require_bearer(
    State(store): State<Store>,
    mut req: Request,
    next: Next,
) -> Response {
    let peer_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip().to_string());
    let Some(token) = bearer_token(req.headers()) else {
        return V1Error::Unauthorized.into_response();
    };
    let now = now_ms();
    let row = match store.api_token_by_hash(&api_token::hash_token(token)).await {
        Ok(Some(row)) if row.is_active(now) => row,
        Ok(_) => return V1Error::Unauthorized.into_response(),
        Err(err) => {
            tracing::error!(error = %err, "查询 API 令牌失败");
            return V1Error::Internal.into_response();
        }
    };
    if store.token_touch_due(row.id)
        && let Err(err) = store.touch_api_token(row.id, now, peer_ip.as_deref()).await
    {
        // 使用记录写失败不影响请求本身
        tracing::warn!(error = %err, token = %row.name, "更新令牌最近使用时间失败");
    }
    let principal = V1Principal {
        id: row.id,
        name: row.name.clone(),
        scopes: api_token::scopes_from_json(&row.scopes),
    };
    let identity = AuthIdentity(format!("token:{}#{}", principal.name, principal.id));
    req.extensions_mut().insert(principal);
    let mut response = next.run(req).await;
    response.extensions_mut().insert(identity);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// v1 未匹配路径（含 `/v1` 本身）：也要经过 Bearer 中间件
///
/// 必须做成路由表里的兜底路由，不能用 `Router::fallback`：`admin.rs` 顶层还会
/// `.fallback(not_found)`，它会覆盖 `merge` 进来的 v1 fallback——那样未带令牌探测
/// `/v1/<任意>` 会直接落到全局 404，既绕过 Bearer 也让「路径是否存在」可被枚举
/// （有效路径 401 / 未定义路径 404；20 册 §2.3）。
async fn v1_not_found() -> V1Error {
    V1Error::NotFound("not found".to_string())
}

/// 对外接口 Router：全部路由与兜底路由都在 Bearer 中间件之后
///
/// 只用 `GET`（读）与 `POST`（修改/动作）；定义路径上的其它方法由 axum 返回 405。
pub(super) fn v1_router(state: &AdminState) -> Router<AdminState> {
    Router::new()
        .route("/v1/healthz", get(super::health::healthz))
        .route("/v1/readyz", get(super::health::readyz))
        .route("/v1/metrics", get(super::health::metrics))
        .route("/v1/tunnels", get(super::v1::list_tunnels))
        .route("/v1/tunnels/{id}", get(super::v1::get_tunnel))
        .route(
            "/v1/tunnels/{id}/acl",
            get(super::v1::get_tunnel_acl).post(super::v1::set_tunnel_acl),
        )
        .route("/v1/tunnels/{id}/enable", post(super::v1::enable_tunnel))
        .route("/v1/tunnels/{id}/disable", post(super::v1::disable_tunnel))
        .route("/v1/logs/connections", get(super::v1::connection_logs))
        .route("/v1/audit", get(super::v1::audit_logs))
        .route(
            "/v1/security/countries",
            get(super::v1::get_countries).post(super::v1::set_countries),
        )
        // 兜底必须留在路由表里（随 `.layer(require_bearer)` 一起包裹），见 `v1_not_found`
        .route("/v1", any(v1_not_found))
        .route("/v1/", any(v1_not_found))
        .route("/v1/{*rest}", any(v1_not_found))
        .layer(middleware::from_fn_with_state(
            state.store.clone(),
            require_bearer,
        ))
}

// ---------------------------------------------------------------- Web 端令牌管理（Cookie + CSRF）

/// 令牌行 → 接口返回（**永不含** `token_hash` 与明文）
fn token_json(row: &ApiTokenRow, now: i64) -> Value {
    let scopes: Vec<&'static str> = api_token::scopes_from_json(&row.scopes)
        .into_iter()
        .map(Scope::as_str)
        .collect();
    json!({
        "id": row.id,
        "name": row.name,
        "scopes": scopes,
        "scopes_text": scopes.join(", "),
        "created_at": row.created_at,
        "created_by": row.created_by,
        "expires_at": row.expires_at,
        "last_used_at": row.last_used_at,
        "last_used_ip": row.last_used_ip,
        "revoked_at": row.revoked_at,
        "status": row.status(now),
    })
}

fn parse_name(obj: &serde_json::Map<String, Value>) -> Result<String, ApiError> {
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if name.is_empty() || name.chars().count() > 64 {
        return Err(ApiError::BadRequest("名称长度需为 1–64 个字符".to_string()));
    }
    Ok(name.to_string())
}

fn parse_scopes(obj: &serde_json::Map<String, Value>) -> Result<Vec<String>, ApiError> {
    let Some(Value::Array(items)) = obj.get("scopes") else {
        return Err(ApiError::BadRequest(
            "scopes 必须是 scope 名称组成的字符串数组".to_string(),
        ));
    };
    let mut raw = Vec::with_capacity(items.len());
    for item in items {
        let Some(scope) = item.as_str() else {
            return Err(ApiError::BadRequest(
                "scopes 必须是 scope 名称组成的字符串数组".to_string(),
            ));
        };
        raw.push(scope.to_string());
    }
    api_token::normalize_scopes(&raw).map_err(ApiError::BadRequest)
}

/// 过期时间：`expires_in_days`（0=长期）与 `expires_at`（null=长期）二选一；
/// 都不传默认 90 天
fn parse_expiry(obj: &serde_json::Map<String, Value>, now: i64) -> Result<Option<i64>, ApiError> {
    let has_days = obj.contains_key("expires_in_days");
    let has_at = obj.contains_key("expires_at");
    if has_days && has_at {
        return Err(ApiError::BadRequest(
            "expires_in_days 与 expires_at 只能传一个".to_string(),
        ));
    }
    if has_days {
        let days = obj
            .get("expires_in_days")
            .and_then(Value::as_i64)
            .ok_or_else(|| ApiError::BadRequest("expires_in_days 必须是整数".to_string()))?;
        if days < 0 {
            return Err(ApiError::BadRequest(
                "expires_in_days 不能为负数（0 = 长期有效）".to_string(),
            ));
        }
        return Ok((days > 0).then(|| now + days.saturating_mul(api_token::DAY_MS)));
    }
    match obj.get("expires_at") {
        None => Ok(Some(
            now + api_token::DEFAULT_EXPIRES_DAYS * api_token::DAY_MS,
        )),
        Some(Value::Null) => Ok(None),
        Some(value) => match value.as_i64() {
            Some(ms) if ms > now => Ok(Some(ms)),
            _ => Err(ApiError::BadRequest(
                "expires_at 必须是晚于当前时间的毫秒时间戳或 null".to_string(),
            )),
        },
    }
}

pub(super) async fn list_api_tokens(
    State(state): State<AdminState>,
) -> Result<Json<Value>, ApiError> {
    let now = now_ms();
    let items: Vec<Value> = state
        .store
        .api_tokens()
        .await?
        .iter()
        .map(|row| token_json(row, now))
        .collect();
    Ok(Json(json!({ "items": items })))
}

pub(super) async fn create_api_token(
    State(state): State<AdminState>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let obj = json_object(&body)?;
    let name = parse_name(obj)?;
    let scopes = parse_scopes(obj)?;
    let now = now_ms();
    let expires_at = parse_expiry(obj, now)?;

    let token = api_token::generate_token();
    let hash = api_token::hash_token(&token);
    let scopes_json = serde_json::to_string(&scopes)
        .map_err(|err| ApiError::Internal(format!("序列化 scope 失败: {err}")))?;
    let id = state
        .store
        .create_api_token(&name, &hash, &scopes_json, "admin", expires_at)
        .await
        .map_err(|err| match err.downcast_ref::<ApiTokenNameTaken>() {
            Some(taken) => ApiError::BadRequest(format!("令牌名称已存在: {}", taken.0)),
            None => err.into(),
        })?;
    let row = state
        .store
        .api_token_by_id(id)
        .await?
        .ok_or_else(|| ApiError::Internal("令牌创建后读取失败".to_string()))?;
    audit_op(
        &state,
        &session,
        &peer,
        "api_token.create",
        Some(format!("api_token:{id}")),
        Some(format!(
            "name={name} scopes=[{}] expires_at={}",
            scopes.join(","),
            expires_at
                .map(|at| at.to_string())
                .unwrap_or_else(|| "never".to_string())
        )),
    )
    .await;

    // 明文只在这里出现一次；禁止任何缓存
    let mut response =
        Json(json!({ "token": token, "item": token_json(&row, now) })).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

pub(super) async fn revoke_api_token(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Result<Json<Value>, ApiError> {
    let existing = state
        .store
        .api_token_by_id(id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("令牌不存在: {id}")))?;
    let now = now_ms();
    if existing.revoked_at.is_none() {
        let changed = state.store.revoke_api_token(id, now).await?;
        if changed {
            audit_op(
                &state,
                &session,
                &peer,
                "api_token.revoke",
                Some(format!("api_token:{id}")),
                Some(format!("name={}", existing.name)),
            )
            .await;
        }
    }
    let row = state
        .store
        .api_token_by_id(id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("令牌不存在: {id}")))?;
    Ok(Json(json!({ "item": token_json(&row, now) })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::Arc;
    use std::time::Duration;

    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use tower::ServiceExt;

    use crate::auth::Auth;
    use crate::store::Store;

    async fn temp_store() -> (Store, std::path::PathBuf) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("frl-api-token-test-{}-{}", std::process::id(), seq));
        let store = Store::open(&dir).await.expect("打开测试库");
        (store, dir)
    }

    fn auth_router(auth: Arc<Auth>) -> Router {
        Router::new()
            .route(
                "/api/overview",
                get(|| async { "web-get" }).post(|| async { "web-post" }),
            )
            .route_layer(middleware::from_fn_with_state(auth, require_auth))
    }

    fn bearer_router(store: Store) -> Router {
        Router::new()
            .route(
                "/v1/healthz",
                get(|_scope: Scoped<HealthRead>| async { "ok-health" }),
            )
            .route(
                "/v1/metrics",
                get(|_scope: Scoped<MetricsRead>| async { "ok-metrics" }),
            )
            .route(
                "/v1/tunnels",
                get(|_scope: Scoped<TunnelsRead>| async { "ok-read" })
                    .post(|_scope: Scoped<TunnelsWrite>| async { "ok-write" }),
            )
            .route("/v1", any(v1_not_found))
            .route("/v1/", any(v1_not_found))
            .route("/v1/{*rest}", any(v1_not_found))
            .layer(middleware::from_fn_with_state(store, require_bearer))
    }

    async fn create_token(store: &Store, name: &str, scopes: &[&str]) -> String {
        let scopes_json = serde_json::to_string(&scopes).unwrap();
        let token = api_token::generate_token();
        store
            .create_api_token(
                name,
                &api_token::hash_token(&token),
                &scopes_json,
                "admin",
                None,
            )
            .await
            .unwrap();
        token
    }

    fn bearer_req(method: &str, uri: &str, token: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .extension(ConnectInfo(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(203, 0, 113, 9)),
                4444,
            )))
            .body(Body::empty())
            .unwrap()
    }

    async fn send(router: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, String) {
        let resp = router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, headers, String::from_utf8_lossy(&bytes).to_string())
    }

    #[tokio::test]
    async fn bearer_endpoints_require_token_and_enforce_scopes_strictly() {
        let (store, dir) = temp_store().await;
        let health = create_token(&store, "health", &["health:read"]).await;
        let metrics = create_token(&store, "metrics", &["metrics:read"]).await;
        let write_only = create_token(&store, "write-only", &["tunnels:write"]).await;
        let read_only = create_token(&store, "read-only", &["tunnels:read"]).await;
        let router = bearer_router(store.clone());

        // 缺失 / 错误方案 / 假令牌 → 401 + WWW-Authenticate + no-store
        for req in [
            Request::builder()
                .uri("/v1/healthz")
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .uri("/v1/healthz")
                .header(header::AUTHORIZATION, "Basic abc")
                .body(Body::empty())
                .unwrap(),
            bearer_req("GET", "/v1/healthz", "frl_api_not_a_real_token"),
        ] {
            let (status, headers, body) = send(&router, req).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert_eq!(headers.get(header::WWW_AUTHENTICATE).unwrap(), "Bearer");
            assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
            assert!(body.contains("unauthorized"), "{body}");
        }

        // 正确 scope → 200
        let (status, _, body) = send(&router, bearer_req("GET", "/v1/healthz", &health)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, _, _) = send(&router, bearer_req("GET", "/v1/metrics", &metrics)).await;
        assert_eq!(status, StatusCode::OK);

        // scope 按实体严格独立：health 令牌不能抓 metrics，tunnels:write 令牌不能读同实体资源，
        // read 令牌不能写同实体资源，tunnels 令牌不能探活
        let (status, _, body) = send(&router, bearer_req("GET", "/v1/metrics", &health)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(body.contains("insufficient_scope"), "{body}");
        let (status, _, _) = send(&router, bearer_req("GET", "/v1/healthz", &write_only)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _, _) = send(&router, bearer_req("GET", "/v1/tunnels", &write_only)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _, _) = send(&router, bearer_req("POST", "/v1/tunnels", &read_only)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _, _) = send(&router, bearer_req("POST", "/v1/tunnels", &write_only)).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) = send(&router, bearer_req("GET", "/v1/tunnels", &read_only)).await;
        assert_eq!(status, StatusCode::OK);

        // fallback 也要先鉴权：无令牌 401、有令牌 404
        let req = Request::builder()
            .uri("/v1/anything")
            .extension(ConnectInfo(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(203, 0, 113, 9)),
                4444,
            )))
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = send(&router, req).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "无令牌探测 v1 路径必须 401"
        );
        let (status, headers, _) = send(&router, bearer_req("GET", "/v1/anything", &health)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn revoked_expired_and_unknown_tokens_are_unauthorized() {
        let (store, dir) = temp_store().await;
        let token = create_token(&store, "short", &["health:read"]).await;
        let id = store.api_token_by_name("short").await.unwrap().unwrap().id;
        let router = bearer_router(store.clone());
        assert_eq!(
            send(&router, bearer_req("GET", "/v1/healthz", &token))
                .await
                .0,
            StatusCode::OK
        );

        store.revoke_api_token(id, now_ms()).await.unwrap();
        let (status, headers, body) = send(&router, bearer_req("GET", "/v1/healthz", &token)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "吊销立即生效：{body}");
        assert_eq!(headers.get(header::WWW_AUTHENTICATE).unwrap(), "Bearer");

        // 过期令牌同样 401
        let expired = api_token::generate_token();
        store
            .create_api_token(
                "expired",
                &api_token::hash_token(&expired),
                r#"["health:read"]"#,
                "admin",
                Some(now_ms() - 1),
            )
            .await
            .unwrap();
        assert_eq!(
            send(&router, bearer_req("GET", "/v1/healthz", &expired))
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn web_and_bearer_auth_never_mix() {
        let (store, dir) = temp_store().await;
        let token = create_token(&store, "ci", &["health:read"]).await;
        let auth = Arc::new(Auth::new(Duration::from_secs(3600)));
        let hash = crate::auth::hash_password("e2e-Passw0rd").unwrap();
        let (sid, session) = auth
            .login(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                "admin",
                "e2e-Passw0rd",
                "admin",
                Some(&hash),
            )
            .unwrap();
        let web = auth_router(auth.clone());
        let bearer = bearer_router(store.clone());

        // Web 接口：只带有效 Bearer、没有 Cookie → 401（不拿 Bearer 顶替会话）
        let (status, _, _) = send(&web, bearer_req("GET", "/api/overview", &token)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Web 接口：有效 Cookie 正常；写操作仍需 CSRF（Bearer 不豁免）
        let cookie = format!("{}={sid}", crate::auth::SESSION_COOKIE);
        let req = Request::builder()
            .uri("/api/overview")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap();
        let (status, _, body) = send(&web, req).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let req = Request::builder()
            .method("POST")
            .uri("/api/overview")
            .header(header::COOKIE, &cookie)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = send(&web, req).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "写操作缺 CSRF 必须 403");

        // v1 接口：只带有效 Cookie、没有 Bearer → 401（不拿会话顶替令牌）
        let req = Request::builder()
            .uri("/v1/healthz")
            .header(header::COOKIE, &cookie)
            .extension(ConnectInfo(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                4444,
            )))
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = send(&bearer, req).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Cookie + 有效 Bearer 同发到 v1：按 Bearer 路径处理（Cookie 被忽略）；
        // 用无 health scope 的 tunnels:write 令牌验证 cookie 没有把权限带进来
        let write_only = create_token(&store, "write-only", &["tunnels:write"]).await;
        let req = Request::builder()
            .uri("/v1/healthz")
            .header(header::COOKIE, &cookie)
            .header(header::AUTHORIZATION, format!("Bearer {write_only}"))
            .extension(ConnectInfo(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                4444,
            )))
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = send(&bearer, req).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "v1 不认 Cookie 带来的权限");
        let _ = session;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn last_used_is_recorded_with_peer_ip_and_throttled() {
        let (store, dir) = temp_store().await;
        store.reset_token_touch_throttle();
        let token = create_token(&store, "probe", &["health:read"]).await;
        let router = bearer_router(store.clone());
        let id = store.api_token_by_name("probe").await.unwrap().unwrap().id;
        assert_eq!(
            send(&router, bearer_req("GET", "/v1/healthz", &token))
                .await
                .0,
            StatusCode::OK
        );
        let row = store.api_token_by_id(id).await.unwrap().unwrap();
        assert!(row.last_used_at.is_some());
        assert_eq!(row.last_used_ip.as_deref(), Some("203.0.113.9"));
        let first = row.last_used_at;

        // 立刻再请求：节流窗口内不再写库（时间戳保持第一次的值）
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(
            send(&router, bearer_req("GET", "/v1/healthz", &token))
                .await
                .0,
            StatusCode::OK
        );
        let row = store.api_token_by_id(id).await.unwrap().unwrap();
        assert_eq!(row.last_used_at, first, "60s 节流窗口内不应重复写库");

        // 忽略 X-Forwarded-For：仍记录对端地址
        let mut req = bearer_req("GET", "/v1/healthz", &token);
        req.headers_mut()
            .insert("x-forwarded-for", HeaderValue::from_static("198.51.100.1"));
        store.reset_token_touch_throttle();
        let _ = send(&router, req).await;
        let row = store.api_token_by_id(id).await.unwrap().unwrap();
        assert_eq!(row.last_used_ip.as_deref(), Some("203.0.113.9"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn expiry_defaults_and_validation() {
        let now = 1_000_000;
        let empty = serde_json::Map::new();
        assert_eq!(
            parse_expiry(&empty, now).unwrap(),
            Some(now + api_token::DEFAULT_EXPIRES_DAYS * api_token::DAY_MS)
        );
        let mut null = serde_json::Map::new();
        null.insert("expires_at".into(), Value::Null);
        assert_eq!(parse_expiry(&null, now).unwrap(), None);
        let mut days = serde_json::Map::new();
        days.insert("expires_in_days".into(), json!(0));
        assert_eq!(parse_expiry(&days, now).unwrap(), None);
        days.insert("expires_in_days".into(), json!(-1));
        assert!(parse_expiry(&days, now).is_err());
        let mut both = serde_json::Map::new();
        both.insert("expires_at".into(), Value::Null);
        both.insert("expires_in_days".into(), json!(30));
        assert!(parse_expiry(&both, now).is_err());
    }
}

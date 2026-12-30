//! 对外接口 v1（Bearer API 令牌）：资源路由 handler
//!
//! 命名空间与鉴权隔离见 `admin/api_tokens.rs` 模块头与 20 册。这里只做「按实体拆分」
//! 的运维接口：隧道（读、启停、来源名单）、连接日志、审计日志、全局国家名单。
//! 只使用 `GET`（读）与 `POST`（修改/动作）；scope 由 [`Scoped`] 提取器逐路由声明。
//!
//! 业务写入全部复用 Web 端同一条链路（`TunnelWriter::update` / `persist_security_patch`），
//! 只在审计 actor 与错误类型上区分：v1 写操作的 actor 为 `token:<name>#<id>`，来源 IP
//! 只取对端地址（不信任 `X-Forwarded-For`）。

use std::collections::HashMap;
use std::net::SocketAddr;

use axum::Extension;
use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{ConnectInfo, Path, Query, State};
use serde_json::{Value, json};

use super::AdminState;
use super::api_tokens::{
    AuditRead, LogsRead, Scoped, SecurityRead, SecurityWrite, TunnelsRead, TunnelsWrite, V1Error,
    V1Principal,
};
use super::audit::{AuditQuery, audit_json, record_audit};
use super::logs::{LogQuery, connection_logs_json};
use super::policy_api::{normalize_tunnel_countries, persist_security_patch};
use crate::security;
use crate::store::{TunnelPatch, TunnelRow};

const ACL_FIELDS: [&str; 4] = [
    "allow_cidrs",
    "deny_cidrs",
    "allow_countries",
    "deny_countries",
];

/// 单隧道资源响应（与 Web 端隧道对象同构，列表与详情/动作返回同一个形状）
async fn tunnel_resource(state: &AdminState, tunnel: &TunnelRow) -> Result<Value, V1Error> {
    let client = state.store.client_by_id(tunnel.client_id).await?;
    let (client_name, local) = match client {
        Some(client) => {
            let local = client.is_local();
            (client.name, local)
        }
        None => ("-".to_string(), false),
    };
    Ok(super::tunnels::tunnel_json(tunnel, &client_name, local))
}

fn acl_json(tunnel: &TunnelRow) -> Value {
    json!({
        "tunnel_id": tunnel.id,
        "allow_cidrs": tunnel.allow_cidrs,
        "deny_cidrs": tunnel.deny_cidrs,
        "allow_countries": tunnel.allow_countries,
        "deny_countries": tunnel.deny_countries,
    })
}

async fn load_tunnel(state: &AdminState, id: i64) -> Result<TunnelRow, V1Error> {
    state
        .store
        .tunnel_by_id(id)
        .await?
        .ok_or_else(|| V1Error::NotFound(format!("隧道不存在: {id}")))
}

/// 路径参数 `{id}` 必须是整数；axum 默认拒绝是纯文本 400，这里改走 v1 JSON 错误体
fn tunnel_id(path: Result<Path<i64>, PathRejection>) -> Result<i64, V1Error> {
    let Path(id) = path.map_err(|err| V1Error::BadRequest(format!("路径参数非法: {err}")))?;
    Ok(id)
}

/// 列表：`{ "items": [隧道对象...] }`
pub(super) async fn list_tunnels(
    State(state): State<AdminState>,
    _scope: Scoped<TunnelsRead>,
) -> Result<Json<Value>, V1Error> {
    let clients = state.store.clients().await?;
    let names: HashMap<i64, (String, bool)> = clients
        .into_iter()
        .map(|client| {
            let local = client.is_local();
            (client.id, (client.name, local))
        })
        .collect();
    let tunnels = state.store.tunnels().await?;
    let mut items = Vec::with_capacity(tunnels.len());
    for tunnel in &tunnels {
        let (name, local) = names
            .get(&tunnel.client_id)
            .cloned()
            .unwrap_or_else(|| ("-".to_string(), false));
        items.push(super::tunnels::tunnel_json(tunnel, &name, local));
    }
    Ok(Json(json!({ "items": items })))
}

/// 单隧道详情
pub(super) async fn get_tunnel(
    State(state): State<AdminState>,
    _scope: Scoped<TunnelsRead>,
    id: Result<Path<i64>, PathRejection>,
) -> Result<Json<Value>, V1Error> {
    let tunnel = load_tunnel(&state, tunnel_id(id)?).await?;
    Ok(Json(tunnel_resource(&state, &tunnel).await?))
}

/// 读取隧道来源名单（IP + 国家黑白名单）
pub(super) async fn get_tunnel_acl(
    State(state): State<AdminState>,
    _scope: Scoped<TunnelsRead>,
    id: Result<Path<i64>, PathRejection>,
) -> Result<Json<Value>, V1Error> {
    let tunnel = load_tunnel(&state, tunnel_id(id)?).await?;
    Ok(Json(acl_json(&tunnel)))
}

struct TunnelAcl {
    allow_cidrs: String,
    deny_cidrs: String,
    allow_countries: String,
    deny_countries: String,
}

fn parse_field_string<'a>(
    object: &'a serde_json::Map<String, Value>,
    key: &str,
) -> Result<&'a str, V1Error> {
    match object.get(key) {
        None => Err(V1Error::BadRequest(format!("缺少字段: {key}"))),
        Some(Value::String(text)) => Ok(text),
        Some(_) => Err(V1Error::BadRequest(format!("字段 {key} 必须是字符串"))),
    }
}

/// 解析隧道 ACL 覆盖请求：四个字段全部必填，未知字段直接拒绝（400）
fn parse_tunnel_acl(body: &Value) -> Result<TunnelAcl, V1Error> {
    let object = body
        .as_object()
        .ok_or_else(|| V1Error::BadRequest("请求体必须是 JSON 对象".to_string()))?;
    for key in object.keys() {
        if !ACL_FIELDS.contains(&key.as_str()) {
            return Err(V1Error::BadRequest(format!(
                "不支持的字段: {key}（仅支持 {}）",
                ACL_FIELDS.join(" / ")
            )));
        }
    }
    let allow_cidrs = parse_field_string(object, "allow_cidrs")?
        .trim()
        .to_string();
    let deny_cidrs = parse_field_string(object, "deny_cidrs")?.trim().to_string();
    // 国家名单只做类型与字段完备校验，归一化与 GeoIP 就绪检查统一走
    // `normalize_tunnel_countries`（与 Web 端建/改隧道同一份口径）
    let allow_countries = parse_field_string(object, "allow_countries")?.to_string();
    let deny_countries = parse_field_string(object, "deny_countries")?.to_string();
    Ok(TunnelAcl {
        allow_cidrs,
        deny_cidrs,
        allow_countries,
        deny_countries,
    })
}

/// 覆盖隧道来源名单（全量替换四个字段，`""` 表示清空）
pub(super) async fn set_tunnel_acl(
    State(state): State<AdminState>,
    _scope: Scoped<TunnelsWrite>,
    id: Result<Path<i64>, PathRejection>,
    Extension(principal): Extension<V1Principal>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Json<Value>, V1Error> {
    let id = tunnel_id(id)?;
    let Json(body) = body.map_err(|err| V1Error::BadRequest(format!("请求体非法: {err}")))?;
    let mut fields = parse_tunnel_acl(&body)?;
    // 先判存在：GeoIP 库不可用不应把「隧道不存在」盖成 422
    load_tunnel(&state, id).await?;
    let (allow_countries, deny_countries) = normalize_tunnel_countries(
        &state,
        Some(&fields.allow_countries),
        Some(&fields.deny_countries),
    )
    .await?;
    fields.allow_countries = allow_countries.unwrap_or_default();
    fields.deny_countries = deny_countries.unwrap_or_default();

    let actor = principal.actor();
    // 只填来源名单四个字段：其余字段为 None，来源校验与写入复用 `patch_tunnel` 的
    // 事务内合并校验与单条 UPDATE（不会顺手改动目标、端口、启停或限速）
    let patch = TunnelPatch {
        name: None,
        public_port: None,
        target_host: None,
        target_port: None,
        enabled: None,
        allow_cidrs: Some(&fields.allow_cidrs),
        deny_cidrs: Some(&fields.deny_cidrs),
        allow_countries: Some(&fields.allow_countries),
        deny_countries: Some(&fields.deny_countries),
        rate_kbps: None,
        max_conns: None,
        log_denied: None,
        proxy_proto: None,
        protocol: None,
    };
    let updated = state.writer.update(&state.store, id, patch).await;
    // 事务内写入：Err 时整体回滚、Ok(false) 是隧道不存在，均无需唤醒对齐
    let updated = updated?;
    if updated {
        state.tunnels.notify_as(&actor);
    }
    if !updated {
        return Err(V1Error::NotFound(format!("隧道不存在: {id}")));
    }
    let tunnel = load_tunnel(&state, id).await?;
    record_audit(
        &state,
        &actor,
        Some(peer.ip().to_string()),
        "tunnel.update",
        Some(format!("tunnel:{id}")),
        Some(format!(
            "allow_cidrs={:?} deny_cidrs={:?} allow_countries={:?} deny_countries={:?}",
            fields.allow_cidrs, fields.deny_cidrs, fields.allow_countries, fields.deny_countries
        )),
    )
    .await;
    Ok(Json(acl_json(&tunnel)))
}

/// 启用 / 停用隧道（幂等：已是目标状态直接返回当前资源，不重复写库与审计）
async fn set_tunnel_state(
    state: &AdminState,
    id: i64,
    enabled: bool,
    principal: &V1Principal,
    peer: SocketAddr,
) -> Result<Json<Value>, V1Error> {
    let existing = load_tunnel(state, id).await?;
    if (existing.enabled != 0) == enabled {
        return Ok(Json(tunnel_resource(state, &existing).await?));
    }
    let actor = principal.actor();
    let patch = TunnelPatch {
        name: None,
        public_port: None,
        target_host: None,
        target_port: None,
        enabled: Some(enabled),
        allow_cidrs: None,
        deny_cidrs: None,
        allow_countries: None,
        deny_countries: None,
        rate_kbps: None,
        max_conns: None,
        log_denied: None,
        proxy_proto: None,
        protocol: None,
    };
    let updated = state.writer.update(&state.store, id, patch).await;
    // 事务内写入：Err 时整体回滚、Ok(false) 是隧道不存在，均无需唤醒对齐
    let updated = updated?;
    if updated {
        state.tunnels.notify_as(&actor);
    }
    if !updated {
        return Err(V1Error::NotFound(format!("隧道不存在: {id}")));
    }
    let tunnel = load_tunnel(state, id).await?;
    let action = if enabled {
        "tunnel.enable"
    } else {
        "tunnel.disable"
    };
    record_audit(
        state,
        &actor,
        Some(peer.ip().to_string()),
        action,
        Some(format!("tunnel:{id}")),
        Some(format!(
            "name={} port={} enabled={enabled}",
            existing.name, existing.public_port
        )),
    )
    .await;
    Ok(Json(tunnel_resource(state, &tunnel).await?))
}

/// 启用 / 启动隧道
pub(super) async fn enable_tunnel(
    State(state): State<AdminState>,
    _scope: Scoped<TunnelsWrite>,
    id: Result<Path<i64>, PathRejection>,
    Extension(principal): Extension<V1Principal>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Result<Json<Value>, V1Error> {
    set_tunnel_state(&state, tunnel_id(id)?, true, &principal, peer).await
}

/// 停用 / 停止隧道
pub(super) async fn disable_tunnel(
    State(state): State<AdminState>,
    _scope: Scoped<TunnelsWrite>,
    id: Result<Path<i64>, PathRejection>,
    Extension(principal): Extension<V1Principal>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Result<Json<Value>, V1Error> {
    set_tunnel_state(&state, tunnel_id(id)?, false, &principal, peer).await
}

/// 读取连接日志（与 Web 端 `GET /api/logs/connections` 同参数、同结构）
pub(super) async fn connection_logs(
    State(state): State<AdminState>,
    _scope: Scoped<LogsRead>,
    query: Result<Query<LogQuery>, QueryRejection>,
) -> Result<Json<Value>, V1Error> {
    let Query(query) = query.map_err(|err| V1Error::BadRequest(format!("查询参数非法: {err}")))?;
    Ok(Json(connection_logs_json(&state, &query).await?))
}

/// 读取审计日志（与 Web 端 `GET /api/audit` 同参数、同结构）
pub(super) async fn audit_logs(
    State(state): State<AdminState>,
    _scope: Scoped<AuditRead>,
    query: Result<Query<AuditQuery>, QueryRejection>,
) -> Result<Json<Value>, V1Error> {
    let Query(query) = query.map_err(|err| V1Error::BadRequest(format!("查询参数非法: {err}")))?;
    Ok(Json(audit_json(&state, &query).await?))
}

/// 当前生效的全局来源国家名单
pub(super) async fn get_countries(
    State(state): State<AdminState>,
    _scope: Scoped<SecurityRead>,
) -> Json<Value> {
    let loaded = state.security.current();
    Json(json!({
        "allow_countries": loaded.settings.allow_countries,
        "deny_countries": loaded.settings.deny_countries,
    }))
}

fn parse_countries_body(body: &Value) -> Result<(String, String), V1Error> {
    let object = body
        .as_object()
        .ok_or_else(|| V1Error::BadRequest("请求体必须是 JSON 对象".to_string()))?;
    for key in object.keys() {
        if key != "allow_countries" && key != "deny_countries" {
            return Err(V1Error::BadRequest(format!(
                "不支持的字段: {key}（仅支持 allow_countries / deny_countries）"
            )));
        }
    }
    let allow = parse_field_string(object, "allow_countries")?;
    let deny = parse_field_string(object, "deny_countries")?;
    Ok((allow.to_string(), deny.to_string()))
}

/// 全量替换全局来源国家名单（两个字段必填，`""` 表示清空）
pub(super) async fn set_countries(
    State(state): State<AdminState>,
    _scope: Scoped<SecurityWrite>,
    Extension(principal): Extension<V1Principal>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Json<Value>, V1Error> {
    let Json(body) = body.map_err(|err| V1Error::BadRequest(format!("请求体非法: {err}")))?;
    let (allow_raw, deny_raw) = parse_countries_body(&body)?;
    let allow = crate::geo::normalize_list(&allow_raw)
        .map_err(|err| V1Error::Unprocessable(format!("allow_countries: {err}")))?;
    let deny = crate::geo::normalize_list(&deny_raw)
        .map_err(|err| V1Error::Unprocessable(format!("deny_countries: {err}")))?;

    let current = state.security.current();
    let stored = state.store.setting(security::SECURITY_KEY).await?;
    let mut merged: security::Patch = stored
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default();
    merged.preset = Some(current.preset);
    merged.allow_countries = Some(allow);
    merged.deny_countries = Some(deny);
    let (loaded, warnings) = persist_security_patch(&state, merged, current.preset)
        .await
        .map_err(V1Error::from)?;

    let actor = principal.actor();
    record_audit(
        &state,
        &actor,
        Some(peer.ip().to_string()),
        "security.update",
        Some("countries".to_string()),
        Some(format!(
            "allow_countries={} deny_countries={}",
            loaded.settings.allow_countries, loaded.settings.deny_countries
        )),
    )
    .await;

    let mut response = json!({
        "allow_countries": loaded.settings.allow_countries,
        "deny_countries": loaded.settings.deny_countries,
    });
    if !warnings.is_empty()
        && let Some(map) = response.as_object_mut()
    {
        map.insert("warnings".to_string(), json!(warnings));
    }
    Ok(Json(response))
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{HeaderMap, Request, StatusCode, header};
    use serde_json::Value;
    use tokio_util::sync::CancellationToken;
    use tower::ServiceExt;

    use super::super::AdminState;
    use super::super::api_tokens::v1_router;
    use crate::auth::Auth;
    use crate::bridge::Bridge;
    use crate::confighub::ConfigHub;
    use crate::connlog::ConnLogger;
    use crate::geo::GeoStore;
    use crate::registry::Registry;
    use crate::schedule::Scheduler;
    use crate::security::Security;
    use crate::stats::StatsHub;
    use crate::store::{AuditEntry, ConnLogEntry, Store, TunnelSpec};
    use crate::tunnel::Supervisor;

    async fn temp_dir() -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::env::temp_dir().join(format!("frl-v1-api-test-{}-{}", std::process::id(), seq))
    }

    async fn test_router_with_geo(with_geo: bool) -> (Router, Store, PathBuf, CancellationToken) {
        let dir = temp_dir().await;
        let store = Store::open(&dir).await.expect("打开测试库");
        let geo_dir = dir.join("geoip");
        if with_geo {
            // 放一份最小 GeoIP 库（country-v4.csv），让非空国家名单路径可跑通
            std::fs::create_dir_all(&geo_dir).expect("建 geoip 目录");
            std::fs::write(
                geo_dir.join("country-v4.csv"),
                "203.0.113.0,203.0.113.255,CN\n",
            )
            .expect("写测试 GeoIP 库");
        }
        let security = Arc::new(
            Security::load(&store, false, false)
                .await
                .expect("加载安全策略"),
        );
        let registry = Registry::new();
        let stats = StatsHub::new();
        let cancel = CancellationToken::new();
        let supervisor = Arc::new(Supervisor::new(
            store.clone(),
            registry.clone(),
            ConnLogger::for_test(),
            security.clone(),
            Arc::new(GeoStore::new(geo_dir)),
            cancel.clone(),
        ));
        let (_scheduler, schedule) =
            Scheduler::new(store.clone(), supervisor.clone(), cancel.clone());
        let bridge = Bridge::for_test(
            store.clone(),
            registry.clone(),
            stats.clone(),
            security.clone(),
            supervisor.clone(),
            cancel.clone(),
        );
        let state = AdminState {
            store: store.clone(),
            registry: registry.clone(),
            started_at: Instant::now(),
            ready: Arc::new(AtomicBool::new(true)),
            tunnels: supervisor,
            stats,
            pin: "sha256:test".to_string(),
            writer: Default::default(),
            config: ConfigHub::new(store.clone(), registry, security.clone()),
            auth: Arc::new(Auth::new(Duration::from_secs(3600))),
            admin_user: "admin".to_string(),
            security,
            bridge,
            schedule,
            secure_cookie: false,
            sdui_shell: super::super::render_sdui_shell(""),
            ui_base: String::new(),
            cookie_path: "/".to_string(),
        };
        // 与 `admin.rs::serve` 一样的装配顺序：先 `merge(v1)` 再挂顶层 fallback，
        // 确保 v1 兜底路由没有被全局 fallback 盖掉（未鉴权探测仍是 401）
        let router = Router::new()
            .merge(v1_router(&state))
            .fallback(|| async {
                (
                    StatusCode::NOT_FOUND,
                    axum::Json(
                        serde_json::json!({ "code": "global_not_found", "message": "global" }),
                    ),
                )
            })
            .with_state(state);
        (router, store, dir, cancel)
    }

    async fn test_router() -> (Router, Store, PathBuf, CancellationToken) {
        test_router_with_geo(true).await
    }

    async fn create_token(store: &Store, name: &str, scopes: &[&str]) -> (String, i64) {
        let token = crate::api_token::generate_token();
        let hash = crate::api_token::hash_token(&token);
        let scopes_json = serde_json::to_string(scopes).expect("序列化 scope");
        let id = store
            .create_api_token(name, &hash, &scopes_json, "test", None)
            .await
            .expect("创建测试令牌");
        (token, id)
    }

    fn api_req(method: &str, uri: &str, token: &str, body: Option<Value>) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .extension(ConnectInfo(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(203, 0, 113, 5)),
                5555,
            )));
        let body = match body {
            Some(value) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(value.to_string())
            }
            None => Body::empty(),
        };
        builder.body(body).expect("构造请求")
    }

    async fn send(router: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, Value) {
        let resp = router.clone().oneshot(req).await.expect("请求失败");
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .expect("读取响应体");
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).to_string()));
        (status, headers, body)
    }

    async fn add_tunnel_with_countries(
        store: &Store,
        client_id: i64,
        name: &str,
        port: u16,
        allow_countries: &str,
    ) -> i64 {
        store
            .add_tunnel_full(TunnelSpec {
                client_id,
                name,
                kind: "tcp",
                public_port: port,
                sni_host: "",
                target_host: "127.0.0.1",
                target_port: 19_001,
                allow_cidrs: "",
                deny_cidrs: "",
                allow_countries,
                deny_countries: "",
                rate_kbps: 0,
                proxy_proto: "none",
                max_conns: 0,
                log_denied: -1,
                protocol: None,
            })
            .await
            .expect("新增隧道")
    }

    #[tokio::test]
    async fn tunnel_routes_manage_state_and_acl_with_entity_scopes() {
        let (router, store, dir, cancel) = test_router().await;
        let (client_id, _) = store
            .add_client("c1", None, None, None)
            .await
            .expect("新增客户端");
        let tunnel_id = add_tunnel_with_countries(&store, client_id, "t1", 18_101, "").await;
        let (read_token, _) = create_token(&store, "tunnels-read", &["tunnels:read"]).await;
        let (write_token, write_id) =
            create_token(&store, "tunnels-write", &["tunnels:write"]).await;

        // 列表 / 详情 / ACL 读取（tunnels:read）
        let (status, headers, body) =
            send(&router, api_req("GET", "/v1/tunnels", &read_token, None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
        assert_eq!(body["items"].as_array().unwrap().len(), 1);
        assert_eq!(body["items"][0]["id"], tunnel_id);

        let (status, _, body) = send(
            &router,
            api_req(
                "GET",
                &format!("/v1/tunnels/{tunnel_id}"),
                &read_token,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["enabled"], true);

        // 路径参数非法：必须是 v1 的 JSON 错误体，不是 axum 默认纯文本 400
        let (status, headers, body) = send(
            &router,
            api_req("GET", "/v1/tunnels/not-a-number", &read_token, None),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
        assert_eq!(body["code"], "bad_request", "{body}");
        // scope 校验先于路径 / 请求体解析：写令牌读非法路径仍是 403
        let (status, _, body) = send(
            &router,
            api_req("GET", "/v1/tunnels/not-a-number", &write_token, None),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "insufficient_scope", "{body}");

        let (status, _, body) = send(
            &router,
            api_req(
                "GET",
                &format!("/v1/tunnels/{tunnel_id}/acl"),
                &read_token,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["allow_cidrs"], "");
        assert_eq!(body["allow_countries"], "");

        // scope 按实体严格独立：读令牌不能写、写令牌不能读
        let (status, _, body) = send(
            &router,
            api_req(
                "POST",
                &format!("/v1/tunnels/{tunnel_id}/disable"),
                &read_token,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "insufficient_scope");
        let (status, _, _) = send(&router, api_req("GET", "/v1/tunnels", &write_token, None)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // 启停：停用 → enabled=false；重复停用幂等；启用 → enabled=true；
        // 审计 actor 为 token:<name>#<id>
        let (status, _, body) = send(
            &router,
            api_req(
                "POST",
                &format!("/v1/tunnels/{tunnel_id}/disable"),
                &write_token,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["enabled"], false);
        assert_eq!(
            store
                .tunnel_by_id(tunnel_id)
                .await
                .unwrap()
                .unwrap()
                .enabled,
            0
        );
        let (status, _, body) = send(
            &router,
            api_req(
                "POST",
                &format!("/v1/tunnels/{tunnel_id}/disable"),
                &write_token,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["enabled"], false, "重复停用应幂等返回当前状态");

        let (status, _, body) = send(
            &router,
            api_req(
                "POST",
                &format!("/v1/tunnels/{tunnel_id}/enable"),
                &write_token,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["enabled"], true);
        assert_eq!(
            store
                .tunnel_by_id(tunnel_id)
                .await
                .unwrap()
                .unwrap()
                .enabled,
            1
        );

        // ACL 覆盖：四个字段必填、国家码归一化、CIDR 校验复用 store
        let (status, _, body) = send(
            &router,
            api_req(
                "POST",
                &format!("/v1/tunnels/{tunnel_id}/acl"),
                &write_token,
                Some(serde_json::json!({
                    "allow_cidrs": "203.0.113.0/24",
                    "deny_cidrs": "",
                    "allow_countries": "cn",
                    "deny_countries": "",
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["allow_cidrs"], "203.0.113.0/24");
        assert_eq!(body["allow_countries"], "CN");
        let (status, _, body) = send(
            &router,
            api_req(
                "GET",
                &format!("/v1/tunnels/{tunnel_id}/acl"),
                &read_token,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["allow_countries"], "CN");

        // 未知字段 / 缺字段 400；非法值 422；不存在 404
        let (status, _, _) = send(
            &router,
            api_req(
                "POST",
                &format!("/v1/tunnels/{tunnel_id}/acl"),
                &write_token,
                Some(serde_json::json!({
                    "allow_cidrs": "", "deny_cidrs": "", "allow_countries": "", "deny_countries": "",
                    "name": "hacked",
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _, _) = send(
            &router,
            api_req(
                "POST",
                &format!("/v1/tunnels/{tunnel_id}/acl"),
                &write_token,
                Some(serde_json::json!({
                    "allow_cidrs": "", "deny_cidrs": "", "allow_countries": "",
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _, _) = send(
            &router,
            api_req(
                "POST",
                &format!("/v1/tunnels/{tunnel_id}/acl"),
                &write_token,
                Some(serde_json::json!({
                    "allow_cidrs": "not-a-cidr", "deny_cidrs": "", "allow_countries": "", "deny_countries": "",
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, _, _) = send(
            &router,
            api_req(
                "POST",
                "/v1/tunnels/999999/acl",
                &write_token,
                Some(serde_json::json!({
                    "allow_cidrs": "", "deny_cidrs": "", "allow_countries": "", "deny_countries": "",
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            store.tunnel_by_id(tunnel_id).await.unwrap().unwrap().name,
            "t1",
            "未知字段不得改动其它字段"
        );

        // 只允许 GET / POST：其它方法 405
        let (status, _, _) = send(
            &router,
            api_req(
                "PATCH",
                &format!("/v1/tunnels/{tunnel_id}"),
                &write_token,
                Some(serde_json::json!({ "enabled": false })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);

        // 审计：动作与 actor/IP 正确
        let audits = store.recent_audit(100).await.unwrap();
        let actor = format!("token:tunnels-write#{write_id}");
        let actions: Vec<&str> = audits
            .iter()
            .filter(|row| row.actor == actor)
            .map(|row| row.action.as_str())
            .collect();
        assert!(actions.contains(&"tunnel.disable"), "{actions:?}");
        assert!(actions.contains(&"tunnel.enable"), "{actions:?}");
        assert!(actions.contains(&"tunnel.update"), "{actions:?}");
        assert!(
            audits
                .iter()
                .filter(|row| row.actor == actor)
                .all(|row| row.ip.as_deref() == Some("203.0.113.5"))
        );

        cancel.cancel();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn logs_and_audit_endpoints_require_entity_scopes_and_filters() {
        let (router, store, dir, cancel) = test_router().await;
        let (logs_token, _) = create_token(&store, "logs-read", &["logs:read"]).await;
        let (audit_token, _) = create_token(&store, "audit-read", &["audit:read"]).await;

        store
            .insert_connection_logs(&[ConnLogEntry {
                tunnel_id: 7,
                client_id: 3,
                remote: "198.51.100.2:1234".parse().unwrap(),
                started_at: 1_000,
                ended_at: 1_050,
                bytes_in: 10,
                bytes_out: 20,
                error: None,
                stage: crate::store::STAGE_CONN,
            }])
            .await
            .expect("写连接日志");
        store
            .insert_audit(&AuditEntry {
                at: 2_000,
                actor: "admin".to_string(),
                action: "tunnel.update".to_string(),
                target: Some("tunnel:7".to_string()),
                detail: Some("test".to_string()),
                ip: Some("127.0.0.1".to_string()),
            })
            .await
            .expect("写审计");

        // logs:read 只能读连接日志，不能读审计
        let (status, _, body) = send(
            &router,
            api_req("GET", "/v1/logs/connections?limit=10", &logs_token, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["items"].as_array().unwrap().len(), 1);
        assert_eq!(body["items"][0]["result"], "ok");
        let (status, _, body) = send(
            &router,
            api_req(
                "GET",
                "/v1/logs/connections?stage=denied",
                &logs_token,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["items"].as_array().unwrap().is_empty());
        let (status, _, body) = send(
            &router,
            api_req("GET", "/v1/logs/connections?stage=bogus", &logs_token, None),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let (status, _, _) = send(
            &router,
            api_req("GET", "/v1/logs/connections?limit=abc", &logs_token, None),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _, _) = send(&router, api_req("GET", "/v1/audit", &logs_token, None)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // audit:read 只能读审计，不能读连接日志
        let (status, _, _) = send(
            &router,
            api_req("GET", "/v1/logs/connections", &audit_token, None),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _, body) =
            send(&router, api_req("GET", "/v1/audit", &audit_token, None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["items"][0]["action"], "tunnel.update");

        cancel.cancel();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 连接日志随行带友好标签：隧道 / 客户端名 + `#id`，内置客户端显示「服务端自身」，
    /// 已删除实体回退为「#id（已删除）」；原始 `tunnel_id` / `client_id` 保持不变。
    #[tokio::test]
    async fn connection_logs_include_entity_labels() {
        let (router, store, dir, cancel) = test_router().await;
        let (logs_token, _) = create_token(&store, "logs-read", &["logs:read"]).await;
        let (client_id, _) = store
            .add_client("edge-a", None, None, None)
            .await
            .expect("新增客户端");
        let tunnel_id = add_tunnel_with_countries(&store, client_id, "web-ssh", 18_104, "").await;
        let local_id = store.ensure_local_client().await.expect("内置客户端");
        let local_tunnel_id =
            add_tunnel_with_countries(&store, local_id, "local-web", 18_105, "").await;

        let entry = |tunnel_id: i64, client_id: i64, started_at: i64, remote: &str| ConnLogEntry {
            tunnel_id,
            client_id,
            remote: remote.parse().unwrap(),
            started_at,
            ended_at: started_at,
            bytes_in: 0,
            bytes_out: 0,
            error: None,
            stage: crate::store::STAGE_CONN,
        };
        store
            .insert_connection_logs(&[
                entry(tunnel_id, client_id, 3_000, "198.51.100.1:1000"),
                entry(local_tunnel_id, local_id, 2_000, "198.51.100.1:1001"),
                entry(999, 888, 1_000, "198.51.100.1:1002"),
            ])
            .await
            .expect("写连接日志");

        let (status, _, body) = send(
            &router,
            api_req("GET", "/v1/logs/connections?limit=10", &logs_token, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let items = body["items"].as_array().unwrap();
        assert_eq!(items.len(), 3);

        assert_eq!(items[0]["tunnel_id"], tunnel_id);
        assert_eq!(items[0]["client_id"], client_id);
        assert_eq!(items[0]["tunnel_label"], format!("web-ssh (#{tunnel_id})"));
        assert_eq!(items[0]["client_label"], format!("edge-a (#{client_id})"));
        // 内置归属显示「服务端自身」而不是库里的 server-self
        assert_eq!(
            items[1]["tunnel_label"],
            format!("local-web (#{local_tunnel_id})")
        );
        assert_eq!(
            items[1]["client_label"],
            format!("服务端自身 (#{local_id})")
        );
        // 已删除实体：日志行仍在，标签给出占位而不是裸 id
        assert_eq!(items[2]["tunnel_label"], "#999（已删除）");
        assert_eq!(items[2]["client_label"], "#888（已删除）");

        cancel.cancel();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn global_country_lists_roundtrip_and_validation() {
        let (router, store, dir, cancel) = test_router().await;
        let (client_id, _) = store
            .add_client("c1", None, None, None)
            .await
            .expect("新增客户端");
        // 一条只允许 US 的隧道：全局改成只允许 CN 时应返回冲突告警
        add_tunnel_with_countries(&store, client_id, "us-only", 18_102, "US").await;
        let (read_token, _) = create_token(&store, "security-read", &["security:read"]).await;
        let (write_token, write_id) =
            create_token(&store, "security-write", &["security:write"]).await;

        let (status, _, body) = send(
            &router,
            api_req("GET", "/v1/security/countries", &read_token, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["allow_countries"], "");
        assert_eq!(body["deny_countries"], "");

        // 严格独立：读令牌不能写、写令牌不能读
        let (status, _, _) = send(
            &router,
            api_req(
                "POST",
                "/v1/security/countries",
                &read_token,
                Some(serde_json::json!({ "allow_countries": "CN", "deny_countries": "" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _, _) = send(
            &router,
            api_req("GET", "/v1/security/countries", &write_token, None),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // 覆盖为 allow CN（归一化 + 冲突告警）
        let (status, _, body) = send(
            &router,
            api_req(
                "POST",
                "/v1/security/countries",
                &write_token,
                Some(serde_json::json!({ "allow_countries": "cn, hk", "deny_countries": "" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["allow_countries"], "CN,HK");
        assert_eq!(body["deny_countries"], "");
        assert!(
            body["warnings"]
                .as_array()
                .is_some_and(|items| !items.is_empty()),
            "与隧道 allow 名单无交集应返回告警: {body}"
        );
        let (status, _, body) = send(
            &router,
            api_req("GET", "/v1/security/countries", &read_token, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["allow_countries"], "CN,HK");

        // 字段校验：未知 / 缺失 400，非法国家码 422
        for bad in [
            serde_json::json!({ "allow_countries": "", "deny_countries": "", "extra": 1 }),
            serde_json::json!({ "allow_countries": "" }),
            serde_json::json!({ "allow_countries": "China", "deny_countries": "" }),
        ] {
            let (status, _, _) = send(
                &router,
                api_req("POST", "/v1/security/countries", &write_token, Some(bad)),
            )
            .await;
            assert!(
                status == StatusCode::BAD_REQUEST || status == StatusCode::UNPROCESSABLE_ENTITY
            );
        }

        // 切到 deny 并清空
        let (status, _, body) = send(
            &router,
            api_req(
                "POST",
                "/v1/security/countries",
                &write_token,
                Some(serde_json::json!({ "allow_countries": "", "deny_countries": "ru" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["allow_countries"], "");
        assert_eq!(body["deny_countries"], "RU");
        let (status, _, body) = send(
            &router,
            api_req(
                "POST",
                "/v1/security/countries",
                &write_token,
                Some(serde_json::json!({ "allow_countries": "", "deny_countries": "" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["deny_countries"], "");

        let audits = store.recent_audit(100).await.unwrap();
        let actor = format!("token:security-write#{write_id}");
        assert!(
            audits.iter().any(|row| row.actor == actor
                && row.action == "security.update"
                && row.target.as_deref() == Some("countries")),
            "{audits:?}"
        );

        cancel.cancel();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn unknown_v1_paths_require_bearer_even_with_outer_fallback() {
        let (router, store, dir, cancel) = test_router().await;
        // 无令牌访问未定义 v1 路径：必须 401（不是顶层 fallback 的 404）
        let req = Request::builder()
            .uri("/v1/does-not-exist")
            .extension(ConnectInfo(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(203, 0, 113, 5)),
                5555,
            )))
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) = send(&router, req).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(headers.get(header::WWW_AUTHENTICATE).unwrap(), "Bearer");
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");

        // 有效令牌访问未定义 v1 路径：v1 的 404 JSON（不是全局 fallback）
        let (token, _) = create_token(&store, "health", &["health:read"]).await;
        for path in ["/v1", "/v1/", "/v1/does-not-exist"] {
            let (status, headers, body) = send(&router, api_req("GET", path, &token, None)).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
            assert_eq!(body["code"], "not_found", "{path}: {body}");
            assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
        }

        // 非 v1 路径仍落到顶层全局 fallback
        let (status, _, body) =
            send(&router, api_req("GET", "/api/does-not-exist", &token, None)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["code"], "global_not_found", "{body}");

        cancel.cancel();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn missing_geoip_blocks_country_lists_but_allows_clearing() {
        let (router, store, dir, cancel) = test_router_with_geo(false).await;
        let (client_id, _) = store
            .add_client("c1", None, None, None)
            .await
            .expect("新增客户端");
        let tunnel_id = add_tunnel_with_countries(&store, client_id, "t1", 18_103, "").await;
        let (tunnels_write, _) = create_token(&store, "tunnels-write", &["tunnels:write"]).await;
        let (security_write, _) = create_token(&store, "security-write", &["security:write"]).await;

        // 隧道国家名单非空但缺库 → 422，且不落库
        let (status, _, body) = send(
            &router,
            api_req(
                "POST",
                &format!("/v1/tunnels/{tunnel_id}/acl"),
                &tunnels_write,
                Some(serde_json::json!({
                    "allow_cidrs": "",
                    "deny_cidrs": "",
                    "allow_countries": "CN",
                    "deny_countries": "",
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            store
                .tunnel_by_id(tunnel_id)
                .await
                .unwrap()
                .unwrap()
                .allow_countries,
            ""
        );

        // 空名单（清空）不需要 GeoIP 库 → 200
        let (status, _, body) = send(
            &router,
            api_req(
                "POST",
                &format!("/v1/tunnels/{tunnel_id}/acl"),
                &tunnels_write,
                Some(serde_json::json!({
                    "allow_cidrs": "",
                    "deny_cidrs": "",
                    "allow_countries": "",
                    "deny_countries": "",
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // 全局国家名单同理：非空 422，清空 200
        let (status, _, body) = send(
            &router,
            api_req(
                "POST",
                "/v1/security/countries",
                &security_write,
                Some(serde_json::json!({ "allow_countries": "CN", "deny_countries": "" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let (status, _, body) = send(
            &router,
            api_req(
                "POST",
                "/v1/security/countries",
                &security_write,
                Some(serde_json::json!({ "allow_countries": "", "deny_countries": "" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        cancel.cancel();
        let _ = std::fs::remove_dir_all(dir);
    }
}

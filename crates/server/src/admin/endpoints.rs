use super::*;
use crate::bridge::ReloadReport;

/// 把方式列表规范化并校验
///
/// 只认已知且已实现的方式；空列表直接拒绝——那样的接入点绑上了也没人能连，
/// 留在库里只会让「保存成功但客户端连不上」变成谜。
fn check_methods(endpoint: &str, methods: &[String]) -> Result<String, ApiError> {
    let normalized = frl_proto::carrier::normalize(methods);
    if normalized.is_empty() {
        return Err(ApiError::Unprocessable(format!(
            "接入点 {endpoint} 至少要勾一个接入方式（{}）",
            frl_proto::carrier::CARRIERS
                .iter()
                .map(|meta| meta.name)
                .collect::<Vec<_>>()
                .join(" / ")
        )));
    }
    serde_json::to_string(&normalized)
        .map_err(|err| ApiError::Unprocessable(format!("方式列表序列化失败: {err}")))
}

fn check_listen(endpoint: &str, listen: &str) -> Result<(), ApiError> {
    if listen.parse::<SocketAddr>().is_err() {
        return Err(ApiError::Unprocessable(format!(
            "接入点 {endpoint} 的监听地址非法: {listen}（形如 0.0.0.0:443）"
        )));
    }
    Ok(())
}

/// 把热重载结果转成响应体
///
/// 语义分开写清楚：`ok` 表示「配置已落库」，`applied` 表示「运行中的监听已按新配置重建」。
/// 两者分开是因为后者可能失败（端口被占、端口被别的进程占着），而失败时把已落库的改动回滚
/// 反而更难排查——管理员看到 `failed` 就能直接去修占用，修完点一次「重载监听」即可。
fn reload_json(result: anyhow::Result<ReloadReport>) -> Value {
    match result {
        Ok(report) => json!({
            "ok": true,
            "applied": true,
            "restart_required": false,
            "started": report.started,
            "stopped": report.stopped,
            "failed": report.failed,
            "note": if report.has_failure() {
                "部分接入点未能监听，详见 failed；其余接入点已生效"
            } else if report.started.is_empty() && report.stopped.is_empty() {
                "已生效（监听未变化）"
            } else {
                "已在运行中生效，不需重启"
            },
        }),
        Err(err) => json!({
            "ok": true,
            "applied": false,
            "restart_required": false,
            "started": [],
            "stopped": [],
            "failed": [],
            "error": format!("{err:#}"),
            "note": "改动已写入，但当前无法据此重建监听；修正后点「重载监听」即可生效",
        }),
    }
}

pub(super) async fn list_endpoints(
    State(state): State<AdminState>,
) -> Result<Json<Value>, ApiError> {
    let endpoints = state.store.bridge_endpoints().await?;
    // 实际在听什么以监管器为准：DB 是期望态，重载失败时两者会不一致，
    // 这种不一致必须能在页面上看出来（「保存成功但没生效」是最难查的一类）
    let running = state.bridge.running().await;
    let items: Vec<Value> = endpoints
        .iter()
        .map(|endpoint| {
            let live = running
                .iter()
                .find(|item| item.name == endpoint.name)
                .map(|item| item.listen.clone());
            let methods = endpoint.method_list();
            json!({
                "id": endpoint.id,
                "name": endpoint.name,
                "listen": endpoint.listen,
                "path": endpoint.path,
                "methods": methods,
                "enabled": endpoint.enabled != 0,
                "running": live.is_some(),
                "active_listen": live,
            })
        })
        .collect();
    // 新建接入点时默认勾哪些方式由服务端定（安全默认：全部加密方式），
    // 前端不重复一份，免得两边漂移
    Ok(Json(json!({
        "items": items,
        "default_methods": frl_proto::carrier::default_methods(),
    })))
}

/// 手动重载监听：DB 被 CLI 改过、或上次重载有 `failed` 时用
pub(super) async fn reload_endpoints(
    State(state): State<AdminState>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Result<Json<Value>, ApiError> {
    let report = state.bridge.reload().await;
    let body = reload_json(report);
    audit_op(
        &state,
        &session,
        &peer,
        "endpoint.reload",
        Some("bridge_endpoints".to_string()),
        Some(body["note"].as_str().unwrap_or("-").to_string()),
    )
    .await;
    Ok(Json(body))
}

#[derive(Debug, Deserialize)]
pub(super) struct EndpointCreate {
    name: String,
    listen: String,
    /// 省略时按安全默认勾选全部加密方式（明文必须显式勾）
    #[serde(default)]
    methods: Vec<String>,
}

/// 新增接入点：写库后立即重建监听（ADR-014 热重载，不需重启）
pub(super) async fn create_endpoint(
    State(state): State<AdminState>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<EndpointCreate>,
) -> Result<Json<Value>, ApiError> {
    let name = body.name.trim().to_string();
    if name.is_empty() {
        return Err(ApiError::Unprocessable("接入点名称不能为空".to_string()));
    }
    check_listen(&name, &body.listen)?;
    let methods = if body.methods.is_empty() {
        serde_json::to_string(&frl_proto::carrier::default_methods())
            .map_err(|err| ApiError::Unprocessable(format!("默认方式序列化失败: {err}")))?
    } else {
        check_methods(&name, &body.methods)?
    };
    if !state
        .store
        .add_endpoint(&name, body.listen.trim(), &methods)
        .await?
    {
        return Err(ApiError::Conflict(format!("接入点名称已存在: {name}")));
    }
    audit_op(
        &state,
        &session,
        &peer,
        "endpoint.create",
        Some(name.clone()),
        Some(format!("listen={} methods={methods}", body.listen)),
    )
    .await;
    Ok(Json(reload_json(state.bridge.reload().await)))
}

#[derive(Debug, Deserialize)]
pub(super) struct EndpointUpdate {
    id: i64,
    enabled: bool,
    listen: String,
    /// 该端口允许的接入方式
    #[serde(default)]
    methods: Vec<String>,
}

pub(super) async fn update_endpoints(
    State(state): State<AdminState>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(items): Json<Vec<EndpointUpdate>>,
) -> Result<Json<Value>, ApiError> {
    let mut audit = Vec::new();
    for item in &items {
        check_listen(&format!("#{}", item.id), &item.listen)?;
        // 停用的接入点允许方式为空（等价于关掉），启用的必须有方式可服务
        let methods = if item.methods.is_empty() {
            if item.enabled {
                return Err(ApiError::Unprocessable(format!(
                    "接入点 {} 已启用，至少要勾一个接入方式",
                    item.id
                )));
            }
            "[]".to_string()
        } else {
            check_methods(&format!("#{}", item.id), &item.methods)?
        };
        if !state
            .store
            .update_endpoint(item.id, item.listen.trim(), &methods, item.enabled)
            .await?
        {
            return Err(ApiError::NotFound(format!("接入点不存在: {}", item.id)));
        }
        audit.push(format!(
            "{}:enabled={} listen={} methods={methods}",
            item.id, item.enabled, item.listen
        ));
    }
    audit_op(
        &state,
        &session,
        &peer,
        "endpoint.update",
        Some("bridge_endpoints".to_string()),
        Some(audit.join("; ")),
    )
    .await;
    Ok(Json(reload_json(state.bridge.reload().await)))
}

pub(super) async fn delete_endpoint(
    State(state): State<AdminState>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    axum::extract::Path(id): axum::extract::Path<i64>,
) -> Result<Json<Value>, ApiError> {
    if !state.store.delete_endpoint(id).await? {
        return Err(ApiError::NotFound(format!("接入点不存在: {id}")));
    }
    audit_op(
        &state,
        &session,
        &peer,
        "endpoint.delete",
        Some(id.to_string()),
        None,
    )
    .await;
    Ok(Json(reload_json(state.bridge.reload().await)))
}

/// 换握手路径：路径被扫到时的应急手段（会让已发出的接入码失效）
pub(super) async fn rotate_endpoint_path(
    State(state): State<AdminState>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    axum::extract::Path(id): axum::extract::Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let Some(path) = state.store.rotate_endpoint_path(id).await? else {
        return Err(ApiError::NotFound(format!("接入点不存在: {id}")));
    };
    audit_op(
        &state,
        &session,
        &peer,
        "endpoint.rotate_path",
        Some(id.to_string()),
        Some("已换新握手路径（旧接入码失效）".to_string()),
    )
    .await;
    let mut body = reload_json(state.bridge.reload().await);
    body["path"] = json!(path);
    body["note"] = json!("握手路径已更新，请重新生成接入码（旧码失效）");
    Ok(Json(body))
}

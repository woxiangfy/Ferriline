use super::*;

pub(super) async fn list_carriers(
    State(state): State<AdminState>,
) -> Result<Json<Value>, ApiError> {
    let carriers = state.store.carriers().await?;
    Ok(Json(json!({
        "items": carriers.iter().map(|carrier| json!({
            "name": carrier.name,
            "enabled": carrier.enabled != 0,
            "listen": carrier.listen,
            "secure": carrier.secure != 0,
            "path": carrier.path,
        })).collect::<Vec<_>>(),
    })))
}

#[derive(Debug, Deserialize)]
pub(super) struct CarrierUpdate {
    name: String,
    enabled: bool,
    #[serde(default)]
    listen: Option<String>,
    #[serde(default)]
    path: Option<String>,
}

/// 承载启停与监听地址修改；**监听器变更需要重启服务端**（当前不做热重建）
pub(super) async fn update_carriers(
    State(state): State<AdminState>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(items): Json<Vec<CarrierUpdate>>,
) -> Result<Json<Value>, ApiError> {
    for item in &items {
        if let Some(listen) = item.listen.as_deref()
            && listen.parse::<SocketAddr>().is_err()
        {
            return Err(ApiError::Unprocessable(format!(
                "承载 {} 的监听地址非法: {listen}",
                item.name
            )));
        }
        if let Some(path) = item.path.as_deref()
            && !path.starts_with('/')
        {
            return Err(ApiError::Unprocessable(format!(
                "承载 {} 的路径必须以 / 开头",
                item.name
            )));
        }
        let updated = state
            .store
            .set_carrier_full(
                &item.name,
                item.enabled,
                item.listen.as_deref(),
                item.path.as_deref(),
            )
            .await?;
        if !updated {
            return Err(ApiError::NotFound(format!("承载不存在: {}", item.name)));
        }
    }
    audit_op(
        &state,
        &session,
        &peer,
        "carrier.update",
        Some("carriers".to_string()),
        Some(
            items
                .iter()
                .map(|item| {
                    format!(
                        "{}:enabled={} listen={:?} path={:?}",
                        item.name, item.enabled, item.listen, item.path
                    )
                })
                .collect::<Vec<_>>()
                .join("; "),
        ),
    )
    .await;
    Ok(Json(json!({
        "ok": true,
        "restart_required": true,
        "note": "承载监听在服务端启动时建立，修改后需重启服务端生效",
    })))
}

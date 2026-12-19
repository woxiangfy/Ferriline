use super::*;

pub(super) async fn record_audit(
    state: &AdminState,
    actor: &str,
    ip: Option<String>,
    action: &str,
    target: Option<String>,
    detail: Option<String>,
) {
    let entry = AuditEntry {
        at: now_ms(),
        actor: actor.to_string(),
        action: action.to_string(),
        target,
        detail,
        ip,
    };
    if let Err(err) = state.store.insert_audit(&entry).await {
        tracing::warn!(error = %err, action, "写审计失败");
    }
}

/// 带会话与来源 IP 的审计（管理面写操作统一入口）
pub(super) async fn audit_op(
    state: &AdminState,
    session: &SessionInfo,
    peer: &SocketAddr,
    action: &str,
    target: Option<String>,
    detail: Option<String>,
) {
    record_audit(
        state,
        &session.user,
        Some(peer.ip().to_string()),
        action,
        target,
        detail,
    )
    .await;
}

#[derive(Debug, Deserialize)]
pub(super) struct AuditQuery {
    #[serde(default)]
    pub(super) limit: Option<i64>,
}

pub(super) async fn audit_json(state: &AdminState, query: &AuditQuery) -> Result<Value, ApiError> {
    let items = state.store.recent_audit(query.limit.unwrap_or(100)).await?;
    Ok(json!({ "items": items }))
}

pub(super) async fn list_audit(
    State(state): State<AdminState>,
    Query(query): Query<AuditQuery>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(audit_json(&state, &query).await?))
}

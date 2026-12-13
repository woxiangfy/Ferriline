//! 配置快照与回滚（C）。

use super::*;

/// 列表条数（默认 50，最多 500——由 store 侧 clamp）
#[derive(Debug, Deserialize)]
pub(super) struct LimitQuery {
    #[serde(default)]
    limit: Option<i64>,
}

/// 回滚请求体
#[derive(Debug, Deserialize)]
pub(super) struct RollbackBody {
    /// 目标快照的版本号
    revision: i64,
}

pub(super) async fn list_snapshots(
    State(state): State<AdminState>,
    Query(query): Query<LimitQuery>,
) -> Result<Json<Value>, ApiError> {
    let items = state
        .store
        .config_snapshots(query.limit.unwrap_or(50))
        .await?;
    Ok(Json(json!({
        "items": items,
        "current": state.store.config_revision().await?,
        "keep": crate::store::SNAPSHOT_KEEP,
        "retention_days": crate::store::SNAPSHOT_RETENTION_DAYS,
    })))
}

pub(super) async fn get_snapshot(
    State(state): State<AdminState>,
    Path(revision): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let row = state
        .store
        .config_snapshot(revision)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("快照不存在: revision {revision}")))?;
    // bundle 解析失败说明快照本身坏了：如实报出来，不要返回一个空配置让前端以为「这条是空的」
    let bundle: Value = serde_json::from_str(&row.bundle_json)
        .map_err(|err| ApiError::Internal(format!("快照内容无法解析: {err}")))?;
    Ok(Json(json!({
        "revision": row.revision,
        "actor": row.actor,
        "reason": row.reason,
        "created_at": row.created_at,
        "bundle": redact_bundle(bundle),
    })))
}

/// 快照 bundle 里对 UI 不该出现的键
///
/// 就是回滚时本来就不恢复的那两项（`PROTECTED_SETTINGS`）：展示出来只是噪音。
/// token 哈希与口令哈希则完全没必要送到浏览器。
const REDACT_SETTINGS: [&str; 2] = crate::store::PROTECTED_SETTINGS;

/// 把 bundle 裁剪成「只够做差异预览」的形态
fn redact_bundle(mut bundle: Value) -> Value {
    if let Some(settings) = bundle.get_mut("settings").and_then(Value::as_array_mut) {
        settings.retain(|entry| {
            !REDACT_SETTINGS.contains(&entry.get("key").and_then(Value::as_str).unwrap_or(""))
        });
    }
    if let Some(clients) = bundle.get_mut("clients").and_then(Value::as_array_mut) {
        for client in clients {
            if let Some(object) = client.as_object_mut() {
                object.remove("token_hash");
                object.remove("token_prev_hash");
                object.remove("token_prev_at");
            }
        }
    }
    bundle
}

/// 当前配置的导出形态
///
/// 与快照里的 `bundle` 同构，前端才能做「回滚会发生什么」的精确差异预览——
/// 只靠列表页的元数据看不到会删哪条隧道，回滚就变成了盲操作。
pub(super) async fn current_config(
    State(state): State<AdminState>,
) -> Result<Json<Value>, ApiError> {
    let bundle = state.store.export_config().await?;
    let value = serde_json::to_value(&bundle)
        .map_err(|err| ApiError::Internal(format!("当前配置无法序列化: {err}")))?;
    Ok(Json(redact_bundle(value)))
}

/// 回滚到指定快照
///
/// 语义是**精确恢复**：快照里没有的隧道会被删除；客户端只 upsert 不删除
/// （删客户端会连带作废凭据，风险远大于收益）。回滚本身也会产生一条新快照，
/// 所以「回滚的回滚」可用。
pub(super) async fn rollback(
    State(state): State<AdminState>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<RollbackBody>,
) -> Result<Json<Value>, ApiError> {
    let report = state
        .store
        .restore_config(body.revision, &session.user)
        .await
        .map_err(|err| ApiError::Unprocessable(err.to_string()))?;
    // 让 supervisor 收敛：监听重建、在线客户端拿到新配置
    state.tunnels.notify_as(&session.user);
    // 安全策略（含全局来源国家名单）也在快照里：不重载的话，库里回滚了、
    // 进程内还是旧规则——「回滚了但没生效」是最难查的一类问题。
    if let Err(err) = state.security.reload(&state.store).await {
        tracing::warn!(error = %err, "回滚后重载安全策略失败，请再保存一次安全策略");
    }
    audit_op(
        &state,
        &session,
        &peer,
        "config.rollback",
        Some(format!("revision:{}", body.revision)),
        Some(format!(
            "from={} to={} deleted_tunnels={} skipped={}",
            body.revision,
            report.revision,
            report.deleted_tunnels.len(),
            report.skipped.len()
        )),
    )
    .await;
    Ok(Json(
        serde_json::to_value(&report).unwrap_or_else(|_| json!({})),
    ))
}

use super::*;

pub(super) async fn get_security(State(state): State<AdminState>) -> Json<Value> {
    Json(state.security.current().to_json())
}

pub(super) async fn patch_security(
    State(state): State<AdminState>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let object = body
        .as_object()
        .ok_or_else(|| ApiError::BadRequest("请求体必须是 JSON 对象".to_string()))?;
    // 允许只读的 TOML 项被显式拒绝，避免管理员以为改成功了
    for key in ["allow_insecure", "allow_plaintext_token"] {
        if object.contains_key(key) {
            return Err(ApiError::Unprocessable(format!(
                "{key} 只能在 TOML 修改，管理面不允许放宽"
            )));
        }
    }
    for key in object.keys() {
        if !security::SECURITY_KEYS.contains(&key.as_str()) {
            return Err(ApiError::BadRequest(format!("不支持的策略项: {key}")));
        }
    }

    let patch: security::Patch = serde_json::from_value(body)
        .map_err(|err| ApiError::Unprocessable(format!("策略参数非法: {err}")))?;
    // 生效预设 = 本次提交的 preset（省略则沿用当前值）；strict 的收紧校验必须
    // 按生效预设做，否则「只提交单个字段」就能绕过 strict 的限制
    let current = state.security.current();
    let preset = patch.preset.unwrap_or(current.preset);
    security::check_strict_tightening(&patch, preset)
        .map_err(|err| ApiError::Unprocessable(err.to_string()))?;

    // 与已有覆盖合并后做完整校验，避免「单项合法、组合非法」
    let stored = state.store.setting(security::SECURITY_KEY).await?;
    let mut merged_patch: security::Patch = stored
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default();
    // 用新提交的字段覆盖旧字段
    let incoming: Value =
        serde_json::to_value(&patch).map_err(|err| ApiError::Internal(err.to_string()))?;
    let mut merged_value =
        serde_json::to_value(&merged_patch).map_err(|err| ApiError::Internal(err.to_string()))?;
    if let (Some(target), Some(source)) = (merged_value.as_object_mut(), incoming.as_object()) {
        for (key, value) in source {
            if !value.is_null() {
                target.insert(key.clone(), value.clone());
            }
        }
    }
    merged_value["preset"] = json!(preset.as_str());
    merged_patch = serde_json::from_value(merged_value)
        .map_err(|err| ApiError::Unprocessable(format!("策略参数非法: {err}")))?;

    let settings = merged_patch.apply_to(preset.baseline());
    settings
        .validate()
        .map_err(|err| ApiError::Unprocessable(err.to_string()))?;

    let text =
        serde_json::to_string(&merged_patch).map_err(|err| ApiError::Internal(err.to_string()))?;
    state
        .store
        .set_setting(security::SECURITY_KEY, &text)
        .await?;
    let loaded = state.security.reload(&state.store).await?;

    audit_op(
        &state,
        &session,
        &peer,
        "security.update",
        Some(format!("preset:{}", preset.as_str())),
        Some(format!(
            "max_streams_per_client={} fail_threshold={} decoy={}",
            loaded.settings.max_streams_per_client,
            loaded.settings.fail_threshold,
            loaded.settings.decoy_response.as_str()
        )),
    )
    .await;

    Ok(Json(loaded.to_json()))
}

pub(super) async fn get_client_policy(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let client = state
        .store
        .client_by_id(id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("客户端不存在: {id}")))?;
    let policy = ClientPolicy::parse(&client.policy_json).map_err(|err| {
        ApiError::Internal(format!("客户端策略 JSON 非法（需管理员修正）: {err}"))
    })?;
    let loaded = state.security.current();
    Ok(Json(json!({
        "client_id": id,
        "policy": policy,
        "effective_max_streams": policy.effective_max_streams(loaded.settings.max_streams_per_client),
        "preset": loaded.preset.as_str(),
    })))
}

pub(super) async fn put_client_policy(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let client = state
        .store
        .client_by_id(id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("客户端不存在: {id}")))?;
    let policy: ClientPolicy = serde_json::from_value(body)
        .map_err(|err| ApiError::Unprocessable(format!("策略 JSON 非法: {err}")))?;
    policy
        .validate()
        .map_err(|err| ApiError::Unprocessable(err.to_string()))?;
    let loaded = state.security.current();
    policy
        .check_tighten(loaded.preset, &loaded.settings)
        .map_err(|err| ApiError::Unprocessable(err.to_string()))?;

    let previous = ClientPolicy::parse(&client.policy_json).unwrap_or_default();
    state
        .store
        .update_client_policy(id, &policy.to_json())
        .await?;

    // 热生效：并发流上限立即更新，配置快照立即下发；IP 白名单变化直接断会话
    state
        .registry
        .set_max_streams(
            id,
            policy.effective_max_streams(loaded.settings.max_streams_per_client),
        )
        .await;
    state.config.push_client(id, &session.user).await?;
    let ip_changed = previous.ip_allowlist != policy.ip_allowlist;
    if ip_changed {
        state.registry.kick(id).await;
    }

    audit_op(
        &state,
        &session,
        &peer,
        "policy.update",
        Some(format!("client:{id}")),
        Some(format!(
            "carriers={:?} kinds={:?} ip={:?} target={:?} max_streams={}",
            policy.allowed_carriers,
            policy.allowed_kinds,
            policy.ip_allowlist,
            policy.target_allowlist,
            policy.max_streams
        )),
    )
    .await;

    Ok(Json(json!({
        "client_id": id,
        "policy": policy,
        "kicked": ip_changed,
        "applied": "新连接立即生效；在线会话的流上限已更新，IP 白名单变化会断开会话",
    })))
}

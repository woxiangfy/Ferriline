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
        // `reset` 是「把这几项恢复成继承基线」的指令数组，不是策略字段本身
        if key == "reset" {
            continue;
        }
        if !security::SECURITY_KEYS.contains(&key.as_str()) {
            return Err(ApiError::BadRequest(format!("不支持的策略项: {key}")));
        }
    }

    // 先取出 reset（若有），再把它从请求体里摘掉，剩下的才是策略字段
    let mut rest = body.clone();
    let reset_keys: Vec<String> = match rest.as_object_mut().and_then(|map| map.remove("reset")) {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .into_iter()
            .map(|item| match item {
                Value::String(key) => Ok(key),
                other => Err(ApiError::Unprocessable(format!(
                    "reset 只接受字段名数组，收到 {other}"
                ))),
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(other) => {
            return Err(ApiError::Unprocessable(format!(
                "reset 只接受字段名数组，收到 {other}"
            )));
        }
    };

    let patch: security::Patch = serde_json::from_value(rest.clone())
        .map_err(|err| ApiError::Unprocessable(format!("策略参数非法: {err}")))?;
    // `reset` 里的键必须在白名单内；同一个字段既赋值又要求恢复继承时语义含糊，
    // 直接拒绝而不是悄悄选一个（那会让 UI 的「保存」结果不可解释）。
    for key in &reset_keys {
        if key == "preset" || !security::SECURITY_KEYS.contains(&key.as_str()) {
            return Err(ApiError::BadRequest(format!("reset 不支持这一项: {key}")));
        }
        if rest.get(key).is_some() {
            return Err(ApiError::Unprocessable(format!(
                "{key} 不能同时赋值与 reset；二选一"
            )));
        }
    }
    // 生效预设 = 本次提交的 preset（省略则沿用当前值）
    let current = state.security.current();
    let preset = patch.preset.unwrap_or(current.preset);

    // 与已有覆盖合并后做完整校验，避免「单项合法、组合非法」
    let stored = state.store.setting(security::SECURITY_KEY).await?;
    let mut merged_patch: security::Patch = stored
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default();
    // 用新提交的字段覆盖旧字段
    merged_patch.merge_from(&patch);
    merged_patch.preset = Some(preset);
    // 恢复继承：真的把覆盖项删掉，不能只是把值改成与基线相同
    for key in &reset_keys {
        merged_patch.clear(key);
    }

    // strict 的收紧校验必须针对「合并后的生效值」：只看本次提交的 patch 会让历史上
    // 显式放宽的字段（如已存的 ip_allowlist_enabled=false）在切换 strict 后继续生效。
    security::check_strict_tightening(&merged_patch, preset)
        .map_err(|err| ApiError::Unprocessable(err.to_string()))?;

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
            "max_streams_per_client={} fail_threshold={} decoy={}{}",
            loaded.settings.max_streams_per_client,
            loaded.settings.fail_threshold,
            loaded.settings.decoy_response.as_str(),
            if reset_keys.is_empty() {
                String::new()
            } else {
                format!(" reset={}", reset_keys.join(","))
            }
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
    // 本机归属不经过客户端，策略里的 target_allowlist / allowed_kinds / 并发上限
    // 一项都不会生效；写入只会让管理员以为生效了，所以直接拒绝
    super::clients::reject_local(&client, "设置客户端策略")?;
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

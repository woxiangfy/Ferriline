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
    let object = json_object(&body)?;
    // 允许只读的 TOML 项被显式拒绝，避免管理员以为改成功了
    for key in ["allow_insecure", "allow_plaintext_token"] {
        if object.contains_key(key) {
            return Err(ApiError::Unprocessable(format!(
                "{key} 只能在 TOML 修改，管理面不允许放宽"
            )));
        }
    }
    for key in object.keys() {
        // `reset` 是「把这几项恢复成继承基线」的指令数组、`clear_overrides` 是 SDUI
        // 预设卡的「同时清除全部覆盖」勾选——都是指令，不是策略字段本身
        if key == "reset" || key == "clear_overrides" {
            continue;
        }
        if !security::SECURITY_KEYS.contains(&key.as_str()) {
            return Err(ApiError::BadRequest(format!("不支持的策略项: {key}")));
        }
    }

    // 先取出 reset（若有），再把它从请求体里摘掉，剩下的才是策略字段
    let mut rest = body.clone();
    let mut reset_keys: Vec<String> = match rest.as_object_mut().and_then(|map| map.remove("reset"))
    {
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

    // SDUI 预设卡的「同时清除全部覆盖」随 dirty values 上送 `clear_overrides: true`。
    // 内核 api.data 的表达式作用域够不着表单 values，reset 清单只能由服务端展开
    // （16-ui-sdui.md §16.3）：摘掉指令字段，reset 扩充为**本次提交前**存储的全部覆盖键
    // （与「清除全部覆盖」按钮的 reset 同源）；未带该字段时视为 false。
    let clear_overrides = rest
        .as_object_mut()
        .and_then(|map| map.remove("clear_overrides"))
        .and_then(|flag| flag.as_bool())
        .unwrap_or(false);

    // SDUI 全量提交的归一化（16-ui-sdui.md §16）：字符串数字转回数字、
    // 等于基线的值并入 reset（「改回基线值 = 回到继承」）。
    // 直接提交改动项（数字/布尔）的请求经这两处归一是恒等变换。
    reset_keys =
        security::normalize_ui_patch(&mut rest, state.security.current().preset, reset_keys);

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
    if clear_overrides
        && let Some(map) = serde_json::to_value(&merged_patch)
            .unwrap_or(Value::Null)
            .as_object_mut()
    {
        map.retain(|key, value| key != "preset" && !value.is_null());
        for key in map.keys() {
            if !reset_keys.iter().any(|item| item == key) {
                reset_keys.push(key.clone());
            }
        }
    }
    // 用新提交的字段覆盖旧字段
    merged_patch.merge_from(&patch);
    merged_patch.preset = Some(preset);
    // 恢复继承：真的把覆盖项删掉，不能只是把值改成与基线相同
    for key in &reset_keys {
        merged_patch.clear(key);
    }

    let (loaded, warnings) = persist_security_patch(&state, merged_patch, preset).await?;

    audit_op(
        &state,
        &session,
        &peer,
        "security.update",
        Some(format!("preset:{}", preset.as_str())),
        Some(format!(
            "max_streams_per_client={} fail_threshold={} decoy={} allow_countries={} deny_countries={}{}",
            loaded.settings.max_streams_per_client,
            loaded.settings.fail_threshold,
            loaded.settings.decoy_response.as_str(),
            if loaded.settings.allow_countries.is_empty() {
                "-"
            } else {
                &loaded.settings.allow_countries
            },
            if loaded.settings.deny_countries.is_empty() {
                "-"
            } else {
                &loaded.settings.deny_countries
            },
            if reset_keys.is_empty() {
                String::new()
            } else {
                format!(" reset={}", reset_keys.join(","))
            }
        )),
    )
    .await;

    let mut body = loaded.to_json();
    if !warnings.is_empty()
        && let Some(map) = body.as_object_mut()
    {
        map.insert("warnings".to_string(), serde_json::json!(warnings));
    }
    Ok(Json(body))
}

/// 归一化隧道级国家名单（可选字段），并在非空时确认 GeoIP 库可用
///
/// Web 端建/改隧道与 v1 的隧道 ACL 覆盖共用这一份：三处各写一遍会在错误文案、
/// 「库不可用何时拒绝」上漂移，也会漏掉「非法国家码不落库」的校验。
pub(super) async fn normalize_tunnel_countries(
    state: &AdminState,
    allow_countries: Option<&str>,
    deny_countries: Option<&str>,
) -> Result<(Option<String>, Option<String>), ApiError> {
    let allow = allow_countries
        .map(crate::geo::normalize_list)
        .transpose()
        .map_err(|err| ApiError::Unprocessable(format!("allow_countries: {err}")))?;
    let deny = deny_countries
        .map(crate::geo::normalize_list)
        .transpose()
        .map_err(|err| ApiError::Unprocessable(format!("deny_countries: {err}")))?;
    let has_countries = [allow.as_deref(), deny.as_deref()]
        .into_iter()
        .flatten()
        .any(|text| !text.is_empty());
    // 库不可用时拒绝写入国家名单：否则会落成一条「永远拒绝一切来源」的隧道
    if has_countries {
        state.tunnels.ensure_geo_ready().await.map_err(|err| {
            ApiError::Unprocessable(format!("GeoIP 库不可用，无法写入国家名单: {err:#}"))
        })?;
    }
    Ok((allow, deny))
}

/// 校验并持久化合并后的安全策略补丁，再热重载；返回生效快照与冲突告警
///
/// Web 端完整策略 PATCH 与 v1 的全局国家名单接口共用这一份写入链路，保证两边在
/// strict 收紧校验、国家名单归一化、GeoIP 库就绪检查、冲突告警与热重载上完全一致。
pub(super) async fn persist_security_patch(
    state: &AdminState,
    mut merged_patch: security::Patch,
    preset: security::Preset,
) -> Result<(std::sync::Arc<security::Loaded>, Vec<String>), ApiError> {
    merged_patch.preset = Some(preset);
    // strict 的收紧校验必须针对「合并后的生效值」：只看本次提交的 patch 会让历史上
    // 显式放宽的字段（如已存的 ip_allowlist_enabled=false）在切换 strict 后继续生效。
    security::check_strict_tightening(&merged_patch, preset)
        .map_err(|err| ApiError::Unprocessable(err.to_string()))?;

    let settings = merged_patch.apply_to(preset.baseline());
    settings
        .validate()
        .map_err(|err| ApiError::Unprocessable(err.to_string()))?;

    // 国家名单：写法与隧道逐字同构（逗号分隔、小写归一、去重、≤250 项）。
    // 归一化针对**合并后**的值——只校验本次提交的话，「历史值是小写、这次没动它」
    // 会原样落库，UI 与库里两份写法各说各话。
    // 刻意不放进 `Settings::validate()`：那里失败会让 `load_from_db` 整体回落到预设
    // 基线，一个手改的错码就会把全局名单连同其它已收紧字段一起静默清空（等于放宽）。
    let allow = crate::geo::normalize_list(&settings.allow_countries)
        .map_err(|err| ApiError::Unprocessable(format!("allow_countries: {err}")))?;
    let deny = crate::geo::normalize_list(&settings.deny_countries)
        .map_err(|err| ApiError::Unprocessable(format!("deny_countries: {err}")))?;
    if merged_patch
        .allow_countries
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
    {
        merged_patch.allow_countries = Some(allow.clone());
    }
    if merged_patch
        .deny_countries
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
    {
        merged_patch.deny_countries = Some(deny.clone());
    }
    // 配了名单却没有库：数据面会 fail-closed 到「全拒」，必须在写入这一步就挡住。
    // `ensure_geo_ready` 会先尝试加载一次，所以「文件刚放好、还没热重载」也能一次成功。
    if !allow.is_empty() || !deny.is_empty() {
        state.tunnels.ensure_geo_ready().await.map_err(|err| {
            ApiError::Unprocessable(format!(
                "GeoIP 库不可用，无法保存国家名单：{err:#}（把 country-v4.csv(.gz) / \
                 country-v6.csv(.gz) 放进 data_dir/geoip/ 后执行 frl geoip reload）"
            ))
        })?;
    }
    // 交集为空不阻断：全局是逐批收紧的对象，「先设全局、再逐条调隧道」时中间态很常见，
    // 422 会逼人先放宽全局（更危险）。运行期仍是 fail-closed，不会误放行。
    let mut warnings = Vec::new();
    if !allow.is_empty() {
        let mut conflicts = Vec::new();
        for row in state.store.tunnels().await? {
            if row.allow_countries.trim().is_empty() {
                continue;
            }
            if crate::geo::allow_disjoint(&allow, &row.allow_countries).unwrap_or(false) {
                conflicts.push(format!("#{} {}", row.id, row.name));
            }
        }
        if !conflicts.is_empty() {
            let shown = conflicts.iter().take(5).cloned().collect::<Vec<_>>();
            warnings.push(format!(
                "全局仅允许 {allow}，这些隧道的允许名单与它没有交集，将拒绝所有公网来源：{}{}",
                shown.join("、"),
                if conflicts.len() > shown.len() {
                    format!(" 等 {} 条", conflicts.len())
                } else {
                    String::new()
                }
            ));
        }
    }

    let text =
        serde_json::to_string(&merged_patch).map_err(|err| ApiError::Internal(err.to_string()))?;
    state
        .store
        .set_setting(security::SECURITY_KEY, &text)
        .await?;
    let old_tls_min = state.security.current().preset.tls_min_version();
    let loaded = state.security.reload(&state.store).await?;
    // 预设切换可能改变数据面 TLS 最低版本：只重建接收器，不断在线会话
    if loaded.preset.tls_min_version() != old_tls_min {
        state
            .bridge
            .refresh_tls()
            .await
            .map_err(|err| ApiError::Internal(format!("刷新数据面 TLS 接收器失败: {err:#}")))?;
    }
    Ok((loaded, warnings))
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
    // SDUI 表单直出的形状归一化（字符串名单 / 字符串数字）；直接以数组 / 数字提交
    // 的请求经归一化是恒等变换
    let policy: ClientPolicy =
        serde_json::from_value(crate::client_policy::normalize_form_json(body))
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

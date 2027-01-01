use super::*;

pub(super) async fn get_settings(State(state): State<AdminState>) -> Result<Json<Value>, ApiError> {
    let mut values = serde_json::Map::new();
    for key in SETTING_KEYS {
        if let Some(value) = state.store.setting(key).await? {
            values.insert(key.to_string(), Value::String(value));
        }
    }
    // 会话上限的默认与生效值单独给顶层：`items` 里只有显式设过的项，设置页要显示
    // 未设置时的实际生效值（默认随 CPU 核数，封顶 8）
    let stored_sessions = values
        .get(keys::MAX_SESSIONS_PER_CLIENT)
        .and_then(Value::as_str);
    let max_sessions = json!({
        "default": crate::store::max_sessions_default(),
        "effective": crate::store::max_sessions_effective(stored_sessions),
    });
    Ok(Json(json!({
        "items": values,
        "max_sessions": max_sessions,
        "port_range": PortRange::load(&state.store).await.ok().map(|range| json!({
            "start": range.start,
            "end": range.end,
            "reserved": range.reserved.iter().copied().collect::<Vec<_>>(),
        })),
        "password_set": state
            .store
            .setting(keys::ADMIN_PASSWORD_HASH)
            .await?
            .is_some_and(|hash| !hash.trim().is_empty()),
    })))
}

pub(super) async fn patch_settings(
    State(state): State<AdminState>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let object = json_object(&body)?;
    // 先把所有值解析并做单值校验，任何一项不合法都不写库
    let mut items: Vec<(String, String)> = Vec::with_capacity(object.len());
    for (key, value) in object {
        if !SETTING_KEYS.contains(&key.as_str()) {
            return Err(ApiError::BadRequest(format!("不支持的设置项: {key}")));
        }
        let text = match value {
            Value::String(text) => text.clone(),
            Value::Number(number) => number.to_string(),
            other => {
                return Err(ApiError::Unprocessable(format!(
                    "设置项 {key} 的值必须是字符串或数字，收到 {other}"
                )));
            }
        };
        // 单值校验（范围与枚举）与管理面 CLI 共用同一套规则，放在 store 层：
        // 两边各写一份就会出现「页面拒绝、CLI 放行」，库里留下永远不生效的值
        crate::store::validate_setting_value(key, &text).map_err(ApiError::Unprocessable)?;
        items.push((key.clone(), text));
    }

    // 端口区间：把本次提交与库中现值合并后整体校验，通过才写库。
    // 这里直接读设置项而不是 `PortRange::load`，否则库里已存在非法值时连修正提交都会被自己挡住。
    let touches_range = items
        .iter()
        .any(|(key, _)| key == keys::PORT_RANGE_START || key == keys::PORT_RANGE_END);
    if touches_range {
        let pick = |name: &str| {
            items
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        };
        let fallback = |value: i64, default: u16| u16::try_from(value).unwrap_or(default);
        let start = match pick(keys::PORT_RANGE_START) {
            Some(text) => text.parse::<u16>().map_err(|_| {
                ApiError::Unprocessable(format!("{} 非法: {text}", keys::PORT_RANGE_START))
            })?,
            None => fallback(
                state
                    .store
                    .setting_i64(
                        keys::PORT_RANGE_START,
                        crate::allocator::DEFAULT_RANGE_START as i64,
                    )
                    .await?,
                crate::allocator::DEFAULT_RANGE_START,
            ),
        };
        let end = match pick(keys::PORT_RANGE_END) {
            Some(text) => text.parse::<u16>().map_err(|_| {
                ApiError::Unprocessable(format!("{} 非法: {text}", keys::PORT_RANGE_END))
            })?,
            None => fallback(
                state
                    .store
                    .setting_i64(
                        keys::PORT_RANGE_END,
                        crate::allocator::DEFAULT_RANGE_END as i64,
                    )
                    .await?,
                crate::allocator::DEFAULT_RANGE_END,
            ),
        };
        if start == 0 || start > end {
            return Err(ApiError::Unprocessable(format!(
                "端口区间非法: {start}-{end}（要求 0 < start <= end）"
            )));
        }
    }

    // 校验全部通过后再落库，设置项与快照整批在一个事务里
    let revision = state
        .store
        .set_settings_recorded(&items, &session.user, "settings")
        .await?;
    audit_op(
        &state,
        &session,
        &peer,
        "settings.update",
        Some("settings".to_string()),
        Some(
            object
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect::<Vec<_>>()
                .join("; "),
        ),
    )
    .await;
    // 选路策略改完立刻生效：不重启也不影响在途的流，只影响后续新建的数据流
    if let Some((_, value)) = items.iter().find(|(key, _)| key == keys::DATA_PLANE) {
        let selection = crate::registry::Selection::parse(Some(value));
        state.registry.set_selection(selection);
        tracing::info!(data_plane = selection.as_str(), "数据面选路策略已热更新");
    }
    // 拒绝连接入表的全局开关：它是「全局 + 隧道三态」合成的一部分，改完必须让
    // supervisor 立刻重算每条隧道的生效值（否则最长要等 15s 兜底轮询）。
    //
    // 这里**不会**因此产生配置快照：`reconcile` 只在有隧道字段真的变化时才
    // `broadcast`，而这个开关既不进客户端快照，也不改任何隧道的 `log_denied`。
    // 用 `notify_as` 是为了「本轮若恰好还有别的变更」时快照记对人；单独改这一个
    // 设置时 actor 会被 `take_actor()` 取走丢弃，与其它设置项的行为一致。
    if items
        .iter()
        .any(|(key, _)| key == keys::LOG_DENIED_CONNECTIONS)
    {
        state.tunnels.notify_as(&session.user);
    }

    // 定时开关全局暂停：改完唤醒调度器，立即重排（否则最长要等 30s 兜底睡眠）。
    // 恢复（0→1）时调度器的暂停分支已把到期规则滚动重算过，这里不会补执行（17 册 D3）。
    if items
        .iter()
        .any(|(key, _)| key == keys::TUNNEL_SCHEDULE_ENABLED)
    {
        state.schedule.wake();
    }
    Ok(Json(json!({ "ok": true, "revision": revision })))
}

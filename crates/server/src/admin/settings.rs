use super::*;

pub(super) async fn get_settings(State(state): State<AdminState>) -> Result<Json<Value>, ApiError> {
    let mut values = serde_json::Map::new();
    for key in SETTING_KEYS {
        if let Some(value) = state.store.setting(key).await? {
            values.insert(key.to_string(), Value::String(value));
        }
    }
    Ok(Json(json!({
        "items": values,
        "port_range": PortRange::load(&state.store).await.ok().map(|range| json!({
            "start": range.start,
            "end": range.end,
            "reserved": range.reserved.iter().copied().collect::<Vec<_>>(),
        })),
        "password_set": state
            .store
            .setting("admin_password_hash")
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
    let object = body
        .as_object()
        .ok_or_else(|| ApiError::BadRequest("请求体必须是 JSON 对象".to_string()))?;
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
        // 数字类设置做取值范围校验，避免把监听或超时改成 0 之类
        match key.as_str() {
            "port_range_start" | "port_range_end" => {
                let port: u16 = text
                    .parse()
                    .map_err(|_| ApiError::Unprocessable(format!("{key} 非法: {text}")))?;
                if port == 0 {
                    return Err(ApiError::Unprocessable(format!("{key} 不能为 0")));
                }
            }
            "log_retention_days" => {
                let days: i64 = text
                    .parse()
                    .map_err(|_| ApiError::Unprocessable(format!("{key} 非法: {text}")))?;
                if !(1..=3650).contains(&days) {
                    return Err(ApiError::Unprocessable(
                        "log_retention_days 必须在 1..=3650".to_string(),
                    ));
                }
            }
            "traffic_minute_days" | "traffic_hour_days" => {
                let days: i64 = text
                    .parse()
                    .map_err(|_| ApiError::Unprocessable(format!("{key} 非法: {text}")))?;
                if !(1..=3_650).contains(&days) {
                    return Err(ApiError::Unprocessable(format!("{key} 必须在 1..=3650 天")));
                }
            }
            "log_max_rows" => {
                let rows: i64 = text
                    .parse()
                    .map_err(|_| ApiError::Unprocessable(format!("{key} 非法: {text}")))?;
                if !(0..=100_000_000).contains(&rows) {
                    return Err(ApiError::Unprocessable(
                        "log_max_rows 必须在 0..=100000000（0 表示不限制）".to_string(),
                    ));
                }
            }
            "udp_session_idle_secs" => {
                let secs: i64 = text
                    .parse()
                    .map_err(|_| ApiError::Unprocessable(format!("{key} 非法: {text}")))?;
                if !(1..=3600).contains(&secs) {
                    return Err(ApiError::Unprocessable(
                        "udp_session_idle_secs 必须在 1..=3600".to_string(),
                    ));
                }
            }
            "max_udp_sessions_per_tunnel" => {
                let limit: i64 = text
                    .parse()
                    .map_err(|_| ApiError::Unprocessable(format!("{key} 非法: {text}")))?;
                if !(1..=65_535).contains(&limit) {
                    return Err(ApiError::Unprocessable(
                        "max_udp_sessions_per_tunnel 必须在 1..=65535".to_string(),
                    ));
                }
            }
            "data_plane" if !matches!(text.as_str(), "primary_backup" | "round_robin") => {
                return Err(ApiError::Unprocessable(format!(
                    "data_plane 取值非法: {text}（可选 primary_backup / round_robin）"
                )));
            }
            _ => {}
        }
        items.push((key.clone(), text));
    }

    // 端口区间：把本次提交与库中现值合并后整体校验，通过才写库。
    // 这里直接读设置项而不是 `PortRange::load`，否则库里已存在非法值时连修正提交都会被自己挡住。
    let touches_range = items
        .iter()
        .any(|(key, _)| key == "port_range_start" || key == "port_range_end");
    if touches_range {
        let pick = |name: &str| {
            items
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        };
        let fallback = |value: i64, default: u16| u16::try_from(value).unwrap_or(default);
        let start = match pick("port_range_start") {
            Some(text) => text
                .parse::<u16>()
                .map_err(|_| ApiError::Unprocessable(format!("port_range_start 非法: {text}")))?,
            None => fallback(
                state
                    .store
                    .setting_i64(
                        "port_range_start",
                        crate::allocator::DEFAULT_RANGE_START as i64,
                    )
                    .await?,
                crate::allocator::DEFAULT_RANGE_START,
            ),
        };
        let end = match pick("port_range_end") {
            Some(text) => text
                .parse::<u16>()
                .map_err(|_| ApiError::Unprocessable(format!("port_range_end 非法: {text}")))?,
            None => fallback(
                state
                    .store
                    .setting_i64("port_range_end", crate::allocator::DEFAULT_RANGE_END as i64)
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
    if let Some((_, value)) = items
        .iter()
        .find(|(key, _)| key == crate::registry::Selection::KEY)
    {
        let selection = crate::registry::Selection::parse(Some(value));
        state.registry.set_selection(selection);
        tracing::info!(data_plane = selection.as_str(), "数据面选路策略已热更新");
    }
    Ok(Json(json!({ "ok": true, "revision": revision })))
}

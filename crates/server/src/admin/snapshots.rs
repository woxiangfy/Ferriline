//! 配置快照与回滚（C）。

use std::collections::HashMap;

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

/// 回滚预览：把「回滚到 revision」会发生的变更算成行
///
/// 旧页的「查看差异」是浏览器里 `diffBundle` 算的；SDUI 侧改成服务端算好给行
/// （`target` = 快照、`current` = 当前），页面只需要一张表。与旧页同口径：
/// 快照里有而当前没有的隧道会被**加回**（`added`），当前有而快照里没有的会被**删除**
/// （`removed`），两边都有但字段不同的逐字段列出「当前 → 快照」；客户端只 upsert
/// 不删除，所以只报启用状态变化。
pub(super) async fn snapshot_diff(
    State(state): State<AdminState>,
    Path(revision): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let row = state
        .store
        .config_snapshot(revision)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("快照不存在: revision {revision}")))?;
    let target: Value = serde_json::from_str(&row.bundle_json)
        .map_err(|err| ApiError::Internal(format!("快照内容无法解析: {err}")))?;
    let current = serde_json::to_value(state.store.export_config().await?)
        .map_err(|err| ApiError::Internal(format!("当前配置无法序列化: {err}")))?;
    Ok(Json(json!({
        "revision": row.revision,
        "actor": row.actor,
        "reason": row.reason,
        "created_at": row.created_at,
        "current": state.store.config_revision().await?,
        "items": diff_bundle(&redact_bundle(target), &redact_bundle(current)),
    })))
}

/// 一行差异：`change` ∈ added / removed / changed，`detail` 是「当前 → 快照」的说明
fn diff_row(change: &str, kind: &str, name: &str, detail: String) -> Value {
    json!({ "change": change, "kind": kind, "name": name, "detail": detail })
}

fn str_of<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

/// 数值字段：bundle 里既有数字也可能是数字字符串（旧库 / 导出形态），统一成 i64 再比
fn num_of(value: &Value, key: &str) -> i64 {
    match value.get(key) {
        Some(Value::Number(number)) => number.as_i64().unwrap_or(0),
        Some(Value::String(text)) => text.trim().parse().unwrap_or(0),
        Some(Value::Bool(flag)) => i64::from(*flag),
        _ => 0,
    }
}

fn yes_no(value: &Value, key: &str) -> &'static str {
    if num_of(value, key) != 0 {
        "是"
    } else {
        "否"
    }
}

fn tunnel_key(tunnel: &Value) -> String {
    format!("{}/{}", str_of(tunnel, "client"), str_of(tunnel, "name"))
}

fn tunnel_detail(tunnel: &Value) -> String {
    format!(
        "公网 {} → {}:{}",
        num_of(tunnel, "public_port"),
        str_of(tunnel, "target_host"),
        num_of(tunnel, "target_port"),
    )
}

/// 接入方式的展示文案（与旧页 `METHOD_LABELS` 一致）
fn methods_text(raw: &str) -> String {
    let Ok(Value::Array(methods)) = serde_json::from_str::<Value>(raw) else {
        return if raw.is_empty() {
            "-".into()
        } else {
            raw.to_string()
        };
    };
    let labels: Vec<String> = methods
        .iter()
        .map(|method| {
            let key = method.as_str().unwrap_or("");
            match key {
                "wss" => "WSS",
                "tls" => "TLS",
                "httpupgrade" => "HTTP 升级",
                "quic" => "QUIC",
                "ws" => "明文 WS",
                "tcp" => "明文 TCP",
                other => other,
            }
            .to_string()
        })
        .collect();
    if labels.is_empty() {
        "-".into()
    } else {
        labels.join(" · ")
    }
}

fn rows_of(bundle: &Value, key: &str) -> Vec<Value> {
    bundle
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// 回滚差异（`target` = 快照，`current` = 当前配置）
fn diff_bundle(target: &Value, current: &Value) -> Vec<Value> {
    let mut out = Vec::new();

    // 隧道：快照里有、当前没有 → 回滚会加回；反之 → 回滚会删除
    let target_tunnels: HashMap<String, Value> = rows_of(target, "tunnels")
        .into_iter()
        .map(|tunnel| (tunnel_key(&tunnel), tunnel))
        .collect();
    let current_tunnels: HashMap<String, Value> = rows_of(current, "tunnels")
        .into_iter()
        .map(|tunnel| (tunnel_key(&tunnel), tunnel))
        .collect();
    for (key, tunnel) in &target_tunnels {
        let Some(now) = current_tunnels.get(key) else {
            out.push(diff_row("added", "隧道", key, tunnel_detail(tunnel)));
            continue;
        };
        let mut fields = Vec::new();
        if num_of(tunnel, "public_port") != num_of(now, "public_port") {
            fields.push(format!(
                "公网端口 {} → {}",
                num_of(now, "public_port"),
                num_of(tunnel, "public_port")
            ));
        }
        if str_of(tunnel, "target_host") != str_of(now, "target_host")
            || num_of(tunnel, "target_port") != num_of(now, "target_port")
        {
            fields.push(format!(
                "目标 {}:{} → {}:{}",
                str_of(now, "target_host"),
                num_of(now, "target_port"),
                str_of(tunnel, "target_host"),
                num_of(tunnel, "target_port")
            ));
        }
        if num_of(tunnel, "enabled") != num_of(now, "enabled") {
            fields.push(format!(
                "启用 {} → {}",
                yes_no(now, "enabled"),
                yes_no(tunnel, "enabled")
            ));
        }
        for (label, key, empty) in [
            ("SNI", "sni_host", "-"),
            ("白名单", "allow_cidrs", "不限"),
            ("黑名单", "deny_cidrs", "无"),
            ("允许国家", "allow_countries", "不限"),
            ("拒绝国家", "deny_countries", "无"),
        ] {
            if str_of(tunnel, key) != str_of(now, key) {
                fields.push(format!(
                    "{label} {} → {}",
                    non_empty(str_of(now, key), empty),
                    non_empty(str_of(tunnel, key), empty)
                ));
            }
        }
        if num_of(tunnel, "rate_kbps") != num_of(now, "rate_kbps") {
            fields.push(format!(
                "限速 {} → {} KB/s",
                num_of(now, "rate_kbps"),
                num_of(tunnel, "rate_kbps")
            ));
        }
        if num_of(tunnel, "max_conns") != num_of(now, "max_conns") {
            fields.push(format!(
                "并发上限 {} → {}",
                num_of(now, "max_conns"),
                num_of(tunnel, "max_conns")
            ));
        }
        let proxy = |value: &Value| {
            let raw = str_of(value, "proxy_proto");
            if raw.is_empty() {
                "none".to_string()
            } else {
                raw.to_string()
            }
        };
        if proxy(tunnel) != proxy(now) {
            fields.push(format!("PROXY {} → {}", proxy(now), proxy(tunnel)));
        }
        if !fields.is_empty() {
            out.push(diff_row("changed", "隧道", key, fields.join("；")));
        }
    }
    for (key, tunnel) in &current_tunnels {
        if !target_tunnels.contains_key(key) {
            out.push(diff_row("removed", "隧道", key, tunnel_detail(tunnel)));
        }
    }

    // 客户端：回滚只 upsert 不删除，所以只报启用状态
    let current_clients: HashMap<String, Value> = rows_of(current, "clients")
        .into_iter()
        .map(|client| (str_of(&client, "name").to_string(), client))
        .collect();
    for client in rows_of(target, "clients") {
        let name = str_of(&client, "name").to_string();
        match current_clients.get(&name) {
            None => out.push(diff_row("added", "客户端", &name, String::new())),
            Some(now) if num_of(&client, "enabled") != num_of(now, "enabled") => {
                out.push(diff_row(
                    "changed",
                    "客户端",
                    &name,
                    format!(
                        "启用 {} → {}",
                        yes_no(now, "enabled"),
                        yes_no(&client, "enabled")
                    ),
                ));
            }
            Some(_) => {}
        }
    }

    // 设置：键值对，未设置 = 默认
    let current_settings: HashMap<String, String> = rows_of(current, "settings")
        .into_iter()
        .map(|entry| {
            (
                str_of(&entry, "key").to_string(),
                setting_text(entry.get("value")),
            )
        })
        .collect();
    for entry in rows_of(target, "settings") {
        let key = str_of(&entry, "key").to_string();
        let value = setting_text(entry.get("value"));
        let now = current_settings.get(&key);
        if now != Some(&value) {
            out.push(diff_row(
                "changed",
                "设置",
                &key,
                format!(
                    "{} → {}",
                    now.cloned().unwrap_or_else(|| "（默认）".into()),
                    value
                ),
            ));
        }
    }

    // 接入点：两边都有的才比（回滚不删接入点）
    let current_endpoints: HashMap<String, Value> = rows_of(current, "endpoints")
        .into_iter()
        .map(|endpoint| (str_of(&endpoint, "name").to_string(), endpoint))
        .collect();
    for endpoint in rows_of(target, "endpoints") {
        let name = str_of(&endpoint, "name").to_string();
        let Some(now) = current_endpoints.get(&name) else {
            continue;
        };
        let mut fields = Vec::new();
        if num_of(&endpoint, "enabled") != num_of(now, "enabled") {
            fields.push(format!(
                "启用 {} → {}",
                yes_no(now, "enabled"),
                yes_no(&endpoint, "enabled")
            ));
        }
        if str_of(&endpoint, "listen") != str_of(now, "listen") {
            fields.push(format!(
                "监听 {} → {}",
                str_of(now, "listen"),
                str_of(&endpoint, "listen")
            ));
        }
        if str_of(&endpoint, "methods") != str_of(now, "methods") {
            fields.push(format!(
                "方式 {} → {}",
                methods_text(str_of(now, "methods")),
                methods_text(str_of(&endpoint, "methods"))
            ));
        }
        if !fields.is_empty() {
            out.push(diff_row("changed", "接入点", &name, fields.join("；")));
        }
    }

    out
}

fn non_empty<'a>(value: &'a str, empty: &'a str) -> &'a str {
    if value.is_empty() { empty } else { value }
}

fn setting_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn tunnel(client: &str, name: &str, port: i64) -> Value {
        json!({
            "client": client,
            "name": name,
            "public_port": port,
            "target_host": "10.0.0.1",
            "target_port": 22,
            "enabled": 1,
        })
    }

    fn bundle(tunnels: Vec<Value>) -> Value {
        json!({
            "tunnels": tunnels,
            "clients": [],
            "endpoints": [],
            "settings": [],
        })
    }

    #[test]
    fn identical_bundles_have_no_diff() {
        let current = bundle(vec![tunnel("office-nas", "ssh", 10022)]);
        assert!(diff_bundle(&current, &current).is_empty());
    }

    /// 快照里有、当前没有 → 回滚会加回；反之会删除
    #[test]
    fn diff_reports_added_and_removed_tunnels() {
        let target = bundle(vec![
            tunnel("office-nas", "ssh", 10022),
            tunnel("home-pc", "rdp", 13389),
        ]);
        let current = bundle(vec![tunnel("office-nas", "ssh", 10022)]);
        let rows = diff_bundle(&target, &current);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["change"], "added");
        assert_eq!(rows[0]["kind"], "隧道");
        assert_eq!(rows[0]["name"], "home-pc/rdp");
        assert_eq!(rows[0]["detail"], "公网 13389 → 10.0.0.1:22");

        let rows = diff_bundle(&current, &target);
        assert_eq!(rows[0]["change"], "removed");
        assert_eq!(rows[0]["name"], "home-pc/rdp");
    }

    #[test]
    fn diff_lists_changed_fields_as_current_to_target() {
        let mut target = tunnel("office-nas", "ssh", 10022);
        target["public_port"] = json!(10023);
        target["enabled"] = json!(0);
        target["allow_cidrs"] = json!("10.0.0.0/8");
        target["rate_kbps"] = json!("2048");
        let current = tunnel("office-nas", "ssh", 10022);
        let rows = diff_bundle(&bundle(vec![target]), &bundle(vec![current]));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["change"], "changed");
        let detail = rows[0]["detail"].as_str().unwrap();
        assert!(detail.contains("公网端口 10022 → 10023"), "{detail}");
        assert!(detail.contains("启用 是 → 否"), "{detail}");
        assert!(detail.contains("白名单 不限 → 10.0.0.0/8"), "{detail}");
        // 数值字段可能是字符串，字符串与数字要按同一个值比
        assert!(detail.contains("限速 0 → 2048 KB/s"), "{detail}");
    }

    #[test]
    fn settings_and_endpoints_changes_are_listed() {
        let target = json!({
            "tunnels": [],
            "clients": [{ "name": "office-nas", "enabled": 0 }],
            "endpoints": [{
                "name": "default",
                "enabled": 1,
                "listen": "0.0.0.0:8025",
                "methods": "[\"wss\",\"quic\"]",
            }],
            "settings": [
                { "key": "log_retention_days", "value": "7" },
                { "key": "public_host", "value": "tunnel.example.com" },
            ],
        });
        let current = json!({
            "tunnels": [],
            "clients": [{ "name": "office-nas", "enabled": 1 }],
            "endpoints": [{
                "name": "default",
                "enabled": 1,
                "listen": "0.0.0.0:8024",
                "methods": "[\"wss\",\"httpupgrade\"]",
            }],
            "settings": [{ "key": "log_retention_days", "value": "3" }],
        });
        let rows = diff_bundle(&target, &current);
        let text = serde_json::to_string(&rows).unwrap();
        // 客户端只报启用状态
        assert!(text.contains("\"kind\":\"客户端\""), "{text}");
        assert!(text.contains("启用 是 → 否"), "{text}");
        // 设置：当前有值 → 快照值；当前没设过 → 「（默认）」
        assert!(text.contains("log_retention_days"), "{text}");
        assert!(text.contains("3 → 7"), "{text}");
        assert!(text.contains("（默认） → tunnel.example.com"), "{text}");
        // 接入点：监听与方式都变了，方式按标签展示
        assert!(text.contains("监听 0.0.0.0:8024 → 0.0.0.0:8025"), "{text}");
        assert!(text.contains("方式 WSS · HTTP 升级 → WSS · QUIC"), "{text}");
    }
}

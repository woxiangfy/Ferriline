//! 命令通道管理面：下发、详情、历史（14-command-channel.md §2.7）。

use super::*;

use crate::command_hub::SubmitError;
use crate::registry::CommandBlockReason;
use crate::store::CommandRow;

/// 命令通道总开关是否开启（`settings.commands_enabled == "1"`，缺省关）
pub(super) async fn commands_enabled(state: &AdminState) -> Result<bool, ApiError> {
    Ok(state
        .store
        .setting(keys::COMMANDS_ENABLED)
        .await?
        .as_deref()
        == Some("1"))
}

/// 单客户端命令就绪态：`(command_ready, command_block_reason)`
///
/// 优先级：`server_disabled` → `policy_disabled` → `offline` → `no_secure_session` →
/// `no_capability` → `busy`。
pub(super) async fn command_readiness(
    state: &AdminState,
    client: &ClientRow,
    server_enabled: bool,
) -> (bool, Option<&'static str>) {
    if !server_enabled {
        return (false, Some(CommandBlockReason::ServerDisabled.as_str()));
    }
    let policy_disabled = ClientPolicy::parse(&client.policy_json)
        .map(|policy| policy.commands_disabled)
        .unwrap_or(true);
    if policy_disabled {
        return (false, Some(CommandBlockReason::PolicyDisabled.as_str()));
    }
    if let Some(reason) = state.registry.command_session_block(client.id) {
        return (false, Some(reason.as_str()));
    }
    if state.commands.is_busy(client.id).await {
        return (false, Some(CommandBlockReason::Busy.as_str()));
    }
    (true, None)
}

fn argv_json(row: &CommandRow) -> Value {
    serde_json::from_str::<Value>(&row.argv).unwrap_or_else(|_| Value::String(row.argv.clone()))
}

/// 命令 JSON：`include_output = false` 时（历史列表）不含 `stdout` / `stderr` 文本
pub(super) fn command_json(row: &CommandRow, include_output: bool) -> Value {
    let mut value = json!({
        "id": row.id,
        "client_id": row.client_id,
        "session_id": row.session_id,
        "argv": argv_json(row),
        "timeout_ms": row.timeout_ms,
        "status": row.status,
        "reason": row.reason,
        "exit_code": row.exit_code,
        "signal": row.signal,
        "duration_ms": row.duration_ms,
        "stdout_bytes": row.stdout_bytes,
        "stderr_bytes": row.stderr_bytes,
        "truncated": row.truncated != 0,
        "omitted_bytes": row.omitted_bytes,
        "late": row.late != 0,
        "actor": row.actor,
        "issued_at": row.issued_at,
        "accepted_at": row.accepted_at,
        "finished_at": row.finished_at,
    });
    if include_output && let Some(map) = value.as_object_mut() {
        map.insert("stdout".to_string(), json!(row.stdout));
        map.insert("stderr".to_string(), json!(row.stderr));
    }
    value
}

fn block_message(reason: CommandBlockReason) -> String {
    let text = match reason {
        CommandBlockReason::ServerDisabled => {
            "服务端命令通道未开启（settings.commands_enabled = 0）"
        }
        CommandBlockReason::PolicyDisabled => "该客户端策略已禁止命令下发",
        CommandBlockReason::Offline => "客户端不在线（或为内置「服务端自身」）",
        CommandBlockReason::NoSecureSession => "客户端没有加密会话（命令仅允许加密承载）",
        CommandBlockReason::NoCapability => "客户端不支持 command.v1（请升级 frlc）",
        CommandBlockReason::Busy => "该客户端已有在途命令",
    };
    format!("命令不可下发（{}）: {text}", reason.as_str())
}

/// `POST /api/clients/{id}/commands`：校验 → 原子受理 → 202
pub(super) async fn post_command(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let object = json_object(&body)?;
    let argv_value = object
        .get("argv")
        .ok_or_else(|| ApiError::BadRequest("缺少 argv".to_string()))?;
    let argv: Vec<String> = serde_json::from_value(argv_value.clone())
        .map_err(|_| ApiError::BadRequest("argv 必须是字符串数组".to_string()))?;
    frl_proto::msg::validate_argv(&argv)
        .map_err(|err| ApiError::BadRequest(format!("argv 非法: {err}")))?;
    let timeout_ms = match object.get("timeout_ms") {
        None | Some(Value::Null) => frl_proto::msg::DEFAULT_COMMAND_TIMEOUT_MS,
        Some(value) => {
            let raw = value
                .as_u64()
                .and_then(|number| u32::try_from(number).ok())
                .ok_or_else(|| ApiError::BadRequest("timeout_ms 必须是整数".to_string()))?;
            frl_proto::msg::effective_command_timeout_ms(Some(raw))
                .map_err(|err| ApiError::BadRequest(err.to_string()))?
        }
    };

    let client = state
        .store
        .client_by_id(id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("客户端不存在: {id}")))?;
    let server_enabled = commands_enabled(&state).await?;
    let policy_disabled = ClientPolicy::parse(&client.policy_json)
        .map(|policy| policy.commands_disabled)
        .unwrap_or(true);

    let submitted = state
        .commands
        .submit(
            client.id,
            argv.clone(),
            timeout_ms,
            &session.user,
            server_enabled,
            policy_disabled,
        )
        .await
        .map_err(|err| match err {
            SubmitError::Busy => ApiError::Conflict(block_message(CommandBlockReason::Busy)),
            SubmitError::Blocked(reason) => ApiError::Unprocessable(block_message(reason)),
            SubmitError::Internal(err) => ApiError::from(err),
        })?;

    let detail = json!({
        "command_id": submitted.id,
        "argv": argv,
        "timeout_ms": timeout_ms,
        "session_id": submitted.session_id,
        "status": submitted.status,
    });
    audit_op(
        &state,
        &session,
        &peer,
        "client.command",
        Some(format!("client:{id}")),
        Some(detail.to_string()),
    )
    .await;

    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "id": submitted.id,
            "client_id": submitted.client_id,
            "session_id": submitted.session_id,
            "status": submitted.status,
        })),
    ))
}

/// `GET /api/commands/{id}`：全字段（含输出文本）
pub(super) async fn get_command(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let row = state
        .store
        .command_by_id(id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("命令不存在: {id}")))?;
    Ok(Json(command_json(&row, true)))
}

#[derive(Debug, Deserialize)]
pub(super) struct CommandListQuery {
    #[serde(default)]
    pub(super) limit: Option<i64>,
    #[serde(default)]
    pub(super) offset: Option<i64>,
}

/// `GET /api/clients/{id}/commands`：按 id 倒序返回元数据（不含输出文本）
pub(super) async fn list_client_commands(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
    Query(query): Query<CommandListQuery>,
) -> Result<Json<Value>, ApiError> {
    state
        .store
        .client_by_id(id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("客户端不存在: {id}")))?;
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let offset = query.offset.unwrap_or(0).max(0);
    let rows = state.store.list_commands(id, limit, offset).await?;
    let items: Vec<Value> = rows.iter().map(|row| command_json(row, false)).collect();
    Ok(Json(json!({ "items": items })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::Arc;
    use std::time::Duration;

    use axum::extract::ConnectInfo;
    use frl_proto::msg::{CAP_COMMAND_V1, Command, CommandResult, CommandStatus};
    use frl_transport::{BoxStream, Error as TransportError};
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use crate::auth::{Auth, SessionInfo};
    use crate::bridge::Bridge;
    use crate::confighub::ConfigHub;
    use crate::connlog::ConnLogger;
    use crate::geo::GeoStore;
    use crate::registry::{Registry, SessionGuard};
    use crate::schedule::Scheduler;
    use crate::security::Security;
    use crate::stats::StatsHub;
    use crate::store::Store;
    use crate::tunnel::Supervisor;

    #[derive(Debug)]
    struct FakeSession;

    #[async_trait::async_trait]
    impl frl_transport::Session for FakeSession {
        async fn open_stream(&self) -> Result<BoxStream, TransportError> {
            Err(TransportError::Closed)
        }

        async fn accept_stream(&self) -> Result<BoxStream, TransportError> {
            Err(TransportError::Closed)
        }

        async fn close(&self) {}
    }

    struct TestEnv {
        state: AdminState,
        store: Store,
        registry: Registry,
        dir: std::path::PathBuf,
        cancel: CancellationToken,
    }

    async fn env() -> TestEnv {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "frl-command-api-test-{}-{}",
            std::process::id(),
            seq
        ));
        let store = Store::open(&dir).await.expect("打开测试库");
        let security = Arc::new(Security::load(&store, false, false).await.unwrap());
        let registry = Registry::new();
        let stats = StatsHub::new();
        let cancel = CancellationToken::new();
        let supervisor = Arc::new(Supervisor::new(
            store.clone(),
            registry.clone(),
            ConnLogger::for_test(),
            security.clone(),
            Arc::new(GeoStore::new(dir.join("geoip"))),
            cancel.clone(),
        ));
        let (_scheduler, schedule) =
            Scheduler::new(store.clone(), supervisor.clone(), cancel.clone());
        let bridge = Bridge::for_test(
            store.clone(),
            registry.clone(),
            stats.clone(),
            security.clone(),
            supervisor.clone(),
            cancel.clone(),
        );
        let state = AdminState {
            store: store.clone(),
            registry: registry.clone(),
            started_at: Instant::now(),
            ready: Arc::new(AtomicBool::new(true)),
            tunnels: supervisor,
            stats,
            pin: "sha256:test".to_string(),
            writer: Default::default(),
            config: ConfigHub::new(store.clone(), registry.clone(), security.clone()),
            auth: Arc::new(Auth::new(Duration::from_secs(3600))),
            admin_user: "admin".to_string(),
            security,
            bridge,
            schedule,
            commands: crate::command_hub::CommandHub::new(store.clone(), registry.clone()),
            secure_cookie: false,
            sdui_shell: render_sdui_shell(""),
            ui_base: String::new(),
            cookie_path: "/".to_string(),
        };
        TestEnv {
            state,
            store,
            registry,
            dir,
            cancel,
        }
    }

    fn session_info() -> SessionInfo {
        SessionInfo {
            id: "sid".to_string(),
            user: "admin".to_string(),
            csrf: "csrf".to_string(),
            expires_at: Instant::now() + Duration::from_secs(3600),
        }
    }

    fn peer() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 40000)
    }

    async fn post(
        state: &AdminState,
        client_id: i64,
        body: Value,
    ) -> Result<(StatusCode, Json<Value>), ApiError> {
        post_command(
            State(state.clone()),
            Path(client_id),
            axum::Extension(session_info()),
            ConnectInfo(peer()),
            Json(body),
        )
        .await
    }

    async fn add_session(
        registry: &Registry,
        store: &Store,
        client_id: i64,
    ) -> (SessionGuard, mpsc::Receiver<Command>, u64) {
        let client = store.client_by_id(client_id).await.unwrap().unwrap();
        let (config_tx, _config_rx) = mpsc::channel(1);
        let (command_tx, command_rx) = mpsc::channel(4);
        let (guard, _kick) = registry
            .insert(
                &client,
                "tls",
                0,
                "127.0.0.1:1",
                Arc::new(FakeSession),
                config_tx,
                command_tx,
                8,
                true,
                vec![CAP_COMMAND_V1.to_string()],
            )
            .await;
        let session_id = registry
            .snapshot()
            .await
            .into_iter()
            .filter(|info| info.client_id == client_id)
            .map(|info| info.session_id)
            .max()
            .unwrap();
        (guard, command_rx, session_id)
    }

    #[tokio::test]
    async fn post_validates_then_enforces_switch_policy_and_online() {
        let env = env().await;
        let (client_id, _token) = env.store.add_client("c1", None, None, None).await.unwrap();

        // 400：argv / timeout_ms 校验
        let err = post(&env.state, client_id, json!({"argv": []}))
            .await
            .unwrap_err();
        assert!(matches!(err, ApiError::BadRequest(message) if message.contains("argv")));
        let err = post(
            &env.state,
            client_id,
            json!({"argv": ["a"], "timeout_ms": 0}),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ApiError::BadRequest(message) if message.contains("timeout_ms")));
        let err = post(&env.state, client_id, json!({"argv": "echo"}))
            .await
            .unwrap_err();
        assert!(matches!(err, ApiError::BadRequest(_)));
        // 404：客户端不存在
        let err = post(&env.state, 999_999, json!({"argv": ["echo"]}))
            .await
            .unwrap_err();
        assert!(matches!(err, ApiError::NotFound(_)));

        // 422 server_disabled（缺省关）
        let err = post(&env.state, client_id, json!({"argv": ["echo"]}))
            .await
            .unwrap_err();
        assert!(
            matches!(err, ApiError::Unprocessable(message) if message.contains("server_disabled")),
            "缺省应拒绝并带 server_disabled"
        );

        env.store
            .set_setting(keys::COMMANDS_ENABLED, "1")
            .await
            .unwrap();
        // 422 policy_disabled
        env.store
            .update_client_policy(client_id, r#"{"commands_disabled":true}"#)
            .await
            .unwrap();
        let err = post(&env.state, client_id, json!({"argv": ["echo"]}))
            .await
            .unwrap_err();
        assert!(
            matches!(err, ApiError::Unprocessable(message) if message.contains("policy_disabled"))
        );
        env.store
            .update_client_policy(client_id, "{}")
            .await
            .unwrap();
        // 422 offline
        let err = post(&env.state, client_id, json!({"argv": ["echo"]}))
            .await
            .unwrap_err();
        assert!(matches!(err, ApiError::Unprocessable(message) if message.contains("offline")));

        env.cancel.cancel();
        std::fs::remove_dir_all(&env.dir).ok();
    }

    #[tokio::test]
    async fn post_accepts_tracks_busy_and_reads_detail_and_history() {
        let env = env().await;
        env.store
            .set_setting(keys::COMMANDS_ENABLED, "1")
            .await
            .unwrap();
        let (client_id, _token) = env.store.add_client("c1", None, None, None).await.unwrap();
        let (guard, mut command_rx, session_id) =
            add_session(&env.registry, &env.store, client_id).await;

        let (status, Json(body)) = post(
            &env.state,
            client_id,
            json!({"argv": ["echo", "hi"], "timeout_ms": 5000}),
        )
        .await
        .unwrap();
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(body["status"], "sent");
        assert_eq!(body["client_id"], client_id);
        let command_id = body["id"].as_i64().unwrap();
        let command = command_rx.recv().await.unwrap();
        assert_eq!(command.id, command_id as u64);
        assert_eq!(command.timeout_ms, 5000);

        // 在途时第二次下发 409
        let err = post(&env.state, client_id, json!({"argv": ["echo"]}))
            .await
            .unwrap_err();
        assert!(matches!(err, ApiError::Conflict(message) if message.contains("busy")));

        // 未终态：详情 stdout/stderr 为 null
        let Json(detail) = get_command(State(env.state.clone()), Path(command_id))
            .await
            .unwrap();
        assert_eq!(detail["status"], "sent");
        assert!(detail["stdout"].is_null());
        assert_eq!(detail["argv"], json!(["echo", "hi"]));

        // 终态：输出与字节数落库
        env.state
            .commands
            .on_result(
                session_id,
                CommandResult {
                    id: command_id as u64,
                    status: CommandStatus::Ok,
                    duration_ms: 3,
                    stdout_bytes: 3,
                    stderr_bytes: 0,
                    reason: None,
                    exit_code: Some(0),
                    signal: None,
                    stdout: Some("hi\n".to_string()),
                    stderr: None,
                    truncated: false,
                    omitted_bytes: 0,
                },
            )
            .await;
        let Json(detail) = get_command(State(env.state.clone()), Path(command_id))
            .await
            .unwrap();
        assert_eq!(detail["status"], "ok");
        assert_eq!(detail["stdout"], "hi\n");
        assert_eq!(detail["exit_code"], 0);
        assert_eq!(detail["late"], false);

        // 历史：不含输出文本
        let Json(history) = list_client_commands(
            State(env.state.clone()),
            Path(client_id),
            Query(CommandListQuery {
                limit: None,
                offset: None,
            }),
        )
        .await
        .unwrap();
        let item = &history["items"][0];
        assert_eq!(item["id"], command_id);
        assert!(item.get("stdout").is_none());
        assert!(item.get("stderr").is_none());
        assert_eq!(item["argv"], json!(["echo", "hi"]));

        let err = get_command(State(env.state.clone()), Path(999_999))
            .await
            .unwrap_err();
        assert!(matches!(err, ApiError::NotFound(_)));

        let _ = guard.finish().await;
        env.cancel.cancel();
        std::fs::remove_dir_all(&env.dir).ok();
    }
}

//! 命令通道服务端：在途槽、选会话、看门狗、迟到改判与审计。
//!
//! 状态机（14-command-channel.md §2.3）：
//!
//! ```text
//! sent ──Accepted──▶ running ──Result──▶ ok / failed / timeout
//!   ├──Result(rejected)──────────────▶ rejected
//!   ├──看门狗 timeout_ms+5s──────────▶ timeout（30s 内迟到结果可改判，late=1）
//!   └──会话收尾 / 入队失败 / 启动恢复─▶ lost
//! ```
//!
//! 所有状态迁移与落库经同一把 `tokio::sync::Mutex` 串行（命令是低频管理动作，
//! 串行化换取原子受理与不丢事件）。会话读循环只投递事件（`on_accepted` / `on_result`
//! 由独立任务调用），不阻塞心跳。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use frl_proto::msg::Command;
use frl_proto::msg::CommandResult;
use tokio::sync::Mutex as TokioMutex;

use crate::registry::{CommandBlockReason, Registry};
use crate::store::{AuditEntry, CommandFinish, Store, now_ms};

/// 看门狗宽限：覆盖客户端本地超时 + 2s 杀进程 + 0.5s 管道排空
pub const WATCHDOG_GRACE_MS: u64 = 5_000;
/// 看门狗判 `timeout` 后仍接受迟到结果的窗口
pub const LATE_WINDOW_MS: u64 = 30_000;

/// 一次成功受理的结果（`status` 为 `sent` 或 `lost`）
#[derive(Debug, Clone)]
pub struct SubmitOk {
    pub id: i64,
    pub client_id: i64,
    pub session_id: u64,
    pub status: &'static str,
}

/// 受理失败：409（busy）/ 422（blocked）/ 内部错误
#[derive(Debug)]
pub enum SubmitError {
    Busy,
    Blocked(CommandBlockReason),
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for SubmitError {
    fn from(err: anyhow::Error) -> Self {
        Self::Internal(err)
    }
}

struct InFlight {
    command_id: i64,
    session_id: u64,
    timeout_ms: u32,
    accepted: bool,
    actor: String,
}

struct LateSlot {
    client_id: i64,
    actor: String,
    deadline: Instant,
}

#[derive(Default)]
struct HubState {
    /// 按客户端（每客户端最多 1 条在途）
    inflight: HashMap<i64, InFlight>,
    /// 看门狗判 `timeout` 后 30s 内可改判的槽，键 `(session_id, command_id)`
    late: HashMap<(u64, i64), LateSlot>,
}

struct Inner {
    store: Store,
    registry: Registry,
    state: TokioMutex<HubState>,
}

/// 命令通道服务句柄（克隆共享同一份状态）
#[derive(Clone)]
pub struct CommandHub {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for CommandHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandHub").finish_non_exhaustive()
    }
}

impl CommandHub {
    /// 创建服务并在注册表上挂会话收尾钩子
    pub fn new(store: Store, registry: Registry) -> Self {
        let hub = Self {
            inner: Arc::new(Inner {
                store,
                registry,
                state: TokioMutex::new(HubState::default()),
            }),
        };
        let weak = Arc::downgrade(&hub.inner);
        hub.inner
            .registry
            .set_session_end_hook(Arc::new(move |session_id| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let hub = CommandHub { inner };
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        hub.on_session_end(session_id).await;
                    });
                }
            }));
        hub
    }

    /// 启动恢复：把库中 `sent` / `running` 批量置 `lost`（只记汇总日志，不补审计）
    pub async fn startup_recover(&self) -> anyhow::Result<u64> {
        let count = self.inner.store.mark_active_commands_lost(now_ms()).await?;
        if count > 0 {
            tracing::info!(count, "启动恢复：上次进程遗留的命令已置为 lost");
        }
        Ok(count)
    }

    /// 该客户端当前是否有在途命令（管理面就绪字段用）
    pub async fn is_busy(&self, client_id: i64) -> bool {
        self.inner
            .state
            .lock()
            .await
            .inflight
            .contains_key(&client_id)
    }

    /// 原子受理：查在途 → 选会话 → 占槽 → 落库(sent) → 入命令通道
    ///
    /// 选中会话刚好收尾导致入通道失败时置 `lost` 并返回 `status = "lost"`，
    /// **不重选会话**、不补发。
    #[allow(clippy::too_many_arguments)]
    pub async fn submit(
        &self,
        client_id: i64,
        argv: Vec<String>,
        timeout_ms: u32,
        actor: &str,
        server_enabled: bool,
        policy_disabled: bool,
    ) -> Result<SubmitOk, SubmitError> {
        let mut state = self.inner.state.lock().await;
        if !server_enabled {
            return Err(SubmitError::Blocked(CommandBlockReason::ServerDisabled));
        }
        if policy_disabled {
            return Err(SubmitError::Blocked(CommandBlockReason::PolicyDisabled));
        }
        let (session_id, command_tx) = self
            .inner
            .registry
            .command_session(client_id)
            .map_err(SubmitError::Blocked)?;
        if state.inflight.contains_key(&client_id) {
            return Err(SubmitError::Busy);
        }

        let issued_at = now_ms();
        let argv_json =
            serde_json::to_string(&argv).map_err(|err| SubmitError::Internal(err.into()))?;
        let id = self
            .inner
            .store
            .insert_command_log(
                client_id,
                session_id as i64,
                &argv_json,
                i64::from(timeout_ms),
                actor,
                issued_at,
            )
            .await?;
        state.inflight.insert(
            client_id,
            InFlight {
                command_id: id,
                session_id,
                timeout_ms,
                accepted: false,
                actor: actor.to_string(),
            },
        );

        let command = Command {
            id: id as u64,
            argv,
            timeout_ms,
            issued_at,
        };
        if command_tx.send(command).await.is_err() {
            // 选中会话刚好收尾：置 lost，不换会话补发
            state.inflight.remove(&client_id);
            let finished_at = now_ms();
            if let Err(err) = self.inner.store.mark_command_lost(id, finished_at).await {
                tracing::warn!(command_id = id, error = %err, "命令置 lost 失败");
            }
            audit_terminal(
                &self.inner.store,
                actor,
                client_id,
                id,
                "lost",
                None,
                None,
                false,
            )
            .await;
            tracing::info!(
                command_id = id,
                client_id,
                session_id,
                "命令入队失败，终态 lost"
            );
            return Ok(SubmitOk {
                id,
                client_id,
                session_id,
                status: "lost",
            });
        }

        let hub = self.clone();
        tokio::spawn(async move {
            let wait = Duration::from_millis(u64::from(timeout_ms) + WATCHDOG_GRACE_MS);
            tokio::time::sleep(wait).await;
            hub.on_watchdog(client_id, id).await;
        });

        Ok(SubmitOk {
            id,
            client_id,
            session_id,
            status: "sent",
        })
    }

    /// `CommandAccepted`：仅 `sent` 时置 `running` 并记 `accepted_at`，终态后忽略
    pub async fn on_accepted(&self, session_id: u64, id: u64) {
        let mut state = self.inner.state.lock().await;
        let Some(flight) = state
            .inflight
            .values_mut()
            .find(|flight| flight.command_id == id as i64 && flight.session_id == session_id)
        else {
            tracing::debug!(
                command_id = id,
                session_id,
                "忽略未匹配或已终态的命令受理回执"
            );
            return;
        };
        if flight.accepted {
            return;
        }
        flight.accepted = true;
        let accepted_at = now_ms();
        if let Err(err) = self
            .inner
            .store
            .mark_command_running(id as i64, accepted_at)
            .await
        {
            tracing::warn!(command_id = id, error = %err, "命令置 running 失败");
        }
    }

    /// `CommandResult`：匹配在途槽则写终态；匹配迟到槽（30s 内）则改判并置 `late=1`；其余忽略
    pub async fn on_result(&self, session_id: u64, result: CommandResult) {
        if let Err(err) = result.validate() {
            tracing::warn!(command_id = result.id, error = %err, "忽略非法的命令结果");
            return;
        }
        let mut state = self.inner.state.lock().await;
        let matched_client = state
            .inflight
            .iter()
            .find(|(_, flight)| {
                flight.command_id == result.id as i64 && flight.session_id == session_id
            })
            .map(|(client_id, _)| *client_id);
        if let Some(client_id) = matched_client {
            let Some(flight) = state.inflight.remove(&client_id) else {
                return;
            };
            let finished_at = now_ms();
            let finish = finish_from_result(&result, finished_at);
            match self
                .inner
                .store
                .complete_command(flight.command_id, &finish)
                .await
            {
                Ok(true) => {
                    audit_terminal(
                        &self.inner.store,
                        &flight.actor,
                        client_id,
                        flight.command_id,
                        result.status.as_str(),
                        result.reason.as_deref(),
                        result.exit_code,
                        false,
                    )
                    .await;
                    tracing::info!(
                        command_id = flight.command_id,
                        client_id,
                        status = result.status.as_str(),
                        duration_ms = result.duration_ms,
                        "命令终态"
                    );
                }
                Ok(false) => {
                    tracing::debug!(command_id = flight.command_id, "命令已是终态，忽略重复结果");
                }
                Err(err) => {
                    tracing::warn!(command_id = flight.command_id, error = %err, "写命令终态失败");
                }
            }
            return;
        }

        let key = (session_id, result.id as i64);
        let Some(slot) = state.late.get(&key) else {
            tracing::debug!(command_id = result.id, session_id, "忽略未匹配的命令结果");
            return;
        };
        if Instant::now() > slot.deadline {
            state.late.remove(&key);
            tracing::debug!(
                command_id = result.id,
                session_id,
                "迟到窗口已过，忽略命令结果"
            );
            return;
        }
        let client_id = slot.client_id;
        let actor = slot.actor.clone();
        state.late.remove(&key);
        let finished_at = now_ms();
        let finish = finish_from_result(&result, finished_at);
        match self
            .inner
            .store
            .override_command_late(result.id as i64, &finish)
            .await
        {
            Ok(true) => {
                audit_terminal(
                    &self.inner.store,
                    &actor,
                    client_id,
                    result.id as i64,
                    result.status.as_str(),
                    result.reason.as_deref(),
                    result.exit_code,
                    true,
                )
                .await;
                tracing::info!(
                    command_id = result.id,
                    client_id,
                    status = result.status.as_str(),
                    "迟到命令结果已改判（late=1）"
                );
            }
            Ok(false) => {
                tracing::debug!(command_id = result.id, "迟到改判未命中（已改判或已清理）");
            }
            Err(err) => {
                tracing::warn!(command_id = result.id, error = %err, "迟到改判写库失败");
            }
        }
    }

    /// 看门狗：从入队起 `timeout_ms + 5s` 无终态 → 置 `timeout`、释放在途槽
    pub async fn on_watchdog(&self, client_id: i64, command_id: i64) {
        let mut state = self.inner.state.lock().await;
        let Some(flight) = state.inflight.get(&client_id) else {
            return;
        };
        if flight.command_id != command_id {
            return;
        }
        let Some(flight) = state.inflight.remove(&client_id) else {
            return;
        };
        let finished_at = now_ms();
        let finish = CommandFinish {
            status: "timeout".to_string(),
            reason: None,
            exit_code: None,
            signal: None,
            duration_ms: i64::from(flight.timeout_ms),
            stdout: None,
            stderr: None,
            stdout_bytes: 0,
            stderr_bytes: 0,
            truncated: false,
            omitted_bytes: 0,
            finished_at,
        };
        match self
            .inner
            .store
            .complete_command(flight.command_id, &finish)
            .await
        {
            Ok(true) => {
                audit_terminal(
                    &self.inner.store,
                    &flight.actor,
                    client_id,
                    flight.command_id,
                    "timeout",
                    None,
                    None,
                    false,
                )
                .await;
                tracing::info!(command_id = flight.command_id, client_id, "命令看门狗超时");
            }
            Ok(false) => {
                tracing::debug!(command_id = flight.command_id, "看门狗触发时命令已是终态");
                return;
            }
            Err(err) => {
                tracing::warn!(command_id = flight.command_id, error = %err, "看门狗写终态失败");
                return;
            }
        }
        let deadline = Instant::now() + Duration::from_millis(LATE_WINDOW_MS);
        state.late.insert(
            (flight.session_id, flight.command_id),
            LateSlot {
                client_id,
                actor: flight.actor,
                deadline,
            },
        );
        let hub = self.clone();
        let session_id = flight.session_id;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(LATE_WINDOW_MS)).await;
            let mut state = hub.inner.state.lock().await;
            if let Some(slot) = state.late.get(&(session_id, command_id))
                && Instant::now() >= slot.deadline
            {
                state.late.remove(&(session_id, command_id));
            }
        });
    }

    /// 会话收尾：该会话上的在途命令置 `lost`、释放在途槽（不换会话补发）
    pub async fn on_session_end(&self, session_id: u64) {
        let mut state = self.inner.state.lock().await;
        let clients: Vec<i64> = state
            .inflight
            .iter()
            .filter(|(_, flight)| flight.session_id == session_id)
            .map(|(client_id, _)| *client_id)
            .collect();
        for client_id in clients {
            let Some(flight) = state.inflight.remove(&client_id) else {
                continue;
            };
            let finished_at = now_ms();
            match self
                .inner
                .store
                .mark_command_lost(flight.command_id, finished_at)
                .await
            {
                Ok(true) => {
                    audit_terminal(
                        &self.inner.store,
                        &flight.actor,
                        client_id,
                        flight.command_id,
                        "lost",
                        None,
                        None,
                        false,
                    )
                    .await;
                    tracing::info!(
                        command_id = flight.command_id,
                        client_id,
                        session_id,
                        "选中会话收尾，在途命令置 lost（不换会话补发）"
                    );
                }
                Ok(false) => {}
                Err(err) => {
                    tracing::warn!(command_id = flight.command_id, error = %err, "会话收尾置 lost 失败");
                }
            }
        }
        // 该会话已结束，不可能再送来迟到结果
        state.late.retain(|(sid, _), _| *sid != session_id);
    }
}

fn finish_from_result(result: &CommandResult, finished_at: i64) -> CommandFinish {
    CommandFinish {
        status: result.status.as_str().to_string(),
        reason: result.reason.clone(),
        exit_code: result.exit_code,
        signal: result.signal.map(i64::from),
        duration_ms: result.duration_ms as i64,
        stdout: result.stdout.clone(),
        stderr: result.stderr.clone(),
        stdout_bytes: result.stdout_bytes as i64,
        stderr_bytes: result.stderr_bytes as i64,
        truncated: result.truncated,
        omitted_bytes: result.omitted_bytes as i64,
        finished_at,
    }
}

/// 终态审计（`actor` 取原操作者、`ip=None`；detail 含 command_id/status/reason/exit_code/late）
#[allow(clippy::too_many_arguments)]
async fn audit_terminal(
    store: &Store,
    actor: &str,
    client_id: i64,
    command_id: i64,
    status: &str,
    reason: Option<&str>,
    exit_code: Option<i64>,
    late: bool,
) {
    let detail = serde_json::json!({
        "command_id": command_id,
        "status": status,
        "reason": reason,
        "exit_code": exit_code,
        "late": late,
    });
    let entry = AuditEntry {
        at: now_ms(),
        actor: actor.to_string(),
        action: "client.command_result".to_string(),
        target: Some(format!("client:{client_id}")),
        detail: Some(detail.to_string()),
        ip: None,
    };
    if let Err(err) = store.insert_audit(&entry).await {
        tracing::warn!(error = %err, command_id, "写命令终态审计失败");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use frl_proto::msg::{CommandStatus, reject_reason};
    use frl_transport::{BoxStream, Error as TransportError};
    use tokio::sync::mpsc;

    use crate::registry::SessionGuard;
    use crate::store::Store;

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

    async fn temp_store() -> (Store, std::path::PathBuf) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "frl-command-hub-test-{}-{}",
            std::process::id(),
            seq
        ));
        let store = Store::open(&dir).await.expect("打开测试库");
        (store, dir)
    }

    async fn add_client(store: &Store, name: &str) -> i64 {
        let (id, _token) = store.add_client(name, None, None, None).await.unwrap();
        id
    }

    struct Session {
        guard: SessionGuard,
        rx: mpsc::Receiver<Command>,
        session_id: u64,
    }

    async fn add_session(
        registry: &Registry,
        client_id: i64,
        carrier: &str,
        secure: bool,
        caps: Vec<String>,
    ) -> Session {
        let (config_tx, _config_rx) = mpsc::channel(1);
        let (command_tx, command_rx) = mpsc::channel(4);
        let (guard, _kick) = registry
            .insert(
                &crate::store::ClientRow {
                    id: client_id,
                    name: format!("c{client_id}"),
                    kind: crate::store::REMOTE_CLIENT_KIND.to_string(),
                    token_hash: String::new(),
                    token_prev_hash: None,
                    token_prev_at: None,
                    enroll_expires_at: None,
                    enrolled_at: None,
                    token_expires_at: None,
                    policy_json: "{}".to_string(),
                    enabled: 1,
                    remark: None,
                    client_version: None,
                    client_hostname: None,
                    last_carrier: None,
                    last_peer: None,
                    online: 0,
                    last_seen_at: None,
                    created_at: 0,
                },
                carrier,
                0,
                "127.0.0.1:1",
                Arc::new(FakeSession),
                config_tx,
                command_tx,
                8,
                secure,
                caps,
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
        Session {
            guard,
            rx: command_rx,
            session_id,
        }
    }

    fn ok_result(id: u64) -> CommandResult {
        CommandResult {
            id,
            status: CommandStatus::Ok,
            duration_ms: 5,
            stdout_bytes: 2,
            stderr_bytes: 0,
            reason: None,
            exit_code: Some(0),
            signal: None,
            stdout: Some("ok".to_string()),
            stderr: None,
            truncated: false,
            omitted_bytes: 0,
        }
    }

    #[tokio::test]
    async fn submit_accepted_result_flow_persists_and_audits() {
        let (store, dir) = temp_store().await;
        let registry = Registry::new();
        let hub = CommandHub::new(store.clone(), registry.clone());
        let client_id = add_client(&store, "c1").await;
        let mut session = add_session(
            &registry,
            client_id,
            "tls",
            true,
            vec![frl_proto::msg::CAP_COMMAND_V1.to_string()],
        )
        .await;

        let submitted = hub
            .submit(
                client_id,
                vec!["echo".to_string(), "hi".to_string()],
                30_000,
                "admin",
                true,
                false,
            )
            .await
            .unwrap();
        assert_eq!(submitted.status, "sent");
        let command = session.rx.recv().await.expect("应收到命令");
        assert_eq!(command.id, submitted.id as u64);
        assert_eq!(command.argv, vec!["echo", "hi"]);
        assert_eq!(command.timeout_ms, 30_000);

        let row = store.command_by_id(submitted.id).await.unwrap().unwrap();
        assert_eq!(row.status, "sent");
        assert_eq!(row.session_id, Some(session.session_id as i64));
        assert_eq!(row.actor.as_deref(), Some("admin"));
        assert_eq!(row.stdout, None);

        hub.on_accepted(session.session_id, command.id).await;
        let row = store.command_by_id(submitted.id).await.unwrap().unwrap();
        assert_eq!(row.status, "running");
        assert!(row.accepted_at.is_some());

        hub.on_result(session.session_id, ok_result(command.id))
            .await;
        let row = store.command_by_id(submitted.id).await.unwrap().unwrap();
        assert_eq!(row.status, "ok");
        assert_eq!(row.exit_code, Some(0));
        assert_eq!(row.stdout.as_deref(), Some("ok"));
        assert_eq!(row.stdout_bytes, 2);
        assert_eq!(row.late, 0);
        assert!(row.finished_at.is_some());
        assert!(!hub.is_busy(client_id).await);

        let audits = store.recent_audit(10).await.unwrap();
        let audit = audits
            .iter()
            .find(|row| row.action == "client.command_result")
            .expect("终态应写审计");
        assert_eq!(audit.actor, "admin");
        assert_eq!(
            audit.target.as_deref(),
            Some(format!("client:{client_id}").as_str())
        );
        let detail: serde_json::Value =
            serde_json::from_str(audit.detail.as_deref().unwrap_or("{}")).unwrap();
        assert_eq!(detail["command_id"], submitted.id);
        assert_eq!(detail["status"], "ok");
        assert_eq!(detail["late"], false);
        let _ = session.guard.finish().await;
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn submit_blocks_with_documented_reason_priority() {
        let (store, dir) = temp_store().await;
        let registry = Registry::new();
        let hub = CommandHub::new(store.clone(), registry.clone());
        let client_id = add_client(&store, "c1").await;
        let argv = vec!["echo".to_string()];

        let err = hub
            .submit(client_id, argv.clone(), 1000, "admin", false, false)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            SubmitError::Blocked(CommandBlockReason::ServerDisabled)
        ));
        let err = hub
            .submit(client_id, argv.clone(), 1000, "admin", true, true)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            SubmitError::Blocked(CommandBlockReason::PolicyDisabled)
        ));
        let err = hub
            .submit(client_id, argv.clone(), 1000, "admin", true, false)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            SubmitError::Blocked(CommandBlockReason::Offline)
        ));

        let insecure = add_session(&registry, client_id, "ws", false, vec![]).await;
        let err = hub
            .submit(client_id, argv.clone(), 1000, "admin", true, false)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            SubmitError::Blocked(CommandBlockReason::NoSecureSession)
        ));
        drop(insecure);

        let no_cap = add_session(&registry, client_id, "tls", true, vec![]).await;
        let err = hub
            .submit(client_id, argv.clone(), 1000, "admin", true, false)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            SubmitError::Blocked(CommandBlockReason::NoCapability)
        ));
        drop(no_cap);

        let mut session = add_session(
            &registry,
            client_id,
            "tls",
            true,
            vec![frl_proto::msg::CAP_COMMAND_V1.to_string()],
        )
        .await;
        let first = hub
            .submit(client_id, argv.clone(), 1000, "admin", true, false)
            .await
            .unwrap();
        assert_eq!(first.status, "sent");
        let _ = session.rx.recv().await;
        let err = hub
            .submit(client_id, argv, 1000, "admin", true, false)
            .await
            .unwrap_err();
        assert!(matches!(err, SubmitError::Busy));
        assert!(hub.is_busy(client_id).await);
        let _ = session.guard.finish().await;
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn watchdog_marks_timeout_and_late_result_overrides_once() {
        let (store, dir) = temp_store().await;
        let registry = Registry::new();
        let hub = CommandHub::new(store.clone(), registry.clone());
        let client_id = add_client(&store, "c1").await;
        let mut session = add_session(
            &registry,
            client_id,
            "tls",
            true,
            vec![frl_proto::msg::CAP_COMMAND_V1.to_string()],
        )
        .await;
        let submitted = hub
            .submit(client_id, vec!["sleep".into()], 1000, "admin", true, false)
            .await
            .unwrap();
        let command = session.rx.recv().await.unwrap();
        hub.on_watchdog(client_id, submitted.id).await;
        let row = store.command_by_id(submitted.id).await.unwrap().unwrap();
        assert_eq!(row.status, "timeout");
        assert_eq!(row.late, 0);
        assert!(!hub.is_busy(client_id).await);

        hub.on_result(session.session_id, ok_result(command.id))
            .await;
        let row = store.command_by_id(submitted.id).await.unwrap().unwrap();
        assert_eq!(row.status, "ok");
        assert_eq!(row.late, 1);
        assert_eq!(row.stdout.as_deref(), Some("ok"));
        // 第二次重复结果忽略
        hub.on_result(session.session_id, ok_result(command.id))
            .await;
        let row = store.command_by_id(submitted.id).await.unwrap().unwrap();
        assert_eq!(row.status, "ok");
        assert_eq!(row.late, 1);
        let _ = session.guard.finish().await;
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn rejected_result_is_terminal_and_watchdog_is_ignored_afterwards() {
        let (store, dir) = temp_store().await;
        let registry = Registry::new();
        let hub = CommandHub::new(store.clone(), registry.clone());
        let client_id = add_client(&store, "c1").await;
        let mut session = add_session(
            &registry,
            client_id,
            "tls",
            true,
            vec![frl_proto::msg::CAP_COMMAND_V1.to_string()],
        )
        .await;
        let submitted = hub
            .submit(client_id, vec!["echo".into()], 1000, "admin", true, false)
            .await
            .unwrap();
        let command = session.rx.recv().await.unwrap();
        hub.on_result(
            session.session_id,
            CommandResult::rejected(command.id, reject_reason::DISABLED),
        )
        .await;
        let row = store.command_by_id(submitted.id).await.unwrap().unwrap();
        assert_eq!(row.status, "rejected");
        assert_eq!(row.reason.as_deref(), Some(reject_reason::DISABLED));
        assert_eq!(row.duration_ms, Some(0));
        hub.on_watchdog(client_id, submitted.id).await;
        let row = store.command_by_id(submitted.id).await.unwrap().unwrap();
        assert_eq!(row.status, "rejected");
        let _ = session.guard.finish().await;
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn session_end_marks_inflight_lost_and_releases_slot() {
        let (store, dir) = temp_store().await;
        let registry = Registry::new();
        let hub = CommandHub::new(store.clone(), registry.clone());
        let client_id = add_client(&store, "c1").await;
        let mut session = add_session(
            &registry,
            client_id,
            "tls",
            true,
            vec![frl_proto::msg::CAP_COMMAND_V1.to_string()],
        )
        .await;
        let submitted = hub
            .submit(client_id, vec!["echo".into()], 1000, "admin", true, false)
            .await
            .unwrap();
        let _ = session.rx.recv().await.unwrap();
        // 会话收尾钩子异步触发
        assert!(session.guard.finish().await);
        let mut row = None;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let current = store.command_by_id(submitted.id).await.unwrap().unwrap();
            if current.status == "lost" {
                row = Some(current);
                break;
            }
        }
        let row = row.expect("会话收尾后应置 lost");
        assert!(row.finished_at.is_some());
        assert!(!hub.is_busy(client_id).await);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn startup_recovery_marks_active_commands_lost() {
        let (store, dir) = temp_store().await;
        let client_id = add_client(&store, "c1").await;
        let first = store
            .insert_command_log(client_id, 1, "[\"a\"]", 1000, "admin", 1)
            .await
            .unwrap();
        let second = store
            .insert_command_log(client_id, 1, "[\"b\"]", 1000, "admin", 2)
            .await
            .unwrap();
        store.mark_command_running(second, 3).await.unwrap();
        let hub = CommandHub::new(store.clone(), Registry::new());
        assert_eq!(hub.startup_recover().await.unwrap(), 2);
        for id in [first, second] {
            let row = store.command_by_id(id).await.unwrap().unwrap();
            assert_eq!(row.status, "lost");
            assert!(row.finished_at.is_some());
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}

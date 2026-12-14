//! 隧道定时规则的 REST 管理面（17 册第 3 步）。
//!
//! 规则挂在隧道下：列表与新建走 `/api/tunnels/{id}/schedules`，单条走
//! `/api/schedules/{id}`。校验只有 store 层一份（cron 归一化、永不触发拒绝、
//! 重复 409、单隧道 16 条上限），这里只做「隧道存在性 + 透传 + 审计 + 唤醒」。
//!
//! `POST /run` 是验证用的人工执行：只应用动作、不推进 `next_run_at`、不改 `last_*`——
//! 与到点执行（`fire_schedule`）的语义边界，别在这里复用。

use axum::Json;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::StatusCode;
use chrono::{DateTime, Local, SecondsFormat};
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::SocketAddr;

use super::*;

/// 每条规则预览的未来触发次数（17 册 §6 的「接下来 3 次」）
const PREVIEW_RUNS: usize = 3;

/// 规则的响应体：定义 + 运行态 + 预览
///
/// `next_runs` 是本地时区 ISO 串（API 消费者用）；`next_runs_text` 是给 UI 直接
/// 展示的短格式（服务器本地时区，与 D2「cron 一律按服务器时区解释」同一口径）。
pub(super) fn schedule_json(row: &crate::store::ScheduleRow, now: i64) -> Value {
    let runs = crate::store::schedule_next_runs(&row.cron, PREVIEW_RUNS);
    let next_runs: Vec<String> = runs.iter().map(|ms| iso_local(*ms)).collect();
    let next_runs_text: Vec<String> = runs.iter().map(|ms| short_local(*ms)).collect();
    json!({
        "id": row.id,
        "tunnel_id": row.tunnel_id,
        "action": row.action,
        "cron": row.cron,
        "enabled": row.is_enabled(),
        "note": row.note,
        "next_run_at": row.next_run_at,
        "due": row.next_run_at.is_some_and(|at| at <= now),
        "last_run_at": row.last_run_at,
        "last_result": row.last_result,
        "last_error": row.last_error,
        "next_runs": next_runs,
        "next_runs_text": next_runs_text,
    })
}

/// UTC 毫秒 → 本地时区 ISO（带偏移）
fn iso_local(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .unwrap_or_else(chrono::Utc::now)
        .with_timezone(&Local)
        .to_rfc3339_opts(SecondsFormat::Secs, false)
}

/// UTC 毫秒 → 本地时区短格式（`MM-DD HH:MM`），抽屉里的「接下来」一列直接用
fn short_local(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .unwrap_or_else(chrono::Utc::now)
        .with_timezone(&Local)
        .format("%m-%d %H:%M")
        .to_string()
}

#[derive(Debug, Deserialize)]
pub(super) struct ScheduleBody {
    action: String,
    cron: String,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    note: Option<String>,
}

pub(super) async fn list_tunnel_schedules(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    state
        .store
        .tunnel_by_id(id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("隧道不存在: {id}")))?;
    let rows = state.store.schedules_for_tunnel(id).await?;
    let now = crate::store::now_ms();
    let items: Vec<Value> = rows.iter().map(|row| schedule_json(row, now)).collect();
    Ok(Json(json!({ "items": items })))
}

pub(super) async fn create_schedule(
    State(state): State<AdminState>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(id): Path<i64>,
    Json(body): Json<ScheduleBody>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    state
        .store
        .tunnel_by_id(id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("隧道不存在: {id}")))?;
    let spec = crate::store::ScheduleSpec {
        tunnel_id: id,
        action: body.action.trim(),
        cron: body.cron.as_str(),
        enabled: body.enabled.unwrap_or(true),
        note: body.note.as_deref().unwrap_or(""),
    };
    let row = state.store.add_schedule(spec, &session.user).await?;
    // 管理面写完立即重排，不等 30s 兜底（CLI 改库才走兜底）
    state.schedule.wake();
    audit_op(
        &state,
        &session,
        &peer,
        "schedule.create",
        Some(format!("schedule:{}", row.id)),
        Some(format!(
            "tunnel={id} cron={:?} action={} enabled={}",
            row.cron,
            row.action,
            row.is_enabled() as i64
        )),
    )
    .await;
    Ok((
        StatusCode::CREATED,
        Json(schedule_json(&row, crate::store::now_ms())),
    ))
}

#[derive(Debug, Deserialize)]
pub(super) struct SchedulePatchBody {
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    cron: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    note: Option<String>,
}

pub(super) async fn patch_schedule(
    State(state): State<AdminState>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(id): Path<i64>,
    Json(body): Json<SchedulePatchBody>,
) -> Result<Json<Value>, ApiError> {
    let patch = crate::store::SchedulePatch {
        action: body.action.as_deref().map(str::trim),
        cron: body.cron.as_deref(),
        enabled: body.enabled,
        note: body.note.as_deref(),
    };
    let row = state
        .store
        .patch_schedule(id, patch, &session.user)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("规则不存在: {id}")))?;
    state.schedule.wake();
    audit_op(
        &state,
        &session,
        &peer,
        "schedule.update",
        Some(format!("schedule:{id}")),
        Some(format!(
            "tunnel={} cron={:?} action={} enabled={}",
            row.tunnel_id,
            row.cron,
            row.action,
            row.is_enabled() as i64
        )),
    )
    .await;
    Ok(Json(schedule_json(&row, crate::store::now_ms())))
}

pub(super) async fn delete_schedule(
    State(state): State<AdminState>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let existed = state.store.delete_schedule(id, &session.user).await?;
    if !existed {
        return Err(ApiError::NotFound(format!("规则不存在: {id}")));
    }
    state.schedule.wake();
    audit_op(
        &state,
        &session,
        &peer,
        "schedule.delete",
        Some(format!("schedule:{id}")),
        None,
    )
    .await;
    Ok(Json(json!({ "deleted": true })))
}

/// 人工执行一次（验证用）：应用动作，**不推进** `next_run_at`、不改 `last_*`
pub(super) async fn run_schedule(
    State(state): State<AdminState>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let rule = state
        .store
        .schedule_by_id(id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("规则不存在: {id}")))?;
    let action = crate::store::ScheduleAction::parse(&rule.action)?;
    let enabled = state
        .store
        .set_tunnel_enabled_by_id(rule.tunnel_id, action)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("规则所属隧道不存在: {}", rule.tunnel_id)))?;
    // 人工执行走人工归属：监听启停 actor 记操作人，而不是 scheduler:<id>
    state.tunnels.notify_as(&session.user);
    audit_op(
        &state,
        &session,
        &peer,
        "schedule.run",
        Some(format!("schedule:{id}")),
        Some(format!(
            "tunnel={} action={} enabled={}",
            rule.tunnel_id, rule.action, enabled as i64
        )),
    )
    .await;
    Ok(Json(json!({ "enabled": enabled, "action": rule.action })))
}

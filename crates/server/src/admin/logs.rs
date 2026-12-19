use super::*;

/// 连接日志查询参数（Web 与 v1 共用；字段语义见各字段注释）
#[derive(Debug, Deserialize)]
pub(super) struct LogQuery {
    #[serde(default)]
    pub(super) limit: Option<i64>,
    /// 连接阶段：`conn`（进过转发）/ `denied`（被闸门拒绝）；留空表示不筛
    #[serde(default)]
    pub(super) stage: Option<String>,
    /// 单隧道视图（隧道抽屉的「最近连接」）
    #[serde(default)]
    pub(super) tunnel_id: Option<i64>,
    /// `true` 只看有错误、`false` 只看没有错误；留空表示不筛
    ///
    /// 「正常 / 失败」是 `stage = conn` 下 `error` 有无，「拒绝」才是 `stage = denied`。
    /// 只加 `stage` 的话，选「失败」仍会是「最近 200 条里前端筛出 N 条」。
    #[serde(default)]
    pub(super) errors: Option<bool>,
}

pub(super) async fn connection_logs_json(
    state: &AdminState,
    query: &LogQuery,
) -> Result<Value, ApiError> {
    // 取值不猜：写错的 stage 返回 422，而不是静默当成「不筛」——后者会让人以为
    // 「拒绝一条都没有」，实际是全都在。
    let stage = match query.stage.as_deref() {
        None => None,
        Some(value @ (crate::store::STAGE_CONN | crate::store::STAGE_DENIED)) => Some(value),
        Some(other) => {
            return Err(ApiError::Unprocessable(format!(
                "stage 取值非法: {other}（可选 conn / denied）"
            )));
        }
    };
    let filter = crate::store::ConnLogFilter {
        stage,
        tunnel_id: query.tunnel_id,
        errors: query.errors,
    };
    let limit = query.limit.unwrap_or(100);
    let items: Vec<Value> = state
        .store
        .recent_connection_logs(limit, filter)
        .await?
        .into_iter()
        .map(|entry| {
            // `result` 是给表格「一个字段一个值」用的：正常 / 失败 / 拒绝 三档。
            // 用 `stage` + `error` 两个字段拼不出可筛选的列（同 clients.status 的理由）。
            let result = if entry.stage == crate::store::STAGE_DENIED {
                "denied"
            } else if entry.error.is_some() {
                "error"
            } else {
                "ok"
            };
            json!({
                "tunnel_id": entry.tunnel_id,
                "client_id": entry.client_id,
                "remote": entry.remote,
                "started_at": entry.started_at,
                "ended_at": entry.ended_at,
                "bytes_in": entry.bytes_in,
                "bytes_out": entry.bytes_out,
                "error": entry.error,
                "stage": entry.stage,
                "result": result,
            })
        })
        .collect();
    Ok(json!({ "items": items }))
}

pub(super) async fn connection_logs(
    State(state): State<AdminState>,
    Query(query): Query<LogQuery>,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(connection_logs_json(&state, &query).await?))
}

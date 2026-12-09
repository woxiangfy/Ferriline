use super::*;

#[derive(Debug, Deserialize)]
pub(super) struct LogQuery {
    #[serde(default)]
    limit: Option<i64>,
}

pub(super) async fn connection_logs(
    State(state): State<AdminState>,
    Query(query): Query<LogQuery>,
) -> Result<Json<Value>, ApiError> {
    let limit = query.limit.unwrap_or(100);
    let items = state.store.recent_connection_logs(limit).await?;
    Ok(Json(json!({ "items": items })))
}

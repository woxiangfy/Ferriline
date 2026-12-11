//! 流量聚合查询：按范围自动选档，并把结果降采样到可控点数。

use super::*;
use crate::store::{TrafficTier, now_ms};

/// 默认最多返回的点数（超过后由服务端按 step 聚合）
const DEFAULT_MAX_POINTS: i64 = 2_000;
/// 允许查询的最大时间跨度（10 年）
const MAX_RANGE_SECS: i64 = 10 * 365 * 86_400;

#[derive(Debug, Deserialize)]
pub(super) struct TrafficQuery {
    /// 起始时间（UTC epoch 秒），默认 24 小时前
    #[serde(default)]
    from: Option<i64>,
    /// 结束时间（UTC epoch 秒），默认现在
    #[serde(default)]
    to: Option<i64>,
    /// 指定档位：minute / hour / day；缺省按范围自动选
    #[serde(default)]
    tier: Option<String>,
    #[serde(default)]
    tunnel_id: Option<i64>,
    #[serde(default)]
    client_id: Option<i64>,
    #[serde(default)]
    max_points: Option<i64>,
}

pub(super) async fn traffic_series(
    State(state): State<AdminState>,
    Query(query): Query<TrafficQuery>,
) -> Result<Json<Value>, ApiError> {
    // 用秒级时间，避免前端传毫秒把范围放大 1000 倍
    let now = now_ms() / 1000;
    let to = query.to.unwrap_or(now);
    let from = query.from.unwrap_or(to - 86_400);
    if from >= to {
        return Err(ApiError::BadRequest("from 必须早于 to".to_string()));
    }
    if to - from > MAX_RANGE_SECS {
        return Err(ApiError::BadRequest(
            "查询范围过大（上限 10 年）".to_string(),
        ));
    }

    let minute_days = state
        .store
        .setting_i64("traffic_minute_days", 3)
        .await
        .unwrap_or(3)
        .clamp(1, 3_650);
    let hour_days = state
        .store
        .setting_i64("traffic_hour_days", 60)
        .await
        .unwrap_or(60)
        .clamp(1, 3_650);

    // 选「能覆盖整个起点、且最细」的档：分钟层覆盖不到就用小时层，再不行用天层
    let auto_tier = if now - from <= minute_days * 86_400 {
        TrafficTier::Minute
    } else if now - from <= hour_days * 86_400 {
        TrafficTier::Hour
    } else {
        TrafficTier::Day
    };
    let tier = match query.tier.as_deref() {
        None | Some("auto") => auto_tier,
        Some(name) => TrafficTier::parse(name)
            .ok_or_else(|| ApiError::BadRequest(format!("未知档位: {name}")))?,
    };

    let max_points = query
        .max_points
        .unwrap_or(DEFAULT_MAX_POINTS)
        .clamp(60, 5_000);
    let range = to - from;
    let mut step = tier.secs();
    if range > max_points * step {
        let need = (range + max_points - 1) / max_points;
        step = (need + tier.secs() - 1) / tier.secs() * tier.secs();
    }

    let points = state
        .store
        .traffic_series(tier, from, to, step, query.tunnel_id, query.client_id)
        .await?;
    Ok(Json(json!({
        "tier": tier.as_str(),
        "step": step,
        "from": from,
        "to": to,
        "points": points,
    })))
}

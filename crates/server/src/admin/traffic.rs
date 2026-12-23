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

    let raw = state
        .store
        .traffic_series(tier, from, to, step, query.tunnel_id, query.client_id)
        .await?;
    let points = dense_points(&raw, from, to, step);
    let totals = traffic_totals(&points);
    Ok(Json(json!({
        "tier": tier.as_str(),
        "step": step,
        "from": from,
        "to": to,
        "points": points,
        "totals": totals,
    })))
}

/// 把稀疏聚合点补齐成稠密序列（对齐 `step` 的每个桶都出一个点）
///
/// 存储层只落有流量的桶，直接连线会把「没流量」画成斜坡；这里按桶补零，
/// 同时给每个点补 `ts_ms`（ECharts 时间轴要毫秒时间戳）。
fn dense_points(raw: &[crate::store::TrafficPoint], from: i64, to: i64, step: i64) -> Vec<Value> {
    let start = from - from.rem_euclid(step);
    let by_ts: std::collections::HashMap<i64, &crate::store::TrafficPoint> =
        raw.iter().map(|point| (point.ts, point)).collect();
    let mut out = Vec::new();
    let mut ts = start;
    while ts < to {
        let point = by_ts.get(&ts);
        out.push(json!({
            "ts": ts,
            "ts_ms": ts * 1_000,
            "conns": point.map_or(0, |p| p.conns),
            "failed": point.map_or(0, |p| p.failed),
            "bytes_in": point.map_or(0, |p| p.bytes_in),
            "bytes_out": point.map_or(0, |p| p.bytes_out),
        }));
        ts += step;
    }
    out
}

/// 曲线窗口内的合计、单桶峰值与空态判定（Schema 脚注 / 空态 / y 轴上限直接引用）
fn traffic_totals(points: &[Value]) -> Value {
    let mut bytes_in = 0i64;
    let mut bytes_out = 0i64;
    let mut peak = 0i64;
    for point in points {
        let vin = point["bytes_in"].as_i64().unwrap_or(0);
        let vout = point["bytes_out"].as_i64().unwrap_or(0);
        bytes_in += vin;
        bytes_out += vout;
        peak = peak.max(vin).max(vout);
    }
    json!({
        "bytes_in": bytes_in,
        "bytes_out": bytes_out,
        "peak": peak,
        "empty": bytes_in + bytes_out == 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::TrafficPoint;

    #[test]
    fn dense_points_fill_missing_buckets_and_totals() {
        let raw = vec![
            TrafficPoint {
                ts: 120,
                conns: 2,
                failed: 1,
                bytes_in: 100,
                bytes_out: 300,
            },
            TrafficPoint {
                ts: 300,
                conns: 1,
                failed: 0,
                bytes_in: 200,
                bytes_out: 50,
            },
        ];
        let points = dense_points(&raw, 125, 360, 60);
        // 起点向下对齐到 120：120 / 180 / 240 / 300 四个桶（to=360 不含）
        let ts: Vec<i64> = points.iter().map(|p| p["ts"].as_i64().unwrap()).collect();
        assert_eq!(ts, vec![120, 180, 240, 300]);
        assert_eq!(points[0]["ts_ms"], 120_000);
        assert_eq!(points[1]["bytes_in"], 0);
        assert_eq!(points[1]["bytes_out"], 0);
        let totals = traffic_totals(&points);
        assert_eq!(totals["bytes_in"], 300);
        assert_eq!(totals["bytes_out"], 350);
        assert_eq!(totals["peak"], 300);
        assert_eq!(totals["empty"], false);
        assert_eq!(traffic_totals(&points[1..2])["empty"], true);
    }
}

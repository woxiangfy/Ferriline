//! 流量聚合（分钟 / 小时 / 天）的写入、查询与清理。
//!
//! 桶由服务端每分钟采样隧道计数器差值得到，因此**行数只与隧道数有关**，
//! 与连接速率无关。三档在同一个事务里写入，避免「分钟层有、日层没有」的层间不一致。

use super::*;

/// 一个采样窗口的增量（计数器差）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrafficDelta {
    pub conns: u64,
    pub failed: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
}

impl TrafficDelta {
    pub fn is_zero(&self) -> bool {
        self.conns == 0 && self.failed == 0 && self.bytes_in == 0 && self.bytes_out == 0
    }
}

/// 查询返回的一个数据点
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct TrafficPoint {
    /// 桶起点（UTC epoch 秒）
    pub ts: i64,
    pub conns: i64,
    pub failed: i64,
    pub bytes_in: i64,
    pub bytes_out: i64,
}

/// 聚合分辨率
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrafficTier {
    Minute,
    Hour,
    Day,
}

impl TrafficTier {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "minute" => Some(Self::Minute),
            "hour" => Some(Self::Hour),
            "day" => Some(Self::Day),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Minute => "minute",
            Self::Hour => "hour",
            Self::Day => "day",
        }
    }

    fn table(self) -> &'static str {
        match self {
            Self::Minute => "traffic_minute",
            Self::Hour => "traffic_hour",
            Self::Day => "traffic_day",
        }
    }

    /// 桶宽（秒）
    pub fn secs(self) -> i64 {
        match self {
            Self::Minute => 60,
            Self::Hour => 3_600,
            Self::Day => 86_400,
        }
    }
}

/// 把秒级时间戳对齐到桶起点
pub fn floor_to(secs: i64, width: i64) -> i64 {
    secs - secs.rem_euclid(width)
}

impl Store {
    /// 写入一次采样：三档同事务 UPSERT（同桶累加）
    pub async fn add_traffic_sample(
        &self,
        at_secs: i64,
        tunnel_id: i64,
        client_id: i64,
        delta: TrafficDelta,
    ) -> Result<()> {
        if delta.is_zero() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        for tier in [TrafficTier::Minute, TrafficTier::Hour, TrafficTier::Day] {
            let bucket = floor_to(at_secs, tier.secs());
            // 表名来自固定枚举，不含外部输入；绑定参数全部走占位符
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {} (bucket_start, tunnel_id, client_id, conns, failed, bytes_in, bytes_out)
                 VALUES (?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT(bucket_start, tunnel_id, client_id) DO UPDATE SET
                     conns = conns + excluded.conns,
                     failed = failed + excluded.failed,
                     bytes_in = bytes_in + excluded.bytes_in,
                     bytes_out = bytes_out + excluded.bytes_out",
                tier.table()
            )))
            .bind(bucket)
            .bind(tunnel_id)
            .bind(client_id)
            .bind(delta.conns as i64)
            .bind(delta.failed as i64)
            .bind(delta.bytes_in as i64)
            .bind(delta.bytes_out as i64)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// 查询序列：按 `step` 秒重新聚合，返回按时间升序的点
    ///
    /// `step` 必须不小于该档桶宽；跨隧道/客户端时求和。
    pub async fn traffic_series(
        &self,
        tier: TrafficTier,
        from_secs: i64,
        to_secs: i64,
        step: i64,
        tunnel_id: Option<i64>,
        client_id: Option<i64>,
    ) -> Result<Vec<TrafficPoint>> {
        let step = step.max(tier.secs());
        let mut qb = sqlx::QueryBuilder::new(format!(
            "SELECT bucket_start - (bucket_start % {step}) AS ts,
                    SUM(conns), SUM(failed), SUM(bytes_in), SUM(bytes_out)
             FROM {} WHERE bucket_start >= ",
            tier.table()
        ));
        qb.push_bind(from_secs);
        qb.push(" AND bucket_start < ");
        qb.push_bind(to_secs);
        if let Some(tunnel_id) = tunnel_id {
            qb.push(" AND tunnel_id = ");
            qb.push_bind(tunnel_id);
        }
        if let Some(client_id) = client_id {
            qb.push(" AND client_id = ");
            qb.push_bind(client_id);
        }
        qb.push(" GROUP BY ts ORDER BY ts");
        let rows: Vec<(i64, i64, i64, i64, i64)> =
            qb.build_query_as().fetch_all(&self.pool).await?;
        Ok(rows
            .into_iter()
            .map(|(ts, conns, failed, bytes_in, bytes_out)| TrafficPoint {
                ts,
                conns,
                failed,
                bytes_in,
                bytes_out,
            })
            .collect())
    }

    /// 删除某档早于 `before_secs` 的桶，按桶分批（每批 1440 个桶）
    pub async fn prune_traffic_tier(&self, tier: TrafficTier, before_secs: i64) -> Result<u64> {
        const BATCH: i64 = 1_440;
        let mut removed = 0u64;
        loop {
            let sql = format!(
                "DELETE FROM {table} WHERE bucket_start < ?1 AND bucket_start IN (
                     SELECT DISTINCT bucket_start FROM {table}
                     WHERE bucket_start < ?1 ORDER BY bucket_start LIMIT ?2
                 )",
                table = tier.table()
            );
            let affected = sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(before_secs)
                .bind(BATCH)
                .execute(&self.pool)
                .await?
                .rows_affected();
            removed += affected;
            if affected == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        Ok(removed)
    }

    /// 立刻清理日层（`frl stats purge`；常规定时清理见 `maintenance::run_once`）
    pub async fn purge_traffic_day(&self, before_secs: i64) -> Result<u64> {
        self.prune_traffic_tier(TrafficTier::Day, before_secs).await
    }
}

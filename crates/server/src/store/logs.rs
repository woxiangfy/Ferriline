//! 连接日志批量写入与清理。

use super::*;

/// 连接日志的查询条件（三个都可选，全部下推到 SQL）
///
/// 为什么必须下推而不是「取最近的再在前端筛」：拒绝记录是每隧道每规则 1 行/分钟，
/// 几十条被扫的隧道几分钟就能占满 200 条上限——行数上限还差两个数量级，
/// 界面已经看不到正常记录了。
///
/// 「正常 / 失败 / 拒绝」是**两个维度**：`正常 / 失败` 是 `stage = conn` 下 `error`
/// 有无，`拒绝` 才是 `stage = denied`。只加 `stage` 的话选「失败」仍会被截断。
#[derive(Debug, Clone, Copy, Default)]
pub struct ConnLogFilter<'a> {
    /// `Some("conn")` / `Some("denied")`；调用方负责校验取值
    pub stage: Option<&'a str>,
    pub tunnel_id: Option<i64>,
    /// `Some(true)` 只看有 `error` 的，`Some(false)` 只看没有的
    pub errors: Option<bool>,
}

impl Store {
    pub async fn insert_connection_logs(&self, entries: &[ConnLogEntry]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut builder = sqlx::QueryBuilder::new(
            "INSERT INTO connection_logs
                (tunnel_id, client_id, remote, started_at, ended_at, bytes_in, bytes_out, error,
                 stage) ",
        );
        builder.push_values(entries, |mut row, entry| {
            row.push_bind(entry.tunnel_id)
                .push_bind(entry.client_id)
                .push_bind(entry.remote.to_string())
                .push_bind(entry.started_at)
                .push_bind(entry.ended_at)
                .push_bind(entry.bytes_in)
                .push_bind(entry.bytes_out)
                .push_bind(entry.error.as_deref())
                .push_bind(entry.stage);
        });
        builder.build().execute(&self.pool).await?;
        Ok(())
    }

    /// 最近的连接日志（新的在前），可按阶段 / 隧道 / 有无错误过滤
    ///
    /// 只有一条 SQL：三个 `WHERE` 都是「参数为空即不过滤」，不要按组合写成四份。
    /// 它们都能走 `idx_conn_logs_time` 的前缀扫描（`ORDER BY started_at DESC` 命中索引，
    /// 过滤在扫描时进行）。被扫隧道多时会扫得深，那时再补 `(stage, started_at)` 或
    /// 部分索引（见 `migrations/0003_denied_conn_logs.sql` 的注释）。
    pub async fn recent_connection_logs(
        &self,
        limit: i64,
        filter: ConnLogFilter<'_>,
    ) -> Result<Vec<ConnLogRow>> {
        // 同一参数出现两次（`? IS NULL OR col = ?`），按出现顺序绑定即可：
        // 用编号参数（`?1`）也能跑，但重复绑定不依赖驱动的参数下标约定。
        let rows = sqlx::query_as::<_, ConnLogRow>(
            "SELECT id, tunnel_id, client_id, remote, started_at, ended_at,
                    bytes_in, bytes_out, error, stage
               FROM connection_logs
              WHERE (? IS NULL OR stage = ?)
                AND (? IS NULL OR tunnel_id = ?)
                AND (? IS NULL OR (error IS NOT NULL) = ?)
              ORDER BY started_at DESC, id DESC
              LIMIT ?",
        )
        .bind(filter.stage)
        .bind(filter.stage)
        .bind(filter.tunnel_id)
        .bind(filter.tunnel_id)
        .bind(filter.errors)
        .bind(filter.errors)
        .bind(limit.clamp(1, 1000))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// 按时间清理连接日志，返回删除条数
    ///
    /// 分 5000 条一批删：高连接量下过期行可能有几千万条，单条 DELETE 会长时间
    /// 占住 SQLite 的写锁（其余写者只能吃 5s busy_timeout），同时让 WAL 暴涨。
    pub async fn prune_connection_logs(&self, before_ms: i64) -> Result<u64> {
        self.prune_connection_logs_batched(before_ms, 5_000).await
    }

    /// 分批清理的连接日志实现；`batch` 单独参数化是为了用例能压到几条
    pub(crate) async fn prune_connection_logs_batched(
        &self,
        before_ms: i64,
        batch: i64,
    ) -> Result<u64> {
        debug_assert!(batch > 0);
        let mut removed = 0u64;
        loop {
            // SQLite 的 DELETE 默认不支持 LIMIT，用主键子查询切批
            let affected = sqlx::query(
                "DELETE FROM connection_logs WHERE id IN (
                     SELECT id FROM connection_logs
                     WHERE started_at < ? ORDER BY started_at LIMIT ?
                 )",
            )
            .bind(before_ms)
            .bind(batch)
            .execute(&self.pool)
            .await?
            .rows_affected();
            removed += affected;
            if affected < batch as u64 {
                break;
            }
            // 让出一次调度，避免大清理长期霸占写者
            tokio::task::yield_now().await;
        }
        Ok(removed)
    }

    /// 连接日志总行数
    pub async fn connection_log_count(&self) -> Result<i64> {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM connection_logs")
            .fetch_one(&self.pool)
            .await?;
        Ok(count)
    }

    /// 行数上限：只保留最新的 `max_rows` 行，超出部分按最旧优先分批删除
    ///
    /// 只按天保留约束不住体积——同样 7 天，低频部署几万行、高频是几亿行。
    /// 行数才是硬边界，按主键升序删（id 自增，等价于最旧优先）。
    pub async fn trim_connection_logs(&self, max_rows: i64) -> Result<u64> {
        const BATCH: i64 = 5_000;
        // 0 / 负数按「不限制」处理，避免调用方传错时把日志删光
        if max_rows <= 0 {
            return Ok(0);
        }
        let total = self.connection_log_count().await?;
        let mut remaining = total - max_rows;
        if remaining <= 0 {
            return Ok(0);
        }
        let mut removed = 0u64;
        while remaining > 0 {
            let take = remaining.min(BATCH);
            let affected = sqlx::query(
                "DELETE FROM connection_logs WHERE id IN (
                     SELECT id FROM connection_logs ORDER BY id ASC LIMIT ?
                 )",
            )
            .bind(take)
            .execute(&self.pool)
            .await?
            .rows_affected();
            removed += affected;
            remaining -= affected as i64;
            if affected == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        Ok(removed)
    }

    /// 截断 WAL：大量删除后 WAL 不会自己缩，checkpoint 一次把空间还回去
    pub async fn wal_checkpoint(&self) -> Result<()> {
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .fetch_all(&self.pool)
            .await?;
        Ok(())
    }
}

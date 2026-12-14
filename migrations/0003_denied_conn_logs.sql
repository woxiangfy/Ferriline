-- 被闸门拒绝的连接入表（15 册，docs/implementation-plan/15-denied-conn-logs.md）
--
-- 拒绝记录与转发记录共用 `connection_logs`，靠新增的 `stage` 区分：
--   conn   = 进过转发的真实连接（历史行一律回填成这个值，语义正确）
--   denied = 没进转发、被闸门拒掉（来源 ACL / 国家名单）
--
-- 记录是**汇总**的：每（隧道, 规则）每 60s 最多一行，行内 `error` 写的次数是
-- 「上一个窗口被合并掉多少条」。逐条入表在扫描流量下分钟级就能打满
-- `log_max_rows`，把正常连接记录挤出保留窗口——这也是当初故意不记的原因。
--
-- 默认关：`log_denied_connections`（settings）默认 "0"，升级后行为与现在完全一致。

-- 隧道级三态：-1 = 跟随全局（默认）/ 0 = 强制不记 / 1 = 强制记录。
-- 两态（记录 / 不记录）表达不了「跟随」：全局开关一改，两态隧道会被钉死在旧值上。
ALTER TABLE tunnels ADD COLUMN log_denied INTEGER NOT NULL DEFAULT -1;

-- 不给 `stage` 建索引（现阶段的取舍，别看起来像是漏了）：
-- 列表查询走 `idx_conn_logs_time` 边扫边筛（`stage` / `tunnel_id` / `error` 三个过滤
-- 都已下推到 SQL，见 `store/logs.rs`）。被扫隧道多时会扫得深——等出现真实慢查询，
-- 再补 `(stage, started_at)` 或部分索引，判断依据是「需要看到多深的扫描」。
ALTER TABLE connection_logs ADD COLUMN stage TEXT NOT NULL DEFAULT 'conn';

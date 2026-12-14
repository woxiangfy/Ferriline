-- 17 册：隧道定时开关规则（一条隧道可挂多条 cron 规则）
--
-- 规则只表达「到这个时刻做这个动作」（on / off / toggle），执行只写 tunnels.enabled，
-- 之后复用既有启停链路（supervisor → 监听启停 → 配置下发）；调度模型是
-- 「门闩 + 错过不补」：启动 / 恢复暂停时把到期规则重算 next_run_at，不补执行。
-- 不做 per-rule 时区（17 册拍板 D2）：一律按进程本地时区解释。
-- 规则定义不进配置快照与 bundle（拍板 D4）：灾备 / 换机用 `frl schedule add` 重建。

CREATE TABLE IF NOT EXISTS tunnel_schedules (
  id           INTEGER PRIMARY KEY,
  tunnel_id    INTEGER NOT NULL REFERENCES tunnels(id) ON DELETE CASCADE,
  -- 到点动作：on 启用 / off 禁用 / toggle 原子翻转（单条 SQL，不读后写）
  action       TEXT    NOT NULL CHECK (action IN ('on','off','toggle')),
  -- 原始表达式（归一化空白后保存）；5 段（分钟）或 6 段（秒）都接受，不允许年字段；
  -- 写入时必须能解析且能算出下一次（永不触发的表达式在 store 层被拒绝）
  cron         TEXT    NOT NULL,
  enabled      INTEGER NOT NULL DEFAULT 1,
  note         TEXT    NOT NULL DEFAULT '',
  -- 运行态：下次应执行的时刻（UTC 毫秒）；NULL = 不排期（停用 / 尚未计算）
  next_run_at  INTEGER,
  last_run_at  INTEGER,
  -- ok / error；NULL = 从未执行
  last_result  TEXT,
  last_error   TEXT,
  created_at   INTEGER NOT NULL,
  updated_at   INTEGER NOT NULL,
  -- 同一条隧道上「同一时刻做同一件事」只保留一条；note 不参与唯一键
  UNIQUE (tunnel_id, cron, action)
);

-- 调度器每轮只取最早的一条到期规则；skip_overdue 按同样条件批量重算
CREATE INDEX IF NOT EXISTS idx_tunnel_schedules_due
  ON tunnel_schedules(enabled, next_run_at);

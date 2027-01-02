-- 命令通道（ADR-018 / 14-command-channel.md）：服务端下发命令的审计与终态记录
-- id 自增永不复用，直接作为 wire 上的 command id（Command.id / CommandAccepted.id / CommandResult.id）
CREATE TABLE IF NOT EXISTS command_logs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  client_id INTEGER NOT NULL,
  session_id INTEGER,
  argv TEXT NOT NULL,
  timeout_ms INTEGER NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('sent','running','ok','failed','rejected','timeout','lost')),
  reason TEXT,
  exit_code INTEGER,
  signal INTEGER,
  duration_ms INTEGER,
  stdout TEXT,
  stderr TEXT,
  stdout_bytes INTEGER NOT NULL DEFAULT 0,
  stderr_bytes INTEGER NOT NULL DEFAULT 0,
  truncated INTEGER NOT NULL DEFAULT 0 CHECK (truncated IN (0,1)),
  omitted_bytes INTEGER NOT NULL DEFAULT 0,
  late INTEGER NOT NULL DEFAULT 0 CHECK (late IN (0,1)),
  actor TEXT,
  issued_at INTEGER NOT NULL,
  accepted_at INTEGER,
  finished_at INTEGER
);
CREATE INDEX IF NOT EXISTS idx_command_logs_client ON command_logs(client_id, id DESC);

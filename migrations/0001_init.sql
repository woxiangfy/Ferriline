-- M0 初始 schema：客户端、隧道、承载、日志、设置、管理会话
-- 时间戳统一用毫秒（INTEGER）

CREATE TABLE IF NOT EXISTS clients (
  id                INTEGER PRIMARY KEY,
  name              TEXT    NOT NULL UNIQUE,
  token_hash        TEXT    NOT NULL,
  token_prev_hash   TEXT,
  enroll_expires_at INTEGER,
  enrolled_at       INTEGER,
  token_expires_at  INTEGER,
  policy_json       TEXT    NOT NULL DEFAULT '{}',
  enabled           INTEGER NOT NULL DEFAULT 1,
  remark            TEXT,
  agent_version     TEXT,
  agent_hostname    TEXT,
  last_carrier      TEXT,
  online            INTEGER NOT NULL DEFAULT 0,
  last_seen_at      INTEGER,
  created_at        INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_clients_token ON clients(token_hash);
CREATE INDEX IF NOT EXISTS idx_clients_prev_token ON clients(token_prev_hash);

CREATE TABLE IF NOT EXISTS tunnels (
  id          INTEGER PRIMARY KEY,
  client_id   INTEGER NOT NULL REFERENCES clients(id) ON DELETE CASCADE,
  name        TEXT    NOT NULL,
  kind        TEXT    NOT NULL CHECK (kind IN ('tcp','udp')),
  public_port INTEGER NOT NULL,
  target_host TEXT    NOT NULL,
  target_port INTEGER NOT NULL,
  enabled     INTEGER NOT NULL DEFAULT 1,
  state       TEXT    NOT NULL DEFAULT 'stopped',
  last_error  TEXT,
  created_at  INTEGER NOT NULL,
  UNIQUE (kind, public_port),
  UNIQUE (client_id, name)
);

CREATE TABLE IF NOT EXISTS carriers (
  name       TEXT PRIMARY KEY,
  enabled    INTEGER NOT NULL,
  listen     TEXT    NOT NULL,
  -- 该承载是否自带加密：决定是否套 TLS，也决定是否允许携带 token
  secure     INTEGER NOT NULL DEFAULT 0,
  path       TEXT,
  tls_cert   TEXT,
  tls_key    TEXT,
  extra_json TEXT    NOT NULL DEFAULT '{}'
);

CREATE TABLE IF NOT EXISTS connection_logs (
  id         INTEGER PRIMARY KEY,
  tunnel_id  INTEGER NOT NULL,
  client_id  INTEGER NOT NULL,
  remote     TEXT    NOT NULL,
  started_at INTEGER NOT NULL,
  ended_at   INTEGER,
  bytes_in   INTEGER NOT NULL DEFAULT 0,
  bytes_out  INTEGER NOT NULL DEFAULT 0,
  error      TEXT
);
CREATE INDEX IF NOT EXISTS idx_conn_logs_time ON connection_logs(started_at DESC);

CREATE TABLE IF NOT EXISTS audit_logs (
  id     INTEGER PRIMARY KEY,
  at     INTEGER NOT NULL,
  actor  TEXT    NOT NULL,
  action TEXT    NOT NULL,
  target TEXT,
  detail TEXT,
  ip     TEXT
);
CREATE INDEX IF NOT EXISTS idx_audit_at ON audit_logs(at DESC);

CREATE TABLE IF NOT EXISTS settings (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS sessions (
  id         TEXT PRIMARY KEY,
  user       TEXT    NOT NULL,
  expires_at INTEGER NOT NULL
);

-- Ferriline 全量初始 schema（单一迁移）
--
-- 0.1.0 未对外发版，历史上的 0001~0014 拆分迁移已合并进本文件，内容等价于
-- 「全部迁移依次执行完」的最终形态（已删除中途建过又废弃的 `carriers` 表、
-- `bridge_endpoints.path` 列，以及改名前的 `agent_*` 列）。首次对外发布后恢复
-- 「只增不改」：那时起本文件一个字节都不能动，后续变更一律新增迁移。
--
-- 时间戳统一用毫秒（INTEGER）；流量聚合的 bucket_start 例外，是 UTC epoch 秒。

CREATE TABLE IF NOT EXISTS clients (
  id                INTEGER PRIMARY KEY,
  name              TEXT    NOT NULL UNIQUE,
  -- 'remote'：需要接入码接入的客户端；'local'：服务端自身（本机转发，没有会话）
  kind              TEXT    NOT NULL DEFAULT 'remote' CHECK (kind IN ('remote','local')),
  token_hash        TEXT    NOT NULL,
  token_prev_hash   TEXT,
  -- 上一份凭据开始生效的时间（毫秒）；token 轮换宽限期判定用，空 = 没有宽限期旧凭据
  token_prev_at     INTEGER,
  enroll_expires_at INTEGER,
  enrolled_at       INTEGER,
  token_expires_at  INTEGER,
  policy_json       TEXT    NOT NULL DEFAULT '{}',
  enabled           INTEGER NOT NULL DEFAULT 1,
  remark            TEXT,
  client_version    TEXT,
  client_hostname   TEXT,
  last_carrier      TEXT,
  -- 最近一次成功接入的来源地址（ip:port，IPv6 带方括号）；断线不清空
  last_peer         TEXT,
  online            INTEGER NOT NULL DEFAULT 0,
  last_seen_at      INTEGER,
  created_at        INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_clients_token ON clients(token_hash);
CREATE INDEX IF NOT EXISTS idx_clients_prev_token ON clients(token_prev_hash);
-- 「服务端自身」只能有一行：kind='local' 的部分唯一索引把它钉死，
-- 避免并发启动或外部改库后出现两条本机归属。
CREATE UNIQUE INDEX IF NOT EXISTS idx_clients_local ON clients(kind) WHERE kind = 'local';

CREATE TABLE IF NOT EXISTS tunnels (
  id            INTEGER PRIMARY KEY,
  client_id     INTEGER NOT NULL REFERENCES clients(id) ON DELETE CASCADE,
  name          TEXT    NOT NULL,
  kind          TEXT    NOT NULL CHECK (kind IN ('tcp','udp','sni')),
  public_port   INTEGER NOT NULL,
  -- sni 隧道必填；其它类型固定空串，参与唯一键（多条 sni 隧道共享同一个 443）
  sni_host      TEXT    NOT NULL DEFAULT '',
  target_host   TEXT    NOT NULL,
  target_port   INTEGER NOT NULL,
  enabled       INTEGER NOT NULL DEFAULT 1,
  state         TEXT    NOT NULL DEFAULT 'stopped',
  last_error    TEXT,
  created_at    INTEGER NOT NULL,
  -- 逗号分隔的 CIDR；allow 为空表示不限来源，deny 优先于 allow
  allow_cidrs   TEXT    NOT NULL DEFAULT '',
  deny_cidrs    TEXT    NOT NULL DEFAULT '',
  -- 每方向限速（KB/s），0 = 不限
  rate_kbps     INTEGER NOT NULL DEFAULT 0,
  -- 逗号分隔的 ISO 3166-1 alpha-2 国家码；两列都为空 = 不启用 Geo
  allow_countries TEXT  NOT NULL DEFAULT '',
  deny_countries  TEXT  NOT NULL DEFAULT '',
  -- 隧道级 PROXY protocol 注入：none（默认）/ v1 / v2，只对 tcp / sni 有效
  proxy_proto   TEXT    NOT NULL DEFAULT 'none',
  UNIQUE (kind, public_port, sni_host),
  UNIQUE (client_id, name)
);
-- supervisor 每次对齐都按端口取隧道
CREATE INDEX IF NOT EXISTS idx_tunnels_port ON tunnels (kind, public_port);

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

-- 键值设置：bridge_path（服务器级握手路径）、config_revision、端口区间、限额、保留期等
CREATE TABLE IF NOT EXISTS settings (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

-- 配置快照：每次配置变更（或回滚）落一条，供管理面「退回去」
--
-- revision 与 settings.config_revision 同源：快照记录的是「这次变更之后」的完整状态。
-- 回滚本身也产生新 revision，因此「回滚的回滚」天然可用。
CREATE TABLE IF NOT EXISTS config_snapshots (
  revision    INTEGER PRIMARY KEY,
  actor       TEXT NOT NULL,
  reason      TEXT NOT NULL DEFAULT '',
  bundle_json TEXT NOT NULL,
  created_at  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_config_snapshots_created ON config_snapshots(created_at);

-- 接入点 = 一个 `ip:port` + 该端口允许的接入方式（ADR-015）
--
-- 没有「传输族」列：方式自带族（quic 走 UDP，其余走 TCP），所以同一端口号可以
-- 同时开 TCP 与 UDP。握手路径是服务器级设置（`settings.bridge_path`），不在这里。
CREATE TABLE IF NOT EXISTS bridge_endpoints (
  id      INTEGER PRIMARY KEY,
  name    TEXT    NOT NULL UNIQUE,
  listen  TEXT    NOT NULL,
  methods TEXT    NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1
);
CREATE INDEX IF NOT EXISTS idx_bridge_endpoints_enabled ON bridge_endpoints(enabled);

-- 流量聚合：分钟 / 小时 / 天三个分辨率分层存储，各自独立保留期。
-- 数据由服务端每分钟采样隧道计数器的差值得到，不是逐连接累加，
-- 因此行数只与隧道数有关，与连接速率无关。
-- bucket_start 为 UTC epoch 秒，分别对齐整分 / 整点 / 零点；WITHOUT ROWID 让
-- 时间范围扫描直接走主键。
CREATE TABLE IF NOT EXISTS traffic_minute (
  bucket_start INTEGER NOT NULL,
  tunnel_id    INTEGER NOT NULL,
  client_id    INTEGER NOT NULL,
  conns        INTEGER NOT NULL,
  failed       INTEGER NOT NULL,
  bytes_in     INTEGER NOT NULL,
  bytes_out    INTEGER NOT NULL,
  PRIMARY KEY (bucket_start, tunnel_id, client_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_traffic_minute_tunnel ON traffic_minute(tunnel_id, bucket_start);

CREATE TABLE IF NOT EXISTS traffic_hour (
  bucket_start INTEGER NOT NULL,
  tunnel_id    INTEGER NOT NULL,
  client_id    INTEGER NOT NULL,
  conns        INTEGER NOT NULL,
  failed       INTEGER NOT NULL,
  bytes_in     INTEGER NOT NULL,
  bytes_out    INTEGER NOT NULL,
  PRIMARY KEY (bucket_start, tunnel_id, client_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_traffic_hour_tunnel ON traffic_hour(tunnel_id, bucket_start);

CREATE TABLE IF NOT EXISTS traffic_day (
  bucket_start INTEGER NOT NULL,
  tunnel_id    INTEGER NOT NULL,
  client_id    INTEGER NOT NULL,
  conns        INTEGER NOT NULL,
  failed       INTEGER NOT NULL,
  bytes_in     INTEGER NOT NULL,
  bytes_out    INTEGER NOT NULL,
  PRIMARY KEY (bucket_start, tunnel_id, client_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_traffic_day_tunnel ON traffic_day(tunnel_id, bucket_start);

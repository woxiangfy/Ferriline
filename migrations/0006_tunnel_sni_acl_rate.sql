-- SNI 分流、隧道级 ACL 与限速
--
-- 三件事必须一起改表：
-- 1) `kind` 增加 `sni`：同一条 443 由多条隧道按 ClientHello 的 server_name 分流，
--    因此唯一键不能再用 `(kind, public_port)`，否则第二条同端口隧道直接冲突。
-- 2) `sni_host` 用 `NOT NULL DEFAULT ''` 而不是可空：SQLite 的唯一索引把多个 NULL
--    视为互不相等，可空列会让「tcp 同端口」这类旧约束悄悄失效。
-- 3) SQLite 不能就地改 CHECK / UNIQUE，只能重建表；`tunnels` 没有被任何外键引用
--    （conn_log 用弱引用），重建不会级联删数据。

CREATE TABLE tunnels_v2 (
  id          INTEGER PRIMARY KEY,
  client_id   INTEGER NOT NULL REFERENCES clients(id) ON DELETE CASCADE,
  name        TEXT    NOT NULL,
  kind        TEXT    NOT NULL CHECK (kind IN ('tcp','udp','sni')),
  public_port INTEGER NOT NULL,
  -- sni 隧道必填；其它类型固定空串，参与唯一键
  sni_host    TEXT    NOT NULL DEFAULT '',
  target_host TEXT    NOT NULL,
  target_port INTEGER NOT NULL,
  enabled     INTEGER NOT NULL DEFAULT 1,
  state       TEXT    NOT NULL DEFAULT 'stopped',
  last_error  TEXT,
  created_at  INTEGER NOT NULL,
  -- 逗号分隔的 CIDR；allow 为空表示不限来源，deny 优先于 allow
  allow_cidrs TEXT    NOT NULL DEFAULT '',
  deny_cidrs  TEXT    NOT NULL DEFAULT '',
  -- 每方向限速（KB/s），0 = 不限
  rate_kbps   INTEGER NOT NULL DEFAULT 0,
  UNIQUE (kind, public_port, sni_host),
  UNIQUE (client_id, name)
);

INSERT INTO tunnels_v2
  (id, client_id, name, kind, public_port, sni_host, target_host, target_port,
   enabled, state, last_error, created_at)
SELECT
  id, client_id, name, kind, public_port, '', target_host, target_port,
  enabled, state, last_error, created_at
FROM tunnels;

DROP TABLE tunnels;

ALTER TABLE tunnels_v2 RENAME TO tunnels;

-- supervisor 每次对齐都按端口取隧道，按端口建索引
CREATE INDEX IF NOT EXISTS idx_tunnels_port ON tunnels (kind, public_port);

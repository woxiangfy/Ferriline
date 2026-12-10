-- ADR-015：接入点 = 一个端点（一个 IP:端口），自己决定允许哪些接入方式。
--
-- 两个变化：
--   1. `transport`（tcp / udp 二选一）→ `methods`（方式列表）。quic 走 UDP，其余走 TCP，
--      于是同一个端口可以同时开 TCP 与 UDP——两者端口空间本来就独立。
--   2. `path` 从 carriers 表搬到这里，并改为自动生成（不再由管理员配置）：
--      固定路径本身就是指纹，能被扫描器认出来。
--
-- `carriers` 表整张删除：它只剩一个 `enabled` 开关（`secure` / `rank` / `implemented`
-- 都是 `frl_proto::carrier::CARRIERS` 里的常量），开关挂到端点后它没有存在的理由。

CREATE TABLE bridge_endpoints_v2 (
  id      INTEGER PRIMARY KEY,
  name    TEXT    NOT NULL UNIQUE,
  listen  TEXT    NOT NULL,
  path    TEXT    NOT NULL,
  methods TEXT    NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1
);

-- 同一 listen 上的 tcp / udp 两行合并成一行，methods 取两边的并集。
-- 老行一律回填固定路径：已发出的接入码里带的就是它，改了会让存量客户端连不上。
INSERT INTO bridge_endpoints_v2 (name, listen, path, methods, enabled)
SELECT MIN(name), listen, '/__frl/bridge', json_group_array(DISTINCT method), MAX(enabled)
  FROM (
        SELECT e.name, e.listen, e.enabled, 'quic' AS method
          FROM bridge_endpoints e
          JOIN carriers c ON c.name = 'quic' AND c.enabled = 1
         WHERE e.transport = 'udp'
        UNION ALL
        SELECT e.name, e.listen, e.enabled, c.name AS method
          FROM bridge_endpoints e
          JOIN carriers c ON c.enabled = 1 AND c.name <> 'quic'
         WHERE e.transport = 'tcp'
       )
 GROUP BY listen;

-- 原来的接入点上没有任何已启用方式（升级前它本来也起不来）：保留行但停用，
-- 而不是静默删掉——管理员改过的监听地址不该在升级中消失。
INSERT INTO bridge_endpoints_v2 (name, listen, path, methods, enabled)
SELECT name, listen, '/__frl/bridge',
       CASE transport WHEN 'udp' THEN '["quic"]' ELSE '["tls","wss","httpupgrade"]' END,
       0
  FROM bridge_endpoints
 WHERE id NOT IN (
        SELECT e.id
          FROM bridge_endpoints e
          JOIN carriers c ON c.enabled = 1 AND (c.name = 'quic') = (e.transport = 'udp')
       );

DROP TABLE bridge_endpoints;
ALTER TABLE bridge_endpoints_v2 RENAME TO bridge_endpoints;
CREATE INDEX idx_bridge_endpoints_enabled ON bridge_endpoints(enabled);

DROP TABLE carriers;

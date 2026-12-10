-- ADR-016：握手路径从「每个接入点一条」升为「服务器一条」。
--
-- 接入面的握手路径不再随端口变化：客户端只用一条接入码 + 一组有序地址，路径必须由
-- 所有接入点共用，才能在故障切换后继续用同一个 `p`。路径本身仍是自动生成的随机值
-- （固定路径就是指纹），存进 settings 的 `bridge_path`。
--
-- 迁移顺序：先用现有端点里监听地址最小的一条的 path 初始化，保证存量接入码尽量不失效；
-- 表为空（全新库）或没有可用值时生成随机路径；最后删掉 bridge_endpoints.path 列。

INSERT OR IGNORE INTO settings (key, value)
SELECT 'bridge_path', path
  FROM bridge_endpoints
 WHERE path IS NOT NULL AND path <> ''
 ORDER BY listen, id
 LIMIT 1;

INSERT OR IGNORE INTO settings (key, value)
VALUES ('bridge_path', '/ws/' || lower(hex(randomblob(6))));

ALTER TABLE bridge_endpoints DROP COLUMN path;

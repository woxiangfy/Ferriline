-- 命名统一：客户端程序改名 ferriline-client 后，表中两列同步改名
-- 用 RENAME COLUMN（SQLite 3.25+）保留已有数据，不重建表
ALTER TABLE clients RENAME COLUMN agent_version TO client_version;
ALTER TABLE clients RENAME COLUMN agent_hostname TO client_hostname;

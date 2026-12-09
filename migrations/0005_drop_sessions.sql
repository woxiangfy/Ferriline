-- 管理面会话早已改为纯内存（auth.rs），该表从 0001 起就没有读写方。
-- 保留空表只会让备份和排查误以为存在持久化会话（F13）。
DROP TABLE IF EXISTS sessions;

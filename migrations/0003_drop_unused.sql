-- 清理 M0 预留但未使用的结构：
-- * carriers.tls_cert / tls_key：证书由服务端统一自签生成，不按承载分别保存
-- * carriers.extra_json：承载扩展参数未落地，且没有读写方
-- * sessions：管理面会话改为进程内内存保存，不需要持久化
ALTER TABLE carriers DROP COLUMN tls_cert;
ALTER TABLE carriers DROP COLUMN tls_key;
ALTER TABLE carriers DROP COLUMN extra_json;
DROP TABLE IF EXISTS sessions;

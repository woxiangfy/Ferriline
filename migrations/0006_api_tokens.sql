-- 20 册（F4）：自动化 API 令牌
--
-- 令牌只存 SHA-256 哈希（不加盐、不存明文），与 `clients.token_hash` 同一规则；
-- 明文只在创建响应/CLI 输出里出现一次。`scopes` 存 JSON 数组（如
-- ["health:read","metrics:read"]），写入前由 store 校验并规范化。
--
-- 不设外键、不参与配置 bundle（`config export` 不带令牌）；数据库备份会包含哈希，
-- 哈希本身不能用于认证。吊销只写 `revoked_at`、保留行以便审计。
CREATE TABLE api_tokens (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    name         TEXT    NOT NULL UNIQUE,
    token_hash   TEXT    NOT NULL,
    scopes       TEXT    NOT NULL,
    created_at   INTEGER NOT NULL,
    created_by   TEXT    NOT NULL,
    expires_at   INTEGER,
    last_used_at INTEGER,
    last_used_ip TEXT,
    revoked_at   INTEGER
);

CREATE UNIQUE INDEX idx_api_tokens_token_hash ON api_tokens(token_hash);

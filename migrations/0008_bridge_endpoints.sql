-- ADR-014：接入面按传输族建模。
-- 一个接入点 = 一个监听 + 一个传输族（tcp / udp）；承载不再各自占端口，
-- tcp 接入点内部按首字节 + ALPN 协商 tls / wss / httpupgrade / ws / tcp，udp 接入点只有 quic。
CREATE TABLE IF NOT EXISTS bridge_endpoints (
  id        INTEGER PRIMARY KEY,
  name      TEXT    NOT NULL UNIQUE,
  transport TEXT    NOT NULL CHECK (transport IN ('tcp', 'udp')),
  listen    TEXT    NOT NULL,
  enabled   INTEGER NOT NULL DEFAULT 1
);

CREATE INDEX IF NOT EXISTS idx_bridge_endpoints_enabled ON bridge_endpoints(enabled);

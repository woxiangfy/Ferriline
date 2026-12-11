-- 数据面来源国家黑白名单（per-tunnel，逗号分隔的 ISO 3166-1 alpha-2）
ALTER TABLE tunnels ADD COLUMN allow_countries TEXT NOT NULL DEFAULT '';
ALTER TABLE tunnels ADD COLUMN deny_countries TEXT NOT NULL DEFAULT '';

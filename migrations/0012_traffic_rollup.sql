-- 流量聚合：分钟 / 小时 / 天三个分辨率分层存储，各自独立保留期。
-- 数据由服务端每分钟采样隧道计数器的差值得到，不是逐连接累加，
-- 因此行数只与隧道数有关，与连接速率无关。
-- 主键 (bucket_start, tunnel_id, client_id)：bucket_start 统一为 UTC epoch 秒，
-- 分别对齐整分 / 整点 / 零点；WITHOUT ROWID 让时间范围扫描直接走主键。

CREATE TABLE traffic_minute (
    bucket_start INTEGER NOT NULL,
    tunnel_id    INTEGER NOT NULL,
    client_id    INTEGER NOT NULL,
    conns        INTEGER NOT NULL,
    failed       INTEGER NOT NULL,
    bytes_in     INTEGER NOT NULL,
    bytes_out    INTEGER NOT NULL,
    PRIMARY KEY (bucket_start, tunnel_id, client_id)
) WITHOUT ROWID;

CREATE INDEX idx_traffic_minute_tunnel ON traffic_minute(tunnel_id, bucket_start);

CREATE TABLE traffic_hour (
    bucket_start INTEGER NOT NULL,
    tunnel_id    INTEGER NOT NULL,
    client_id    INTEGER NOT NULL,
    conns        INTEGER NOT NULL,
    failed       INTEGER NOT NULL,
    bytes_in     INTEGER NOT NULL,
    bytes_out    INTEGER NOT NULL,
    PRIMARY KEY (bucket_start, tunnel_id, client_id)
) WITHOUT ROWID;

CREATE INDEX idx_traffic_hour_tunnel ON traffic_hour(tunnel_id, bucket_start);

CREATE TABLE traffic_day (
    bucket_start INTEGER NOT NULL,
    tunnel_id    INTEGER NOT NULL,
    client_id    INTEGER NOT NULL,
    conns        INTEGER NOT NULL,
    failed       INTEGER NOT NULL,
    bytes_in     INTEGER NOT NULL,
    bytes_out    INTEGER NOT NULL,
    PRIMARY KEY (bucket_start, tunnel_id, client_id)
) WITHOUT ROWID;

CREATE INDEX idx_traffic_day_tunnel ON traffic_day(tunnel_id, bucket_start);

-- 隧道级 PROXY protocol 注入开关：none（默认）/ v1 / v2
--
-- 目标服务（或其前面的 nginx/HAProxy）开启 proxy_protocol 后，客户端在连上
-- 内网目标时会先写一段 PROXY 头，让目标拿到公网访客的真实来源地址。
-- 只对 tcp / sni 隧道有效，udp 在写入时直接拒绝。
ALTER TABLE tunnels ADD COLUMN proxy_proto TEXT NOT NULL DEFAULT 'none';

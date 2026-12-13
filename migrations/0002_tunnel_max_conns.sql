-- 隧道级并发连接上限（next-steps S3）
--
-- 0 = 不限，保持既有行为。按「公网侧在途连接数」计，闸门在 `tunnel::tcp::admit()`：
-- ACL / 国家 / 目标健康之后、accept 限速之前，被拒的连接计入
-- `frl_tunnel_dropped_reason_total{reason="tunnel_limit"}`。
--
-- UDP 隧道不走这一列：它的容量单位是会话语义（每会话一块缓冲），由全局设置项
-- `max_udp_sessions_per_tunnel` 控制，见 `crates/server/src/udp.rs`。
ALTER TABLE tunnels ADD COLUMN max_conns INTEGER NOT NULL DEFAULT 0;

-- ADR-014 之后「端口归接入点」：监听地址在 bridge_endpoints 表，承载只描述「怎么谈」。
-- carriers.listen 失去作用后只剩误导：UI 把它显示成实际监听（8024 / 8025 / 8028…），
-- 而真正在听的是接入点的端口（管理员可能已改成 443 或 18024）。删掉它，避免第二个真相源。
-- SQLite 3.35+ 支持 DROP COLUMN（sqlx 的 bundled 版本满足）。
ALTER TABLE carriers DROP COLUMN listen;

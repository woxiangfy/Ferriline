# 第四梯队设计 · 全局来源国家黑白名单（global + per-tunnel 两级）

> 状态：**已实施（2026-12-13，v3 补日志与写入顺序）**。不改 wire、不加迁移、不升 `PROTO_VER`。
>
> 落地位置：`geo.rs`（`CountrySet` / `Class` / `CompiledRule` / `compose` / `GeoStore::classify`）、
> `security.rs`（`GlobalGeo` 代际持有者 + `Settings/Patch` 两字段）、`tunnel/policy.rs`
> （合成缓存、`country_gate`、`note_country_denied` 节流日志）、`tcp.rs::gate`、`udp.rs`、
> 管理面 `PATCH /api/security`（归一化 + 库校验 + 冲突告警）、`geoip status`、安全策略页 UI。
>
> 前置阅读：[11-geo-ip-acl.md](11-geo-ip-acl.md)（per-tunnel 已实施）、
> [05-security.md](05-security.md) §8.12（执行顺序与规则优先级）。
>
> 现有实现：`crates/server/src/geo.rs`（库/索引/判定）、`tunnel/policy.rs`（`SourcePolicy`）、
> 执行点 `tunnel/tcp.rs::gate` 与 `udp.rs` 收包路径。
>
> v1 的硬错误（快路径绕过代际、校验塞进 `Settings::validate`、会话 memo 只覆盖被放行流量等）
> 已在 §14 逐条列出并修正，评审时按 §14 对照。


## 分册索引

| 分册 | 覆盖范围 |
| --- | --- |
| [分册一：设计与判定（§0–§8）](13-global-geo-acl/01-design.md) | §0–§8 · 结论、现状、数据模型、判定语义、执行点、性能设计、写入语义与观测 |
| [分册二：管理面、测试与复审（§9–§15）](13-global-geo-acl/02-ui-test-review.md) | §9–§15 · 管理面 UI、测试、实施顺序、决策记录、风险、复审与实现偏差 |

## 阅读顺序

按 § 编号顺序阅读；各分册保留原章节编号，正文里的「见 §x」可按下表定位到分册：

1. [设计与判定（§0–§8）](13-global-geo-acl/01-design.md)
2. [管理面、测试与复审（§9–§15）](13-global-geo-acl/02-ui-test-review.md)

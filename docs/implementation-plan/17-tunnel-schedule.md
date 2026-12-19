# 第六梯队设计 · 隧道定时开关（cron 规则）

> 状态：**D1–D7 已全部拍板（§12）；第 1–3 步 + 管理面 UI 已落地（迁移 0004 +
> `store/schedules.rs` + `schedule.rs` 调度器 + REST `/api/tunnels/{id}/schedules` 与
> `/api/schedules/{id}` + SDUI 隧道页「定时」抽屉 + 设置页「定时任务」卡，2026-12-14）**。
> **CLI（`frl schedule list|add|set|rm|run|pause|resume`）与 `tests/e2e/schedule-e2e.sh` 已落地（2026-12-19）**，与管理面走同一份 store 校验。
> 不改 wire、不升 `PROTO_VER`、不改客户端；
> **配置 bundle 保持 v9（规则不进 bundle，拍板 D4）**。
>
> 前置阅读：[03-server-design.md](03-server-design.md)（隧道 supervisor 与热生效链路）、
> [16-ui-sdui.md](16-ui-sdui.md)（SDUI 双轨与 P2 进度）、
> [15-denied-conn-logs.md](15-denied-conn-logs.md)（同一套「全局开关 + 隧道级三态」的取舍方式）。
>
> 相关代码：`store/tunnels.rs`（`enabled` 的唯一写入点）、`tunnel.rs::reconcile`
> （15s 兜底 + `notify` 事件对齐）、`confighub.rs`（配置下发与快照）、
> `admin/tunnels.rs`（`PATCH /api/tunnels/{id}` 的 `enabled`）、`commands/tunnel.rs`。


## 分册索引

| 分册 | 覆盖范围 |
| --- | --- |
| [分册一：设计（§0–§6）](17-tunnel-schedule/01-design.md) | §0–§6 · 结论、现状、数据模型、执行语义、执行架构、管理面 API |
| [分册二：UI、CLI、测试与决策（§7–§14）](17-tunnel-schedule/02-ui-cli-and-decisions.md) | §7–§14 · CLI/配置/快照、管理面 UI、观测、测试、实施顺序、待决策、风险与验收 |

## 阅读顺序

按 § 编号顺序阅读；各分册保留原章节编号，正文里的「见 §x」可按下表定位到分册：

1. [设计（§0–§6）](17-tunnel-schedule/01-design.md)
2. [UI、CLI、测试与决策（§7–§14）](17-tunnel-schedule/02-ui-cli-and-decisions.md)

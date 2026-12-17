# 可观测性设计 · 拒绝连接入表（全局 + 隧道两级开关）

> 状态：**阶段 1 + 2 + 3 已全部实施**（阶段 1+2 内核 2026-12-14 上午；UI 四处与阶段 3
> UDP ACL 2026-12-14 晚，见 §12.7）。`tests/e2e/guard-e2e.sh` 全程（含第 5 段）已跑通。
>
> 本文定数据模型、开关语义与节流口径。前置阅读：[03-server-design.md](03-server-design.md)
> （隧道 supervisor 与数据模型）、[05-security.md](05-security.md)（三层准入策略）、
> [13-global-geo-acl.md](13-global-geo-acl.md)（拒绝日志的节流先例）。
>
> 关联改动：`crates/transport/src/relay.rs` 的失败方向标注（`RelayError { direction, op }`，
> 2026-12-11 随字节结算一起落地，见 `docs/changes/2026-12-11.md`）与
> `tunnel.rs::describe_relay_failure()` 的主语翻译，为「转发失败」提供了主语；本文补的是
> 「连转发都没进」的那一类。
>
> 复审说明：本文的数字与字段已**两轮**对照当时代码核过（`acl.rs`、`tunnel/{tcp,policy,sni,counters}.rs`、
> `udp.rs`、`connlog.rs`、`store/{logs,tunnels,bundle,settings}.rs`、`store.rs`、`allocator.rs`、
> `admin/{tunnels,settings,logs}.rs`、`ui/index.html`、`migrations/`）。第一轮（上午）修的是
> 「说法与代码不符」；第二轮（下午）改的是**方案本身**——窗口从 10s 提到 60s、国家拒绝复用既有
> 节流、key 改成零分配枚举、查询下推移到阶段 1。逐条明细见 §11。


## 分册索引

| 分册 | 覆盖范围 |
| --- | --- |
| [分册一：结论、模型与记录点（§0–§4）](15-denied-conn-logs/01-model-and-write-path.md) | §0–§4 · 结论、现状审查、数据模型、记录点、节流 `RejectLog` |
| [分册二：展示、实施顺序与决策（§5–§11）](15-denied-conn-logs/02-display-api-and-decisions.md) | §5–§11 · 展示与接口、实施顺序、待拍板、验收、风险、不做的事、复审摘要 |
| [分册三：实施记录（§12）](15-denied-conn-logs/03-implementation.md) | §12 · 实施记录（阶段 1–3 与 UI，2026-12-14） |

## 阅读顺序

按 § 编号顺序阅读；各分册保留原章节编号，正文里的「见 §x」可按下表定位到分册：

1. [结论、模型与记录点（§0–§4）](15-denied-conn-logs/01-model-and-write-path.md)
2. [展示、实施顺序与决策（§5–§11）](15-denied-conn-logs/02-display-api-and-decisions.md)
3. [实施记录（§12）](15-denied-conn-logs/03-implementation.md)

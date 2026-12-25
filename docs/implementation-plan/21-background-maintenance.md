# 后台维护任务统一（janitor）· 方案 A

> 状态：**已实施**（2026-12-24，方案 A；实现记录与验证见 `docs/changes/2026-12-24.md`）。不改 wire、不升 `PROTO_VER`、不新增迁移、
> 不改设置白名单 / REST / UI / CLI、不改客户端、不动配置 bundle。
>
> 前置阅读：[03-server-design.md](03-server-design.md)（存储与后台任务边界）、
> [01-architecture.md](01-architecture.md)（三段式边界：数据面不碰 DB）、
> [17-tunnel-schedule.md](17-tunnel-schedule.md)（同为后台周期任务，但**不共用**调度器）。
>
> 相关代码：`crates/server/src/main.rs`（唯一 Tokio Runtime 与启动顺序）、
> `crates/server/src/traffic.rs`、`crates/server/src/connlog.rs`、
> `crates/server/src/bridge.rs`、`crates/server/src/security/abuse.rs`、
> `crates/server/src/store.rs`（连接池与 `wal_checkpoint`）。

## §0 结论摘要

把现有 **3 个独立的 600s 清理循环**（流量聚合 / 连接日志 / 滥用状态）合并为 **1 个后台维护任务**
（新增 `maintenance.rs`），单轮串行执行，**整轮只在确实删除了行时做一次** `wal_checkpoint(TRUNCATE)`；
首轮延后启动，避免启动瞬间与备份（`t0+60s`）叠加。

- **常驻定时任务 9 → 7**，清理类 3 → 1；进程级 Tokio Runtime 数量不变（仍为 1）。
- **不引入「负载过高就跳过」**：清理只与 SQLite 写者竞争、不与转发热路径竞争；跳过语义会造成积压
  与「永远不清理」。保护手段是串行 + 分批 + 每轮只删过期窗口；如后续确有需要，做「每轮批数上限」
  或「`database is locked` 退避」，而非前置阈值判断（详见 §5）。
- **不做「指定时刻清理」**（如每天 03:00）：固定时刻会放大单次删除量、保留期超期最多 24h、
  并引入漏执行/补跑语义；现有间隔清理 + 保留期设置项 + `frl stats purge` 手动入口已足够。

## §1 改造前现状与问题

### 1.1 运行时与任务模型

`frl` 进程只有 **1 个** Tokio 多线程 Runtime：`main.rs` 的 `Runtime::new()`（Windows 服务入口在
`crates/service/src/windows.rs` 用 `Builder::new_multi_thread().enable_all()`）；worker 线程数默认等于
CPU 核数。所有 `tokio::spawn` 的后台任务都跑在这同一个 Runtime 上，共享同一个 `Store` 连接池
（`max_connections = 8`、WAL、`busy_timeout = 5s`、SQLite 单写者）与同一个 `CancellationToken`。

常驻的周期/维护类任务共 **9 个**（不含按连接/隧道动态 spawn 的任务）：

| 来源 | 任务数 | 周期 | 触发方式 | 说明 |
| --- | --- | --- | --- | --- |
| `traffic.rs` `prune_loop` | 1 | 600s | `tokio::time::interval`（**首 tick 立即**） | 三档保留期；删到行则 checkpoint |
| `connlog.rs` `prune_loop` | 1 | 600s | 同上 | 连接日志保留期 + 行数削顶 + 审计 + 配置快照；删到行则 checkpoint |
| `bridge.rs` 内联 spawn | 1 | 600s | 同上 | fail2ban / 探测限流内存状态回收 |
| `connlog.rs` `writer_loop` | 1 | 500ms 或满 200 条 | `interval` | 连接日志批量落盘（队列满即丢并计数） |
| `traffic.rs` 采样任务 | 1 | 每分钟整分 | `sleep_to_next_minute` | 读计数器差值写三档 |
| `store/backup.rs` `run` | 1 | 首延 60s + 每小时检查 | `sleep` + `interval` | 每日 `VACUUM INTO`，保留 7 份 |
| `geo.rs` `spawn_watch` | 1 | 60s | `interval`（首 tick 跳过） | GeoIP 文件变更热重载 |
| `schedule.rs` `watchdog` | 1 | 60s | `interval` | 隧道定时开关心跳看门狗 |
| `schedule.rs` `run`（runner） | 1 | 按 `next_run_at`，兜底 30s | `select!`（`Notify` 唤醒） | 受 `tunnel_schedule_enabled`（默认 0 暂停）控制 |

**关键结论：清理任务与隧道定时开关跑在「同一个 Runtime」，但不是「同一个任务/调度器」。**
清理不读 `schedules` 表、不写调度审计、不受全局暂停开关影响；调度器重启（watchdog）也不会重跑清理。

### 1.2 问题清单

1. **三个 600s ticker 同相位且在启动瞬间立即触发**：三个 `interval` 在 `start()` 后立刻 tick 一次，
   进程启动时同时跑三路删除；之后每 10 分钟又几乎同时触发。
2. **并发写锁 + 双 checkpoint**：traffic 与 connlog 删除后各自执行 `PRAGMA wal_checkpoint(TRUNCATE)`；
   TRUNCATE 需要没有其它读写者活跃，两个 checkpoint 与连接日志刷盘、每分钟采样互相争抢。
3. **周期任务静默死亡无信号**：清理循环没有心跳/指标（调度器有 watchdog 与
   `frl_schedule_restarts_total`）；若任务 panic 退出，表现是「磁盘慢慢涨」，只能靠日志发现。
4. **日志噪音来源不透明**：`已清理过期流量聚合` 与 `已清理过期的连接日志` 会同时出现，容易被误读为
   与隧道定时开关同源。

## §2 目标与非目标

**目标**

- 合并 3 个周期性清理循环为 1 个单任务，每轮串行执行；一轮最多 1 次 WAL checkpoint。
- 启动时不立即清理；避免与每日备份首检（`t0+60s`）和业务启动叠加。
- 保持所有既有日志文案、保留期默认值、设置项、手动清理入口（`frl stats purge`）行为不变。
- 保持失败隔离：单个清理步骤出错只影响自身（与现状一致），不阻断后续步骤。

**非目标**

- 不做「指定时刻 / 定时窗口」清理；不做「负载过高就跳过」的门槛判断（见 §5）。
- 不引入可观测性指标（`frl_*` 为指标契约，单独评审，见 §10）。
- 不合并备份、GeoIP 热重载、连接日志刷盘、流量采样、隧道调度器：它们的周期、IO 形态或所有权不同。
- 不改 `store` 层清理 SQL、分批大小、删除条件。

## §3 方案选择

| 方案 | 做法 | 任务数 | 评价 |
| --- | --- | --- | --- |
| **A（选定）** | 新建 `maintenance.rs`，一个 600s 任务串行执行三类清理，末尾统一 checkpoint | 9 → 7 | 消除并发写锁与双 checkpoint，职责集中；改动集中在 4 个文件 + 新模块 |
| B（备选） | 保留 3 个循环，只给 ticker 加首轮延迟与固定相位错开 | 9 不变 | 改动最小，但仍是 3 个任务、各自 checkpoint，长期维护仍需记住三处协调 |

选定 A；B 中「首轮延迟 + 错开备份」的思路并入 A。

## §4 目标设计

### 4.1 任务模型

新增 `crates/server/src/maintenance.rs`，暴露：

```rust
/// 启动后台维护任务（随 cancel 退出）
pub fn start(store: Store, security: Arc<Security>, cancel: CancellationToken);

/// 跑一轮维护；返回本轮是否有 DB 行被删除（供测试与未来观测）
pub(crate) async fn run_once(
    store: &Store,
    security: &Security,
    cancel: &CancellationToken,
) -> bool;
```

- 任务体：`interval_at(Instant::now() + FIRST_DELAY, PRUNE_INTERVAL)`，`FIRST_DELAY = 180s`、
  `PRUNE_INTERVAL = 600s`；`MissedTickBehavior::Delay`（单轮耗时超过周期时不补跑风暴，延续现状）。
- 循环内 `select! { cancel.cancelled() => break, ticker.tick() => run_once(..).await }`；
  `run_once` 在每个 DB 步骤前与 checkpoint 前检查 `cancel.is_cancelled()`，已取消则跳过剩余 DB 操作
  （内存清理 `abuse.prune` 照常执行）并返回已累计的 `dirty`。
- 只依赖 `Store` 与 `Arc<Security>`，不依赖 `Supervisor` / `Bridge`，可在启动顺序靠后位置启动。

### 4.2 单轮流程（`run_once`）

```text
dirty = false
1) if !cancel.is_cancelled() { traffic::prune_expired(store).await → dirty |= ... }
2) if !cancel.is_cancelled() && setting 读取成功 { connlog::prune_expired(store).await → dirty |= ... }
3) security.abuse().prune(&security.current().settings)   // 纯内存，始终执行
4) if !cancel.is_cancelled() && dirty: store.wal_checkpoint().await   // 失败仅 debug 日志
5) 返回 dirty
```

- 每个子步骤内部沿用现有的逐项 `match` + `warn!`（单类失败不影响其它类），`info!` 日志文案**保持不变**。
- `traffic::prune_expired`：`PruneOutcome` 用 `bool` 表达「任一档 `removed > 0`」；保留期设置读取与
  `clamp(1, 3_650)` 逻辑不变。
- `connlog::prune_expired`：保留 `days <= 0` 直接跳过日志清理、`max_rows <= 0` 跳过削顶的语义；
  审计固定 180 天、快照「天数 + 份数」双限不变。
- 删除内部两处 `wal_checkpoint` 调用；checkpoint 失败仍只记 `debug!`，不影响清理结果。

### 4.3 启动时机

`main.rs` 在 `scheduler.start().await?`、`traffic::start(...)` 之后调用：

```rust
maintenance::start(store.clone(), Arc::clone(&security), cancel.clone());
```

此时 `security` 已构造（`main.rs` 第 241 行），无需等待 bridge；首轮延迟 180s 保证进程对外就绪
（`ready = true`）前不产生清理 IO。

## §5 负载检查与跳过策略评估

### 5.1 清理竞争的资源

三段式边界决定：**数据面转发零 DB**，清理不碰转发路径、不持有会话/流数据。清理真正竞争的是：

- **SQLite 写锁**：连接日志每 500ms 刷盘、流量采样每分钟一次、管理面写操作、每日 `VACUUM INTO`；
- **少量 CPU / sqlx 阻塞线程**：分批 `DELETE` 与 checkpoint。

因此「在线连接多 / 流量大 / CPU 高」并不等价于「清理会拖慢转发」。

### 5.2 候选负载信号评估

| 候选信号 | 可得性 | 问题 |
| --- | --- | --- |
| 在线连接数 / 流量（`registry.len()`、隧道计数器） | 已有、零成本 | **方向相反**：连接越活跃，日志与聚合增长越快，越需要清理；跳过会积压，下轮删除更多、占锁更久 |
| CPU 利用率 | 无跨平台读数；引入 `sysinfo` 等依赖违背依赖收敛 | 阈值只能凭感觉定；且高负载下停止清理会让保留期无限超期 |
| DB 连接池占用 / 锁等待 | 部分可得（池大小、`database is locked` 错误） | 作为「跳过」依据需要状态机：短间隔重试、连续跳过上限、可观测；复杂度和「静默不清理」风险高于收益 |
| 跳过语义本身 | — | 单轮跳过必须很快重试，否则等于把周期拉长 10 分钟；持续高负载会永远不清理 |

### 5.3 结论

**默认不做执行前负载检查、不跳过整轮。** 现有 + 本方案的保护已足够：单任务串行（消除并发写者）、
既有分批（连接日志 5000 行/批、流量 1440 桶/批）+ `yield_now`、每轮只删过期窗口（常态量很小）、
`MissedTickBehavior::Delay`、首轮延迟错开启动/备份。

若未来压测或线上观测到清理期间抖动，按以下顺序考虑，**均不采用前置阈值跳过**：

1. **每轮批数/时间预算**：每轮每个子步骤最多处理 N 批或 Y 毫秒，到点停止、下轮继续。删除条件幂等
   （按时间戳 / 主键），天然可续跑，保证有进展且单轮锁占用有上界；以常量上限实现，不新增设置项，
   便于单测。
2. **对真实错误退避**：仅在 `wal_checkpoint` / 批量删除返回 `database is locked` 时，下一轮缩短间隔
   重试或本轮跳过 checkpoint，基于真实竞争信号而非猜测阈值。

## §6 改动清单

| 文件 | 改动 |
| --- | --- |
| `crates/server/src/maintenance.rs`（新增） | 任务启动、`run_once`、常量与单测模块；模块文档说明与调度器无关、为何不合并采样/备份 |
| `crates/server/src/main.rs` | `mod maintenance;`；在 `traffic::start` 之后调用 `maintenance::start(store.clone(), Arc::clone(&security), cancel.clone())` |
| `crates/server/src/traffic.rs` | 删除 `prune_loop` 与 `PRUNE_INTERVAL`；`prune_once` → `pub(crate) async fn prune_expired(store: &Store) -> bool`（移除内部 checkpoint）；`start` 只保留采样任务；模块 `//!` 补一句清理由 `maintenance` 调度 |
| `crates/server/src/connlog.rs` | 删除 `prune_loop` 与 `PRUNE_INTERVAL`；`prune` → `pub(crate) async fn prune_expired(store: &Store) -> bool`（移除内部 checkpoint）；`ConnLogger::start` 只 spawn `writer_loop`（签名不变，`tests.rs` 3 处调用不受影响）；模块 `//!` 与 `start` 文档去掉「清理单独任务 / 删后 checkpoint」表述 |
| `crates/server/src/bridge.rs` | 删除 fail2ban 状态清理的内联 spawn 块（`ABUSE_PRUNE_INTERVAL` 常量一并删除）；`security` 仍供准入判定使用 |
| `crates/server/src/store/traffic.rs` | 仅更新 `purge_day_tier` 文档注释里对 `traffic::prune_once` 的引用 → `maintenance::run_once`（不改 SQL） |

说明：`bridge` 不暴露额外句柄——`security.abuse()` 在 `main.rs` 已可直接调用。
`store::wal_checkpoint` 保持现有 `pub` 不变（`store/tests/logs.rs` 也在用）。

## §7 影响面与兼容性

- **协议 / 迁移 / bundle**：无变更（`PROTO_VER`、`frl1://`、握手路径、迁移版本、bundle 版本均不动）。
- **配置 / 设置项 / REST / UI / CLI**：无变更；保留期默认值与 `frl stats purge` 行为不变。
- **运行期行为差异**：
  - 启动后前 180s 不再执行清理，之后每 600s 一轮；启动初期的过期数据最多延迟 3 分钟清掉；
  - 三类清理由并发变为串行，某类积压大时后续类会延后（仍在本轮内执行）；
  - 每轮最多一次 WAL checkpoint（原先最多两次）。
- **后台任务数量**：常驻周期/维护任务 9 → 7；Tokio Runtime 仍为 1 个、worker 线程数不变。

## §8 测试与验收

- **新增单测**（`maintenance.rs` 内联 `#[cfg(test)] mod tests`，临时目录建库、结束删除；
  `Security` 用 `Security::load(&store, false, false)` 构造，与 `tests.rs` 同法）：
  1. 插入过期连接日志 + 过期流量桶 → `run_once(&store, &security, &fresh_token)` 返回 `true`，再执行一次返回 `false`；
  2. 无过期数据时 `run_once` 返回 `false` 且不报错；
  3. 取消令牌已取消时 `run_once` 不执行 DB 删除（插入过期行后返回 `false`，行仍在）；
  4. connlog 现有分批/削顶用例留在 `store` 层，不改断言。
- **既有门禁**：`cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test --all`
  通过数不降低。
- **手工验证**（仓库外临时目录 + 管理面 `18xxx`）：启动 `frl`，日志中不再出现启动瞬间的三条清理
  `info!`；调低 `log_retention_days`/插入旧记录后观察 180s 首轮出现 `已清理过期的连接日志`，
  同一轮只对应一次写锁窗口；隧道定时开关开关状态与清理日志无关联。
- **验收标准**：清理日志文案不变、任务数下降、无并发 checkpoint；e2e 基线（`frl echo` / `bench`）
  不受影响（本改动不触碰转发路径，跑一次冒烟即可）。

## §9 文档与变更记录

- 实施同次写 `docs/changes/2026-12-24.md`：改了什么 / 为什么 / 影响面 / 验证命令与结果。
- 本册状态改为「已实施」并补实现偏差；`docs/implementation-plan.md` 索引与阅读顺序已登记。
- 顺带核对过期描述（实施时处理）：`docs/implementation-plan/03-server-design/01-module-and-data-model.md`
  第 162 行仍写「日层不自动清理」，与现有 `traffic::prune_once` 自动清理日层（`DAY_RETENTION_DAYS = 400`）
  不一致；`08-revisions-m0-m4.md` 历史记录中的旧默认值不改。

## §10 决策项（2026-12-24 已拍板）

| 项 | 选项 | 结论 |
| --- | --- | --- |
| 每轮批数/时间预算 | 本次不做 / 本次加常量上限（如每类每轮最多 N 批） | **先不做**，方案 A 落地观察删除日志；需要时按 §5.3 第 1 条单独小改 |
| 清理可观测性 | 本次不做 / 增加 `last_success` 或删除计数指标（`frl_*` 为契约） | **本次不做**，单独一步评审指标命名与导出 |
| 首轮延迟 `FIRST_DELAY` | 120s / 180s / 300s | **180s**（避开备份 60s，且不拖太久） |

### 实现偏差（实施时回填）

- `run_once` 增补 `cancel: &CancellationToken` 参数（§4.1 初稿签名无 cancel，但流程需在步骤间检查取消）；测试用新令牌调用。
- 额外同步了两处过期注释：`connlog.rs` 模块 `//!` / `ConnLogger::start` 文档（去掉「清理单独任务 / 删后 checkpoint」）、`store/traffic.rs` 对 `traffic::prune_once` 的引用改指 `maintenance::run_once`。
- `docs/implementation-plan/03-server-design/01-module-and-data-model.md` 第 162 行已改为三档保留期 + 自动清理口径。
- 未手工起 `frl` 等 180s 首轮（避免常驻进程验证）；由 3 条 `maintenance` 单测覆盖删除 / 幂等 / 取消语义，启动日志需在后续手工验收时顺带确认。

## §11 风险与回退

- **积压轮次耗时较长**：单轮内前一步大量删除会推迟后续步骤。分批 + `yield_now` 已限制单条语句时长；
  极端场景由「每轮预算」（§10）兜底。
- **checkpoint 偶发 busy 失败**：沿用现状只记 debug，WAL 在下轮清理时再回收；不新增失败路径。
- **任务 panic 无自愈**：与现状相同（原先三个循环同样无看护）；清理代码不含 `unwrap` 风险点，
  DB 错误均以 `Result` 处理。若后续加 watchdog，与调度器看门狗分开实现。
- **回退**：改动不涉及数据与契约；回退到原三循环只需恢复 `prune_loop` 与 `bridge` 内联 spawn
  （建议保留一次回退提交边界）。实施后若发现清理被串行拖慢，可先回退或直接引入 §5.3 预算方案。

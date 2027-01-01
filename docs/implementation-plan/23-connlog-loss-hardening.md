# 连接日志丢失加固（计数、三通道隔离与审计写失败可观测）

> 状态：**已实施**（2026-12-27；同日第二轮复审细化实现约束、并发与验收口径，修订点见 §8，实施结果见 §9）。
> 范围：不改表结构、迁移、协议、配置 schema、UI 与 REST 路由 / JSON；只补「不依赖采样口径也能做、做了不白做」的加固。
> 关联：`docs/performance-and-stability.md` §4.2（采样口径仍待定）、15 册拒绝入表、03 册写入策略。

## 1. 目标

1. 每条丢失路径都计数，且能答出丢的是 `ok` / `failed` / `denied` 哪类、为什么丢。
2. 拒绝汇总（`denied`）、失败连接（`failed`）、成功明细（`ok`）分道，互不挤占；任一道持续有数据时不被写任务饿死。
3. 队满改为丢最旧，保留事故最近现场；关停不再静默丢末批。
4. 审计写库失败有指标可告警，并修掉调度器把审计失败误报成调度失败的问题。

## 2. 现状复核（2026-12-27 对照代码）

| 丢失路径 | 现状 | 问题 |
| --- | --- | --- |
| 队列满 | `record` 的 `Full` 分支计 `frl_connlog_dropped_total` | 只计了 1/3 路径，且无类别 |
| 写任务已退出 | `Closed` 只 `debug` | 不计数、不可见 |
| 批写入失败 | `flush` 丢整批（≤200 条）只 `warn` | 不计数、不可见 |
| 关停刷盘 | `cancel` 时把整个队列 `drain` 进 buffer 一次 INSERT | 队列 8,192 行 + 已取出未刷的 ≤199 行（≤8,391 行）× 9 列 = **≤75,519 个绑定参数**，超过 bundled SQLite 默认 32,766 上限（约 3,640 行），整批写失败且无计数 |

其它问题：

- 单一队列 8,192 条、尾丢（丢新）；三类记录共队，拒绝汇总会被建连洪水挤掉（15 册已记为已知风险）。
- `denied` 速率有上界：单隧道 TCP ≤10 键（8 常规 + `Other` + `Protocol` 例外）+ 国家拒绝 1 条/分钟，
  UDP ≤9 槽 + 国家 1 条/分钟，即 ≤约 11 行/分钟。
- `Store::insert_audit` 失败无任何指标；管理面只 `warn`、CLI 只 stderr、API 返回错误。
  调度器 `tick` 在 `fire_schedule` 已生效后对审计错误用 `?` 上抛，被 `run` 误计
  `frl_schedule_failed_total` 并退避 30s，拖住后续到期规则。

## 3. 拍板结论（2026-12-27）

1. **指标形态**：保留无标签总量 `frl_connlog_dropped_total`（名字不变，语义扩为全部未入库路径），
   另加带标签明细 `frl_connlog_dropped_reason_total{class,reason}`；不给原指标加标签。
2. **三通道容量**：`denied / failed / ok` = 4096 / 2048 / 8192。
3. **调度器审计写失败**：不再 `?` 上抛，改为记指标 + `warn` 后继续；本轮一并实施。

## 4. 方案

### 4.1 计数与指标

- `metrics.rs` 定义 `ConnLogClass`（`denied / failed / ok`）与 `ConnLogDropReason`
  （`queue_full / writer_closed / write_failed`），各自 `as_str()` 返回标签文本、`usize` 作下标；
  计数用按枚举轴定维的二维表 `[[AtomicU64; CONNLOG_REASONS]; CONNLOG_CLASSES]`（维度取各自 `ALL.len()`，
  当前 3×3，`Relaxed`，无锁、无 map）。**不再保留独立的单一总量原子量**，总量由快照求和得到，避免双记账。
- 类别在 `record` 入口按条目派生一次：`stage == STAGE_DENIED → denied`；否则 `error.is_some() → failed`；
  其余 → `ok`。通道内类别一致；`write_failed` 仍按条目逐条归类累加，不假设批内同类。
- 原因三个固定值：
  - `queue_full`：通道满、头丢（计被淘汰的旧条数，每挤 1 条计 1 次）；
  - `writer_closed`：写任务已关停后到达；
  - `write_failed`：批写库失败被丢弃。
- **快照与 `/metrics` 输出**（同一快照读 9 格，保证总量与分类和一致）：
  - `frl_connlog_dropped_total`：快照之和；HELP 改为「连接日志未入库而丢弃的条数（队列满 / 写库失败 / 写任务已退出；大于 0 表示审计有缺口）」；
  - `frl_connlog_dropped_reason_total{class="ok|failed|denied",reason="queue_full|writer_closed|write_failed"}`：
    标签只取枚举常量，形态沿用 `frl_carrier_handshake_failed_total`——`HELP` / `TYPE` 始终输出，
    样本只输出非零项（缺失序列按 0 看）。
  - 兼容性：既有总量指标保留原名与 counter 类型，但语义由「仅队列满」扩为「全部未入库」，值可能增大；
    新指标为纯增补，既有告警表达式不需改，归因看 `reason` 标签。
- 日志：
  - `queue_full`：按类别独立 10s 限频 `warn`（3 个时间戳，避免一类刷屏压掉别类首报），带类别与累计值；
  - `write_failed`：按类别独立 10s 限频 `warn`（避免写库故障时每批一条把日志打爆），带类别、本批条数、错误；
  - `writer_closed`：只 `debug` + 计数。

### 4.2 三通道队列

| 通道 | 类别 | 容量 | 每轮取用 |
| --- | --- | --- | --- |
| `denied` | 拒绝汇总 | 4096 | 每通道各 ≤200 条，分别写库 |
| `failed` | 转发失败明细 | 2048 | 同上 |
| `ok` | 成功连接明细 | 8192 | 同上 |

- 总量 14,336（`ConnLogEntry` 约 120 B/条，满队最坏约 1.7 MB 常驻 + 错误文案，与旧 8,192 队列同量级）。
- `denied` 容量依据：≤约 11 行/分钟/隧道，4,096 可吸收数百条隧道同秒首拒的扫描突发；稳态远低于写任务能力，
  且不再被 `failed` / `ok` 挤占。
- 三个通道统一**头丢**：满时先 `pop_front` 旧条目再 `push_back` 新条目，记 `queue_full`（按该通道类别）。
  `denied` 的保证是「不被其他类挤占，仅自身满时丢最旧并计数」，不是绝对不丢。
- 结构：`ConnLogger` 持 `Option<Arc<Shared>>`（`None` 即 `for_test()` 静默丢弃，不进入任何队列与指标）；
  `Shared` 含三个通道，每个通道一个 `std::sync::Mutex<ChanState { closed: bool, queue: VecDeque<ConnLogEntry> }>`、
  一把写任务 `Notify`、通道容量（生产取常量，测试可注入小容量）。`record(entry)` 签名不变。
- `record` 顺序：
  1. 取通道锁（吞 poison：`unwrap_or_else(|e| e.into_inner())`）；**在锁内检查 `closed`**，
     已关停则解锁后计 `writer_closed` 并返回（`closed` 必须与入队在同一个临界区，否则
     「查到未关 → 写任务取空 → 推入」会静默丢）；
  2. 满则 `pop_front`，再 `push_back`；解锁后对淘汰条目计 `queue_full` / 限频告警（析构 `String` 不占锁）；
  3. 入队后该通道长度达到刷盘阈值（`min(BATCH_MAX, 容量)`，生产即 200）时 `notify_one`；
     不要每条都 notify，否则低速率下写任务会被逐条唤醒空转。
- 写任务排空（避免固定优先级饿死与 500ms 节流限速）：
  - 每次唤醒（阈值通知或 500ms 节拍）后**持续排空**：只要任一通道仍有 ≥200 条，就逐通道各取至多 200 条、
    每通道单独执行一次 `insert_connection_logs`（≤200 行 × 9 列 = 1,800 参数，远低于上限），写成功或失败都
    立即取下一批，直到全部通道 <200 条；不要每 500ms 只取一批（否则积压时实际吞吐被锁死在 400 条/秒）；
  - 500ms 节拍分支在排空后再把各通道不足 200 条的余量各写一批；
  - **不设 `denied → failed → ok` 固定优先级**：持续有数据的 `denied` / `failed` 会让低优先级通道永不落盘；
    改为每轮访问所有非空通道，各自成批、各自成败，互不拖累；
  - 取出即写，不跨 `await` 持有从队列取出的条目（取消只在写完成后被观察到，关停时队列内与已在写批次不重不漏）；
  - 写失败只丢该通道该批，逐条按类别计 `write_failed`；通道内其余条目保留待下轮。

### 4.3 关停与刷盘

- 关停分支：先在三个通道锁内置 `closed` 再整队取空；之后到达的记录计 `writer_closed`（按类别）。
  写任务用 Drop guard 兜底置 `closed`，任务异常退出（panic）时后续记录也不会被误报为 `queue_full`。
- 退出刷盘按通道各自分块，每块 ≤200 条（绝不把整队塞进单条 INSERT）；块顺序固定、每块单独一句 INSERT。
- 任一块写失败：该块按类别计 `write_failed`，其余尚未写出的条目（含其余通道）全部按类别计
  `write_failed` 并停止重试；最多只等一次 `busy_timeout`（外加取消前已在途的那一次写）。
- 正常刷盘失败：丢该批（≤200 条），逐条按类别计 `write_failed`，限频 `warn`；不重试该批。

### 4.4 审计写失败

- 在 `Store::insert_audit` 错误分支统一计 `frl_audit_write_failed_total`（单一入口覆盖管理面
  `record_audit`、调度器、store 内规则变更、对外 API 与 CLI），再按原样返回错误。
- `/metrics` 增加同名 counter，HELP 写明「服务端进程内审计日志写库失败次数（大于 0 表示审计有缺口）」。
- CLI 是独立进程，指标不可采集，维持退出码 / stderr 提示（`api_token` 仅 eprintln），文档写明边界。
- 调度器 `tick`：`fire_schedule` 返回 `Applied` 后先 `notify_as`（动作必须生效，不因审计失败跳过），
  再写审计；审计失败只 `warn!(rule, action, error)` 并继续下一条到期规则，不再 `?` 上抛；指标已由
  `insert_audit` 计入。避免误记 `frl_schedule_failed_total` 与 30s 退避拖住后续规则。
- `fire_schedule` / `next_due_schedule` 等真实 DB 错误仍按原样上抛并计调度失败。
- `store/schedules` 的「变更已提交、审计失败返回错误」属既有非事务行为，本轮不动，由新指标暴露频率。

### 4.5 写入速率基准（独立，不阻塞 4.1–4.4）

- `store/tests/logs.rs` 增加 `#[ignore]` 用例 `bench_connlog_write_rate`：临时库 + 真迁移，200 条/批；
  **两档各自新建临时库、每档 ≥20 万行**：仅写 / 混入每 10ms 一条审计单行写（独立任务同 Store 池）；
  先热身再计时，输出持续行/秒与批延迟 p50/p95/p99、耗时。
- 运行：`cargo test -p frl --bin frl bench_connlog_write_rate -- --ignored --nocapture`；
  Windows 本机与 Linux 固定 VM 各跑一次，按 `docs/performance-and-stability.md` §5 格式记录环境与数字。
- 只作 §4.2 第 1 条采样口径的预算输入与队列容量复核，不作本轮验收门槛。

## 5. 实施顺序

1. `metrics.rs` + `connlog.rs` + `/metrics` 一次改造完（不先给旧 mpsc 写一遍随即删除的计数分支）：
   3×3 计数与快照、三通道队列与头丢、关停封口与分块刷盘、全部计数点与用例。
2. 审计指标（`store/audit.rs` + `metrics.rs` + `/metrics`）与调度器 `tick` 语义修正（`schedule.rs` + 用例）。
3. 写入速率基准并记录结果。
4. 文档同步：`docs/implementation-plan/03-server-design/01-module-and-data-model.md`（写入策略）、
   `02-forwarding-api-and-observability.md`（指标清单）、`15-denied-conn-logs/02-display-api-and-decisions.md`
   （「共队」风险行）与 `01-model-and-write-path.md`（8192 通道描述）、`docs/performance-and-stability.md`
   §4.2 状态、`docs/changes/2026-12-27.md`（或实施当日）。

## 6. 验收

新增回归用例覆盖（全局计数在并行测试间共享，涉计数断言的用例统一经 `metrics` 的测试锁串行，
如 `tokio::sync::Mutex` 懒初始化；测试用 `#[cfg(test)]` 小容量构造，避免为验证满队塞 8,192 条）：

1. 每条丢失路径按 `class / reason` 计数，总量等于分类和；
2. 三通道隔离：某类洪水不挤占另外两类；头丢保留最新、淘汰最旧并计 `queue_full`；
3. 关停后到达的记录计 `writer_closed`，此前入队的条目全部落盘、不重复计数；
4. 正常刷盘失败（`DROP TABLE connection_logs` 等）整批按类别计 `write_failed`，申请总量守恒；
5. 退出时 >3,640 条分块全部落盘（旧实现必败）；首块失败时余量全部计 `write_failed` 且不重试；
6. `for_test()` 静默丢弃、不增任何计数；
7. 审计写失败 `frl_audit_write_failed_total` +1、成功不增；
8. 调度器审计写失败时 `tick` 仍返回 `Ok`、`frl_schedule_fired_total` 增长、`frl_schedule_failed_total` 不增，
   且同一轮后续到期规则继续执行。

门禁：`cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test --all`
（通过数只增不降；`ignored` 6 → 7。实施后基线：Windows 586 passed / 7 ignored，Linux 588 passed / 7 ignored）。
不改迁移、协议、配置 schema、REST 与 UI；既有 `/metrics` 文本仅新增指标 / 改 HELP（属可观测输出变更）。

## 7. 本轮不做

- 采样率、零字节连接不入表、`merged` 列等属于采样口径，另待拍板（性能文档 §4.2 第 1 条）。
- `log_retention_days` / `log_max_rows` 口径调整。
- `/v1/metrics` JSON 与 UI 展示新计数。
- `store/schedules` 变更与审计的事务化。
- 新增 SQLite pragma、独立审计写通道或新队列依赖。

## 8. 本轮复审修正（相对上一稿）

1. **写任务饥饿与限速**：删去 `denied → failed → ok` 固定优先级（持续非空时饿死低优先级通道），改为每轮逐通道各 ≤200 条分别写；积压 ≥200 时连续排空，不再受 500ms 节拍限制为 400 条/秒。
2. **关停竞态**：`closed` 必须与入队同锁检查；写任务加 Drop guard 兜底 panic；写任务不跨 `await` 持有已取出条目；`for_test()` 用 `Option<Arc<Shared>>` 的 `None` 表达。
3. **唤醒规则**：只在通道长度跨过刷盘阈值时 `notify_one`，避免低速率逐条唤醒写任务空转。
4. **日志限频**：`queue_full` 与 `write_failed` 都按类别各自 10s 限频，防写库故障时告警自身放大。
5. **指标一致性**：总量由 9 格快照求和，去掉独立总量原子量；明确 `HELP/TYPE` 始终输出、样本只出非零。
6. **基准与验收**：基准两档各自新建临时库、每档 ≥20 万行并给运行命令；补并行测试隔离、小容量测试构造、DB 失败注入与调度器后续规则继续执行的验收点；明确当前门禁基线。
7. **调度器顺序**：`notify_as` 先于审计写，保证审计失败不跳过配置下发。

## 9. 实施结果（2026-12-27）

- **代码**：`metrics.rs`（`ConnLogClass` / `ConnLogDropReason`、3×3 原子计数与快照、`frl_audit_write_failed_total`、测试锁）、
  `connlog.rs`（三通道队列 / 头丢 / 锁内 `closed` / Drop guard 兜底 / 阈值唤醒与连续排空 / 逐通道分块写库 /
  关停首错即停 / 全路径计数 / 小容量测试构造）、`admin/health.rs`（总量 HELP、带标签明细只出非零、审计失败指标）、
  `store/audit.rs`（失败单点计数）、`schedule.rs`（先 `notify_as` 后审计、审计失败仅 warn 并继续）、
  `store.rs`（仅 `#[cfg(test)]` SQL 注入辅助 `exec_for_test`）。无迁移、协议、配置 schema、UI、REST 路由 / JSON 变更。
- **测试**：新增 9 个常规用例（`connlog` +7、`store::tests::audit` +1、`schedule` +1）与 1 个 `#[ignore]` 基准；
  `cargo fmt --all -- --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test --all` 双端通过：
  Windows **586 passed / 7 ignored**（frl 390 / frl-proto 70 / frl-service 14 / frl-transport 49 / frlc 63），
  Linux 固定 VM **588 passed / 7 ignored**（多 2 条 Unix 专属用例）。
- **写入基准**（debug 测试构建，commit `8d89bcb` + 本次工作区，参数：200 条/批 × 1000 批 = 20 万行/档，
  各档新建临时库、先热身 50 批；Windows 本机 i7-11700 / 4 逻辑核 / 9.3 GiB，Linux VM 4 vCPU / 3.8 GiB）：
  - Windows：`write_only` 87,691 rows/s（p50 1.981 / p95 3.249 / p99 7.091 ms）；
    `mixed_audit_10ms` 56,779 rows/s（p50 2.142 / p95 8.491 / p99 27.267 ms）。
  - Linux VM：`write_only` 252,953 rows/s（p50 0.742 / p95 1.162 / p99 1.383 ms）；
    `mixed_audit_10ms` 250,651 rows/s（p50 0.734 / p95 1.241 / p99 1.385 ms）。
  - 仅作采样口径预算输入与队列容量复核，不作验收门槛；非常驻压测数字。

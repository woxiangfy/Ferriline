# 第六梯队设计 · 隧道定时开关（cron 规则）

> 状态：**D1–D7 已全部拍板（§12）；第 1–3 步 + 管理面 UI 已落地（迁移 0004 +
> `store/schedules.rs` + `schedule.rs` 调度器 + REST `/api/tunnels/{id}/schedules` 与
> `/api/schedules/{id}` + SDUI 隧道页「定时」抽屉 + 设置页「定时任务」卡，2026-12-14）**。
> **CLI（`frl schedule` 子命令）未实现**，改规则目前只有管理面一条入口。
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

## 0. 结论

1. **规则挂在隧道上，一条隧道可有多条规则**：新表 `tunnel_schedules`，字段为
   `action`（`on` / `off` / `toggle`）、`cron`、`enabled`、`note` 与运行态
   `next_run_at` / `last_run_at` / `last_result` / `last_error`。
2. **执行只写一个字段**：`tunnels.enabled`。之后完全复用现有链路
   `Supervisor::notify_as` → `reconcile` → 停/起监听 → `ConfigHub::broadcast` →
   配置快照，不新增任何数据面入口，也不需要改协议或客户端。
3. **调度模型是「门闩」，错过不补**：`now >= next_run_at` 才执行；执行后从
   **当前时刻**重算下一次。停机或全局暂停期间到期的规则**不执行**——启动或恢复时
   直接把 `next_run_at` 重算到未来，不重放历史也不补做（拍板 D3）。
4. **`toggle` 是相对执行瞬间的翻转**（`UPDATE tunnels SET enabled = 1 - enabled`）。
   多条 `toggle` 允许并存且**不做警告**（拍板 D7）；表达营业时间窗口仍建议写
   `on` / `off` 两条规则，语义更可读。
5. **全局暂停开关** `settings.tunnel_schedule_enabled`（`0` / `1`，**默认 `0`**，拍板 D6）。
   升级后定时默认不跑，需在设置页手动开启；维护窗口一键停掉所有规则；
   暂停期间的到期规则同样不补（按第 3 条重算）。
6. **定时动作可审计，规则不进 bundle**（拍板 D4）：每次执行写 `audit_logs`
   （actor = `scheduler:<id>`）；规则定义**不进**配置快照与 `frl config export`
   （bundle 保持 v9，不加字段），灾备 / 换机部署用 `frl schedule add` 重建。
7. **依赖**：`croner 5.0.2`（5 / 6 段、`chrono` 后端）+ `chrono 0.4`。全部纯 Rust、无 CGO、
   无 OpenSSL；`croner` 的 MSRV 1.85 低于本仓库的 1.94。**不做 per-rule 时区**（拍板 D2）：
   一律按进程本地时区解释 cron，与日志时间戳一致（日志已同轮改为服务器本地时区）。
8. **管理面**新增 `/api/tunnels/{id}/schedules` 与 `/api/schedules/{id}`；UI 随 SDUI
   隧道页的 P2 写操作一起做，**旧 classic 页不加**（双轨期只有 `/sdui` 能编辑规则）。

## 1. 现状与缺口

| 环节 | 位置 | 现状 |
| --- | --- | --- |
| 开关字段 | `tunnels.enabled` | 人工启用 / 禁用后，supervisor 在毫秒级（notify）或 15s（兜底轮询）内停 / 起监听 |
| 写入口 | 管理面 `PATCH /api/tunnels/{id}`、`frl tunnel enable\|disable` | 只写库 + `notify_as`，没有时间维度 |
| 下发 | `Supervisor::reconcile` → `ConfigHub::broadcast` | `TunnelDef.enabled` 随配置同步给客户端 |

缺口很直接：**只能人工按时间点去点**。营业时间、夜间停服、临时演练窗口都要求人守着，
忘记恢复就是一次真实故障；现有链路已足够，缺的只是一层「到点写 `enabled`」的调度器。

## 2. 目标 / 非目标

**目标**

- 每条隧道可配置多条 cron 规则，动作为开 / 关 / 翻转。
- 规则到点后，服务端监听、客户端本地表、隧道状态三者与人工点「停用 / 启用」完全一致。
- 规则定义与执行结果都可查询：下次执行时间、上次执行结果、审计记录。
- 停机重启、全局暂停、时区与夏令时都有明确语义，不出现「看起来配了、实际没跑」。
- 实现集中在服务端；客户端零改动，wire 不变。

**非目标**

- 一次性延时任务（`at 2026-12-31 23:00`）与固定间隔语法（`every 30m`）。cron 足够，
  多一种时间语法就多一套校验、预览与文档。
- 「窗口」语法（`08:00-18:00` 一条表达）。用 `on` + `off` 两条规则表达，语义与排查都更直白。
- 客户端本地定时：客户端离线、时钟漂移、多客户端各跑一份都会让状态分叉。
- 定时改端口 / 目标 / ACL / 限速。v1 只动 `enabled`；其余字段的定时变更需要单独的
  「配置版本」语义，不在本册范围。
- 多实例分布式调度：当前是单进程持有 DB 与端口，两个实例本就会抢端口（并发保护见 §5.5）。
- 自动创建 / 删除隧道、任务依赖、失败重试队列。

## 3. 数据模型

### 3.1 迁移 `0004_tunnel_schedules.sql`

```sql
CREATE TABLE IF NOT EXISTS tunnel_schedules (
  id           INTEGER PRIMARY KEY,
  tunnel_id    INTEGER NOT NULL REFERENCES tunnels(id) ON DELETE CASCADE,
  action       TEXT    NOT NULL CHECK (action IN ('on','off','toggle')),
  -- 原始表达式（归一化空白后保存）；5 段（分钟）或 6 段（秒）都接受
  cron         TEXT    NOT NULL,
  -- 一律按进程本地时区解释（拍板 D2），没有时区列
  enabled      INTEGER NOT NULL DEFAULT 1,
  note         TEXT    NOT NULL DEFAULT '',
  -- 运行态：下次应执行的时刻（毫秒）；NULL = 不排期（停用 / 尚未计算）
  next_run_at  INTEGER,
  last_run_at  INTEGER,
  -- ok / error；NULL = 从未执行
  last_result  TEXT,
  last_error   TEXT,
  created_at   INTEGER NOT NULL,
  updated_at   INTEGER NOT NULL,
  -- 同一条隧道上「同一时刻做同一件事」只保留一条；note 不参与唯一键
  UNIQUE (tunnel_id, cron, action)
);
-- 调度器每次只取最早的一条到期规则
CREATE INDEX IF NOT EXISTS idx_tunnel_schedules_due
  ON tunnel_schedules(enabled, next_run_at);
```

- **定义**（action / cron / enabled / note）与**运行态**（next / last / result）
  分列，UI 列表把运行态作为观测面，规则 CRUD 不碰运行态（除 `next_run_at` 重算）。
- `ON DELETE CASCADE`：隧道删除、客户端删除（级联隧道）时规则自动消失，不需要额外清理。
- 规则不引用客户端名或端口，隧道改名 / 改端口不影响规则。
- 上限：单隧道最多 **16 条规则**（常量 `MAX_SCHEDULES_PER_TUNNEL`，不是设置项）——
  规则是运维配置，上限只用来拦住脚本误刷。

### 3.2 cron 与时间

| 项 | 规则 |
| --- | --- |
| 段数 | 5 段（分 时 日 月 周）或 6 段（秒 分 时 日 月 周）；解析器用 `Seconds::Optional`（拍板 D1：开放秒级） |
| 年字段 | 不允许（`Year::Disallowed`）；「只在某年」不是隧道开关的诉求 |
| 语义 | DOM / DOW 组合沿用 `croner` 默认；本册不另立规则，UI 的「接下来 3 次」是唯一口径 |
| 别名 | 接受 `@daily` / `@hourly` 等 `croner` 内置别名；UI 仍以 5 段为主 |
| 归一化 | 去首尾空白、连续空白压成一个空格；长度 1..=128；原文入库便于展示与审计 |
| 时区 | **只有进程本地时区一档**（拍板 D2，无时区列）。容器里默认 UTC，此时「每天 08:00」指 UTC 08:00——与日志时间戳同一口径，不会出现「日志一个时间、定时一个时间」 |
| 写入校验 | 解析成功 **且** 能算出下一次（`0 0 30 2 *` 这类永不触发的表达式直接 422） |
| 精度 | 5 段在分钟边界（秒 = 0）；6 段到秒；调度任务按 `next_run_at` sleep，触发误差 < 1s |

`next_run_at` 统一存 UTC 毫秒时间戳。计算方式：

```text
now = Local::now()                        // 进程本地时区
下次 = Cron.find_local_next_occurrence(now) // 严格晚于 now
入库 = 下次.timestamp_millis()             // 统一转 UTC 毫秒存库
```

### 3.3 快照与 bundle（拍板 D4：规则不进）

- **bundle 保持 v9，`ConfigBundle` 不加字段**：`frl config export/import` 与快照回滚
  都**不含**定时规则。快照与 bundle 的语义是「客户端 / 隧道 / 接入点配置」，定时规则
  是运行策略，混进去会让「回滚配置」顺带动运行策略，边界不清。
- 规则的 CRUD 也**不递增 `config_revision`、不落快照**：定时执行只改 `tunnels.enabled`，
  与人工启停一致，同样不产生快照（`config_unchanged` 不受影响）。
- 规则随库文件走（`data/frl.db`）：同机备份 / 迁库时规则自然保留；换机重建用
  `frl schedule add`。

## 4. 执行语义

### 4.1 动作

| 动作 | SQL（事务内执行） | 含义 |
| --- | --- | --- |
| `on` | `UPDATE tunnels SET enabled = 1 WHERE id = ?` | 到点启用；已启用则无变化 |
| `off` | `UPDATE tunnels SET enabled = 0 WHERE id = ?` | 到点禁用；已禁用则无变化 |
| `toggle` | `UPDATE tunnels SET enabled = 1 - enabled WHERE id = ?` | 原子翻转当前值 |

`toggle` 必须用单条 SQL 翻转，不能「先读再写」：管理面 PATCH 与调度器可能同时改同一条
隧道，读后写会把人工操作覆盖掉。`on` / `off` 落在同一行的最后写入者胜出，两者都是幂等的。

**`off` 是「停服务」而不是「停止接新连接」**：隧道监听停止后，该隧道所有在途连接随
`TunnelCtx.cancel` 一起被强制收尾（`relay_limited_with_cancel` 命中取消 → 一条
「隧道已停用或删除，连接被强制关闭」的连接日志），否则用户会看到「定时关了隧道，
已有连接还能继续传」。管理面停用 / 删除走同一条链路，语义一致。

### 4.2 触发模型（门闩 + 错过不补）

```text
loop:
  rule = 最早的一条 enabled=1 且 next_run_at <= now 的规则
  if 没有: 睡到 min(下一条 next_run_at, 30s) 或被 wake 唤醒; continue
  执行 rule（§5.3）
  执行后 next_run_at = 从 now 重算的下一次
```

**调度器活着时到点的规则照常执行**；「不补」只发生在**错过之后**——启动、恢复暂停时
把所有已到期（`next_run_at <= now`）的启用规则直接重算 `next_run_at` 到未来，不执行。
由此得到几条直接可验收的性质：

- **重启不补**：停机 3 天、某规则每天 18:00 关，恢复启动后不执行这条「关」（可能停错
  状态），`next_run_at` 直接指向下一个 18:00。错过的就是错过了——拍板 D3。
- **暂停同样不补**：`tunnel_schedule_enabled = 0` 时循环不执行任何动作，且每轮把已到期
  规则的 `next_run_at` 滚动重算到未来（同 `skip_overdue`，不执行）。恢复时库里没有
  overdue 规则，天然不补——不需要单独的「恢复」过渡逻辑；暂停期间 UI 显示的下次执行
  始终是未来时刻，不会出现「待执行」。
- **运行期不漏**：只要进程在跑，到点必执行；只有崩溃 / 停机 / 暂停窗口内的到点才跳过。
  对「窗口用 on/off 两条」的配置，跳过的代价是一次幂等动作，下一次到点自然纠正；
  对 `toggle` 的代价是翻转次数少一次——这正是 D3 明确接受的行为。
- **不需要「上一次执行是否成功」来决定状态**：规则只表达「到这个时刻做这个动作」，
  最终状态由「当前 `enabled` + 最近一次命中」决定，没有隐式的 desired-state 求解。
- **周 / 月的长周期**：一次性表达式（如 `0 0 1 1 *`）执行后仍能算出下一年，不会失效；
  永不触发的表达式在写入时就被拒绝。

### 4.3 多条规则与冲突

- 同一轮里按 `(next_run_at, id)` 升序逐条执行；同一分钟内多条规则命中时，**后执行者胜出**，
  并打一条 `info`：`同一分钟有多条定时规则命中隧道 X（规则 a/b），按 id 顺序执行`。
- **多条 `toggle` 允许并存，不做任何警告**（拍板 D7）。「工作日 / 周末两套窗口」、
  「每 30 分钟翻转一次」都是合法配置，服务端不拦、UI 也不提示。
- 推荐写法（仅文档建议，不做强制或提示）：窗口 = `on` + `off` 两条；`toggle` 适合
  「明确知道停机窗口会吞掉次数」的场景。

### 4.4 与人工操作、全局开关的关系

- **到点规则覆盖人工状态**：人工在 17:59 启用的隧道，18:00 的 `off` 规则仍会关掉它。
  这是定时的本意；UI「下次执行」常驻展示，避免「谁把它关了」变成悬案。
- **人工启停不会自动停用规则**：停用规则是独立动作，必须显式操作；否则一次临时禁用会把
  整周的定时悄悄废掉。
- **全局暂停**（`tunnel_schedule_enabled = 0`）只停调度器，不改变任何隧道当前状态，
  也不清 `next_run_at`；恢复时错过的执行不补（§4.2）。
- 客户端离线、隧道当前 `state = error`、SNI / UDP / 本机归属隧道：一律照常写 `enabled`。
  能不能真正转发由既有 supervisor 与健康检查决定，定时器不重复判定。
- 本机归属隧道（`kind = local`）的规则与管理面「启用 / 停用」按钮完全同权，没有额外限制。

### 4.5 失败与重试

一次执行分两步：**先 CAS 推进规则运行态，再改隧道**，同一事务提交（§5.3）。失败语义：

| 失败点 | 处理 |
| --- | --- |
| 事务 `SQLITE_BUSY` | 30ms 后重试，最多 3 次；仍失败则本轮放弃，规则保持到期 |
| 规则 CAS 未命中（被并发改 / 删） | 回滚，静默跳过；下一轮按最新规则重算 |
| 隧道已删除 | 级联删除规则，CAS 必然未命中；无需特判 |
| 动作非法 / 隧道行缺失（防御路径） | **不回滚、不重试**：标 `last_result = 'error'` 并把 `next_run_at` 滚动到未来，本次到期就此了结（否则每 30s 无限重试）；调度器补 `warn` + `frl_schedule_failed_total` |
| 其它 DB 错误 | `warn` + 内存退避 30s（同一规则不连打），`next_run_at` 不推进，恢复后重试 |
| 进程崩溃 | 事务未提交则不生效；已提交则重启后不会重复执行（`next_run_at` 已推进） |

`last_result` / `last_error` 是**展示用**：成功写 `ok` 并清空错误；失败尽量写入
`error` + 原因（DB 都写不进去时只能靠日志与 `frl_schedule_failed_total`）。失败不改变
「下一次」——下一次仍按 cron 计算，不做指数退避，因为隧道开关不是会持续失败的远端调用。

### 4.6 时钟与时区

- 一律用**墙上时钟**（`SystemTime`）解释 cron；调度循环的 sleep 用单调时钟，
  但每轮都重新读墙上时间，NTP 前跳会在下一轮立即触发，后跳则等到点。
- 时区只有进程本地时区一档（拍板 D2）。容器里默认 UTC，此时「每天 08:00」指 UTC 08:00；
  这与日志时间戳（同轮改为服务器本地时区）完全一致，运维对表只需要看日志时间。
- **夏令时**：只有服务器时区本身带 DST 时才可能出现「同一钟点出现两次」（中国时区没有）。
  `on` / `off` 幂等，重复执行无副作用；`toggle` 若写成区间任务可能翻两次——用户已知情
  并接受（D3 同理：跳过也只影响次数），不做隐式去重。

## 5. 执行架构

### 5.1 新模块 `crates/server/src/schedule.rs`

```rust
pub enum Action { On, Off, Toggle }

pub struct Rule {            // tunnel_schedules 行
    pub id: i64, pub tunnel_id: i64, pub action: Action,
    pub cron: String, pub enabled: bool,
    pub next_run_at: Option<i64>, pub last_run_at: Option<i64>,
    pub last_result: Option<String>, pub last_error: Option<String>,
}

pub struct Scheduler {
    store: Store,
    tunnels: Arc<Supervisor>,   // 只用于 notify_as
    cancel: CancellationToken,
    wake: Arc<Notify>,
}

pub struct Handle { wake: Arc<Notify>, /* 心跳、统计 */ }

impl Scheduler {
    pub fn new(store, tunnels, cancel) -> (Self, Handle);
    pub async fn start(self: Arc<Self>) -> Result<()>; // 首轮跳过错过的 + spawn 循环
    async fn tick(&self) -> Result<bool>;              // 返回「执行过至少一条」
    async fn fire(&self, rule: &Rule) -> Result<FireOutcome>;
}
```

`main.rs` 在 `tunnels.start().await?` 之后、`ready = true` 之前启动调度器。
**首轮不执行任何到期规则**（拍板 D3）：把所有 `enabled = 1 且 next_run_at <= now`
的规则直接重算 `next_run_at` 到未来——进程对外可服务时，状态就是重启前的状态，
错过的时间点不补。`AdminState` 增加 `schedule: schedule::Handle`，
管理面写完规则后调用 `wake.notify_one()`，CRUD 立即重排，不必等 30s 兜底。

### 5.2 store 接口（`store/schedules.rs`）

| 方法 | 作用 |
| --- | --- |
| `schedules()` / `schedules_for_tunnel(id)` | 列表（含运行态）；后者供 REST / UI |
| `schedule_by_id(id)` | 单条 |
| `add_schedule(spec, actor)` | 校验 + 计算 `next_run_at` + 插入（审计落 `audit_logs`） |
| `patch_schedule(id, patch, actor)` | 部分更新；cron / enabled 变化时重算 `next_run_at`（审计落 `audit_logs`） |
| `delete_schedule(id, actor)` | 删除（审计落 `audit_logs`；不影响隧道当前状态） |
| `next_due_schedule(now)` | 最早一条 `enabled = 1 AND next_run_at <= now` |
| `ms_until_next(now)` | 下一次到期还有多久（上限 30s 由调用方夹） |
| `advance_schedule(id, expected_next, next, result, error)` | 手动推进运行态（测试模拟到期用；生产路径走 `fire_schedule`） |
| `fire_schedule(rule_id)` | **一次到期执行的完整事务**（§5.3）：读到期规则 → CAS 推进 → 原子动作，返回 `Applied{enabled}` / `Skipped` |
| `set_tunnel_enabled_by_id(id, action)` | 原子应用动作，返回执行后的 `enabled` 与是否命中 |
| `skip_overdue(now)` | 把所有 `enabled = 1 且 next_run_at <= now` 的规则重算到未来（启动 / 恢复暂停时调用，**不执行动作**，拍板 D3）；返回跳过条数供日志 |

校验（与 REST / CLI 共用，只有这一份）：

- `action` 在三值内；`cron` 归一化后解析成功且能算出下一次；
- `note` 去首尾空白、字符数 ≤ 200；`enabled` 为布尔；
- 隧道存在；单隧道规则数 < 16；`(tunnel_id, cron, action)` 不重复；
- 非法分别映射 422 / 404 / 409（复用 `TunnelInvalid` / `TunnelConflict` 的映射方式）。

### 5.3 一次执行的完整步骤

```text
tx = begin()
rule = SELECT ... WHERE id = ? AND enabled = 1 AND next_run_at <= now   // 到期才取
next = next_occurrence(rule.cron, now)     // 事务内从规则自己的 cron 重算；60s 兜底
hit  = UPDATE ... SET next_run_at = next, last_run_at = now, last_result = 'ok'
       WHERE id = ? AND next_run_at = rule.next_run_at    // CAS，精确匹配本次到期时刻
if hit == 0: rollback; return Skipped      // 并发改过，交给下一轮
enabled = apply_action(rule.tunnel_id, rule.action)     // 0 行 = 隧道已删，回滚
tx.commit()                                 // 以上整体是 store::fire_schedule(rule_id)
tunnels.notify_as(&format!("scheduler:{}", rule.id))    // 毫秒级生效
audit(action = "tunnel.schedule", actor = "scheduler:<id>",
      target = "tunnel:<id>",
      detail = "rule=<id> cron=<...> action=<...> enabled=<0|1> scheduled_at=<occ>")
```

- **先 CAS 再改隧道**：反过来会出现「隧道被改了、规则却因为并发没推进」，下一次重复执行。
- 失败时事务整体回滚，规则保持到期，按 §4.5 退避。
- `scheduled_at` 进审计而不是单独加列：执行时刻与计划时刻的偏差一目了然。
- 执行只依赖 `tunnel_id`，不依赖隧道当前端口 / 名称；改名、改端口期间不会误伤。

### 5.4 唤醒与兜底

| 来源 | 延迟 |
| --- | --- |
| 规则到点 | sleep 到 `next_run_at`，误差 < 1s |
| 管理面 CRUD | `Handle::wake()` 立即重排 |
| CLI 改库（另一个进程） | 最多 30s（循环的兜底睡眠上限） |
| 系统时间前跳 | 下一轮（≤30s）触发 |

调度任务的心跳写进 `metrics`；外部看门狗每 60s 检查一次，超过 2 分钟没心跳就
`error!` 并按既有「accept 任务崩溃自愈」的思路重启调度任务（`frl_schedule_restarts_total`）。
不能只靠日志：调度器静默死掉的表现是「定时开关再也不生效」，没有报错。

### 5.5 并发与幂等

- 单进程单任务执行；`next_run_at` 的 CAS 保证即使误起两个进程，同一次到期也只有一个
  能把规则推进并应用动作（另一个 `hit == 0` 回滚）。
- `toggle` 的 SQL 是原子的；人工 PATCH 与定时器并发时，两者都成功、以提交顺序为准，
  审计里两条记录都在。
- 规则 CRUD 与执行可能并发：CRUD 写定义、执行写运行态，CAS 冲突时执行方放弃本轮，
  下一轮按新定义重算，不会把旧动作落到新规则上。

### 5.6 依赖与体积

| crate | 版本 | 用途 | 说明 |
| --- | --- | --- | --- |
| `croner` | 5.0.2 | 解析 cron、算下一次 | 默认 `chrono` 后端；支持 5 / 6 段、别名；本地时区直接用 `chrono::Local` |
| `chrono` | 0.4 | 时间类型与本地时区 | `clock` 默认开启；纯 Rust（本册之前已进 workspace：日志时间戳改本地时区时引入） |

两者只由 `crates/server` / `crates/service` 引用；不触碰 proto / transport / client。
（`chrono-tz` 因 D2 拍板不再引入。）

## 6. 管理面 API

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `GET` | `/api/tunnels/{id}/schedules` | 某隧道的规则 + 每条未来 3 次执行时间 |
| `POST` | `/api/tunnels/{id}/schedules` | 新建；body `{action, cron, enabled?, note?}` |
| `PATCH` | `/api/schedules/{id}` | 改 `cron` / `action` / `enabled` / `note`（不能改归属隧道） |
| `DELETE` | `/api/schedules/{id}` | 删除规则（不影响隧道当前状态） |
| `POST` | `/api/schedules/{id}/run` | 立即执行一次用于验证；**不推进** `next_run_at`、不改 `last_*` |

响应示例：

```json
{
  "items": [{
    "id": 7, "tunnel_id": 3, "action": "off", "cron": "0 18 * * *",
    "enabled": true, "note": "营业结束",
    "next_run_at": 1765888800000, "due": false,
    "last_run_at": 1765802400123, "last_result": "ok", "last_error": null,
    "next_runs": ["2026-12-16T18:00:00+08:00", "2026-12-17T18:00:00+08:00", "2026-12-18T18:00:00+08:00"]
  }]
}
```

- `GET /api/tunnels` 的每个条目增加汇总字段（一次查询全部规则后分组，不逐隧道查）：
  `schedule_count`（规则总数）、`schedule_enabled`（**启用且已排期**的规则数）、
  `schedule_next_at` 与 `schedule_next_action`（启用规则里最早的一条），
  UI 表格直接显示「2 条 · 下次 18:00 关」。
- 错误：cron / 永不触发 → `422`；不存在 → `404`；重复 → `409`；超过 16 条 → `422`。
- 写接口沿用现有鉴权、CSRF 与 `DefaultBodyLimit`；审计动作：
  `schedule.create` / `schedule.update` / `schedule.delete` / `schedule.run`。
- 全局暂停复用 `PATCH /api/settings`：`{"tunnel_schedule_enabled":"0"}`，
  在 `SETTING_KEYS` 与 `validate_setting_value` 中登记（只认 `0` / `1`；**默认 `0`**，拍板 D6）。
  写完唤醒调度器立即重排，不等 30s 兜底。
- **落地偏差**（2026-12-14）：响应另带 `next_runs_text`（服务器本地时区 `%m-%d %H:%M`
  短格式，UI 直接展示；与 D2「cron 按服务器时区解释」同一口径）；
  管理面写完规则调用 `Handle::wake()`，CRUD 立即生效。

## 7. CLI、配置与快照

```text
frl schedule list [--tunnel <client/name>]
frl schedule add --tunnel <client/name> --cron "0 8 * * *" --action on
                 [--note 早班开门] [--disabled]
frl schedule set <id> [--cron ...] [--action ...] [--note ...]
                 [--enable | --disable]
frl schedule rm <id>
frl schedule run <id>          # 立即执行一次（同 REST /run）
frl schedule pause | resume    # 全局开关，等价 frl setting set tunnel_schedule_enabled 0|1
```

- CLI 走**同一份 store 校验**，审计 actor 记 `cli`；不重复实现 cron 校验。
- 运行中的服务端最迟 30s 看到 CLI 的规则变更（§5.4）；管理面操作是即时的。
- `frl schedule list` 输出：ID、隧道、动作、cron、下次执行、上次结果、启用。
- 规则不进 `frl config export`（拍板 D4）；换机部署用 `frl schedule add` 重建。

## 8. 管理面 UI（SDUI）

只做 SDUI，不新增菜单页；规则是隧道的附属信息，入口放在隧道页：

1. **隧道表格**新增「定时」列：`2 条 · 下次 18:00 关`；无规则显示 `-`。
2. 行操作新增「定时」：打开抽屉，列出该隧道规则（动作、cron 人类可读描述、
   下次 / 上次、启用开关、编辑、删除），底部「新增规则」。
3. 新增 / 编辑表单：动作下拉（开 / 关 / 翻转）、cron 输入 + 常用预设
   （每天 08:00、每天 18:00、工作日 09:00、每分钟——最后一项目标是验证用）、
   备注、启用开关；输入变化后调
   `GET .../schedules` 的预览接口展示「接下来 3 次」，不等到保存才发现写错。
4. 页首在全局暂停时显示 `alert`：`定时任务已暂停（设置页可恢复）`；暂停开关本身放在
   **设置页**新增「定时任务」卡片（`select` 0/1），与其余设置项同一套 PATCH。
5. Playwright：新增规则 → 看到下次时间 → 停用规则 → 删除；暂停开关切换后隧道页提示出现。
   秒级规则留在 e2e 脚本里，浏览器用例不等待真实触发。

**落地偏差**（2026-12-14，均记录在 `pages/tunnel_schedules.rs` 头注释）：

- 「接下来 3 次」预览放在**列表列**（服务端按本地时区格式化），表单不做输入即预览——
  实时预览需要表达式级联取数，Budding 内核没有验证过的能力，不值得为它冒险。
- cron「常用预设」没做下拉联动，改为输入框 hint 给示例（`0 9 * * 1-5` 等）。
- 编辑规则用**对话框**从抽屉行按钮打开（嵌套图层只用一层；15.4 的教训是抽屉表单的
  onSuccess 链里再开图层会撞 15.2-2/3，行按钮开图层没有这条链，但 Playwright 未跑，
  首轮浏览器验收要重点看这里）。
- 抽屉列表用 `autoRefresh: 4s` 自刷新，写操作后最迟 4s 看到新列表；
  写链路一律 `refreshPage`（已验证原语），不依赖未验证的局部刷新动作。
- 页首暂停 `alert` 未做（列表抽屉副标题已提示「全局暂停在设置页」），够用且少一个状态源。

**旧 classic 页不加**：双轨期新功能只进 SDUI（16 册 §11 的既定策略）。若部署仍以
`classic` 为默认入口，需访问 `/sdui`，或按 16 册计划把默认入口切到 `sdui`（§12 D5）。

## 9. 观测

- **日志**：每次执行 `info`（规则、隧道、动作、`scheduled_at`、执行后 `enabled`）；
  失败 `warn`（含原因与退避）；启动时 `info` 打印跳过的到期规则数（D3：只重算、不执行）。
- **审计**：`tunnel.schedule`（定时触发，actor `scheduler:<id>`）与四个 CRUD / run 动作；
  审计里能回答「18:00 是谁关的」。
- **指标**：`frl_schedule_fired_total`、`frl_schedule_failed_total`、
  `frl_schedule_restarts_total`；`/metrics` 输出与现有计数器同格式。
- **UI**：规则的 `next_run_at` / `last_result` 就是主要观测面；概览页不新增卡片。

## 10. 测试

**单元（crates/server 内联）**

- cron：5 段 / 6 段 / 别名；非法段、越界、空串；永不触发（`0 0 30 2 *`）→ 拒绝；
  分钟边界与跨日 / 跨月的 `next_run_at` 计算（一律本地时区）。
- store：CRUD 校验、重复 409、单隧道 16 条上限、删除隧道级联、`enabled=false` 时
  `next_run_at` 为 NULL、改 cron / 启用后重算。
- 动作：`on` / `off` 幂等；`toggle` 两次回到原值；多条 `toggle` 并存合法（D7，无警告）；
  隧道不存在时 CAS 与动作均不生效。
- 门闩：运行期到点执行；启动时到期规则**不执行**、`next_run_at` 重算到未来（D3）；
  暂停期间不执行、恢复时同样跳过重算；多规则按
  `(next_run_at, id)` 顺序执行，后执行者胜出。
- bundle：**保持 v9**——`config export` / 导入 / 回滚用例不含规则，现有断言不变
  （回归确认规则 CRUD 不递增 `config_revision`、不产生新快照）。
- 调度器心跳：任务被取消 / 长时间无 tick 时看门狗能发现（用缩短的阈值测试）。

**e2e（`tests/e2e/schedule-e2e.sh`，端口按仓库约定用 18xxx / 19xxx）**

1. 建客户端 + 隧道（REST），加 6 段规则 `*/10 * * * * *` 动作 `off`；等待 ≤15s，
   校验 `/api/tunnels/{id}` 的 `enabled=false`、`state=stopped`、`/api/clients` 的
   隧道表已更新（用 `frl_clients_online` + 客户端日志「本地隧道表已更新」双条件）。
2. 再加 `*/10 * * * * *` 动作 `on`；等待 ≤15s 后 `enabled=true`、`state=running`，
   并用 `frl bench` 跑一次字节一致性（证明真的恢复转发，不只看状态）。
3. 人工禁用后等下一次 `on` 命中 → 被规则覆盖；审计出现 `scheduler:` 行。
4. 全局暂停 → 等一个周期状态不变；恢复 → 错过的规则**不执行**，`next_run_at` 重算指向未来。
5. 重启服务端且保留一条已到期规则 → 启动后**不执行**该规则，`next_run_at` 直接重算指向未来。
6. 删除隧道 → 规则级联消失；`config export` 含规则，导入新目录后规则恢复。

**门禁**：`cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings &&
cargo test --all`；当前基线 351 passed / 6 ignored，新增用例只增不减。

## 11. 实施顺序（每步独立可合入）

| 步 | 内容 | 可验收点 |
| --- | --- | --- |
| 1 | 迁移 0004 + `store/schedules.rs` + 依赖 + 单元测试 | `cargo test` 通过；规则可 CRUD、校验与 `next_run_at` 正确；尚无调度任务 |
| 2 | `schedule.rs` 调度任务 + `main.rs` 接线 + 心跳看门狗 + 审计 / 指标 | e2e 第 1、2 步：秒级规则真的能开关隧道 |
| 3 | REST API + `/api/tunnels` 汇总字段 + CLI | 管理面与 CLI 都能增删改查；`run` 可手动验证 |
| 4 | SDUI 隧道页「定时」+ 设置页暂停卡 + Playwright | 浏览器完成新增 → 停用 → 删除；暂停提示正确 |
| 5 | 文档回写（本册状态、`AGENTS.md` 索引、`next-steps.md`）+ 变更记录 | 文档与实现一致 |

每一步都跑全量门禁；第 2 步之后再跑 `tests/e2e/schedule-e2e.sh`，避免功能半成品进主线。
（原「bundle v10」一步因 D4 拍板取消。）

## 12. 待决策问题（2026-12-14 已拍板）

| # | 问题 | 方案与取舍 | 结果 |
| --- | --- | --- | --- |
| D1 | 是否开放 6 段（秒级）cron | 开放：验证不用等分钟边界；不开放：只能 5 段 | **开放**，UI 默认 5 段 |
| D2 | 时区粒度 | per-rule IANA / 仅本地 | **不做时区列，一律进程本地时区**；同轮把日志时间戳改为服务器本地时区，两处口径一致 |
| D3 | 停机 / 暂停期间错过的执行 | 只补一次 / 全补 / 不补 | **不补**：启动与恢复时把到期规则重算到未来，不执行动作 |
| D4 | 规则是否进 bundle 与回滚 | 进：导出完整、回滚精确；不进：灾备后规则丢失 | **不进**（bundle 保持 v9）；规则随库走，换机用 `frl schedule add` 重建 |
| D5 | UI 只做 SDUI 还是同步改 classic | 只做 SDUI：符合 16 册路线；同步改：双倍实现 | **只做 SDUI** |
| D6 | 全局暂停的键名与默认值 | `tunnel_schedule_enabled`（0/1）显式可审计 | **默认 `0`**：升级后定时默认不跑，设置页手动开启 |
| D7 | 是否允许多条 `toggle` | 允许 / 拒绝 | **允许，不警告**（文档仍建议窗口用 on/off 两条） |

## 13. 风险与对策

| 风险 | 影响 | 对策 |
| --- | --- | --- |
| 误配把生产端口关掉 / 不开 | 直接故障 | 下次执行常驻展示 + 预览 + 全局暂停 + 审计；推荐 `on`/`off` 成对 |
| 调度任务静默死亡 | 定时全失效且无报错 | 心跳 + 看门狗重启 + `frl_schedule_restarts_total`；每轮重算到期 |
| 与人工操作互相覆盖 | 状态反复 | 单条原子 SQL；两边都写审计；UI 明确「规则会覆盖人工」 |
| D3 不补导致停机后状态不对 | 停机窗口吞掉动作，隧道停 / 开在非预期状态 | 已明确接受（拍板结论）；下次到点自然纠正，`on`/`off` 幂等；UI 常驻「下次执行」 |
| DST 重复小时 | `toggle` 翻两次 | 仅服务器时区带 DST 时出现；不做隐式去重 |
| 灾备 / 换机不带规则 | bundle 恢复后规则不在新库 | 已拍板 D4 接受；规则随库文件走，换机用 `frl schedule add` 重建 |
| 升级后定时默认不跑（D6 默认 0） | 用户以为配了就生效 | 设置页卡片 + UI 首次提示；文档与发布说明写明 |

## 14. 验收口径

- wire、`PROTO_VER`、客户端二进制零改动；`cargo test --all` 351+ 通过且不低于基线。
- 秒级规则在 e2e 中 ≤15s 完成「关 → 开」，`frl bench` 字节一致；停机重启、全局暂停恢复
  都**不执行**错过的规则，`next_run_at` 重算指向未来。
- `config export/import` 与快照回滚**不含**规则定义（bundle 保持 v9，拍板 D4）；
  规则 CRUD 不递增 `config_revision`。

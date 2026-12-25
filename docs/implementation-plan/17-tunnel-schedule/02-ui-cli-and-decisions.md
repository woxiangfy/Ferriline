# 第六梯队设计 · 隧道定时开关（cron 规则） · 分册二：UI、CLI、测试与决策（§7–§14）

> 所属索引：[17-tunnel-schedule.md](../17-tunnel-schedule.md)（本分册收录 §7–§14）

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
- 已实现（2026-12-19）：`crates/server/src/commands/schedule.rs`；审计 actor 记 `cli`；改动最迟 30s 被运行中服务端调度器发现（急用走管理面）。

## 8. 管理面 UI（SDUI）

只做 SDUI，不新增菜单页；规则是隧道的附属信息，入口放在隧道页：

1. **隧道表格**新增「定时」列，单元格两行展示：第一行 `2 条`（有停用规则时 `2 条 · 启用 1`），
   第二行 `下次 12-15 18:00 关`（紧凑时间，不截断）；**全局暂停时第二行显示「全局暂停」**
   而不是下次时间（暂停期间 `next_run_at` 仍会滚动到未来，只显示下次时间会误导）；无规则显示 `-`。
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
  （**2026-12-24 已改**：全站取消 `autoRefresh`，规则表加「刷新」按钮并在写后 `parallel [invoke reload, refreshPage]`，见 `docs/changes/2026-12-24.md`。）
- 页首暂停 `alert` 未做（列表抽屉副标题已提示「全局暂停在设置页」），够用且少一个状态源。
- **定时列两行 + 全局暂停显式展示（2026-12-18）**：`/api/tunnels` 每条新增 `schedule_paused`
  布尔字段（该请求内统一读一次 `settings.tunnel_schedule_enabled`）；列宽 210 → 230，
  摘要拆成 `scheduleHead` / `scheduleNextText` 两行，时间改为紧凑格式 `fmtScheduleTime`
  （`MM-DD HH:MM`，非本年带年份、有秒带秒）避免完整 `toLocaleString` 被截断；全局暂停时
  第二行显示 warning 色「全局暂停」；「管理」抽屉的 `scheduleSummary` 同步带出「全局暂停」。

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

已实现（2026-12-19）：
1. 建客户端 + TCP 隧道，打开全局开关；加 6 段规则 `*/10 * * * * *` 动作 `off` → 等到
   `enabled=false`、客户端日志「本地隧道表已更新 tunnels=0」；停用该规则避免干扰后续步骤。
2. 加 `on` 规则 → 等到 `enabled=true`、`state=running`、客户端隧道表回到 1 条，并 `bench` 校验一致。
3. 人工禁用 → 下一次 `on` 命中覆盖；审计出现 `scheduler:<id>` 与 `tunnel.schedule`。
4. 全局暂停 → 到期规则只滚动 `next_run_at`，人工禁用后跨过一个周期仍为停用；恢复后立刻仍停用、
   `next_run_at` 不变（错过的执行不补），下一个正常到点照常触发。
5. 停用 `on` 规则后在服务端停服期间构造到期 `off` 规则 → 重启后不执行该规则、`next_run_at` 重算到未来。
6. `frl schedule` CLI：`add`（停用）/ `list --tunnel` / `set --enable` / `run` / `rm` / 重复规则被拒 /
   `pause` / `resume` 全流程，审计 `actor=cli`、`schedule.run`。
7. 删除隧道 → 规则级联消失；`config export` **不含规则**（拍板 D4）。

**门禁**：`cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings &&
cargo test --all`；当前基线以 `AGENTS.md` 为准（2026-12-19：496 passed / 6 ignored），新增用例只增不减。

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

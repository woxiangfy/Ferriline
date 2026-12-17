# 16 · 管理面改为 Schema 驱动（SDUI） · 分册三：入口切换与体验对齐（§17–§19）

> 所属索引：[16-ui-sdui.md](../16-ui-sdui.md)（本分册收录 §17–§19）

## 17. 默认入口切到 `sdui`（2026-12-14）

§11 补充决定的第二步——「P2 完成、旧页确认无误后再把默认值改成 `sdui`」——执行：P2 十页全部
落地并通过 Playwright 写操作链路验证，用户确认切换。

- `[admin] ui` 默认值改为 `sdui`（`config.rs` 默认值与字段注释、`frl.toml.example`），`/` 交给
  Schema 驱动外壳；
- 经典页保留可配（`ui = "classic"`）且 `/legacy` 直达入口在两种模式下都在——双轨开关不删，
  P3 删旧页时才固定为 `sdui`；
- 路由本来就按 `sdui_default` 布尔分发，无测试硬编码默认值，因此没有其它代码改动。

## 18. 体验对齐轮（2026-12-14）：弹窗化新建 + 接入码确认 + 补齐旧版能力

用户反馈三条：新增动作都应该是弹窗、客户端页「接入码」点击即换码很诡异、多数页面没对标
旧版。逐页对照经典页排查后本轮修掉以下差异（快照页的「差异 + 回滚」本轮拍板不做，
见 §16.5 之外的新欠账）。

### 18.1 落地的内容

| 页面 | 改动 |
| --- | --- |
| 客户端 | 新建从折叠卡改为**页头按钮 → 弹窗**；表单补齐旧版的「首次接入时限 / 凭据有效期」（缺省 0 = 不限）；「接入码」改名「**重新签发**」并加确认框（根因：服务端只存哈希，取码 = 轮换，直接点击就换码）；补「踢下线」「策略」（接入方式 / 隧道类型 / IP 白名单 / 目标白名单 / 并发流，全量 PUT）「详情」三个行操作 |
| 隧道 | 新建折叠卡 → 页头按钮 + 弹窗；行操作补「复制地址」（`copy` 动作，旧版地址旁的复制按钮） |
| 接入点 | 新建折叠卡 → 页头按钮 + 弹窗 |
| 连接日志 | 补「隧道」筛选下拉：选项取 `/api/tunnels`，选值写数据域 `tunnelFilter`，`reloadOn` 接受数组（本轮核实），`tunnel_id` 服务端下推 |

### 18.2 图层叠加与双层关闭（新核实的内核行为）

12. `parallel` = `Promise.all(actions.map(run))`（1.9.4 源码）。`close` 是**同步**动作，
    `parallel` 里多个 `close` 按数组顺序同步执行、全部完成后才轮到 Vue 卸载节点——
    所以 `parts::dismiss_layers(n)`（`close × n + refreshPage` 并发）能一次关多层。
    串行 `[close, close, refresh]` 会被第一层关闭截断（15.2-2 的机制）。
13. 图层可以叠（`layerStack.push`）：「新建客户端 → 创建成功 → 接入码弹窗」就是弹窗上叠
    弹窗；`close` 不带 `layerId` 时关栈顶，栈空时 no-op，多关无害。§15.4「接入码流程
    无解」的结论由此推翻：当年只试了「先关再开」（串行，死）与「单层内换内容」
    （`assign` 不可见，死），没试「先开再关」。
14. `source.reloadOn` 接受字符串**或数组**。

### 18.3 客户端策略的 PUT 是整体替换语义

`ClientPolicy` 带 `#[serde(default)]`：PUT 缺的字段按空值落库（空 = 不限制 = 放宽）。
内核 api 模式只发 dirty values（16.2-9），会让没动过的白名单被静默清空——所以策略表单
必须走事件模式、`data: "${values}"` 全量上送。配套 additive：`client_policy::normalize_form_json`
把表单直出的形状（逗号分隔字符串名单、字符串数字）归一成经典界面的形状（数组 + 数字），
对经典界面恒等；单测锁定两个方向的形状。

### 18.4 拍板与欠账

- 客户端「详情」（该客户端的隧道）：**不给 `/api/tunnels` 加 `client_id` 参数**——抽屉里给
  全量隧道表，用「客户端」列表头漏斗筛（列筛选是既有内核能力）。
- 配置快照页的「查看差异 + 回滚」：本轮不做（需要服务端 diff fragment 端点，工作量另评）。
  → 已在下一轮补齐（18 册 §4：`GET /api/config/snapshots/{revision}/diff`）。
- 连接日志 / 审计的**文本搜索框**未做（需要 additive 的 `q` 参数或前端过滤表达式，低价值缓办）。
  → 下一轮用 `query-table` 本地关键字补上（18 册 §2）。

### 18.5 验证

- `cargo fmt --check` / `clippy --all-targets -D warnings` / `cargo test --all` 全绿
  （**403 passed / 6 ignored**）。新增单测：新建弹窗结构（三页）、接入码确认链回归锚、
  踢下线链、策略表单全量上送、详情抽屉列筛选、`dismiss_layers` 层数（1/2）、
  `normalize_form_json` 两个方向、日志页隧道筛选与 reloadOn 数组。
- **Playwright 未跑**（e2e 需要起临时服务端，按仓库约定先征得同意）；§18.2 的双层关闭
  是读内核源码得出的结论，未经浏览器实测——e2e 跑「新建客户端 → 接入码弹窗 → 完成」
  全链路时必须覆盖。

### 18.6 复审补记（发版前自查，两处修正 + e2e 适配）

- **策略初值改走节点级 `data`**：内核 `Form` 组件对 `initialValues` 做**原始值**的
  `typeof == 'object'` 检查，字符串表达式 `"${policy}"` 会被直接跳过（读 1.9.4 源码
  核实：`initialValues&&typeof==object&&Object.assign(e, expr.value(...))`）；而
  `schema.data` 是先 `expr.value` 再判对象。`node.rs` 补 `data()` 构造件，策略表单
  从 `initialValues` 改为 `data("${policy}")`。
- **`max_streams` 字段统一用 `number` 渲染器**（0–65535，0 = 沿用全局），不再用
  `input-text` + `type: number` 的拼凑写法。
- **`tests/ui/sdui.spec.ts` 跟新交互**：客户端「创建并生成接入码」、接入点
  「添加并监听」、三处新建入口改页头按钮定位；新增两条断言——「完成」后双层
  图层清空（`toHaveCount(0)`）、重新签发确认框取消后零 `/enroll` 请求（问题 2 的
  浏览器级回归锚）。
- e2e 由 CI `workflow_dispatch` 跑（含 Playwright UI 冒烟与 9 个专项场景），本地不再
  起临时服务端。

> 续作见 [18-ui-interaction-alignment.md](../18-ui-interaction-alignment.md)：同一轮用户反馈的
> 另一半（主题、外壳、页头动作、行操作抽屉、列表筛选、表格列宽、表单初值与常显说明、快照差异与回滚）。

## 19. P3 收尾：删除经典页与 `classic` 分支（2026-12-17）

新版 SDUI 已稳定，按用户拍板的「旧版不再需要，直接删除」执行 P3：

- **删除**：`crates/server/src/ui/index.html`（旧单文件页，约 3090 行）、`/legacy` 与 `/sdui`
  入口、`SHELL_HTML` / `render_shell` / `legacy_page` / `entry_page` 分发、`AdminState` 的
  `shell` 与 `sdui_default`；`[admin] ui` 保留但只接受 `sdui`（写 `classic` 或其它值启动即报错，
  避免既有配置因 `deny_unknown_fields` 只看到含糊的「未知字段」）。
- **登录页迁到 SDUI**：旧页原先还承担登录表单（外壳 401 时跳 `/legacy?next=1`）。现由
  免鉴权的 `GET /api/ui/login` 下发登录页 Schema（`pages/login.rs`：用户名 / 口令 + 表单，
  `POST /api/auth/login`，`onSuccess` 走宿主动作 `frl:reload` 整页重载），外壳发现 401 时
  原地 embed 它；退出登录改为清会话后回入口重载。错误文案来自服务端 `message`（未配置
  `errorMessage`，交给请求适配器透出）。
- **占位页清理**：九页均已迁移，删除 `pages/placeholder.rs`、`page_schema` 的 `placeholder`
  分支与 `PageMeta.migrated` 字段；`routes::PAGES` 即完整菜单。
- **测试**：删除 `tests/ui/ui.spec.ts`（经典页专用）；`tests/ui/sdui.spec.ts` 改用登录页
  登录（helper 统一 12 处），移除 `/legacy` 深链与 `#sdui-btn` 断言，`frl.toml` 测试配置
  去掉 `ui = "sdui"` 以覆盖默认值。新增单测：`config::tests::classic_ui_is_rejected_with_a_clear_hint`、
  `pages::login::tests::login_schema_is_a_form_posting_to_login_endpoint`。
- **文档**：`AGENTS.md`、`README.md`、`frl.toml.example`、`docs/implementation-plan.md`、
  `docs/full-review.md`（移除已关闭的 B7）与 16 册状态头同步。
- **复审修正**：`tests/ui/sdui.spec.ts` 的登录输入改按 label 定位（Budding 的 `testId`
  落在 `VTextField` 根包装上，不是 `<input>`，`getByTestId` 无法 `.fill()`）；
  `tests/ui/playwright.config.ts` 的 `baseURL` 与端口环境变量对齐 `sdui.spec.ts`
  （`FRL_UI_SDUI_PORT` / `18088`）；活跃架构文档里仍把旧页 `ui/index.html` 当现状的
  三处描述改为 SDUI 外壳；`next-steps.md` 测试基线 458 → 460。
- **未做（与设计稿的差值）**：设计稿 §6 / §P3 还包含「路由从 hash 切到 history + 服务端
  回退」，本轮只做删除旧页与登录页迁移；外壳仍是 `routerMode: "hash"`（深链 `#/x`），
  history 切换未实施、另议。

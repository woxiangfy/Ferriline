# 18 · 管理面交互对齐轮（二）：主题、外壳、表格可读性与表单说明 · 分册三：第 6–8 轮与 Budding 升级（§10–§22）

> 所属索引：[18-ui-interaction-alignment.md](../18-ui-interaction-alignment.md)（本分册收录 §10–§22）

## 10. 第六轮：列表页去掉外层 card（2026-12-15 晚）

用户反馈：页面的表格外面都套了一层 card，多出一圈边框；表格本身有 `title` 字段，
直接用即可。

### 10.1 做法

- 六个列表页（客户端 / 隧道 / 接入点 / 连接日志 / 审计 / 配置快照）去掉 `card` 包裹，
  标题改走 `query-table` 自带的 `.prop("title", ...)`；卡片原来的 `subtitle` 摘要挪到
  表格工具栏（`muted` 文本），较长的口径说明（入/出方向、明文不入审计）挪到表格上方一行。
- 页头不再挂任何动作（新建/刷新本来就在表格工具栏里），工具栏顺序固定为
  「摘要文字 → 刷新 → 新建」；单测同步锚定这个顺序。
- **总览页保留 card**：那两张表与「管理接入点 / 全部审计」链接共同组成一张内容卡，
  且用的是 plain `table`（没有 title 字段），不属于「给表格套壳」的场景。

### 10.2 内核对齐（这一轮新核实）

- `query-table` 的 head 是 `[title][toolbar]`：`title` 是 `flex:auto`，会吃掉剩余宽度，
  工具栏只剩收缩后的宽度（实测 1440 宽下约 150px）——**别把长摘要塞进工具栏**，
  会把按钮挤成两行；摘要短（`0 在线 / 1 总计`、`1 / 1 监听中`、`最近 N 条`）没问题。
- `exportable` 生成的「导出 CSV」不在 head 里，而在表格自带的 `bud-table-toolbar`
  （表格上方独立一行，右对齐）——这是内核行为，经典页同样如此。
- `query-table` 没有 `subtitle`，卡片 slogan 类文案要么进 title、要么放表格上方。

### 10.3 验证

- 浏览器逐页截图（1440×900）：六页 DOM 里已无 `.v-card`（`hasVCard: false`），
  标题 / 摘要 / 刷新 / 新建在同一行，页头无多余动作。
- `cargo test --all`：**418 passed / 6 ignored**（页面 Schema 单测 49 passed）；
  `npx playwright test`：**14 passed**。

**后续调整（2026-12-18）**：顶栏路由 meta 已有页面标题 / 副标题，页内 `query-table.title`
全部移除（客户端 / 隧道 / 接入点 / 连接日志 / 审计 / 配置快照 / API 令牌）；页头静态口径
说明与警示从列表页移除（审计明文说明、连接日志节流口径、快照两条说明、接入点 / API 令牌 /
安全策略 / 设置页说明），必要的操作后果收进弹窗、抽屉或字段 hint；`exportable` 的
`.bud-table-toolbar` 导出行由外壳 CSS 收起，审计 / 连接日志页在 `query-table` 工具栏加
「导出 CSV」按钮（`parts::export_button` → 宿主动作 `frl:exportCsv` 触发内核原按钮）。
（2026-12-19 起工具栏的统计摘要也已全部移除，只留「刷新 · 导出 CSV / 新建」，见 §19。）

## 11. 第七轮：隧道页列内修改入口（2026-12-15）

用户逐条反馈的六处，全部落在 Schema 层与壳子 helper，没有动 REST 语义
（`PATCH /api/tunnels/{id}` 的部分更新语义天然支持「字段分入口维护」）。

| # | 要求 | 落地 |
| --- | --- | --- |
| 1 | 「来源限制」列用简单的话描述规则，旁边给修改按钮；编辑隧道不再设置这类信息 | 列摘要换成 `tunnelPolicyBrief`（`IP白名单 2 条 · 国家黑名单 2 条` 的条数口径，悬停看全文），旁边「修改」按钮打开 600 宽抽屉：IP 三态 + 国家三态 + 拒绝入表（原编辑表单的三态字段整体迁过来，`dataExp` 初值与 `submitData` 折算不变）；「管理 → 编辑」抽屉只剩名称 / 端口 / 目标 / SNI 只读 / 限额 / 启停 |
| 2 | 新增「定时」列，摘要 + 修改按钮；操作列的「定时」按钮取消 | 新列在「来源限制」之后：`scheduleSummary` 摘要（`1 条 · 下次 …`）+「修改」按钮打开原 80% 抽屉；名称列里的定时摘要副行同步删除（一处信息只放一处）；行操作回到「连接 / 管理」两个 |
| 3 | 「连接」弹窗里的表格不套 card，用 query-table 固定头尾 | 「最近连接」抽屉正文直接是 `query-table`（`fillHeight` 内核默认开），卡片壳去掉；`autoRefresh` 保留在表格节点的 `source` 上（`refreshPage` 不重拉抽屉 source，见 §8.1） |
| 4 | 状态列的「目标 未知」是什么，全是这条 | `unknown` 是健康判定的默认态（客户端零流量时判定不了目标），展示出来只有噪音——`tunnelHint` 改为只在 `up` / `down` 时显示「目标 可达 / 不可达」，未知不占行 |
| 5 | 整个表格用 query-table，底部「定时 1 条 · 启用 0」这类文字不要 | 定时摘要从名称列副行移除（并入第 2 条的专用列）；「定时规则」抽屉里的规则表也去掉 card，改 `query-table`，新增规则进表格工具栏 |
| 6 | 新建弹窗去掉来源 IP / 国家 / 拒绝入表 | 三组字段从新建表单删除；后端缺省即「不启用」与「跟随全局」（`POST /api/tunnels` 的 `unwrap_or("")` / `unwrap_or(-1)`），要配置时用「来源限制」列的修改按钮 |

### 11.1 实现要点

- **列单元格里的按钮**：`columns[].body` 只收一个节点，摘要 + 按钮用横向 `flex`
  （`gap: 4` + `align: center` + **`wrap: false`**）排；不关 wrap 的话摘要截断后
  「修改」会折到第二行（浏览器截图实测）。两个按钮给 `testId`
  （`tunnels-policy-edit` / `tunnels-schedule-edit`），Playwright 按行 scope 定位，
  不依赖「修改」这个重名文案。
- **三态编辑抽屉**是原编辑表单字段的整体搬迁：`data: "${record}"` + `dataExp`
  派生四键 + `submitData` 折算四列 + `dismiss()` 收尾（独立抽屉不叠层，只关一层），
  18 册 §9 的初值结论原样适用——抽屉打开时 `record` 已就位，`data` 字符串表达式可深层求值。
- **限额信息没有丢**：`tunnelPolicy` 原来把限速 / 并发 / PROXY 混在来源限制摘要里，
  拆成 `tunnelPolicyBrief`（列 + 管理抽屉）与 `tunnelLimits`（管理抽屉「限额」行）；
  `tunnelPolicy` 与 `briefList` 在壳子里已无人引用，直接删除（经典页 `index.html`
  有自己的副本，不受影响）。
- **临时库验证辅助**：手动截图脚本放 `%TEMP%`（零污染原则），数据用 REST 造
  （建客户端 → 建隧道带名单 → 加定时规则）。

### 11.2 验证

- **门禁**：`cargo fmt --all -- --check` / `cargo clippy --all-targets -- -D warnings` 全绿；
  `cargo test --all` = **419 passed / 6 ignored**（server 278，新增
  `policy_and_schedule_columns_have_inline_edit_buttons` 一条：锚定两列的修改按钮与
  名称列不再有定时副行；`rule_editor_is_three_state_with_one_country_input` /
  `log_denied_select_is_three_state` 改锚「来源限制」修改抽屉）。
- **Playwright**（`tests/ui/sdui.spec.ts`）：14 passed——隧道写操作用例改为
  「新建（无来源字段）→ 编辑（改名 + 断言没有来源字段）→ 来源限制列修改抽屉三态落库 +
  回显 + 不改保存不清空 → 定时列修改抽屉 80% 宽 + 工具栏新增规则弹窗」。
- **浏览器截图**（临时实例 18098，两条隧道 + 一条定时规则）：主表两列摘要 +
  修改按钮同行；状态列无「目标 未知」；「最近连接」「定时规则」抽屉均无 card 边框、
  新增规则按钮在工具栏右上。

## 12. 第八轮：客户端页列内入口 + 设置页竖向标签（2026-12-15）

| # | 要求 | 落地 |
| --- | --- | --- |
| 1 | 「隧道」列显示数量，点击弹出该客户端所有隧道；操作列的「隧道」按钮取消 | 数量按钮（`variant: text`）即入口，打开原 760 宽抽屉；抽屉里用壳子 helper `clientTunnels(items, record)` 本地过滤（`/api/tunnels` 没有 client_id 查询参数，拍板不加），客户端列随之省去 |
| 2 | 点名称弹窗改名称与备注；「管理」抽屉去掉「编辑」 | 名称列对普通客户端渲染成可点击名称（内置归属仍是纯文本），打开 480 宽 `dialog`（原编辑抽屉整体改弹窗，`data: "${record}"` 初值与 `taken` / `original` 判重字段照旧）；管理抽屉操作区只剩策略 / 重新签发 / 踢下线 / 停用 / 启用 / 删除 |
| 3 | 设置页改竖向标签（同安全策略页） | 六段 `tabs`（`direction: vertical`，条目是节点级 `items: {key,label,body}`）：公网与端口 / 日志与 UDP / 数据面 / 定时任务 / 管理面 / 修改口令，卡片 `testId` 不变（Playwright 按标签切页后定位） |
| 4 | 左侧菜单加图标 | 路由表条目本来就有 `icon` 字段（即上游的配置属性），1.9.4 内核菜单渲染端到端支持——实测已在显示；若旧实例看不到，升级二进制即可 |

### 12.1 实现要点与内核坑（本轮实测）

- **抽屉里带表头筛选（`filterable` / `searchable` 列）会让图层的 Esc 关闭失效**——
  主内容 inert、对话框正常渲染，但按 Esc 毫无反应，只能点右上 ×。用路由拦截逐因素
  隔离实测（任意组合去掉 filterable / searchable / data / card）确认：只要
  `filterable` 或 `searchable` 任一存在即复现，两者都无则 Esc 正常；`props.data`
  预填与 card 壳都不是诱因。受影响的「客户端隧道」抽屉当时临时改为 helper 本地过滤，
  不再带筛选列；其余抽屉（最近连接、定时规则、编辑弹窗）本就无筛选列，不受影响。
  （**1.9.5 已修复**，筛选列已加回，见 §13。）
- **表格节点自带 `source` 时，`items` 表达式会被 source 数据覆盖**——「父节点
  （page / card）挂 source、子表格用 `items: 表达式`」才走得通（页面本来就是这
  个结构）。想对 source 数据做本地过滤时，把 source 挂在 card 上、过滤写在表格
  的 `items` 表达式里。（1.9.5 把该语义固化为诊断 `SOURCE_ITEMS_IGNORED`，同节点
  写法会被 lint 拦截。）
- **单元格按钮的动作必须走 `onEvent` 链**：节点级 `action` 也能打开图层（渲染无差
  异）。当时误判「节点级 action 打开的图层 Esc 关不掉」，1.9.5 复测定案为误报
  （两条路径同一动作引擎，见 §13）；当时失败的真正原因就是本条第一个坑（抽屉里
  带筛选列）。列内按钮仍统一 `row_button` 或 `.on("click", {"actions": [...]})`，
  与行操作按钮保持一致。
- 标签页条目是 `items`（节点级），不在 `body` 里——整树遍历（`find_by_id` 式）
  才能找到里面的卡片；`collect_test_ids` 不遍历 `items`，标签页内 testId 不参与
  页级唯一性校验。

### 12.2 验证

- **门禁**：fmt / clippy 全绿；`cargo test --all` = **421 passed / 6 ignored**
  （server 280，客户端页新增「隧道数量即入口」「名称列即编辑入口」两条，设置页
  `form_order_matches_the_settings_nav` 改断言标签页顺序）。
- **Playwright**：14 passed——客户端写操作改为「点名称弹窗改名 → 隧道数量抽屉
  （Esc 可关）」，设置页写操作先切「日志与 UDP」「修改口令」标签再操作卡片。
- **浏览器实测**（临时实例 18097，两台客户端 + 一条隧道）：数量抽屉按行过滤正确
  （probe-client 空态「还没有任何隧道」、服务端自身 1 条）、Esc 全部可关；编辑
  弹窗 Esc 可关；设置页六段竖向标签渲染正常。

## 13. 上游 1.9.5 升级：图层问题定案（2026-12-15）

上游对 §12.1 反馈的三个图层问题的结论随 1.9.5 发布，本仓库完成升级与回归。

| # | 上游结论 | 本仓库动作 | 1.9.5 实测 |
| --- | --- | --- | --- |
| 1 | 抽屉内筛选列 Esc 失效：表头筛选键盘事件隔离误用全量拦截（`keydown.stop`），图层 Esc 监听挂在 window 冒泡阶段，初始焦点落在表头按钮时 Esc 被吞——已修复 | 「客户端隧道」抽屉把协议 / 状态 `filterable` 与隧道名 `searchable` 加回（§12 临时去掉的），Schema 其余不动 | 带筛选列 + helper 过滤的抽屉 Esc 可关 ✅ |
| 2 | 同节点 `source` + `items` 是既定合流语义（setData > source > items），1.9.5 加 error 级诊断 `SOURCE_ITEMS_IGNORED` | 「定时规则」「最近连接」两个表格把冗余的 `items: "${items}"` 去掉（source 同节点时本就被忽略）；「客户端隧道」抽屉维持推荐结构（source 挂 card、items 挂表格） | 单测锚定三处：同节点不再带 items ✅ |
| 3 | 静态分析两条触发路径（节点级 `action` 与 `onEvent` 链）走同一动作引擎，要求提供复现 + `inspectLayers()` | **定案为误报**：1.9.5 上「节点级 `action` + 纯文本抽屉」Esc 正常关闭（opened=1 / afterEsc=0），与上游分析一致——当时的「复现」其实是一次改动里同时碰了两个因素（节点级 action **和** 抽屉里的筛选列），问题 3 场景从未独立成立过 | `inspectLayers()`（挂载元素 `__vue_app__._context.config.globalProperties.$budding`）在图层打开时报告栈里恰好一层（`layer-1, kind: drawer`）✅ |

### 13.1 升级内容

- `assets/ui-vendor/1.9.4/` → `1.9.5/`（8 文件 + `SHA256SUMS`，取包
  `/download/budding-web-1.9.5.zip`，4 381 352 B；`budding.js` 1 119 997 → 1 120 823 B，
  图标子集 json 有更新）；`admin::ui::VENDOR_VERSION` 同步；echarts Pack 与 1.9.4 逐字节相同。
- 问题 3 的 `inspectLayers` 挂载点备忘：实例不在 `window.BuddingSDK` 上，在
  `document.getElementById("root").__vue_app__._context.config.globalProperties.$budding`。

### 13.2 验证

- 门禁全绿：fmt / clippy / `cargo test --all` **421 passed / 6 ignored**；
  `npx playwright test` **14 passed**。
- 浏览器实测（临时实例 18097，1.9.5）：带筛选列的隧道抽屉 / 节点级 action 纯文本
  抽屉 / 名称编辑弹窗三个场景 Esc 全部可关；图层打开时 `inspectLayers()` 报告单层。

## 14. 上游 1.9.5 重建：`flex` 等容器新增 `noMargin`（2026-12-16）

上游未升版本号，重建了 1.9.5 交付包（清单 `builtAt = 2026-12-15T22:03:32.397Z`）：
`flex` / `row` / `card` / `grid` / `alert` / `redirect` / `tabs` / `collapse` / `steps`
新增布尔属性 `noMargin`（默认 `false`），开启后根元素不再带 `mb-4`；`flex` 源码由
固定 `mb-4` 改为 `noMargin === true ? [] : ['mb-4']`。内核契约以 `/catalog.json` 为准。

### 14.1 同步内容

- `assets/ui-vendor/1.9.5/`：替换重建后的 `budding.js`（1 120 823 → 1 121 360 B，
  sha256 `851745d1…`）与 `budding.css`（仅 Vue scope id 哈希重排，规则逐字节等价）；
  其余 6 个文件（图标子集 css/woff2/json、echarts Pack 与清单、README）不变；
  `SHA256SUMS` 重算。取包 `/download/budding-web-1.9.5.zip`（4 381 889 B）。
- 表格单元格里的 Flex 去掉 `style.marginBottom: "0"` 绕过，统一改 `.prop("noMargin", true)`：
  `parts.rs` 的 `stack` / `stack_w` / `row_actions` 与 `pages/tunnels.rs` 的 `cell_with_edit`；
  保留 `stack_w` 原有的 `maxWidth` / `overflow` 样式。
- 单测改断言 `props.noMargin === true` 且不再带 `style.marginBottom`
  （`parts::tests::cell_stacks_clear_flex_bottom_margin`、`tunnels::tests::policy_and_schedule_columns_have_inline_edit_buttons`）。
- 未改接口、迁移、页面结构或 `VENDOR_VERSION`（上游未升版本号；目录与常量仍为 `1.9.5`）。

### 14.2 验证

- `sha256sum -c assets/ui-vendor/1.9.5/SHA256SUMS` 全部 OK。
- 门禁见 `docs/changes/2026-12-16.md`；未新起本地服务 / 浏览器（按项目约定）。

## 15. 更正：定时规则新增失败改走 `props.initialValues`（2026-12-16）

用户复测「新增定时规则」仍报「创建失败：表达式无法解析、永远不会触发、备注过长或该隧道已有同样的规则」。
按表单默认值提交链路复核并做隔离实测（Budding 1.9.5）：

- 现象只在动作保持默认「关」、填合法 cron 点创建时出现；改成「开」则成功——因为下拉
  只有发生 change 才会把 `action` 写进表单 `values`；默认「关」时 `values` 里没有 `action`，
  请求体缺必填字段，后端返回 422，界面只能显示静态 `errorMessage`。
- 1.9.5 的 Form（api 模式）提交的 `values` 只含「已写入初值或被用户改动」的字段；
  节点级 `data` 只并入作用域，不进入 `values`（上一版把 `{action:"off",enabled:true}`
  挂在 `data` 上，故单测过而运行仍失败）。只有表单组件的字面量对象 `props.initialValues`
  会被 Form 读入 `values`。
- 修复：`pages/tunnel_schedules.rs` 的新增规则表单改 `.prop("initialValues", { "action": "off", "enabled": true })`；
  单测 `rule_form_posts_to_the_tunnel_scope` 断言 `props.initialValues` 且节点无 `data`。
  编辑规则仍保留 `.data("${record}")`（`initialValues` 不接受字符串表达式）。
- 未改后端接口、迁移与页面结构。

## 16. 隧道页错误提示透出服务端真实原因（2026-12-16）

用户截图：新建域名隧道（server-self / u9web / 127.0.0.1:80 / 公网端口 42782 /
u9-app.jclm.net / 两者都接受）只弹出「创建失败：客户端不允许该协议、隧道数已达上限、
端口越界、域名隧道没填域名或协议非法」，无法判断到底哪一条不满足。

- 根因：SDUI 内核默认请求适配器在非 2xx 时只抛 `HTTP <status>`，服务端
  `{code, message}` 被丢弃；表单写了静态 `errorMessage`，界面只能展示这段猜谜式文案。
  按默认端口区间 10000–20000，42782 会命中「对外端口 42782 不在允许区间 10000-20000 内」。
- 修复：`crates/server/src/ui/shell.html` 的 `embed` 传入 `platform.request` 自定义适配器，
  保持默认请求语义（GET 合并查询串、非 GET 发 JSON、204 返回 null），失败时解析服务端
  `message` 抛成 `Error.message`（`${` 拆开避免二次模板求值）。
- 页面：`crates/server/src/admin/ui/pages/tunnels.rs` 的创建 / 编辑 / 来源限制三张表单
  去掉静态 `errorMessage`，改由内核缺省分支展示 `e.message`；公网端口提示补默认区间
  （10000–20000，取自 `allocator` 常量）。其余页面仍保留静态文案，待后续逐页收敛。
- 验证：见 `docs/changes/2026-12-16.md`（门禁 + `node --check` 校验外壳脚本）。

## 17. 上游 1.9.6 升级：图层 `persistent` 与资源防缓存（2026-12-17）

### 17.1 同步内容

- `assets/ui-vendor/1.9.5/` → `1.9.6/`：8 个用得到的文件 + 重算 `SHA256SUMS`。
  取包 `/download/budding-web-1.9.6.zip`（4 410 413 B，`builtAt = 2026-12-17T05:47:59.008Z`）；
  `budding.js` 1 121 360 → 1 140 451 B，`budding.css` 592 995 → 602 428 B，图标子集 json 有更新，
  echarts Pack / 图标字体与 1.9.5 逐字节相同。`admin::ui::VENDOR_VERSION` 改为 `1.9.6`，
  `include_bytes!` 与图标清单断言路径同步。
- 1.9.6 新增图层动作属性 **`persistent`**（`props.persistent: true`，点击遮罩 / 按 Esc 不关闭，
  只抖动提示；关闭按钮与 `close` 动作仍可用；旧的 `closeOnOutside` / `closeOnMask` / `closeOnEsc` 已弃用）。

### 17.2 落地

- **`persistent`**：`parts::layer` 让所有 `dialog`（新建 / 编辑客户端、新建隧道、新增接入点、
  预设切换、定时规则新增 / 编辑、一次性接入码弹窗）默认带 `persistent: true`；新增
  `parts::persistent(layer)`，包在 4 个表单编辑抽屉上（客户端策略、编辑隧道、来源限制、
  编辑接入点）。只读 / 管理抽屉（管理客户端 / 管理隧道 / 客户端隧道 / 定时规则 /
  最近连接 / 回滚差异预览）保持可点遮罩或 Esc 关闭。单测 `every_form_layer_is_persistent`
  遍历九页 Schema：弹窗必须常驻、正文含 `form` 的抽屉必须常驻，并钉住两类抽屉数量。
- **资源引用版本号**：`shell.html` 对 `budding.js` / `budding.css` / `budding-icons.css` /
  `packs/echarts.mjs` 的统一引用改为带 `?v=__FRL_VENDOR_VERSION__`，由
  `render_sdui_shell` 注入 `VENDOR_VERSION`；`budding.css` 通过 `embed` 的 `css` 选项
  显式传版本化地址（内核默认按脚本目录自动加载，不带查询串，会命中旧版本 `immutable` 缓存）。
  图标字体由图标 CSS 内部相对路径引用、无法带查询串，`/ui/vendor/*.woff2` 改 `no-cache`
  （ETag 含版本号，换版本必重新拉取）。单测 `sdui_shell_vendor_refs_are_versioned` 断言
  外壳里每一处 `/ui/vendor/` 引用都带当前版本号且无残留占位符。

### 17.3 验证

- `cargo fmt --all -- --check` / `cargo clippy --all-targets -- -D warnings` / `cargo test --all`
  （数字见 `docs/changes/2026-12-17.md`）；`sha256sum -c assets/ui-vendor/1.9.6/SHA256SUMS` 全 OK；
  外壳内联脚本经 `new Function` 语法校验通过。
- 浏览器级交互（含常驻图层点击遮罩 / Esc 不关闭）由 CI 的 UI 冒烟与 E2E 场景覆盖（见当日变更记录）。

### 17.4 1.9.6 图层壳（`VLayerOverlay`）带来的两处行为变化

1.9.6 的图层不再走 `TransitionGroup` 直接渲染 `.bud-layer-mask`，而是换成 Vuetify
`VOverlay` 承载（`VLayerOverlay`，`transition: bud-layer-shell`）。两处差异会影响 Schema
与用例：

- **百分数宽度失效**：`VOverlay` 的 `.v-overlay__content` 按内容收缩，抽屉卡片的
  `width: "80%"` 退化成 `auto`（实测 1280 视口下只有 456px），`maxWidth: 86vw` 也不会
  反向撑开。修复：`parts::drawer_pct` 改下发 `"{percent}vw"`（如 `80vw`）；`tunnel_schedules`
  与 `tunnels` 的单测同步断言 `80vw`。其余抽屉用数字像素宽（`i4()` 补 `px`），不依赖父级宽度。
- **离场图层在 DOM 里多留最多 300ms**：`VLayerOverlay` 用 `leaving` 标记让关闭的图层先播
  离场动画，`onAfterLeave` 或 300ms 兜底定时器才从渲染列表移除（`pointer-events: none`，
  不影响点击）。用例里连续弹两个确认框时不能再按裸 `getByRole("alertdialog")` 取唯一元素
  （会同时匹配到正在离场的上一个），改用带标题的 `getByRole("alertdialog", { name })`；
  断言"图层已关"仍用 `toHaveCount(0)`（Playwright 会等到 DOM 摘除）。`sdui.spec.ts`
  接入点写操作用例已按此修正。

### 17.5 上游同版本热修（1.9.6，`builtAt 2026-12-17T07:38:26Z`）

用户反馈百分数宽度回归后，上游未发新版、直接热修了 1.9.6 产物（`budding-web-1.9.6.zip`
4 410 858 B）。逐文件比对仅两处变化：`budding.js`（+350 B）把 `VLayerOverlay` 的
`content-props` 从「左右 `height: 100%` / 上下 `width: 100%`」改为 `inset: 0` + `display: flex`
铺满，并按 `placement` 设 `flexDirection` / `justifyContent` / `alignItems`（`pointerEvents: none`），
卡片上的百分数宽度改为相对满宽 content 解析；`budding.css`（+95 B）给 `.bud-layer-card` 补
`pointer-events: auto`（离场时 `none`）。其余 6 文件逐字节未变。

- 同步：替换 `assets/ui-vendor/1.9.6/budding.js`、`budding.css`，重算 `SHA256SUMS`（全 OK）。
- 验证：临时把 `parts::drawer_pct` 改回 `"80%"` 构建，`tests/ui` 的「隧道写操作」用例通过
  （抽屉宽 > 896px，即 1280 视口 80%），确认百分数宽度已恢复；随后回退为 `80vw`（对父级
  布局不敏感，上游再变也不受影响）。
- 缓存键：上游没升版本号，`?v=1.9.6` 与 ETag `"1.9.6/<path>"` 已访问过的浏览器仍会命中旧
  `immutable` 缓存。新增 `admin::ui::VENDOR_CACHE_KEY = "1.9.6-20261217"`，外壳 `?v=` 与
  产物 ETag 改用它；占位符随之改名 `__FRL_VENDOR_CACHE_KEY__`。原 `VENDOR_VERSION` 常量
  与缓存键合并为 `VENDOR_CACHE_KEY`（目录名仍 `1.9.6`，注释注明来源目录）。

## 18. 隧道页交互优化：新建最小化、去重复开关、复制地址回退、整行来源限制与抽屉页脚（2026-12-18）

用户逐条反馈隧道页五处交互问题，均落在 Schema / 外壳层，不动 REST 与数据库：

| # | 要求 | 落地 |
| --- | --- | --- |
| 1 | 新建隧道弹窗隐藏限速与并发上限，按默认新建，新建内容最小化 | `pages/tunnels.rs` 新建表单不再渲染 `rate_kbps` / `max_conns`（仅保留 `proxy_proto_field()`），不提交即走服务端缺省 `0`（不限）；编辑抽屉仍可调 |
| 2 | 编辑隧道不需要启用切换 | 编辑表单移除 `enabled` 开关；启停只走「管理」抽屉的停用 / 启用按钮（`PATCH` 缺省字段保持原值） |
| 3 | 「管理隧道 → 复制地址」报「操作失败，请稍后重试」 | 根因：内核复制动作默认只用 `navigator.clipboard`，HTTP（非 HTTPS / 非 localhost）下不可用或拒绝。修复：`shell.html` 通过 `platform.clipboard.writeText` 注入 `copyText`，安全上下文优先现代 API、失败 / 不可用回退隐藏 textarea + `document.execCommand("copy")`；全部复制按钮一并受用 |
| 4 | 来源限制修改界面初始只有 3 项，整行排布、不要两列 | 「来源限制」抽屉表单去掉 `layout: grid` + `columns: 2`，`ip_mode` / `country_mode` / `log_denied` 等字段去掉 `half()`，初始三项与条件出现的 CIDR / 国家输入都占整行 |
| 5 | 抽屉按钮放页脚（footer），一般为保存和取消 | `parts::footer_cancel_save(save_text)` 生成页脚「取消 → 保存」；用于隧道编辑、隧道来源限制、接入点编辑、客户端策略四个表单抽屉，表单内 `content.actions` / `actionsAlign` 移除；页脚 `submit` 可提交本层唯一表单 |

### 18.1 验证

- 单测：`tunnels` 创建（排除 `rate_kbps` / `max_conns`）、编辑（排除 `enabled`、保留限额与页脚）、来源限制（无 grid / span、页脚取消 / 保存）；`endpoints`、`clients::policy_form_submits_all_fields_via_event_mode` 补页脚断言；`shell_provides_clipboard_fallback_for_http_admin` 锚定剪贴板回退。
- 门禁：fmt / clippy 通过，`cargo test --all` 全过（frl 322、frl-proto 62、frl-service 14、frl-transport 32 含 6 ignored、frlc 46），外壳内联脚本 `node` 语法通过；未做浏览器实测（既有 UI 用例按按钮文案定位，不受页脚移动影响）。

## 19. 2026-12-19：列表工具栏去统计摘要 + 隧道列修改按钮改图标

- **去统计摘要**：移除全部列表页工具栏的摘要节点（`clientsSummary` / `tunnelsSummary` / `endpointsSummary` /
  `logsSummary` / `auditSummary` / `apiTokensSummary` 与快照的 `N 条 · 当前 #X`），外壳同步删六个 helper；
  工具栏只留「刷新 · 导出 CSV / 新建」等动作按钮（仍右对齐）。
- **修改按钮改图标**：`tunnels.rs::cell_with_edit` 改用 `row_button(...).prop("icon", "mdi-pencil")`（`text` 作 `aria-label`），外层包 `tooltip`（「修改来源限制」/「修改定时规则」）；省出的宽度给摘要（来源限制 120→140px、定时 156→172px），列宽不变，`testId` 保留。
- 单测：工具栏长度与索引断言改为「刷新 + 创建/导出」；`cell_edit_layer` 改取 `tooltip.content.body[0]` 并断言图标与 tooltip 文案。

## 20. 上游 1.9.7 / 1.9.8 升级与外壳精简（2026-12-22）

- **同步**：1.9.6 → 1.9.8，`VENDOR_CACHE_KEY = "1.9.8"`；1.9.7 图标 83 → 85、`props.items` 迁入节点数据域（`dataExp.items` / `data.items` / `source`，单测 `page_schemas_do_not_use_legacy_props_items` 防回流）；1.9.8 新增 `tree-view` / `bulkActionsVisibleOn` / `selectable`，无破坏性迁移。当时按版本目录落盘，现行已平铺（见 §22）。
- **外壳 558 → 276 行**：流量图 / 运行时长 / 定时摘要 / 日志结果改服务端 Schema；`/api/stats/traffic` 补零并给 `ts_ms` / `totals`；收回导出 / 剪贴板补丁，仅留 9 个 helper 与请求适配（见 `docs/changes/2026-12-22.md`）。

## 21. 上游 1.9.9–1.9.11 升级：外壳 116 行（2026-12-23）

- **同步**：1.9.8 → 1.9.11，`VENDOR_CACHE_KEY = "1.9.11"`；落地默认请求结构化错误、`bytes` / `ago`、`ARRAY_MAP` / `WHERE` / `CONCAT_WS` / `OBJECT_JOIN` / `SPLIT`、`assetVersion` 自动继承、主题预设；移除未使用的 `loop` / `service`。见 16 册 §5.1。
- **外壳 276 → 116 行**：删 8 个展示 helper、`requestWithMessage` / `platform`、显式 `css` 与 Pack 版本；页面改用内置过滤器 / 表达式；`switch` 去 `hint`、`persistentHint` 限 9 个文本族、`confirm` 配色改 `info`。校验：MCP 12 份 Schema 全 OK、`cargo test --all` 526 passed（`docs/changes/2026-12-23.md`）。

## 22. 上游 1.9.12–1.9.16 升级（2026-12-25）

- **同步**：1.9.11 → 1.9.16，`VENDOR_CACHE_KEY = "1.9.16"`，`@budding/kernel 1.5.0 → 1.5.2`；本仓库外壳与页面 Schema 无需改动：1.9.12 调整 `createUi().setup` 的呈现壳装配（`page` / `embed` 行为不变），1.9.13–1.9.15 为未使用的 `transfer` / `tree-view` 增强，1.9.16 升级 vue / vuetify / office Pack 并修正日期控件 ARIA（无 Schema 字段变化）。
- **产物**：`assets/ui-vendor/` 平铺、只留当前一份（旧版本目录已删），原地覆盖为 1.9.16 的 8 个上游文件 + 重算 `SHA256SUMS`：`budding.js` 1 221 038 B、`budding.css` 620 497 B、图标 3 件（json 仅 version 变，85 字形）、`packs/echarts.mjs` 837 330 B（manifest 同步）、`README.txt`。
- **校验**：上游 MCP `validateSchema(strict: true)` 12 份（外壳、登录页与十个页面）全 `ok: true`、`issues = []`、`catalogVersion = "1.9.16"`；门禁见 `docs/changes/2026-12-25.md`。

## 23. 上游 1.9.17–1.9.18 升级（2026-12-27）

- **同步**：1.9.16 → 1.9.18，`VENDOR_CACHE_KEY = "1.9.18"`，`@budding/kernel 1.5.2 → 1.5.3`；两版均为纯增量（`breaking = 0`）：1.9.17 新增表单树选择控件 `tree-select`，1.9.18 新增容器型数组字段 `repeater`、字段数组长度规则 `minItems` / `maxItems` 与相关 SDK 导出；本仓库外壳与页面 Schema 无需改动。
- **产物**：`assets/ui-vendor/` 原地覆盖 8 个上游文件并重算 `SHA256SUMS`：`budding.js` 1 251 526 B（+30 488）、`budding.css` 628 647 B（+8 150）、图标子集 85 → 86 字形（新增 `mdi-menu-up`；`budding-icons.css` 4 907 B、`.woff2` 4 088 B、`.json` 8 782 B）、`packs/echarts.mjs` 837 330 B 与 manifest 与 1.9.16 逐字节相同、`README.txt` 版本号更新。
- **校验**：`sha256sum -c assets/ui-vendor/SHA256SUMS` 8 项全 OK；`cargo fmt --all -- --check`、`cargo clippy --all-targets -- -D warnings` 通过；`cargo test --all` 589 passed / 7 ignored（与升级前持平）。未起服务、未跑 Playwright。

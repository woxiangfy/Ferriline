# 18 · 管理面交互对齐轮（二）：主题、外壳、表格可读性与表单说明

> 2026-12-14 晚。用户反馈：「新版 UI 的交互整体很差，相比较旧版有很多退步」。
> 本册记录**逐页截图对照 → 定位退步 → 修 → 复验**的完整过程，以及这一轮新核实的 Budding 1.9.4 行为。
> 前一轮（弹窗化新建、接入码确认、补齐旧版写操作）见 [16 册 §18](16-ui-sdui.md)；本轮是它的续作。

## 0. 口径与方法

- **对照基准**是经典页（`/legacy`，`crates/server/src/ui/index.html`）：它不是「旧技术」，而是用户已经习惯的那套交互。
  新界面只要在某个动作上比它多一次点击、少一条信息、或让人看不懂，就按退步处理。
- **判断依据是截图**，不是 Schema 形状：临时实例（仓库外临时目录、管理面 `127.0.0.1:18099`、造 5 台客户端 / 6 条隧道 / 2 个接入点 / 42 条审计），
  用 Playwright 对同一份数据各拍一张新版与旧版，逐页比对；改完再拍一轮，直到表格不横向滚动、表头单行、说明文字看得见。
- **契约以源码为准**：拿不准的行为一律去 `assets/ui-vendor/1.9.4/budding.js` 里反查（catalog/guide 只写「有什么」，不写「默认值是什么」）。
- **不改结构**：本轮不做页面重构、不动 REST 语义（唯一新增接口是只读的快照差异，见 §4），只修「读起来费劲 / 多点一次 / 少一条信息」。

## 1. 全局改动（九页共用）

| 项 | 经典页 | 改前（SDUI） | 改后 |
| --- | --- | --- | --- |
| 主题 | 深色手绘风 | Vuetify 默认**浅色**（两套界面并存时观感割裂） | `embed.theme` 显式 `themeMode: "dark"` + 经典页色板（背景 `#0b0f14`、面板 `#11161d`、主色 `#4c8dff`…），壳子树再压一次侧栏/顶栏底色 |
| 页签条 | 无 | 侧栏之外多一条页签条，吃掉一截高度 | `admin.tabsMode: "single"`（整块不渲染；`$tabs` 仍累积访问轨迹） |
| 顶栏 | 刷新 / 已登录 admin / 新界面 / 退出 | 只有标题 | `content.actions` = 刷新（`mdi-cached`）+ 当前用户 + 退出 |
| 侧栏底部 | 版本 + 入口路径 + 复制按钮 | 只有版本 | `content.footer` = 版本 + 入口 + 复制（`tooltip` 包住图标按钮） |
| 主操作位置 | 标题行右侧 | 卡片**底部**（`card.content.actions` 渲染在卡片页脚） | 一律挂 `page.content.actions`（页头右上） |
| 行操作 | 行内 2 个 + 「管理」弹层 | 行内 6–7 个按钮，「操作」列被撑到 ~500px、数据列逐字竖排 | 行内**最多两个**（如「隧道 / 管理」），其余进「管理」抽屉的按钮墙 |
| 列表筛选 | 顶部搜索框 + 下拉 | 只有表头漏斗（列筛选要先点表头） | `query-table` 本地模式：关键字（整行字符串包含）+ 状态下拉/协议/客户端，筛选区在表格上方 |
| 表格可读性 | 密排、列宽可控 | 自动布局把内容列压到最小内容宽，长文本逐字竖排 | `density: "compact"` + 每列写足 `width` + 单元格 `maxWidth` + `truncate`（`clip*` / `stack_w`） |
| 表单初值 | 显示**当前生效值** | 输入框空着（数据到达前表单已 setup，空值被写进表单值） | `visibleOn`（数据到达才渲染）+ 节点级 `dataExp` |
| 表单说明 | `field-hint` 常显 | hint 只在**聚焦**时显示 | Schema 出口统一打开 `persistentHint`（`parts::show_hints`） |
| 图标 | 内联 SVG | 名字没带 `mdi-` 前缀，渲染成 `class="cached mdi"` → 空白 | 全部带前缀，且只用 `budding-icons.json` 的 83 个字形子集（`mdi-key` / `mdi-refresh` 不在，换成 `mdi-lock-outline` / `mdi-cached`） |

## 2. 逐页清单（截图对照的结论）

| 页 | 退步 | 处理 |
| --- | --- | --- |
| 总览 | 流量图只有曲线，没有量级；接入点 / 最近操作卡没有「管理 →」入口；浅色 | 流量卡 `source` 上移到卡片，补「入向合计 / 出向合计 / 单桶峰值」脚注与空态文案；两张卡补 `content.actions` 的 `navigate` 链接；深色主题 |
| 客户端 | 行内 7 个按钮把列挤扁；没有搜索；状态是三个布尔拼的 | 列定宽 + `clip`（ID 56 / 名称 170 / 状态 96 / 隧道 72 / 接入方式 170 / 主机·版本 130 / IP 116 / 延迟 76 / 凭据到期 92）；筛选区关键字 + 状态下拉；行内只留「隧道 / 管理」；「管理」抽屉里是键值表 + 按钮墙（编辑 / 策略 / 重新签发 / 踢下线 / 停用 / 删除），内置「服务端自身」只显示提示 |
| 隧道 | 同上；来源限制列换行成竖排；定时规则摘要被挤掉 | 列定宽 + `stack_w`（隧道名 + 定时摘要副行）；来源限制加 `tooltip`；筛选区关键字 + 状态 + 协议 + 客户端；「管理」抽屉（编辑 / 复制地址 / 定时规则 / 停用 / 删除）；「连接」抽屉加宽到 720 |
| 接入点 | 「操作」列被剩余宽度撑到 387px；图标空白；警示条是 info | 接入方式列写足 420；图标修正；警示条改 warning（明确「改动监听地址或接入方式会断开该端口上的在线会话」） |
| 安全策略 | 输入框空着（看不出当前生效值） | `visibleOn` + `dataExp("${effective}")`，实测显示生效值（客户端总数 500、并发流 4096…） |
| 设置 | 输入框空着；端口区间不显示生效值；说明文字要点了才出现；占位符里的「默认 3」被浮动标签挡住 | 端口区间两栏显示 `port_range` 的生效值（`dataExp` 的 `&` 展开键 + 两行覆盖）；默认值写进常显 hint；说明常显 |
| 配置快照 | 副标题写着「精确回滚」但没有差异也没有回滚（承诺了做不到） | 补 `GET /api/config/snapshots/{revision}/diff`（服务端算差异）+ 「查看差异」抽屉 + 带确认的「回滚」；当前版本行不显示回滚 |
| 连接日志 | 没有搜索框；来源列竖排；错误信息被挤掉 | `filter_table` + 关键字（来源 IP / 隧道 / 错误）；来源列 `clip_mono(154)`；结果列 200 宽、chip + 错误副行 |
| 审计 | 没有搜索框；动作/对象/来源 IP 换行 | `filter_table` + 关键字（操作者 / 动作 / 对象 / 详情）；三列定宽 `clip` |

## 3. 本轮新核实的内核行为（写下来避免重犯）

1. **`card.content.actions` 渲染在卡片底部，`page.content.actions` 才是页头右上**。主操作挂错位置不会报错，只会「按钮在表格下面」。
2. **表格是自动布局**：列 `width` 只是建议；内容列会被压到最小内容宽（能换行的文本于是逐字竖排）；没给宽度的列会和结构化「操作」列平分剩余空间。
   做法二选一：给单元格内容 `maxWidth` + `truncate`（`clip*`），或给某一文本列写足宽度。`actionsColumn` 只能 `{position, hidden}`，不能设宽。
3. **`query-table` 本地模式**：`content.filter` 里的字段名 `keywords` = 对整行所有字符串值做大小写不敏感包含匹配，其余字段名按行字段做包含/等值匹配；
   `fillHeight` 默认 **true**（卡片里必须显式 `false`，否则表格撑满内容区并自带滚动）；选完要按「搜索」才应用。
   独立 `table` 的 `props.keywords` 只发远端参数、**不过滤本地行**。
4. **表单初值三件套**：`initialValues` 做**原始值** `typeof == 'object'` 检查（字符串表达式被跳过）；节点级 `data` 是原样字面量（`${}` 不求值）；
   `dataExp` 按值求值并入节点作用域（字段按「数据域同名标识符」回退）。页面 source 异步到达前表单已 setup 时，字段会把空值写进表单值——
   所以必须 `visibleOn` 门控到数据到达。`dataExp` 的键 **`&`** 是展开键：把求值得到的对象整块并入合成层。
5. **api 模式只提交 dirty 值**（浏览器实测：设置页只改两栏时请求体是 `{"public_host":"…","port_range_start":"12000"}`，空表单是 `{}`）。
   所以「一张卡一个保存按钮」不会误提交别的卡；但 `PUT` 这类**整体替换**语义的接口（客户端策略）必须走事件模式全量上送（16 册 §18.3）。
6. **`hint` 默认只在聚焦时显示**（Vuetify `persistentHint`）：`budding.js` 里 `w = errorMessages.length || (!isDirty && messages.length) ? messages : (hint && (persistentHint || focused) ? hint : messages)`。
   出口统一打开（`parts::show_hints`）比在三十多个字段上各写一遍可靠；只认带 `type` 的节点。
7. **图标名要带 `mdi-` 前缀**且必须在字形子集内，否则空白不报错。
8. **表达式里 `Number()` 未注册**（`function Number is not registered`）：比较用 `record.revision === current`。
9. **`dismiss_layers(n)`**（`close × n` + `refreshPage` 并发）能一次关多层；串行写法会被第一层关闭截断（16 册 §18.2）。

## 4. 服务端新增接口（只读，additive）

`GET /api/config/snapshots/{revision}/diff` → `{ revision, actor, reason, created_at, current, items }`，
`items` 每行 `{ change: added|removed|changed, kind: tunnel|client|setting|endpoint, name, detail }`。
差异口径与经典页 `diffBundle` 一致（隧道加回/删除/修改、客户端只报启用、设置「当前 → 快照」、接入点启用/监听/方式），
在 `admin/snapshots.rs` 里是纯函数 `diff_bundle(target, current)`，带 5 个单测。回滚仍走既有 `POST /api/config/rollback`（本轮只补了 UI 入口与确认）。

## 5. 验证

- **门禁**：`cargo fmt --all -- --check` / `cargo clippy --all-targets -- -D warnings` / `cargo test --all` 全绿（数字见当日变更记录）。
- **单测**：`cargo test -p frl admin::ui` 60 passed（新增：每页 testId 唯一、Schema 不嵌行、快照差异与回滚链、设置卡初值、`every_hint_is_persistent`）。
- **Playwright**（`tests/ui/sdui.spec.ts`）：11 passed / 46s——登录跳转、九页菜单与表格、客户端筛选（状态 + 关键字）、客户端写操作（新建 → 接入码 → 重新签发确认 → 停用 → 改名 → 删除）、
  隧道写操作、接入点重载、设置保存、快照「差异预览 + 回滚」。
- **截图复验**：九页表格宽度均为 1138px（无横向滚动）、表头单行 40px；设置页端口区间显示 10000/20000 生效值、8 条说明常显；
  隧道新建弹窗 720 宽后说明基本单行；控制台除登录前的 401 外无报错。

## 6. 仍欠账（不在本轮范围）

- 卡片的动作区只能在底部：总览的「管理接入点 / 全部审计」在卡片页脚而不是标题行右侧（内核没有标题行插槽）。
- 窄抽屉里卡片副标题会被截断（客户端策略抽屉 560 宽下仍差几个字），只能靠把文案写短。
- 连接日志 / 审计已改成表头弹窗筛选，但仍是「取回 200 / 300 条后本地筛选」，没有接服务端 `q` 参数。
- 新外壳未下发 CSP、路由仍是 hash、`/healthz` 没有 `ui_vendor`（P3 一起做）。

## 7. 第三轮：七项交互优化（2026-12-15）

用户逐条反馈的七处，全部落在 Schema 层，没有新增 REST 字段。
（第 1 条的「快捷多选 + 文本域」与第 5 条的 `keywords` 搜索在第四轮被修正，见 §8。）

| # | 要求 | 落地 |
| --- | --- | --- |
| 1 | 国家 / IP 限制三态 + 国家快捷选择 | 隧道表单与安全策略「来源与国家」都是 **不启用 / 黑名单 / 白名单** 三态 radio + 输入框；国家另给 12 个常用项多选（`multiple` + `chips`），提交时与文本框合并去重 |
| 2 | 客户端列收敛 | 「主机 / 版本」只留版本（列名「版本」）；删除「凭据到期」列（抽屉里仍有） |
| 3 | 隧道表与定时入口 | 公网地址 / 目标合并成一列上下结构；行操作变 **连接 / 定时 / 管理**；「定时」打开 **80% 宽**抽屉，新增规则改 **弹窗**；管理抽屉里的「定时规则」删除 |
| 4 | 安全策略 | 预设切换改 **弹窗**（成功后关弹窗 + 刷新页面）；五个控制段改 **竖向标签页** |
| 5 | 连接日志 | 去掉表格上方的筛选条，改 `query-table` **表头弹窗**：结果 / 隧道 / 客户端是漏斗多选，来源列是搜索框（`keywords` 整行包含） |
| 6 | 审计 | 同上：操作者 / 动作漏斗多选，对象 / 详情 / 来源 IP 是表头搜索框 |
| 7 | 侧栏底部 | 删除「版本 + 入口 + 复制」，侧栏只留导航 |

### 7.1 三态规则的实现要点（踩坑）

- **后端接口不变**：仍然只认 `allow_cidrs` / `deny_cidrs` / `allow_countries` / `deny_countries`。
  隧道表单用 api 模式的 `submitData` 覆盖这四列：选中的一列写名单，另一列显式发空串
  （`null` = 不修改，清不掉旧名单；「不启用」必须能清空）。
- **作用域形状不同**：api 模式的 `submitData` 作用域是**表单值平铺**（`${ip_mode}`），
  事件模式的提交作用域才是 `values.xxx`。第一版按事件模式写了 `values.ip_mode`，
  浏览器实测请求体里 `allow_cidrs` 恒为空——已在 Playwright 里用「选白名单 → 填 CIDR →
  保存 → 回读 `/api/tunnels`」钉住。
- **安全策略「来源与国家」走事件模式**：全局 PATCH 的白名单键是封闭的，不能把
  `country_mode` 等 UI 字段发给后端；事件模式里用对象字面量只发送折算后的两列。
  表单初值用节点级 `data`（`&` 展开 `effective` + 三个派生键），**`visibleOn` 门控到
  `effective` 到达**，否则表单 setup 早于 source 会把空值写进表单值。
- 常用国家清单与经典页一致；`joinCountries` 注册在 `shell.html` 的 helper 表里，
  负责「多选数组 + 文本」合并、大写、去重（服务端还会再归一化一次）。

### 7.2 竖向标签页与表头筛选（内核行为补记）

- `tabs` 的 `items` 是**节点级**属性（`{key,label,body}`，`body` 是子节点数组），
  写进 `props.items` 会编译报错；`direction: "vertical"` 直接支持。
- 表头筛选是列级属性，**不需要** `content.filter`：
  - `filterable: true` → 表头漏斗，选项来自 `mapping` / `items`，否则取行内去重值（多选）；
  - `searchable: <node>` → 表头放大镜，弹窗里渲染该节点表单；字段名 `keywords` 对整行字符串做包含匹配，
    其他字段名对同行字段做包含匹配。
- 表头筛选在**本地模式**下直接过滤已取回的行（仍受 `limit=200/300` 限制，见 §6）。

### 7.3 验证

- **门禁**：`cargo fmt --all -- --check` / `cargo clippy --all-targets -- -D warnings` /
  `cargo test --all` 全绿（**417 passed / 6 ignored**，较基线 +4：三态规则、竖向标签页、
  定时弹窗、表头筛选各一条）。
- **Playwright**（`tests/ui/sdui.spec.ts`）：14 passed——新增「连接日志与审计表头弹窗筛选」
  与「被拒绝的访问能在连接日志里看到」；隧道用例覆盖「定时」80% 抽屉 + 新增规则弹窗 +
  三态白名单落库；安全策略用例改走竖向标签页 + 预设弹窗，仍验证覆盖 / 回继承 / 清覆盖 /
  strict 拒绝放宽。
- **拒绝日志可见性**：`/api/logs/connections` 在无 `stage` 参数时同时返回 `conn` 与 `denied`，
  拒绝行显示为「拒绝」并带原因；前提是设置页「拒绝连接入表」开启或隧道 `log_denied` 强制记录。
  表头筛选是本地过滤（最近 200 条），长期审计需要服务端下推；fail2ban 封禁拦截只记
  `frl_security_blocked_conns_total` 与服务端日志，不在连接日志表中。
- **浏览器实测**：竖向标签页、表头漏斗、80% 抽屉、预设弹窗均按预期渲染，控制台无新增报错。

## 8. 第四轮：表头筛选、工具栏与单国家输入（2026-12-15 晚）

用户对上一轮的表头筛选提了五条修正（表格边框明确不处理，是上游 CSS 的问题）：

| # | 要求 | 落地 |
| --- | --- | --- |
| 1 | 表头筛选按内核语义重做 | `filterable` = 该列去重值多选；`searchable` = 弹层里渲染自定义表单；表级 `props.filters` 简写保留 |
| 2 | 工具栏 + 去自刷新 | `query-table` 的 `content.toolbar`：刷新（`refreshPage`）在前，新建在后；六页页面表格全部去掉 `source.autoRefresh` |
| 3 | `fillHeight` 不要关 | `parts::query_table` 不再写 `fillHeight: false`，回到内核默认 `true`（表头表尾固定、只滚中间，`minHeight: 240`） |
| 4 | 国家黑白名单只能三选一 | 隧道表单与安全策略都改成 **radio 三态 + 一个 `autocomplete` 多选**（`country_list`），删掉「快捷多选 + 补充文本域」两个输入 |
| 5 | 表格边框 | 不处理（用户确认是上游样式问题） |

### 8.1 这一轮核实到的内核行为（都会静默失效，写 Schema 前先看）

- **`searchable` 里的 `keywords` 在本地模式下会把所有行筛掉**。整行包含只在内核的
  `bK` 路径（表格上方筛选条的旧形态）生效；表头弹层走的是 `vK`，按键名取行值匹配，
  `keywords` 于是被当成一个不存在的行字段（`String(undefined)`）。所以表头搜索框的
  `name` **必须是行字段**（`name` / `remark` / `public_addr` / `target` / `remote` / `detail`…）。
  已在客户端、隧道、接入点、连接日志、审计五页统一改正，并在单测里禁止出现 `keywords`。
- **`autocomplete` 的选项形状是 `{title, value}`**（默认 `itemTitle = "title"`），
  和 `select` 的 `{label, value}` 不一样；`chips` 缺省等于 `multiple`，组件不转发
  `closableChips`（多选 chip 自带移除按钮，不用写）。国家候选直接用 `crate::geo::ISO_ALPHA2`
  （249 个码，与后端校验同一份清单），不再维护 12 条手写清单。
- **表格初始筛选走 `props.data`**：内核按 `schema.data ?? schema.initialValues` 取种子，
  再拆成 `keywords` 与 `filters`（字符串表达式会被求值）。客户端详情抽屉用它把
  `client_name` 预填成当前机器。
- **`content.toolbar` 是 `shape: single` 的插槽**，写节点数组（与 `rowActions` 同），
  外层自带 `margin-inline-start: auto` + `gap: 8`，按钮会贴在表格右上。
- 刷新图标用 `mdi-cached`（子集里没有 `mdi-refresh`）。
- **`refreshPage` 只重建页面节点，不会重新拉取抽屉卡片自己的 `source`**：浏览器实测
  （新建一条隧道后点抽屉里的「刷新」，行不出现；同一动作在页面表格上有效）。
  所以「最近连接」与「客户端隧道」两个抽屉保留 `autoRefresh`，刷新按钮只在页面表格里用。

### 8.2 三态国家的实现要点

- 表单字段只剩 `country_mode` + `country_list`（数组）；初值由 `splitCodes(...)` 把库里的
  逗号串拆成数组（`shell.html` 新增并注册），提交时 `joinCountries(country_list)` 合回串。
- 隧道走 api 模式的 `submitData`（作用域是平铺的表单值），安全策略走事件模式
  （`values.country_list` 放进对象字面量，只发折算后的两列）。两个 `joinCountries` 调用点
  都已从「数组 + 文本」改成「数组」。

### 8.3 验证

- **门禁**：`cargo fmt --all -- --check` / `cargo clippy --all-targets -- -D warnings` 全绿；
  `cargo test --all` = **418 passed / 6 ignored**（server 277、client 45、proto 52、service 13、transport 31）。
- **Playwright**（`tests/ui/sdui.spec.ts`）：14 passed——客户端页改用「状态列漏斗 + 名称列
  搜索面板」验证本地筛选真的收敛行；安全策略用例改为验证「三态 radio + 唯一一个
  自动补全输入（黑/白名单只换标签）」。
- 单测补了三条位置锚：工具栏按钮顺序（刷新 → 新建）、`fillHeight` 不得显式关闭、
  表头搜索面板字段名不得是 `keywords`。

## 9. 第五轮：国家名单回显修复（2026-12-15 晚）

用户截图：安全策略「来源与国家」已保存白名单，但 radio 三个都不选中、国家输入框里
是一串 `${splitCodes(...)}` 原文（经典页没有这个问题）。浏览器复现后确认是**初值
求值方式**错了，`data` 与 `dataExp` 的差别比 §8 记录的更细：

### 9.1 内核行为（这次读 1.9.4 源码逐条核实）

- 节点级 `data` 是 `eval: raw`：对象里的 `${}` **不入数据域求值**，原样成为数据域
  同名标识符——字段回退链读到的是表达式原文（多选框于是把原文渲染成一个 chip），
  radio 值对不上任何 item，表现就是「全不选中」。
- `Form` 组件会自己再对 `schema.data` 调一次 `expr.value`（深层求值），但那份快照
  **只在 setup 时取一次**，而页面表单 setup 早于页面 `source` 返回：此时 `effective`
  还是 `undefined`，表达式抛错被 `expr.value` 吞掉后返回 `undefined`，初值就永久是空。
  所以上一轮「`visibleOn` 门控到数据到达再 setup」并不成立（visibleOn 挡不住 setup）。
- 弹窗 / 抽屉里的表单没有这个问题：`record` 在打开时已经就位，`data: "${record}"`
  的单条字符串表达式能正常深层求值并种进表单值。
- 事件模式提交的 payload 是 `{values}`，`values` **只含用户动过的字段**；拿它直接算
  白 / 黑名单映射，等于「什么都没改就点保存」也会把另一列清空（本次实测确实清空过）。

### 9.2 落地

- 安全策略「来源与国家」：初值改走 `dataExp`（逐键求值、随 source 到达响应式更新），
  表达式对 `effective` 未到的情况给默认分支；字段按「数据域同名标识符」实时回退，
  所以 radio / 多选框都能正确回显。
- 提交映射回退：`values.country_mode === undefined ? country_mode : values.country_mode`
  （`country_list` 同理），没动过的字段取数据域初值，只点保存不会再清空名单。
- 隧道编辑抽屉：`data` 保留 `${record}`（整块种进表单值），三态派生键
  （`ip_mode` / `ip_text` / `country_mode` / `country_list`）改走 `dataExp`——原先
  「对象里塞 `${}`」的写法同样会把表达式原文当值。
- **客户端「策略」抽屉**（同病最重，整体替换语义）：卡片 source 是异步的，表单
  setup 早于响应 → 初值全空，而 PUT 是全量替换，**只点「保存策略」就把名单全清空**。
  改法：`/api/clients` 行数据随带 `policy`（新增字段），表单初值改走 `dataExp`
  读 `record.policy.*`，提交映射对没动过的字段回退到初值；卡片自己的 source 删掉。
- 校验了一遍其余同类表单：设置页（页面级 source，已是 `dataExp`）、隧道新建
  （纯字面量初值，raw `data` 可用）、接入点 / 定时 / 编辑客户端抽屉（`${record}`，
  抽屉打开时数据已就绪，实测可回显）。

### 9.3 验证

- **浏览器实测**：安全策略页白名单选中 + chip `US` / `JP`；只点保存后 `/api/security`
  仍是 `allow_countries=US,JP`；隧道编辑抽屉两组三态都选中、CIDR 与 chip 正常；
  客户端「策略」抽屉回显 `WSS`/`TCP` chip、`10.0.0.0/8`、`nas.local:22`、`64`，
  只点「保存策略」后接口值原样保留；隧道**新建**选双白名单（IP + 国家）能落库，
  编辑重开后 chip / CIDR 回显，不改直接保存不会清空。
- **Playwright**：安全策略用例新增回归——PATCH 白名单 → `page.reload()`（同 URL 的
  `goto` 只有 hash 变化，不会重拉 source）→ 断言 radio 选中 + chip 文本 → 点保存后
  接口值不变；客户端写操作用例补「策略抽屉回显 + 只点保存不清空」；隧道写操作用例
  补「三态回显 + 加国家 chip + 不改保存不清空」。用例的临时库预置一份最小 GeoIP 库，
  否则 PATCH 国家名单会被 422 拒绝。
- **单测**：`geo_is_three_state_with_one_country_input` 与
  `edit_drawer_patches_and_never_sends_readonly_kind` 改为锚定新初值方式（`dataExp`），
  防止回退成「对象里写表达式」；`policy_form_submits_all_fields_via_event_mode`
  锚定客户端策略的 `dataExp` + 提交回退。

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

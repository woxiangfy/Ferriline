# 18 · 管理面交互对齐轮（二）：主题、外壳、表格可读性与表单说明 · 分册一：对齐轮（§0–§6）

> 所属索引：[18-ui-interaction-alignment.md](../18-ui-interaction-alignment.md)（本分册收录 §0–§6）

## 0. 口径与方法

- **对照基准**是经典页（`/legacy`，`crates/server/src/ui/index.html`）：它不是「旧技术」，而是用户已经习惯的那套交互。
  新界面只要在某个动作上比它多一次点击、少一条信息、或让人看不懂，就按退步处理。
- **判断依据是截图**，不是 Schema 形状：临时实例（仓库外临时目录、管理面 `127.0.0.1:18099`、造 5 台客户端 / 6 条隧道 / 2 个接入点 / 42 条审计），
  用 Playwright 对同一份数据各拍一张新版与旧版，逐页比对；改完再拍一轮，直到表格不横向滚动、表头单行、说明文字看得见。
- **契约以源码为准**：拿不准的行为一律去 `assets/ui-vendor/budding.js` 里反查（catalog/guide 只写「有什么」，不写「默认值是什么」）。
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
4. **表单初值三件套**：`props.initialValues` 做**原始值** `typeof == 'object'` 检查（字符串表达式被跳过），
   字面量对象会进表单 `values` 并随 api 提交；节点级 `data` 是原样字面量（`${}` 不求值），在 1.9.5 的 Form api 模式只并入作用域、不会让未改动字段出现在提交载荷里；
   `dataExp` 按值求值并入节点作用域（字段按「数据域同名标识符」回退）。页面 source 异步到达前表单已 setup 时，字段会把空值写进表单值——
   所以必须 `visibleOn` 门控到数据到达。`dataExp` 的键 **`&`** 是展开键：把求值得到的对象整块并入合成层。
5. **api 模式只提交 dirty 值**（浏览器实测：设置页只改两栏时请求体是 `{"public_host":"…","port_range_start":"12000"}`，空表单是 `{}`）。
   所以「一张卡一个保存按钮」不会误提交别的卡；但 `PUT` 这类**整体替换**语义的接口（客户端策略）必须走事件模式全量上送（16 册 §18.3）。
   同理，**接口必填而仅靠 `defaultValue` 兜底的字段**（下拉 / 开关没动过时不在 `values` 里）必须写进表单组件的
   `props.initialValues`（字面量对象；节点级 `data` 不会进入提交载荷，1.9.5 实测），否则请求体缺字段被后端 422 拒绝，
   界面只显示静态 `errorMessage`（定时规则新建的 `action` 即此坑）。
6. **`hint` 默认只在聚焦时显示**（Vuetify `persistentHint`）：`budding.js` 里 `w = errorMessages.length || (!isDirty && messages.length) ? messages : (hint && (persistentHint || focused) ? hint : messages)`。
   出口统一打开（`parts::show_hints`）比在三十多个字段上各写一遍可靠；只认带 `type` 的节点。
7. **图标名要带 `mdi-` 前缀**且必须在字形子集内，否则空白不报错。
8. **表达式里 `Number()` 未注册**（`function Number is not registered`）：比较用 `record.revision === current`。
9. **`dismiss_layers(n)`**（`close × n` + `refreshPage` 并发）能一次关多层；串行写法会被第一层关闭截断（16 册 §18.2）。
10. **`flex` 布局根节点默认带 `mb-4`（`margin-bottom:16px`）**：放进表格单元格会把内容往上顶 8px、
    行高虚增 16px，与同行的普通文本列（td 默认垂直居中）错位——看起来就是「内容偏上、下方空白多」。
    上游 2026-12-16 重建 1.9.5 给 `flex`（以及 `row` / `card` / `grid` / `alert` / `redirect` /
    `tabs` / `collapse` / `steps`）加了 `noMargin` 布尔属性（默认 `false`，语义即去掉根元素 `mb-4`）。
    单元格里的 flex（`stack` / `stack_w` / `row_actions` / `cell_with_edit`）统一写
    `.prop("noMargin", true)`；旧的 `style: { marginBottom: 0 }` 绕过写法已移除。
11. **表单的真实失败原因要经 `platform.request` 适配器透出**：`embed` 的 `platform.request`
    可替换内核默认请求实现（`crates/server/src/ui/shell.html` 已替换）。默认实现非 2xx 只抛
    `HTTP <status>`；自定义实现解析服务端 `{code, message}` 后抛 `Error(message)`。
    表单提交 catch 走 `Z(n, d, schema.errorMessage ?? e.message ?? '提交失败')`，所以
    **不写 `errorMessage`** 时看到的就是服务端原话；写了静态 `errorMessage` 仍会把它盖住。
    消息会被再当模板求值一次，适配器里把 `${` 拆成 `$ {` 防止用户输入被求值。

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
- 新外壳当时未下发 CSP、路由仍是 hash、`/healthz` 没有 `ui_vendor`；其中 CSP 已于 2026-12-24 以每请求 nonce 落地（见 `docs/changes/2026-12-24.md`），其余仍属 P3。


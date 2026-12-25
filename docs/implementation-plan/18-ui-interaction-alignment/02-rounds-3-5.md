# 18 · 管理面交互对齐轮（二）：主题、外壳、表格可读性与表单说明 · 分册二：第 3–5 轮（§7–§9）

> 所属索引：[18-ui-interaction-alignment.md](../18-ui-interaction-alignment.md)（本分册收录 §7–§9）

## 7. 第三轮：七项交互优化（2026-12-15）

用户逐条反馈的七处，全部落在 Schema 层，没有新增 REST 字段。
（第 1 条的「快捷多选 + 文本域」与第 5 条的 `keywords` 搜索在第四轮被修正，见 §8。）

| # | 要求 | 落地 |
| --- | --- | --- |
| 1 | 国家 / IP 限制三态 + 国家快捷选择 | 隧道表单与安全策略「来源与国家」都是 **不启用 / 黑名单 / 白名单** 三态 radio + 输入框；国家另给 12 个常用项多选（`multiple` + `chips`），提交时与文本框合并去重 |
| 2 | 客户端列收敛 | 「主机 / 版本」只留版本（列名「版本」）；删除「凭据到期」列（抽屉里仍有） |
| 3 | 隧道表与定时入口 | 公网地址 / 目标合并成一列上下结构；行操作变 **连接 / 定时 / 管理**；「定时」打开 **80vw 宽**抽屉，新增规则改 **弹窗**；管理抽屉里的「定时规则」删除 |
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
  （**2026-12-24 已改**：全站取消 `autoRefresh`，抽屉表格 `source` 下沉到表格节点，靠节点 `id` + `invoke reload` 手动刷新，见 `docs/changes/2026-12-24.md`。）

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


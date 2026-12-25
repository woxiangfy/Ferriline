# 16 · 管理面改为 Schema 驱动（SDUI） · 分册二：P0–P2 实施记录（§13–§16）

> 所属索引：[16-ui-sdui.md](../16-ui-sdui.md)（本分册收录 §13–§16）

## 13. P0 实施记录（2026-12-14）

### 落地的文件

| 文件 | 作用 |
| --- | --- |
| `crates/server/src/ui/shell.html` | 新外壳：会话前置检查 + 一次 `embed` + 宿主 helper（格式化、流量 option） |
| `crates/server/src/admin/ui/mod.rs` | `/api/ui/{shell,routes,pages/:key}` 与 `/ui/vendor/*`；ETag/304 |
| `crates/server/src/admin/ui/node.rs` | 极简 `Node` 构造器（属性进 `props`、能力留顶层） |
| `crates/server/src/admin/ui/ctx.rs` | `UiCtx`（入口前缀）与 ETag 摘要（按响应体内容） |
| `crates/server/src/admin/ui/routes.rs` | 页面清单 + 路由表（菜单唯一来源） |
| `crates/server/src/admin/ui/pages/overview.rs` | 总览页 Schema（指标卡 / 流量图 / 接入点 / 最近操作） |
| `crates/server/src/admin/ui/pages/placeholder.rs` | 未迁移页占位（一键跳经典界面） |
| `assets/ui-vendor/`（当时为 `1.9.5/` 版本目录，现平铺） | 产物入 git（8 个上游文件 + `SHA256SUMS`） |
| `crates/server/src/admin.rs` | `entry_page` / `sdui_page` / `legacy_page`；CSRF 双提交回退 |
| `crates/server/src/admin/login.rs` | 登录下发 `frl_csrf`，登出清两个 Cookie |
| `crates/server/src/config.rs`、`frl.toml.example` | `[admin] ui = "classic" \| "sdui"` |

### 三个入口

| 路径 | 行为 |
| --- | --- |
| `/` | 按 `[admin] ui`：`classic` → 旧页，`sdui` → 新外壳 |
| `/sdui` | 永远是新外壳（免改配置即可验收） |
| `/legacy` | 永远是旧页（回退手段） |

三者都跟随 `[admin] path` 前缀。

### 实现时踩到的五个坑（写下来避免重犯）

1. **数组形式的 `IntoResponse` 在 `HeaderMap` 上是覆盖语义**：登录要下发两个 `Set-Cookie`，
   写成 `[(SET_COOKIE, a), (SET_COOKIE, b)]` 只剩最后一个，表现是「登录成功但会话立刻失效」。
   必须 `response.headers_mut().append(...)`。
2. **`source.write: false` 不是「只读」**：缺省（不写 `write`）才是「写进数据域」，
   `false` 恰好相反（只保留加载状态）。`Node::source` 因此不写 `write` 字段。
3. **`{ type: "page", src: url }` 在 1.9.4 不被接受**：校验器报「未注册的顶层属性 `src`」。
   §2.1 里那句「页面根按地址自行拉取」在零构建通道不可用——外壳改为宿主 `fetch` 一次
   `/api/ui/shell` 再 `embed` 这个对象（结构仍来自 HTTP，且这一步更直白）。
4. **`navigate` 会把同源相对地址当内部路由**：`props.path` 与 `props.url` 都会把
   `/legacy#/clients` 拼成 `#/legacy#/clients`。双轨期去经典界面改用宿主动作 `frl:goto`
   （`location.href = args.url`）。
5. **`style` 是节点级能力**：写进 `props` 不生效（MCP `validateSchema` 报
   `NODE_CAPABILITY_IN_PROPS`）。`Node` 因此提供独立的 `.style(value)`。

### P0 验收（已做）

- `cargo fmt --check` / `clippy --all-targets -D warnings` / `cargo test --all` 全绿
  （**343 passed / 6 ignored**）；
- **浏览器级**（`tests/ui/sdui.spec.ts`，3 用例）：未登录跳经典页登录后回到 SDUI；
  总览 9 个菜单项 + 指标卡 + `chart` 流量图 + 两张表渲染；占位页 → `/legacy#/clients` →
  「新界面」回到 `/sdui`。chromium 下载需走镜像
  （`PLAYWRIGHT_DOWNLOAD_HOST=https://cdn.npmmirror.com/binaries/playwright`）；
- 临时实例（`path = "/"`、`ui = "sdui"`）实测：
  - `POST /api/auth/login` 下发 `frl_sid` + `frl_csrf` 两个 Cookie；
  - `/api/ui/{shell,routes,pages/overview}` 200，ETag 命中后 304；未知页 404；
  - `/ui/vendor/*` 200 且 `Content-Type` 正确（js/css/woff2/mjs），未登记路径 404；
  - `/`、`/sdui`、`/legacy` 三个入口均 200。

### 已知差异（P3 收尾）

- ~~视觉：新界面是 Vuetify 默认浅色主题~~ → 已对齐：深色主题 + 经典页色板（18 册 §1）。
- ~~流量卡片还没有旧页那行「入向合计 / 出向合计 / 峰值」脚注~~ → 已补（18 册 §2）。
- ~~新外壳未下发 CSP（与旧页一致）；Budding 不需要 `unsafe-eval`~~ → 2026-12-24 已下发（同源脚本 + 每请求 nonce、安全头、TLS HSTS、API 默认 `no-store`，见 `docs/changes/2026-12-24.md`）。
- `/healthz` 暂无 `ui_vendor` 字段（§5.1 原计划）；等升级流程真正跑一次再加。

## 14. P1 实施记录（2026-12-14）

### 14.1 落地的文件

| 文件 | 内容 |
| --- | --- |
| `crates/server/src/admin/ui/parts.rs` | **新增**：`table` / `mono` / `muted` / `muted_if` / `chip` / `stack`（只放「写错会静默失效」的构造件，不认识业务概念） |
| `crates/server/src/admin/ui/pages/clients.rs` | **新增**：客户端列表（ID / 名称 / 状态 / 隧道 / 接入方式 / 版本 / IP / 延迟） |
| `.../pages/tunnels.rs` | **新增**：隧道列表（归属、协议、公网地址、目标、状态、流量与会话、来源限制摘要） |
| `.../pages/endpoints.rs` | **新增**：接入点只读列表（名称、监听、接入方式、状态、实际监听） |
| `.../pages/logs.rs` | **新增**：连接日志（含分页 25/页、CSV 导出、结果三档筛选） |
| `.../pages/audit.rs` | **新增**：审计（分页、导出、动作筛选） |
| `.../pages/snapshots.rs` | **新增**：配置快照（版本 / 时间 / 操作者 / 原因 / 大小，当前版本标注） |
| `.../pages/mod.rs` | 七页注册 + `#[cfg(test)] registered()`（从路由表投影，不写第二份清单） |
| `.../routes.rs` | 六页 `migrated: true`；`security` / `settings` 仍是占位 |
| `crates/server/src/ui/shell.html` | 加 15 个展示层 helper（`fmtTime` / `methodList` / `peerIp` / `tunnelPolicy` / `logResultText` …） |
| `crates/server/src/admin/{clients,endpoints,tunnels,logs}.rs` | 各补一个**单值派生字段**（见 §14.2） |
| `tests/ui/sdui.spec.ts` | 3 → 5 用例：六页表格渲染、列筛选收敛、占位页改指「安全策略」 |

### 14.2 为什么要在 REST 上补字段（4 处，都是 additive）

`columns[].filterable` 的匹配与候选都基于**一个字段一个值**，而这三处原先是「多个布尔」或
「两个字段组合」，前端拼不出可筛选的键：

| 接口 | 新字段 | 取值 | 原因 |
| --- | --- | --- | --- |
| `/api/clients` | `status` | `local` / `online` / `offline` / `disabled` | 原来是 `local` + `online` + `enabled` 三个布尔 |
| `/api/endpoints` | `status` | `running` / `stopped` / `disabled` | 原来是 `running` + `enabled` |
| `/api/logs/connections` | `result` | `ok` / `error` / `denied` | 原来是 `stage` + `error.is_some()` |
| `/api/tunnels` | 每行 `public_addr` + 顶层 `public_host` | 拼好的 `host:port` | 否则 UI 要为一个地址再拉一次设置，且行作用域读不到页面数据域 |

四处都不改既有字段语义，经典界面照旧（它不读这些键）。日志接口顺带把航变成显式 `json!`
（此前直接序列化 `ConnLogEntry`），字段名与顺序保持一致。

> 后续追加（2026-12-21）：`/api/logs/connections` 每行再加 `tunnel_label` / `client_label`
> （`名字 (#id)`；内置归属为 `服务端自身 (#id)`；实体已删为 `#id（已删除）`）。日志页两列
> 改为以 label 字段做展示与表头漏斗去重筛选——动态实体名不进 Schema 的静态 `mapping`
> （理由与验证见 `docs/changes/2026-12-21.md`）。

### 14.3 与 P1 原始验收的两处偏差（都是刻意的）

1. **抽屉没做**：旧页的抽屉里全部是写操作（改端口、轮换凭据、踢下线、回滚、查看差异）。
   在 P2（写接口 + 校验 + 二次确认）之前做抽屉，只能做一个「只能看不能动」的空壳，
   反而比点一次「去经典界面」更绕。P2 连同写操作一起做。
2. **接入点页只读**：旧页把「增删改 + 保存即重建监听」放在同一张表单里，那整块属写操作。
   P1 的只读版仍保留最关键的判断——**期望态与运行态不一致**（「生效中 / 未监听 / 已停用」
   三档 + 「实际监听 x.x.x.x:port」副行）。

### 14.4 列筛选是内核能力，不是自己写的

`columns[].filterable: true` 会在表头渲染漏斗，点开是**该列去重值的多选表单**（底部有
「清空 / 取消 / 搜索」）。实测要点：选完必须按「搜索」才应用——脚本里少这一步会得到
「筛选没生效」的假象（第一版用例就这么踩的，已写进 spec 注释）。

### 14.5 验证

- `cargo fmt --check` / `clippy --all-targets -D warnings` / `cargo test --all` 全绿
  （**345 passed / 6 ignored**，比 P0 基线多 2：页面 Schema 结构断言、Schema 不许嵌行数据）。
- **MCP `validateSchema`**：七份页 Schema 全部 `ok: true`、零 issue。
- **Playwright**（`tests/ui/sdui.spec.ts`，5 用例 12s）：六页逐页切过去表格都在、hash 跟着走、
  控制台零报错；客户端页列筛选「离线」后内置行消失、造的那台仍在；占位页仍是「安全策略」。
- 没有为了验证下载任何浏览器或依赖（chromium 是上一轮已装好的）。

### 14.6 仍未做（P2 / P3）

- 写操作与抽屉（P2）；`security` / `settings` 两页仍是占位。
- 日志 / 审计的**服务端筛选**：`/api/logs/connections` 已支持 `stage` / `errors` / `tunnel_id`，
  当前 UI 只在已取回的 200 条上做列筛选；接 `query-table` 后才是真·服务端筛选。
- 隧道页的公网地址还不能一键复制（旧页有复制按钮）。
- `/healthz` 的 `ui_vendor` 字段、history 路由仍属 P3；~~CSP 下发~~ 已于 2026-12-24 完成。

## 15. P2 实施记录（一）：客户端的写操作

P2 的第一刀选客户端页，因为它串起了「写操作」需要的全部能力：表单校验、提交、
二次确认、失败提示、一次性密钥展示、列表刷新。隧道编辑、接入点增删、安全策略与
设置会沿用这里的四件套（`button` / `drawer` / `dialog` / `confirm`），不再重新发明。

### 15.1 落地的内容

| 能力 | 实现 | 位置 |
| --- | --- | --- |
| 新建客户端 | 页内**折叠卡**里的内联表单（`collapse` + `form`），提交走事件模式 | `pages/clients.rs::create_form` |
| 一次性接入码 | 提交成功后弹 `dialog`：`alert` + 等宽码块 + 端口提示 + 「复制接入码」 | `invite_panel` / `invite_dialog` |
| 改名 / 备注 | 行内「编辑」→ `drawer` + 表单，`initialValues: ${record}`，`PATCH /api/clients/{id}` | `edit_action` |
| 启停 | 行内「停用 / 启用」互斥呈现（`visibleOn` 按 `record.enabled` 二选一），停用先 `confirm` | `row_actions_cell` |
| 删除 | `confirm`（error 色）→ `DELETE` → 刷新；提示写明隧道会级联删除 | 同上 |
| 名称判重 | 字段规则 `${!ARRAY_CONTAINS(taken, value) || value === original}` | `name_field` |
| 收尾 | `dismiss()` = `parallel[close, refreshPage]` | `parts`/`clients` |

两个共用件提到 `parts.rs`：`button` / `row_button`（`action` 与 `onEvent` 的分层由它固定）、
`drawer` / `dialog`（图层参数进 `props`、内容插槽进动作顶层的嵌套由它固定）、
`confirm`、`code_block`。业务语义仍然只在 `pages/*.rs` 里。

### 15.2 五条内核行为（都是实测，直接决定 Schema 形状）

1. **节点 `action` 只收单个动作对象**。写成数组会得到 `SCHEMA_INVALID: 动作 xxx 必须是对象`；
   多步流程必须写 `onEvent.click.actions`。行操作按钮因此统一走
   `row_button(text, chain)`，不再有「有时 action、有时 onEvent」两种写法。
2. **`close` 会收掉整条动作链**。`[request, close, dialog]` 里第三个动作永远不执行；
   `form.onSuccess = [close, refreshPage]` 同理（刷新不会发生）。所以「关图层 + 刷新」
   必须写成 `parallel[close, refreshPage]`（`dismiss()`）。
3. **`assign` 只在动作链内可见**，不会落到节点数据域。所以「提交成功后在同一张表单里
   换成接入码面板」（`visibleOn: ${issued}` 两态）行不通——实测点了创建、请求 201、
   toast 正常，但面板不切换。只能再用一层弹窗承接响应。
4. **提交事件的作用域里只有 `values`**。`data: { name: "${name}" }` 会发出 `{}`（服务端
   422「客户端名称不能为空」）；正确写法是 `data: "${values}"`。
5. **HTTP 4xx 的响应体默认读不到**。内核默认请求适配器把非 2xx 统一成
   `ApiError: HTTP 422`，`messages.error` 里的 `${error.message}` 不会被插值，
   最终只剩静态文案。**宿主已在 `shell.html` 用 `platform.request` 自定义适配器补上**：
   失败时解析服务端 `{code, message}` 并以 `Error.message` 抛出；表单不写
   `errorMessage` 时内核的 `errorMessage ?? e.message` 缺省分支就会展示真实原因
   （隧道页已按此改，其余页仍保留静态文案，见 15.3）。

### 15.3 因为读不到 4xx，判重前移到客户端

服务端的 `{code, message}` 在 SDUI 里不可见（15.2-5），而「名称已存在」是最常见的失败。
两条动作：

- `/api/clients` 增加 `names`（**additive**，与 `items` 同源），列表页把它经 `dataExp`
  递进表单，字段规则 `ARRAY_CONTAINS` 直接给出「这个名称已被占用，换一个」；
  改名成自己不算重名（`value === original`）。
- 其余失败（数量上限、没有可用接入点）此前用静态 `messages.error` 讲清三种常见原因，
  比一句「操作失败」有用。现在宿主适配器已能透出服务端 `message`（15.2-5）：新写的
  表单**不写 `errorMessage`** 即可显示真实原因；存量页的静态文案属过渡，逐页改掉前
  仍会盖住真实原因（隧道页的创建 / 编辑 / 来源限制表单已改）。

### 15.4 为什么新建表单不放在抽屉里

原本按 P1 的设计是想做成「页头按钮 → 抽屉表单 → 接入码弹窗」。实测撞上 15.2-2/3：
`close` 会截断链、`assign` 又不共享作用域，于是「提交 → 展示接入码 → 关掉两层」无解
——要么抽屉关不掉，要么弹窗不出现。改成表单内联在页内折叠卡：全程只有一层弹窗，
收尾一次 `close` 就干净了。代价是「新建」入口从页头按钮变成一个折叠卡，不如按钮显眼，
但少一层嵌套、也不会出现「关了一层还剩一层」的死角。

### 15.5 验证

- `cargo fmt --check` / `clippy --all-targets -D warnings` / `cargo test --all` 全绿
  （**351 passed / 6 ignored**，比 P1 多 6：新建表单结构、名称判重规则、行操作节点级能力、
  写操作落点、接入码弹窗、`action` 节点级位置）。
- **MCP `validateSchema`**：客户端页 `ok: true`。第一次校验抓到两处节点级字段写进 `props`
  （`collapse.items`、`form.dataExp`），已改为节点级（`Node::data_exp` / 直接给 JSON）。
- **Playwright**（`tests/ui/sdui.spec.ts`，**6 用例 16s**）：新增一条全链路用例
  —— 新建 → 接入码弹窗（含 `frl1://`）→ 复制按钮可见 → 完成 → 行出现 → 停用（`alertdialog`
  确认）→ 状态变「已停用」、按钮变「启用」→ 编辑改名 → 删除 → 行消失。
  选择器踩到两处细节：**图层页脚不在 `role=dialog` 子树里**（渲染成 `contentinfo`），
  **确认框是 `role=alertdialog`**。
- 没有下载任何依赖或浏览器。

### 15.6 仍未做

- 隧道编辑抽屉 / 接入点增删 / 安全策略 / 设置（P2 余下部分）。
- 服务端失败原因进 UI（依赖内核错误体或宿主请求适配点，已在 15.3 记因）。
- 表格在窄屏（1080px + 侧栏）下把「名称」压成两行：`columns[].width` 只是建议值，
  列多时会被均分。留到 P3 统一处理（或接 `columnConfig` 让用户自己调）。

## 16. P2 实施记录（二）：隧道 / 接入点 / 设置 / 安全策略

P2 后半程把剩下的写操作页全部迁完，双轨期自此 SDUI 十页齐整、`placeholder` 无人引用
（代码保留给以后新增页面用）。四页各自的特点与新增的内核行为如下。

### 16.1 落地的内容

| 页面 | 形态 | 关键点 |
| --- | --- | --- |
| 隧道（`pages/tunnels.rs`） | 新建弹窗 + 编辑抽屉 + 列内修改抽屉 | 客户端下拉走 `/api/clients` 远程选项；「协议」只在创建时可选，编辑表单里没有这个字段（创建时定死也要让人看见——显示在列表）；启停按 `record.enabled` 互斥呈现；来源 IP / 国家限制与拒绝入表由「来源限制」列的修改按钮维护（三态 radio + 输入框，见 18 册 §11），定时由「定时」列的修改按钮维护（80vw 宽抽屉）；新建弹窗不含来源规则（默认不启用 / 跟随全局） |
| 接入点（`pages/endpoints.rs`） | 新建折叠卡 + 编辑抽屉 + 「重载监听」 | 写接口返回「重载报告」，但 UI 一律以状态列（生效中/已停用）为准；方式多选跨两列 |
| 设置（`pages/settings.rs`） | 竖向标签页（六段）各挂一张卡表单 | 分组照旧页导航（公网与端口 / 日志与 UDP / 数据面 / 定时任务 / 管理面 / 修改口令），`tabs` 的 `direction: vertical`（18 册 §12）；数值用 `input-text type=number` 字符串进出（`number` 组件会把空初值变 0）；`PATCH /api/settings` 只收该卡字段，不会「改口令顺带提交端口区间」 |
| 安全策略（`pages/security.rs`） | 竖向标签页（五个控制段）+ 页头预设弹窗 | 继承语义由服务端归一化承担（16.3）；预设切换走弹窗（radio + 「同时清除覆盖」勾选），成功后关弹窗并刷新页面 |

三页写表单统一两列栅格：`form.layout = "grid"` + `columns: 2`，字段用 `parts::half()`
补 `span: 1`——**grid 下字段缺省占整行**，不写 span 就是每行一个。

### 16.2 新增的内核行为（实测）

6. **`request` 动作 `props` 下的 `data` 不求值**。`data: { preset: "${preset}" }` 实测发出
   `{}`——15.2-4 的「只有 `values`」是 form.submit 的规则，request 动作根本没有 `data`
   这个参数（文档动作参数表里就没有）。请求体必须写在 **`api.data`**（「请求体，支持
   表达式」），且对象内插值也不行，要用**单个模板对象字面量**：
   `"data": "${ {preset: preset, reset: override_keys} }"`。
7. **radio / switch 等表单字段的值回退链第一级是「数据域同名标识符」**。页面 source
   数据里恰好有 `preset` 时，radio 不写 `initialValues` 也能跟随当前预设——预设卡因此
   不需要构造初始值对象。
8. **表达式支持对象字面量、三元与 `.length`**（`${override_keys.length > 0}` 做
   `visibleOn`、`${ {a: b} }` 做请求体）。
9. **`form.submit` 的提交体是 dirty values：只发改动过的字段**。初值相同的字段不出现在
   请求体里（探针实测：策略卡只改一项时 body 就是 `{"max_clients":"600"}`）。这推翻了
   「全量提交会钉死覆盖」的担忧——但也意味着**跨字段语义（如 reset 清单）不能指望
   服务端收到全部字段**。
10. **动作 / `api.data` 表达式的求值作用域里没有表单 `values`**。`form.data` 只派生
    节点作用域、不进请求体；`api.data` 与按钮 `disabledOn` 里 `${values.preset}` 实测取不到
    （只有页面数据域可达）。想随提交上送一个表单字段（如「同时清除覆盖」的勾选），
    唯一的路是让它做正常字段、随 dirty values 走，服务端拿到后自行展开。
   **例外：事件模式**（`submitMode: "event"`）的内核分发会把 `{values}` 并入作用域，
   所以 `onEvent.submit` 里的 `api.data` 能读到 `values.xxx`——但那份 `values` 仍然
   只含动过的字段，整体替换接口要自己回退到初值（见 18 册 §9.2）。
11. **`disabledOn` 是 `props` 字段**（顶层没注册这个键，写了会 `SCHEMA_INVALID`）；
    与 `visibleOn`（顶层）不对称。且因 10，它引用不到 `values`，做不了「值没变就禁用
    提交」这类表单内条件。

### 16.3 安全策略的继承语义：服务端归一化 + 指令字段

经典页的草稿模型（每字段「继承 / 覆盖」徽标 + 单字段恢复）在 SDUI 里复刻不了：字段级
徽标与单字段恢复按钮做不了，但**继承语义本身由服务端归一化承担**
（`security::normalize_ui_patch`，`PATCH /api/security` 专用）：

1. `input-text` 提交的字符串数字转回 JSON 数字（空串 = 未提交，摘掉）；
2. 与生效预设基线相同的值从请求体摘掉、并入 `reset`——「改回基线值 = 回到继承」，
   与经典页草稿模型（index.html「改回与基线相同的值时回到继承」）逐字同构；
   国家名单不参与（「清空」必须显式发空串）。

经典界面发的是「改动过的项」的数字/布尔，两处归一对它是恒等变换，双轨语义不漂移。
配套 additive：`GET /api/security` 加 `override_keys`（SDUI 的「清除全部覆盖」要把它
原样发回 `reset`，内核表达式数不出对象键名）。

**预设切换与显式覆盖的冲突**照搬经典页的勾选语义：预设弹窗在有覆盖时显示「同时清除
全部覆盖」checkbox。内核动作表达式够不着 `values`（16.2-10），reset 清单没法在前端拼，
所以勾选值做成普通字段 `clear_overrides: true` 随 dirty values 上送，服务端摘掉这个
指令字段并展开成**本次提交前**存储的全部覆盖键（与「清除全部覆盖」按钮同源）。
不勾就切：覆盖保留，若与 strict 冲突则 422（checkbox 的 hint 写明了因果）。

strict 冲突的前端预检不做：字段 `rules.validator` 够不着三档基线数据，服务端的
`check_strict_tightening` 是唯一裁决者，422 的静态错误文案把原因写全（16 册 15.2-5：
内核读不到 4xx 响应体）。

E2E 还顺带验出一个定位陷阱：**checkbox 点容器中心不切换**（中心落在空白处），
要点 label 文本——表单字段越大（带 hint）越容易踩。

### 16.4 验证

- `cargo fmt --check` / `clippy --all-targets -D warnings` / `cargo test --all` 全绿
  （**373 passed / 6 ignored**，比 §15 又多 22：三页写操作结构、两列栅格、设置卡片
  只提交脏项、安全策略字段名与后端白名单对齐、归一化三态、`UI_NUMBER_KEYS` 与
  `SECURITY_KEYS` 划分兜底等）。
- **MCP `validateSchema`**：九页全部 `ok: true`（1.9.4 目录）。审查轮还抓到
  `disabledOn` 写在节点顶层（`props` 才对，见 16.2-11）。
- **Playwright**（`tests/ui/sdui.spec.ts`，**10 用例** + 经典页 1 用例，全绿）：新增隧道 /
  接入点 / 设置 / 安全策略四条写操作链路；「未迁移页占位」用例改写为「安全策略已迁移 +
  经典页仍在、两边互跳」。安全策略用例三轮实测：抓到 16.2-6（清除覆盖发出 `{}`）、
  16.2-9/10（dirty diff 与表达式作用域，`api.data` 拼不出 reset）、checkbox 点击陷阱。
- 未下载任何依赖或浏览器。

### 16.5 P2 收尾后仍未做

- 服务端失败原因进 UI（等内核错误体或宿主请求适配点，15.3 记因）。
- 表格窄屏列宽（P3）；P3 删旧页（`ui/index.html` 与 `/legacy`）。
- 经典页 `renderSecurity` 与 SDUI 共用同一 REST，双轨期内两边改动都要过
  `tests/ui/ui.spec.ts` + `sdui.spec.ts` 两道。


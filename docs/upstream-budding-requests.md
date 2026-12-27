# 上游 Budding 能力建议（1.9.9–1.9.11 已全部落地）

> 背景：本文基于 1.9.8 与当时的 276 行外壳整理，列出适合由上游 Budding 原生提供的 5 项能力。
> 上游已在 **1.9.9–1.9.11** 全部落地，本仓库同步后外壳降到 **115 行**
> （`crates/server/src/ui/shell.html`，2026-12-23），只留会话检查、`peerIp` helper、主题预设与一次
> `embed`；落地记录见 `docs/changes/2026-12-23.md`。本文保留作需求来源与验收对照。
>
> 版本基线：`assets/ui-vendor/`（Budding 1.9.18，`@budding/kernel 1.5.3`）。
> 原则：全部为**增量、向后兼容**的能力；上游未落地前现有外壳写法继续可用。

## 总览与优先级

| 优先级 | 能力 | 当时的替代写法 | 落地版本 | 本仓库处理 |
| --- | --- | --- | --- | --- |
| P0 | 默认 `platform.request` 错误语义规范化 + 模板插值安全 | `requestWithMessage`（49 行） | 1.9.9 | 删除 `platform` / `requestWithMessage`，表单默认展示 `error.message` |
| P1 | 内置 `bytes` 与 `ago`（或 `FROM_NOW`）格式化 | `fmtBytes`（10 行）、`ago`（9 行） | 1.9.9 | 页面改用 `${x \| bytes}` / `${x \| ago}` / `FILTER(...)` |
| P1 | 数组 / 对象表达式：`ARRAY_MAP`、`WHERE`、`CONCAT_WS`、`OBJECT_JOIN`、`SPLIT` 去空去空白 | 6 个业务 helper（约 64 行） | 1.9.9 | 删除 6 个 helper，改用表达式（映射表放节点 `data`） |
| P2 | 主题预设 / 局部覆盖 | `theme` 完整色板（28 行，顶层与 `dark` 重复） | 1.9.11 | 改为 `preset: "dark"` + 扁平品牌令牌 |
| P2 | 产物版本号自动继承 | `css` / `packs.echarts.url` 手工拼 `?v=` | 1.9.10 | 不再传 `css` / 不拼 Pack 版本，由内核继承脚本 query |

---

## P0 默认请求错误语义与模板插值安全

### 现状

默认请求实现（`budding.js` 的 `t0` / `e0` / `Z1`）在非 2xx 时抛出
`HTTP <status>: <message>`（取 JSON 顶层 `message` / `msg` / `error` 字段并截断），
我们的表单文案直接展示这个字符串，因此只得在宿主覆盖整个 `platform.request`：

- 只保留服务端 `message`（去掉 `HTTP <status>:` 前缀），上限 300 字；
- 把消息里的 `${` 替换成 `$ {`，否则错误文本会被再次当作模板求值（用户可控输入风险）；
- GET 的 `params` / `data` 合并、数组查询串、FormData、204 / 空响应、JSON 回退等逻辑
  与默认实现基本重复（默认实现本身已支持 `baseURL`、`getToken`、`apiAllowlist`）。

### 建议

1. **结构化错误对象**：非 2xx 抛出可识别的 `HttpError`，例如
   `{ status, message, rawMessage, body }`；其中 `message` 默认取服务端 `message` / `msg` / `error`
   字段原文（不带 `HTTP xxx:` 前缀），`rawMessage` 保留 `HTTP xxx: …` 兼容旧展示。
   表单 / 动作的错误展示优先使用 `error.message`。
   可提供 `platform.requestOptions = { errorMessage: "server" | "http" }` 供激进切换，但建议默认即 `"server"`。
2. **插值安全**：区分「Schema 字面模板」与「数据插值」。数据 / 错误消息被插入文本后不得再触发
   `${…}` 求值（在插值边界转义即可），宿主无需手写 `.replace(/\$\{/g, "$ {")`。
3. 顺带确认默认请求显式携带 `credentials: "same-origin"`（当前靠 fetch 默认值；管理面依赖 cookie 鉴权）。

### 验收

- 服务端返回 `400 {"message":"旧口令不正确"}` 时，表单错误文案展示「旧口令不正确」；
- 服务端返回含 `${user}` / `${1+1}` 的 message 时，页面原样显示字面文本，不发生二次求值；
- 默认 `platform.request` 即可替代现有 `requestWithMessage`，无需宿主传 `platform`。

### 落地（1.9.9）

默认请求抛 `ApiError`：`message` 为服务端原文、`rawMessage` 保留 `HTTP xxx:` 旧格式，另有 `status` /
`body`，请求显式带 `credentials: "same-origin"`；form 未配置 `errorMessage` 时直接字面展示
`error.message`。本仓库已删除 `platform` 适配与各页静态 `errorMessage`。

---

## P1 内置字节与相对时间 filter

### 现状

现有 filter 只有 `date` / `datetime` / `number` / `percent` / `json` / `upper` / `lower` /
`trim` / `default` / `join` / `unique` / `sortBy` / `first` / `last` / `length` / `round` /
`encode` / `decode`；没有字节单位与相对时间，外壳常驻两个 helper：

- `fmtBytes(n)`：`0` / 空值 → `0 B`；单位 `B/KiB/MiB/GiB/TiB/PiB`；指数
  `floor(log(n)/log(1024))` 截到 `0..5`；`scaled >= 100` 或 `i === 0` 取整，否则保留 1 位小数，
  格式 `<数值> <单位>`。用于概览流量卡、隧道 / 日志 / 快照流量列共 10 处。
- `ago(ms)`：毫秒时间戳；`0` / 空 → `-`；`< 60s` → `刚刚`；`< 1h` → `N 分钟前`；
  `< 24h` → `N 小时前`；否则 `N 天前`。用于审计 / 日志 / 快照 / 令牌 / 隧道共 9 处。

### 建议

- 新增内置 filter `bytes`：`${x | bytes}`，口径与上面一致（负数或非法值按 `0 B`），
  单位可按 locale 或选项切 `KiB` / `KB`（默认 IEC）。
- 新增内置 filter `ago`：`${ts | ago}`（也接受 ISO 字符串，内部按 `TIMESTAMP` 解析），
  提供第二参数控制精度或语言（可选）；同时自动在文档中声明「按渲染时刻计算」。
  若不便做 filter，提供 `FROM_NOW(ts)` 函数返回同文案亦可。

### 验收

- Schema 写 `${record.bytes_in | bytes}`、`${record.at | ago}` 即为当前展示效果；
- `bytes` 对 `0`、`1023`、`1024`、`102400`、`1073741824` 的输出与现 `fmtBytes` 逐字一致；
- `ago` 对刚刚 / 分钟 / 小时 / 天四档边界与现实现一致。

### 落地（1.9.9）

内置过滤器 `bytes(value, system?)`（默认 IEC 1024）与 `ago(value)`；管道 `${x | bytes}` 与
`FILTER(x, 'bytes')` 均可用。本仓库 10 处字节展示与 9 处相对时间已全部迁移并删除外壳 helper。

---

## P1 数组与对象表达式能力

### 现状

当前数组能力只有 `ARRAY_PLUCK / ARRAY_JOIN / ARRAY_SORT / ARRAY_UNIQ / ARRAY_TOGGLE /
ARRAY_CONTAINS / ARRAY_FLATTEN`，`FILTER(value, filterName, …)` 是调用已注册 filter 的语法糖，
并不是按谓词筛选数组。业务页面因此留在外壳的 helper 有：

| helper | 逻辑 | 使用处 |
| --- | --- | --- |
| `methodList(list, fallback)` | 会话承载数组按映射表转中文标签、`·` 连接，多路追加「（N 路）」；空时回退 `last_carrier` | 客户端列表 / 抽屉、接入点列 |
| `clientTunnels(items, record)` | `items.filter(t => t.client_id === record.id)`（抽屉内本地过滤；`/api/tunnels` 已拍板不加 `client_id` 查询参数） | 客户端「隧道」抽屉 |
| `tunnelHint(t)` | 依次拼接「已禁用」「目标 可达 / 不可达」「最后错误」，空值跳过，` · ` 连接 | 隧道状态列、抽屉 |
| `tunnelLimits(t)` | 非零项拼接「限速 N KB/s」「并发上限 N」「PROXY 协议」，` · ` 连接 | 隧道抽屉 |
| `tunnelPolicyBrief(t)` | 4 个逗号分隔名单字段（allow/deny × CIDR/国家）去空白后计数，非零项拼「IP白名单 N 条」等 | 隧道来源限制列 / 抽屉（4 处） |
| `dropSummary(t)` | 遍历 `stats.dropped_by_reason` 对象，键按映射表转中文，`标签 值` 以 ` · ` 连接 | 隧道丢弃列 / 抽屉 |

### 建议

1. **`ARRAY_MAP(array, mapping, fallback?)`**：逐项按 `mapping` 对象取值（与文本组件
   `mapping` 的语义一致，缺失时回退原值或 `fallback`），返回新数组。配合已有 `ARRAY_JOIN`
   可覆盖 `methodList`。
2. **`WHERE(array, key, value)`**（或 `ARRAY_FILTER(array, predicate)`）：按字段相等筛选数组，
   字段支持点路径（如 `client_id`、`stats.health`）。覆盖 `clientTunnels`，也方便其它页面的
   本地过滤。
3. **`CONCAT_WS(sep, …parts)`**：跳过 `null` / `undefined` / 空串后按 `sep` 连接，**所有部分都为空时返回空串**。
   覆盖 `tunnelHint` / `tunnelLimits` / `tunnelPolicyBrief` 的拼接主干。
4. **`SPLIT(text, sep, opts?)` 增强或新 filter `csv`**：现 `SPLIT` 不 trim、不删空项，
   名单类字符串 `"a, b, "` 会多算条目。建议 `SPLIT` 加第三参数（或新增 filter `csv`）支持
   `trim` 与丢弃空项，返回数组交给 `LEN` 计数。结合 `IF` / `CONCAT_WS` 可表达 `tunnelPolicyBrief`。
5. **`OBJECT_JOIN(obj, mapping, sep = " · ")`**（或先提供 `OBJECT_ENTRIES(obj)` 再配合通用拼接）：
   按插入顺序遍历对象，每项输出 `(mapping[key] ?? key) + " " + value`，以 `sep` 连接；空对象返回空串。
   覆盖 `dropSummary`。若上游倾向更通用的原语，建议给出 `OBJECT_ENTRIES`（返回 `[{key, value}]`）
   与「元素为对象的数组映射/格式化」的表达方式，避免为单一场景做专用函数。

### 验收

- 上述 6 个 helper 可全部改写成表达式，且列表列与抽屉摘要展示与现在逐字一致；
- 缺失键、空对象、空数组、名单含多余逗号 / 空格时结果一致（不产生多余分隔符或多计数）；
- 不改变现有 `SPLIT` / `FILTER` 的既有行为（向后兼容）。

### 落地（1.9.9）

已提供 `ARRAY_MAP`、`WHERE(array, key, value)`、`CONCAT_WS`、`OBJECT_ENTRIES`、`OBJECT_JOIN(obj, mapping, sep?)`，
`SPLIT` 第三参支持 `{trim, dropEmpty}` 或 `true`。映射表放在节点数据域（`CARRIER_LABELS` / `DROP_LABELS`），
不在表达式内写对象字面量（内核校验器会误报嵌套 `{}` 未闭合）。6 个 helper 已全部删除。

---

## P2 主题预设与局部覆盖

### 现状

外壳的 `theme` 对象 28 行：顶层声明 `themeMode` / `background` / `surface` / 语义色，
`dark` 子对象再次重复其中 10 组色值（供 Vuetify 底座映射）。实际品牌差异只有深色底与主色蓝色，
其余都是默认色板量级。参数分散且重复，升级内核主题 token 时容易漂移。

### 建议

- 提供内置预设：`theme: "dark"` / `"light"`（或 `{ preset: "dark" }`），允许只覆盖少量品牌 token；
- 或明确支持「局部 theme 合并到内置暗/亮色板」，文档列出可覆盖键清单及对应的 Vuetify token；
- 可顺带支持 CSS 变量覆盖方式（`:root { --bud-primary: … }`），方便换肤不写 JS。

### 验收

- 外壳只保留 `themeMode` 与 4–6 个品牌色（或一段 CSS 变量），界面与当前暗色外观逐像素一致；
- 浮层（抽屉 / 对话框 / 菜单）跟随暗色，不出现默认亮色残留。

### 落地（1.9.11）

`theme` 支持 `preset: "light" | "dark"`（字符串或对象），先展开内置预设再叠加扁平令牌与按模式嵌套块。
本仓库改为 `preset: "dark"` + `themeMode: "dark"` + 13 个扁平品牌 / 表面令牌，删除重复的 `dark` 块；
同版移除旧组件 `loop` / `service`（本仓库未使用）。

---

## P2 产物版本号自动继承

### 现状

`embed` 选项要求宿主显式给 `css` 带 `?v=`，否则内核按脚本目录加载不带查询串的 `budding.css`，
命中旧的 `immutable` 缓存；Pack 也要手工拼版本号。外壳因此常驻两段地址拼接与说明注释，
升级时容易漏改。

### 建议

- 未传 `css` 时，内核从当前脚本（`budding.js?v=…`）的 query 提取 `v` 并拼到默认样式地址；
- `packs.*.url` 支持相对路径并由内核对同源地址自动附加同一 `v`（或提供 `assetVersion` 选项）。

### 验收

- 宿主不传 `css` 与 pack 版本 query 时，升级 `?v=` 后样式与 ECharts Pack 都随缓存键失效；
- 显式传完整 URL 时保持现有行为。

### 落地（1.9.10）

`embed` 新增 `assetVersion` 并默认从启动脚本 `document.currentScript.src` 的 query 提取 `v`，
给缺省 `budding.css` 与相对 `packs` 地址追加 `?v=`（显式 `css` 字符串不改）。
本仓库已删除显式 `css` 与 Pack `?v=` 拼接，仅 `budding.js` / `budding-icons.css` 引用带版本号。

---

## 可选（低优先）

- **未登录 / 401 钩子**：例如 `embed` 选项 `onUnauthorized` 或默认把 401 交回宿主统一处理。
  本仓库计划用服务端 `/api/ui/boot` 合并首屏取数即可缓解，不阻塞。
- **升级文档**：本仓库已记录 1.9.7 → 1.9.8 → 1.9.11 → 1.9.16 → 1.9.18 的升级内容；建议上游在每个正式版的
  `README.txt` 或变更 JSON 中标出「破坏性迁移 / 可选新特性 / 产物 sha256」，便于锁版本仓库比对。
  当前 1.9.18 已知组件目录约束：`confirm.color` 仅接受 `info / warning / error`；`switch` 不支持
  `hint`；`persistentHint` 仅 9 个文本族组件声明（`checkbox` 仅 `hint`）。

## 可供提给上游的简版文案（1.9.8 基线，已落地）

> 以下为当时提交的原始文案，保留作对照；5 项能力已分别在 1.9.9 / 1.9.10 / 1.9.11 落地。

> Budding 1.9.8 已作为 SDUI 内核嵌入我们的 Rust 管理面，外壳已精简到只保留宿主 helper 与请求适配。
> 希望后续版本考虑（均为向后兼容增量）：
> 1. 默认 `platform.request` 非 2xx 时抛出结构化错误（保留服务端 `message` 原文，不带 `HTTP xxx:` 前缀），
>    并保证数据 / 错误文本插值后不被二次当模板求值；
> 2. 内置 `bytes`（IEC 单位）与 `ago` 格式化 filter；
> 3. 表达式补充 `ARRAY_MAP`、`WHERE`（按字段筛选数组）、`CONCAT_WS`（跳过空值）、`OBJECT_JOIN`（映射 + 拼接对象）/ 通用对象遍历，
>    以及 `SPLIT` 的去空白 / 去空项选项；
> 4. 主题预设与局部覆盖，减少完整色板重复；
> 5. 默认样式 / Pack 自动继承 `budding.js?v=` 的版本号，避免宿主手拼缓存键。
>
> 相关宿主代码：`crates/server/src/ui/shell.html`，验证记录见 `docs/changes/2026-12-23.md`。

# 16 · 管理面改为 Schema 驱动（SDUI） · 分册一：设计（§0–§12）

> 所属索引：[16-ui-sdui.md](../16-ui-sdui.md)（本分册收录 §0–§12）

## 0. 一句话

管理面前端从「一个 175 KB 的手写 HTML（CSS/JS 全内联、9 个页面全写在里面）」改为「**一个薄 shell（现 115 行）+ 每次请求由服务端返回的页面 JSON**」：
结构由服务端 Rust 生成，数据仍走现有 REST，渲染交给 Budding（当前 1.9.18；JSON Schema 驱动的 SDUI 运行时，编译期嵌入二进制，构建不需要 Node）。

三条硬规则，任何实现都不得违反：

1. **页面结构只能来自服务端 HTTP 响应**。不允许把全部页面的 Schema 打成一个 JSON，也不允许把页面布局写回 HTML。
   每一页一个端点：`GET /api/ui/pages/{key}`，**每次请求实时生成**（不是启动时预生成后当静态文件发）。
2. **Schema 里不放数据**。表格行、列表、统计值一律由 `source` / `table.remote` 指回现有 REST，服务端不把 `SELECT` 结果拼进 JSON
   （否则分页、筛选、缓存全部失效，响应体还会涨到几百 KB）。
3. **服务端是唯一结构源**。权限、能力开关直接改变 JSON 的形状 —— 非管理员拿不到设置页的 JSON（403），Geo 未启用时安全策略页的
   JSON 里根本没有国家名单那张卡，而不是"渲染出来再隐藏"。

## 1. 为什么改回来：两个前提都变了

ADR-006（2026-12-09）放弃 Budding 的理由是**构建期要从内部站点拉 `budding.js/css`，当前环境无法访问**。今天两条前提都不成立：

| 前提 | 2026-12-09 | 2026-12-14（实测） |
| --- | --- | --- |
| 内部站点可达性 | 不可达 | `http://10.10.10.8:4173/` **200**、`/AGENTS.md` **200**、`/download/` 返回产物清单 |
| 是否需要 Node 构建链 | 需要（Vite + 依赖安装） | **不需要**：1.9.4 有零构建发行版 `budding.js`（内核 + Vuetify + 内置渲染器），一段 `<script>` + 一次 `embed` 即可 |

另外当时的第二个理由「Schema 层让加一个字段变成两处改动」依然成立，但**这是 SDUI 的固有成本，不是本项目的偏差**：
加字段时 REST 与 Schema 都要动。本册用三条措施把它压到最低（§3.4、§5.2）。

## 2. 形态：四层，各司其职

```
浏览器
  GET /                     → shell.html（内联 boot 脚本 ≈115 行：会话检查 + 主题预设 + peerIp + 一次 embed）
  GET /ui/vendor/*          → budding.js / budding.css / budding-icons.* / packs/echarts.mjs（编译期嵌入，immutable 缓存）
  GET /api/ui/shell         → 外壳 Schema（admin 壳 + 品牌 + 主题）
  GET /api/ui/routes        → 路由表（菜单、页签、权限都从它派生）
  GET /api/ui/pages/{key}   → 单页 Schema，每次请求实时生成
  GET /api/clients|tunnels|… → 现有 REST，数据照旧（Schema 里只写绑定）
```

对应 Budding 的标准后台形态：`admin`（壳）+ `outlet`（路由出口）+ `routesUrl`（路由表）+ 每条路由的 `schema` 指向页面端点。
菜单、页签、面包屑、路由级权限**全部由路由表投影**，不写第二份菜单配置。

### 2.1 shell（唯一留在 HTML 里的东西）

```html
<div id="root"></div>
<link rel="stylesheet" href="__BASE__/ui/vendor/budding-icons.css">
<script src="__BASE__/ui/vendor/budding.js"></script>
<script>
  const base = "__BASE__";
  // 1) 会话前置检查：未登录直接去经典界面登录（P0 复用旧页表单）
  fetch(base + "/api/auth/me", { credentials: "same-origin", cache: "no-store" })
    .then((r) => {
      if (r.status === 401) { location.replace(base + "/legacy?next=1"); return null; }
      if (!r.ok) throw new Error("会话检查失败（HTTP " + r.status + "）");
      // 2) 外壳 Schema 也走 HTTP（`src:` 写法 1.9.4 不认，见 §13）
      return fetch(base + "/api/ui/shell", { credentials: "same-origin" }).then((x) => x.json());
    })
    .then((shell) => shell && BuddingSDK.embed("#root", shell, {
      routesUrl: base + "/api/ui/routes",
      routerMode: "hash",           // 迁移期用 hash；P3 再换 history
      routerBase: base,
      documentTitle: "{title} · Ferriline",
      // 官方 Pack 导出内置裸类型，必须显式声明命名空间与类型
      packs: { echarts: { url: base + "/ui/vendor/packs/echarts.mjs", namespace: "budding", types: ["chart"] } },
      helpers: { fmtBytes, fmtNum, fmtDuration, ago, trafficOption, trafficCaption },
      actions: {
        "frl:logout": () => fetch(base + "/api/auth/logout", { method: "POST" }).then(() => location.replace(base + "/legacy")),
        "frl:goto": (args) => { location.href = args.url; },
      },
    }))
    .catch((e) => { document.getElementById("root").textContent = "管理面加载失败：" + e.message; });
</script>
```

> 上面是 P0 落地时的示意；现外壳已多轮精简（见 `crates/server/src/ui/shell.html`，115 行）：
> 只做会话检查、注册业务侧唯一保留的 `peerIp` helper、`preset: "dark"` 主题预设 + 扁平品牌令牌、
> 一次 `embed`（不传 `platform` / `css`，Pack 用相对地址）；展示表达式、过滤器、图表 option、
> 定时摘要、日志结果等全在服务端 Schema（内置 `bytes` / `ago`、`ARRAY_MAP` / `WHERE` /
> `CONCAT_WS` / `OBJECT_JOIN`、`SPLIT` 选项与组件 `mapping`）。

- `__BASE__` 沿用现有 `[admin] path` 注入机制（`admin.rs` 的 `SHELL_HTML.replace("__FRL_BASE__", prefix)`），只是替换对象从整页换成这 40 行。
- **已核对 1.9.4 的 `budding.js` 实现**：`embed` 的第三个参数并非只认文档表里那些键 —— 源码里 `X4()` 把白名单
  `J4 = [helpers, filters, theme, messages, locale, context, acl, platform, unwrap, actionContentSlots, maxInstances,
  renderers, routes, routesUrl, router, routerMode, routerBase, documentTitle]` 的键搬进实例 `extensions`，
  因此**零构建通道能配路由表、路由模式、平台适配与 ACL，不需要 Node 构建链**。这一条是"零构建能不能做标准后台"的关键，已实测确认。
- `platform.request` 之外的通道：页面 Schema 与路由表的加载走 `platform.loadJson`，默认实现是 `fetch(url, { cache: 'no-cache' })`，
  同源请求自带 Cookie，因此**会话鉴权零改动**。

### 2.2 路由表（`GET /api/ui/routes`）

```json
[
  { "path": "/", "name": "overview", "title": "总览", "icon": "mdi-view-dashboard",
    "schema": "/api/ui/pages/overview", "meta": { "order": 10, "affix": true } },
  { "path": "/clients", "name": "clients", "title": "客户端", "icon": "mdi-account-outline",
    "schema": "/api/ui/pages/clients", "meta": { "order": 20 } },
  { "path": "/settings", "name": "settings", "title": "设置", "icon": "mdi-cog",
    "schema": "/api/ui/pages/settings", "meta": { "order": 90 }, "permission": "admin" }
]
```

- **按账号裁剪**：当前只有一个管理员角色（ADR-011 的单管理员模型），`permission` 先留给后续多角色；
  现在靠"路由表里干脆不放这一条"实现不可见，比渲染后隐藏更彻底。
- `schema` 是**路径字符串**，由 outlet 在切页时按 `platform.loadJson` 取 —— 这就是"每次请求由服务端返回 JSON"的落点。
- **图标必须落在内置子集里**（`assets/ui-vendor/budding-icons.json`，共 86 个字形，填 `mdi` 全名如
  `mdi-pulse`）：漏掉 `mdi-` 前缀或写别的 mdi 名字不会报错，只是空白。`admin/ui/routes.rs`
  有一条单测按清单的 `mdi` 字段精确校验每个图标名。
- 顺序 / 标题 / 图标只改这里，壳与菜单不接受第二份配置。

### 2.3 单页 Schema（`GET /api/ui/pages/{key}`）

以客户端页为例（节选，示意结构与绑定方式，不是最终字段名）：

```json
{
  "type": "page",
  "props": { "title": "客户端" },
  "body": [{
    "type": "query-table",
    "source": { "url": "/api/clients", "write": false },
    "props": {
      "columns": [
        { "key": "id", "label": "ID", "width": 80 },
        { "key": "name", "label": "名称", "body": { "type": "text", "props": { "text": "${record.name}" } } },
        { "key": "rtt_ms", "label": "延迟", "align": "end",
          "body": { "type": "text", "props": { "text": "${record.rtt_ms == null ? '-' : record.rtt_ms + ' ms'}" } }
      ],
      "rowActions": [{
        "type": "button",
        "props": { "text": "隧道", "size": "small", "variant": "text" },
        "onEvent": { "click": [{ "type": "drawer", "props": { "title": "该客户端的隧道", "schema": { "type": "fragment", "source": { "url": "/api/ui/fragments/client-tunnels/${record.id}" } } } }] }
      }]
    },
    "testId": "clients-table"
  }]
}
```

要点：

- `source.url` / `query-table` 的远程取数指向**现有 REST**，参数（页码、排序、筛选）由组件映射成 query string；接口参数名不一致时在 Schema 侧用表达式适配，**不改 REST**。
- 抽屉、确认框、表单校验全部走 Budding 的动作与组件（`drawer` / `confirm` / `form` + `validateApi`），不再手写 `document.querySelector` 与 `innerHTML`。
- `testId` 落在稳定节点上，Playwright 冒烟（`tests/ui/`）脱离文案定位。

## 3. 服务端怎么生成（Rust）

### 3.1 模块

```
crates/server/src/admin/ui/
├── mod.rs        // axum 路由：/api/ui/{shell,routes,pages/:key,fragments/:name}
├── node.rs       // 极简构造器：Node::new("table").prop(..).body([..]) → serde_json::Value
├── ctx.rs        // UiCtx：账号、能力开关、base 路径、版本、品牌名
├── routes.rs     // 路由表（唯一菜单源）
└── pages/
    ├── overview.rs   traffic.rs   clients.rs   tunnels.rs   endpoints.rs
    ├── security.rs   settings.rs  snapshots.rs logs.rs   audit.rs
```

`node.rs` 只做三件事：少写嵌套 `json!`、保证 `props` 与节点级能力（`source` / `onEvent` / `visibleOn` / `testId`）分层正确、序列化时跳过空字段。
**不做二次抽象**（不搞"Schema DSL 编译器"）—— 那会变成第三套要维护的元语言。

```rust
pub struct Node(Value);
impl Node {
    pub fn new(kind: &str) -> Self;
    pub fn prop(self, key: &str, value: impl Into<Value>) -> Self;
    pub fn props(self, value: Value) -> Self;   // 批量
    pub fn body(self, children: impl IntoIterator<Item = Node>) -> Self;
    pub fn content(self, slot: &str, children: Vec<Node>) -> Self;
    pub fn source(self, url: &str) -> Self;     // 只读数据源，自动 write:false
    pub fn on(self, event: &str, actions: Value) -> Self;
    pub fn test_id(self, id: &str) -> Self;
    pub fn build(self) -> Value;
}
```

### 3.2 `UiCtx`：一份上下文同时喂 REST 与 Schema

```rust
pub struct UiCtx {
    pub base: String,          // [admin] path，用于 shell 注入
    pub geo_enabled: bool,     // 国家名单是否可用 → 决定安全策略页有没有那张卡
    pub local_tunnel: bool,    // 「服务端自身」是否存在
    pub session_ttl_hours: u32,
}
```

`UiCtx` 由启动时的能力快照构造（与 `/api/clients` 等接口读同一份配置），**不在每次请求里查库**。
能力开关变化（如 Geo 库热加载成功）时 `ArcSwap` 换一份 —— Schema 随之变化，前端下次请求自然拿到新结构。

### 3.3 端点与响应头

| 端点 | 鉴权 | 说明 |
| --- | --- | --- |
| `GET /` | 免 | shell，`text/html`，注入 `__BASE__`，`Cache-Control: no-cache` |
| `GET /ui/vendor/*` | 免 | 编译期嵌入的产物，`ETag: <VENDOR_CACHE_KEY>/<path>`，`Cache-Control: public, max-age=31536000, immutable`；外壳引用带 `?v=<VENDOR_CACHE_KEY>`（图标字体因 CSS 内相对引用不带查询串，改 `no-cache` 协商） |
| `GET /api/ui/shell` | 会话 | 外壳 Schema |
| `GET /api/ui/routes` | 会话 | 路由表（按账号裁剪） |
| `GET /api/ui/pages/{key}` | 会话 | 单页 Schema；未知 key → 404，无权限 → 403（outlet 显示 `forbidden` 插槽） |
| `GET /api/ui/fragments/{name}` | 会话 | 抽屉 / 局部刷新用的片段（如某客户端的隧道列表） |

- 全部 `Content-Type: application/json; charset=utf-8`，`Cache-Control: no-cache` + **`ETag`**（`sha256(实际下发的 JSON 字节)`，取前 16 字节）。
  按内容取摘要而非「版本 + key」：同版本号下的结构改动（未发版 / 热修）也会换 ETag，
  不会出现 304 复用旧结构；内容没变时仍命中 `If-None-Match` 返回 304。
- 401：壳脚本捕获 embed 的失败或 `loadJson` 的错误态，跳登录页（`/login`，仍是现有页面）。
- **Schema 生成不走任何 IO**：纯内存拼装 + 序列化，实测目标 p99 < 5 ms（9 页最大的一页约 300 个节点）。

### 3.4 把"两处改动"压到最低

| 措施 | 效果 |
| --- | --- |
| 列定义抽成常量，REST 与 Schema 共用（`const CLIENT_COLUMNS: &[Column]`） | 加一列传一数据时，只在常量里加一行 |
| `UiCtx` 单点决定能力开关 | 不再出现"后端隐藏了字段、前端还在渲染" |
| 页面 Schema 有单元测试（快照断言） | 改 REST 字段忘了改 Schema 时，快照测试直接红 |

## 4. 鉴权、CSRF、CSP

- **会话**：沿用现有 Cookie `frl_sid`（HttpOnly）。Schema / 路由表与业务请求都是同源 fetch，Cookie 自动带上，内核无需注入 token。
- **CSRF**：现有实现要求 `x-csrf-token` 请求头等于会话里的 token（`admin.rs`）。
  SDUI 的业务请求由内核发出，因此 **服务端增加一条双提交回退**：请求头缺失时，改比对同值 Cookie `frl_csrf`（非 HttpOnly、`SameSite=Lax`）。
  这比让宿主接管每一个请求简单得多，安全强度与"头 = 会话值"等价（攻击者既不能读 Cookie 也不能设头）。
  登录接口与 `/api/auth/*` 维持现状，不放宽。
- **CSP**：Budding 的表达式解释器不用 `eval` / `new Function`，因此**不需要 `unsafe-eval`**；唯一宽松项是 `style-src 'unsafe-inline'`
  （Vuetify 把主题落在 style 属性上）。**已落地**（2026-12-24）：`GuardedService` 对前缀内全部响应统一加 CSP 与安全头，脚本源为同源 + 每请求随机 nonce（外壳内联脚本带 `nonce="__FRL_CSP_NONCE__"`，`sdui_page` 每请求替换）；TLS 下追加 HSTS，`/api/*` 与 `/v1/*` 默认 `Cache-Control: no-store`。见 `docs/changes/2026-12-24.md`。

## 5. 产物与体积

### 5.1 版本锁定与目录（已落地）

```
assets/ui-vendor/          （平铺，不带版本目录；升级时原地覆盖，只留当前一份）
├── budding.js             1 251 526 B（gzip ≈ 389 KB）
├── budding.css              628 647 B（gzip ≈ 73 KB）
├── budding-icons.css          4 907 B
├── budding-icons.woff2        4 088 B
├── budding-icons.json         8 782 B（图标子集清单，86 个字形；测试用它校验 Schema 里的图标名）
├── packs/echarts.mjs        837 330 B（图表；`chart` 类型）
├── packs/echarts.manifest.json  245 B（含上游 sha384，作升级比对用）
├── README.txt                 2 017 B（上游交付说明，原样保留）
└── SHA256SUMS              （上面每个文件的 sha256）
```

- 取包：`/download/budding-web-1.9.18.zip`（4 522 552 B，`builtAt = 2026-12-27T12:41:29.921Z`，解压即用）。**只解出用得到的 8 个上游文件**（另生成 `SHA256SUMS`），
  `code` / `office` / `pdf` / `terminal` / `markdown` 五个官方 Pack 不落盘（各 90 KB–650 KB，当前页面用不到）。
- 嵌入：`include_bytes!` 编进 `frl`，`/ui/vendor/*` 直接下发；**不引入 `include_dir`**
  （显式清单能一眼看出下发了什么，也避免把 README 之类误发出去）。
- 体积账：未压缩 **+2.67 MB**，release 二进制相应变大。若在意，可在构建期 gzip 预压后嵌入
  （`Content-Encoding: gzip` 直接下发压缩字节）；先不做，等实测再说。
- 升级契约：**原地覆盖** `assets/ui-vendor/` 下 8 个文件并重算 `SHA256SUMS`（目录不带版本号，不保存旧版本副本），同步改 `ui::VENDOR_CACHE_KEY` 常量，跑一遍 UI 冒烟。**不跟随 latest**；版本信息以 `VENDOR_CACHE_KEY`、上游 `README.txt` 与 `docs/changes/` 为准。
- 防缓存：`/ui/vendor/*` 是 `immutable` 长缓存，外壳里的 `budding.js` / `budding-icons.css` 带
  `?v=<VENDOR_CACHE_KEY>`（`shell.html` 的 `__FRL_VENDOR_CACHE_KEY__` 占位符由 `render_sdui_shell` 注入）；
  `budding.css` 与相对 Pack 地址由内核从脚本 query 自动继承 `v`（1.9.10 起），不再显式传 `css` / 拼 Pack 版本。
  `VENDOR_CACHE_KEY` 独立于目录（目录不带版本号）：上游未发新版但同版本热修产物时（如 2026-12-17 的
  1.9.6 热修），文件原地覆盖、只把缓存键改成 `<版本>-<日期>`，`?v=` 与 ETag 一起失效，
  浏览器不会再拿旧产物；1.9.18 是正式版本，缓存键直接用 `1.9.18`。

### 5.2 与"零构建"原则的取舍

| 方案 | 是否需要 Node | 能否用标准 `admin` + `outlet` + 路由表 | 结论 |
| --- | --- | --- | --- |
| 零构建 `budding.js` + `embed` | 否 | **能**（`extensions` 白名单已确认含 `routesUrl` / `platform` / `acl` / `routerMode`） | **采用** |
| Vite + `@budding/kernel` | 是（`package.json` + lockfile + `node_modules`） | 能，且能用 vue-router 适配器 | 不采用：违反单二进制/离线自包含，收益仅是开发期热更新 |
| 只借组件、自己写路由 | 否 | 否（`fragment` 拼壳，失去页签/面包屑/路由权限） | 不采用：等于把要删的手写逻辑换个地方写 |

## 6. 路由模式：先 hash，再 history（已定：先 hash）

| 阶段 | 形态 | 服务端改动 |
| --- | --- | --- |
| 迁移期（P0–P2） | `#/clients`（默认 hash），与现有书签同形 | 无 |
| 收尾期（P3） | `/clients`（`routerMode: 'history'`，`routerBase = [admin] path`） | **axum 需对 `GET` 且 `Accept: text/html` 的未命中路径回退到 shell**，否则刷新深链 404；同时在 shell 里把旧 `#/x` 重定向到 `/x` |

顺序不能反：先把 9 页搬完、路由表稳定，再切 history。切 history 的前提是回退路由与 404 语义都想清楚了（`/api/*` 的 404 不能回退成 HTML）。

## 7. 安全与运维口径不变的部分

- 管理面仍默认只监听 loopback、默认不启 TLS（ADR-011）；远程运维走 SSH / 反代。
- `/metrics` 已迁入对外接口 `<prefix>/v1/metrics`（只认 Bearer 令牌 + `metrics:read`，不再免鉴权；见 [20-api-token.md](../20-api-token.md)）；`/api/ui/*` 一律要会话。
- 无外部请求：vendor 全部本地，断网可用（与现在一致，也是当初选单文件的原始诉求之一）。

## 8. 代价（诚实列出）

1. **开发反馈变慢**：改一行 Schema 要 `cargo build`（debug 增量约数秒到十几秒），没有前端热更新。
   缓解：`frl ui dump --page clients > /tmp/clients.json`，把 JSON 贴进 Playground（`10.10.10.8:4173/play`）调结构，定了再落回 Rust。
2. **两处改动**依旧存在（§3.4 只是压低，不能消除）。
3. **排障链路变长**：页面不对时先看 `GET /api/ui/pages/x` 的响应，再看渲染；比读一段 HTML 多一跳。日志侧在 `/api/ui/*` 打 `debug`（key、节点数、ETag、耗时）。
4. **框架风险外部化**：Budding 内部开发中（1.9.4，接口与契约可调整），锁版本 + 冒烟是唯一防线。

## 9. 迁移分期（每期独立可上线）

| 期 | 内容 | 验收 |
| --- | --- | --- |
| **P0** | vendor 落地 + `/api/ui/shell` + `/api/ui/routes` + 只迁「总览」一页；其余页走占位页（给经典界面深链）；`[admin] ui` 开关 + `/sdui`、`/legacy` 双入口 | 登录 → 总览页由 JSON 渲染（指标卡 / 流量曲线 / 接入点 / 最近操作）；其余页占位且能一键跳旧页；`/api/ui/pages/overview` 304 生效 |
| **P1**（已落地） | 只读页：客户端 / 隧道 / 接入点 / 连接日志 / 审计 / 配置快照 | 每页的列表、筛选、导出与旧页一致（**抽屉与写操作归入 P2**，见 §14.3）；Playwright `testId` 冒烟 + 列筛选收敛用例通过 |
| **P2** | 写操作页：隧道编辑、接入点增删、安全策略、设置（表单 + 校验 + 二次确认 + CSRF） | 建客户端 → 复制接入码 → 建隧道 → 停用 → 删除全流程只在浏览器完成；错口令/越界值仍 422 并回填字段错误 |
| **P3** | 切 history 路由 + 删除旧 `ui/index.html`（3078 行） | 深链刷新不 404；`#/x` 自动跳 `/x`；`crates/server/src/ui/` 只剩 shell + vendor |

P0–P2 期间**双轨并存**：旧页保留在 `/legacy`（或按页灰度），任何一页出问题能立刻切回，不必回滚整个版本。

## 10. 风险

| 风险 | 触发 | 对策 |
| --- | --- | --- |
| Schema 与 REST 语义漂移 | 改了一边忘另一边 | 共享列常量 + Schema 快照测试 + UI 冒烟覆盖关键路径 |
| ETag 算错导致 304 复用旧结构 | 版本号没变但 Schema 结构改了（未发版 / 热修） | ETag 取实际响应体摘要（`ctx::schema_etag`），测试断言"改内容必变 ETag" |
| Budding 升级破坏契约 | 跟 latest | 锁 1.9.4 + `manifest.json` sha256 + 升级前跑全量 UI 冒烟 |
| history 回退误吞 `/api/*` 404 | 回退规则过宽 | 回退只匹配非 `/api`、非 `/ui`、`Accept: text/html` 的 GET |
| 二进制变大影响发布 | +1.8 MB | 先接受；必要时 gzip 预压嵌入 |
| 无前端热更新拖慢迭代 | 每次改 Schema 都要编译 | Playground 调结构 + `frl ui dump`（§8.1） |

## 11. 已拍板（2026-12-14）

| # | 问题 | 结论 | 落点 |
| --- | --- | --- | --- |
| 1 | 路由模式 | **迁移期用 hash**（`routerMode: 'hash'`），零服务端改动 | shell `embed` 参数；history 留到 P3 与旧页一起收尾 |
| 2 | 图表 Pack | **上 `chart`**（ECharts），但**本地下发**：`packs/echarts.mjs` 一并嵌进 vendor（+842 KB），不引运行期外网依赖 | `/ui/vendor/packs/echarts.mjs`；总览页 `chart` 节点 |
| 3 | 双轨期 | **保留旧页可回退**，P0–P2 期间两个界面并存 | `[admin] ui = classic\|sdui` + 固定入口 `/sdui`、`/legacy` |
| 4 | 旧 `ui/index.html` | **等新界面确定无误后一次性删除**（P3），不逐页删 | P3 收尾；期间旧页是回退手段 |
| 5 | vendor 入 git | **入 git**（含 `SHA256SUMS`，平铺 `assets/ui-vendor/` 只留当前一份），离线构建与可审计优先于 4.2 MB 仓库体积 | `assets/ui-vendor/` |

补充决定（实现时定的，同样有约束力）：

- **默认入口仍是 `classic`**：升级后 `/` 行为不变（最小惊讶），新界面固定挂在 `/sdui`，验收不必改配置；
  P2 完成、旧页确认无误后再把默认值改成 `sdui`，最后 P3 删旧页时把本项固定为 `sdui`。
  （**已于 2026-12-14 执行**，见 §17。）
- **未迁移页不隐藏**：路由表列全 9 页，未迁移的 `schema` 指向 `/api/ui/pages/placeholder?page=<key>`，
  占位页给「打开经典界面」的深链。菜单完整可见，迁移一页改一行 `migrated` 即可。
- **登录页暂复用旧页**：新外壳发现 401 就 `replace(base + "/legacy?next=1")`，旧页登录成功后按 `next` 跳回。
  等 P2 有写操作表单时再决定要不要自己实现登录页（登录走 `form` + `submit`，不需要自定义动作）。
- **CSRF 用双提交回退**（§4 的实现版）：登录时额外下发非 HttpOnly 的 `frl_csrf`（`SameSite=Lax`），
  `require_auth` 在头缺失时比对它。**两个 `Set-Cookie` 必须 `HeaderMap::append`**——
  数组形式的 `IntoResponse` 在 `HeaderMap` 上是覆盖语义，只剩最后一个（实测踩到：登录成功但会话立刻失效）。


## 12. 与既有文档的关系

| 文档 | 处理 |
| --- | --- |
| `01-architecture.md` ADR-006 | **改写**为「Schema 驱动 SDUI」，保留 12-09 降级与 12-14 恢复的轨迹 |
| `00-overview.md` 摘要表 / 与 nps 对照表 | 改口径为 SDUI，去掉「因构建期拉不到而放弃」的理由 |
| `03-server-design.md` §6.6/§6.7 | 补 `/api/ui/*` 路由表，§6.7 重写为 SDUI 形态 |
| `07-delivery-plan.md` 阅读提示 | 增加第 ③ 条偏差（M5 的 UI 在 12-14 恢复 SDUI） |
| `09-revisions-m5-m8.md` 15.7 | 只加「后续修订」注记，不改历史结论 |
| `AGENTS.md` | 技术栈一句、仓库结构 `crates/server` 行、当前状态一句 |
| `docs/changes/2026-12-14.md` | 记决策经过、证据与本册链接 |


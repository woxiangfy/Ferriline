# 16 · 管理面改为 Schema 驱动（SDUI）

> 本册是**设计稿**，2026-12-14 立稿，未实施。它取代 [01-architecture.md](01-architecture.md) ADR-006 中「单文件内嵌 HTML」的结论，
> 但保留那段历史轨迹（2026-12-09 降级 → 2026-12-14 恢复），原因见 §1。
> 落地顺序与验收见 §9；需要产品方拍板的 5 项见 §11。

## 0. 一句话

管理面前端从「一个 175 KB 的手写 HTML（CSS/JS 全内联、9 个页面全写在里面）」改为「**一个约 40 行的 shell + 每次请求由服务端返回的页面 JSON**」：
结构由服务端 Rust 生成，数据仍走现有 REST，渲染交给 Budding 1.9.4（JSON Schema 驱动的 SDUI 运行时，编译期嵌入二进制，构建不需要 Node）。

三条硬规则，任何实现都不得违反：

1. **页面结构只能来自服务端 HTTP 响应**。不允许把 9 个页面的 Schema 打成一个 JSON，也不允许把页面布局写回 HTML。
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
  GET /                     → shell.html（内联 boot 脚本，≈40 行）
  GET /ui/vendor/*          → budding.js / budding.css / budding-icons.* / manifest.json（编译期嵌入，immutable 缓存）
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

> 上面是**实际落地版**（与 `crates/server/src/ui/shell.html` 一致），与立稿时的示意差异有三处：
> `src:` 改由宿主先取外壳 JSON；`routerMode` 用 `hash`；CSRF 走服务端双提交回退而不是注入请求头。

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
- **图标必须落在内置子集里**（`assets/ui-vendor/1.9.6/budding-icons.json`，共 83 个字形）：
  写别的 mdi 名字不会报错，只是空白。`admin/ui/routes.rs` 有一条单测拿这份清单校验每个图标名。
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
    ├── overview.rs   clients.rs   tunnels.rs   endpoints.rs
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
    pub version: &'static str, // 版本号，进 shell 与 /api/ui/routes 的 ETag
    pub geo_enabled: bool,     // 国家名单是否可用 → 决定安全策略页有没有那张卡
    pub local_tunnel: bool,    // 「服务端自身」是否存在
    pub session_ttl_hours: u32,
}
```

`UiCtx` 由启动时的能力快照构造（与 `/api/clients` 等接口读同一份配置），**不在每次请求里查库**。
能力开关变化（如 Geo 库热加载成功）时 `ArcSwap` 换一份 —— Schema 的 ETag 随之变化，前端下次请求自然拿到新结构。

### 3.3 端点与响应头

| 端点 | 鉴权 | 说明 |
| --- | --- | --- |
| `GET /` | 免 | shell，`text/html`，注入 `__BASE__`，`Cache-Control: no-cache` |
| `GET /ui/vendor/*` | 免 | 编译期嵌入的产物，`ETag: <VENDOR_CACHE_KEY>/<path>`，`Cache-Control: public, max-age=31536000, immutable`；外壳引用带 `?v=<VENDOR_CACHE_KEY>`（图标字体因 CSS 内相对引用不带查询串，改 `no-cache` 协商） |
| `GET /api/ui/shell` | 会话 | 外壳 Schema |
| `GET /api/ui/routes` | 会话 | 路由表（按账号裁剪） |
| `GET /api/ui/pages/{key}` | 会话 | 单页 Schema；未知 key → 404，无权限 → 403（outlet 显示 `forbidden` 插槽） |
| `GET /api/ui/fragments/{name}` | 会话 | 抽屉 / 局部刷新用的片段（如某客户端的隧道列表） |

- 全部 `Content-Type: application/json; charset=utf-8`，`Cache-Control: no-cache` + **`ETag`**（`sha256(base + key + ctx 摘要 + 版本)`）。
  命中 `If-None-Match` 返回 304 —— schema 结构变化频率很低，多标签页 / 反复切页基本不吃带宽。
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
  （Vuetify 把主题落在 style 属性上）。相对现在手写页面用的是同一套宽松度，没有变差。
  现管理面未下发 CSP 头，落地时按 Budding 文档给的整套响应头一并加上（`default-src 'self'`、`img-src 'self' data:`、`font-src 'self'`）。

## 5. 产物与体积

### 5.1 版本锁定与目录（已落地）

```
assets/ui-vendor/1.9.6/
├── budding.js             1 140 451 B（gzip ≈ 405 KB）
├── budding.css              602 428 B（gzip ≈ 80 KB）
├── budding-icons.css          4 747 B
├── budding-icons.woff2        4 048 B
├── budding-icons.json         8 464 B（图标子集清单，测试用它校验 Schema 里的图标名）
├── packs/echarts.mjs        842 437 B（图表；`chart` 类型）
├── packs/echarts.manifest.json  245 B（含上游 sha384，作升级比对用）
├── README.txt                 2 015 B（上游交付说明，原样保留）
└── SHA256SUMS              （上面每个文件的 sha256）
```

- 取包：`/download/budding-web-1.9.6.zip`（4 410 413 B，`builtAt = 2026-12-17T05:47:59.008Z`，解压即用）。**只解出用得到的 8 个文件**，
  `code` / `office` / `pdf` / `terminal` / `markdown` 五个官方 Pack 不落盘（各 90 KB–650 KB，当前页面用不到）。
- 嵌入：`include_bytes!` 编进 `frl`，`/ui/vendor/*` 直接下发；**不引入 `include_dir`**
  （显式清单能一眼看出下发了什么，也避免把 README 之类误发出去）。
- 体积账：未压缩 **+2.61 MB**，release 二进制相应变大。若在意，可在构建期 gzip 预压后嵌入
  （`Content-Encoding: gzip` 直接下发压缩字节）；先不做，等实测再说。
- 升级契约：换目录 + 改 `ui::VENDOR_CACHE_KEY` 常量，跑一遍 UI 冒烟。**不跟随 latest**。
- 防缓存：`/ui/vendor/*` 是 `immutable` 长缓存，外壳里的引用统一带 `?v=<VENDOR_CACHE_KEY>`
  （`shell.html` 的 `__FRL_VENDOR_CACHE_KEY__` 占位符由 `render_sdui_shell` 注入；`budding.css`
  由 `embed` 的 `css` 选项显式传带版本地址，不依赖脚本目录推导）；图标字体见 §3.3 表。
  `VENDOR_CACHE_KEY` 与目录名解耦：上游未发新版但同版本热修产物时（如 2026-12-17 的 1.9.6
  热修），目录不动，只改缓存键（形如 `<版本>-<日期>`），`?v=` 与 ETag 一起失效，
  浏览器不会再拿旧产物。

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
- `/metrics` 仍免鉴权同端口；`/api/ui/*` 一律要会话。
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
| ETag 算错导致 304 复用旧结构 | 上下文摘要漏字段（如漏 `geo_enabled`） | ETag 输入显式列出全部 `UiCtx` 字段，测试断言"改开关必变 ETag" |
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
| 5 | vendor 入 git | **入 git**（含 `SHA256SUMS`），离线构建与可审计优先于 4.2 MB 仓库体积 | `assets/ui-vendor/1.9.5/` |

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

## 13. P0 实施记录（2026-12-14）

### 落地的文件

| 文件 | 作用 |
| --- | --- |
| `crates/server/src/ui/shell.html` | 新外壳：会话前置检查 + 一次 `embed` + 宿主 helper（格式化、流量 option） |
| `crates/server/src/admin/ui/mod.rs` | `/api/ui/{shell,routes,pages/:key}` 与 `/ui/vendor/*`；ETag/304 |
| `crates/server/src/admin/ui/node.rs` | 极简 `Node` 构造器（属性进 `props`、能力留顶层） |
| `crates/server/src/admin/ui/ctx.rs` | `UiCtx`（前缀 + 版本）与 ETag 摘要 |
| `crates/server/src/admin/ui/routes.rs` | 页面清单 + 路由表（菜单唯一来源） |
| `crates/server/src/admin/ui/pages/overview.rs` | 总览页 Schema（指标卡 / 流量图 / 接入点 / 最近操作） |
| `crates/server/src/admin/ui/pages/placeholder.rs` | 未迁移页占位（一键跳经典界面） |
| `assets/ui-vendor/1.9.5/` | 产物入 git（8 个文件 + `SHA256SUMS`） |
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
- 新外壳未下发 CSP（与旧页一致）；Budding 不需要 `unsafe-eval`，落地时按 §4 一次性加上。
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
- `/healthz` 的 `ui_vendor` 字段、CSP 下发、history 路由（P3）。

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

> 续作见 [18-ui-interaction-alignment.md](18-ui-interaction-alignment.md)：同一轮用户反馈的
> 另一半（主题、外壳、页头动作、行操作抽屉、列表筛选、表格列宽、表单初值与常显说明、快照差异与回滚）。

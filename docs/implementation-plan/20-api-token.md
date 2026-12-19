# 自动化 API 令牌（F4）与受鉴权运维接口

> 状态：**已实现**（2026-12-17 定稿并落地第一阶段；2026-12-19 第二阶段运维接口按实体 scope 落地）。
> 替代原 `docs/next-steps.md` F4「自动化 API Token」
> 条目，并吸收 S2 中「`/metrics` 免鉴权」的问题：管理面的 `/healthz`、`/readyz`、`/metrics`
> 三个免鉴权端点**移除**，改为令牌鉴权的对外接口。
>
> 实现记录见 `docs/changes/2026-12-17.md`「API 令牌与受鉴权运维接口（F4 第一阶段）」与
> `docs/changes/2026-12-19.md`「API 令牌第二阶段：按实体 scope 的运维接口」。
>
> 不改 wire、不升 `PROTO_VER`、不改客户端；配置 bundle 版本不变（令牌不进 bundle）。
> 新增迁移 `0006_api_tokens.sql`（`0001`–`0005` 不动）。
>
> 相关代码：`crates/server/src/admin.rs`（路由与中间件）、`crates/server/src/api_token.rs`
> （scope 定义与规范化）、`crates/server/src/admin/api_tokens.rs`（Bearer 鉴权与 v1 路由装配）、
> `crates/server/src/admin/v1.rs`（v1 资源 handler）、`crates/server/src/admin/health.rs`
> （探针与指标）、`crates/server/src/auth.rs`（`random_secret`、会话与 CSRF）、
> `crates/server/src/commands/`（CLI 子命令）、`crates/server/src/store/`（仓储）、
> `migrations/`。

## 0. 已拍板结论

| 编号 | 决策 | 结论 |
| --- | --- | --- |
| D1 | 三个免鉴权端点 | `/healthz`、`/readyz`、`/metrics` 不再免鉴权，迁入对外接口命名空间，只接受 Bearer 令牌 |
| D2 | 与 F4 的关系 | 同一套「API 令牌」功能：令牌用于对外接口，涵盖三个运维端点与后续自动化资源接口 |
| D3 | 鉴权方式隔离 | Web 管理端只用 Cookie 会话（+ CSRF）；对外接口只用 Bearer。**两者不混用、不互为回退** |
| D4 | 路径隔离 | Web 端路径与对外接口路径**完全分开**，各自独立 Router、独立中间件、独立错误处理 |
| D5 | 传输层 | 接受明文 HTTP（非 HTTPS），不做 TLS 强制、不做「非环回必须 HTTPS」拦截；文档提示风险即可 |
| D6 | 来源限制 | 不做 IP 白名单绑定；只记录 `last_used_ip` 供审计展示，不参与鉴权 |
| D7 | 凭据存储 | 只存 `token_hash`（SHA-256，不加盐、不用 Argon2、不存明文），与客户端 token 同一规则 |
| D8 | 令牌管理入口 | 只能经由 Web 登录会话（Cookie+CSRF）或服务器本机 CLI；**Bearer 令牌不能管理令牌** |
| D9 | 前缀定位 | 入口前缀（`[admin] path`）保留，仅用于「扫不到」，不再承担任何鉴权语义 |
| D10 | 命名空间路径 | 对外接口固定为 `<prefix>/v1/*`（与 `/api/*` 完全分开），发布即冻结 |
| D11 | 令牌默认有效期 | 创建时默认 90 天；允许显式选「长期有效」，界面/命令均给出风险提示 |
| D12 | 第二阶段范围 | 2026-12-19 按运维需求收敛：只开隧道读/启停/来源名单、连接日志、审计日志、全局国家名单；只使用 `GET`（读）与 `POST`（修改/动作），其余资源后置 |
| D13 | scope 关系 | 按实体分类、**严格独立、不隐含**：`health:read`、`metrics:read`、`tunnels:read`、`tunnels:write`、`logs:read`、`audit:read`、`security:read`、`security:write`；同一实体的 write 不自动带 read，各实体互不附带 |

## 1. 背景

管理面按公网远程运维部署（`[admin] bind` 可绑公网地址），因此「只有随机前缀保护」不成立：

- `/healthz` 返回版本、运行时长、数据库状态、在线会话/客户端数；
- `/readyz` 返回就绪状态；
- `/metrics` 返回逐隧道指标（带 `tunnel`、`kind` 标签）、在线数、流量、GeoIP 状态、
  安全拦截计数等；
- 三个端点都在 `require_auth` 之外，任何知道前缀的人可直接读取，无法审计、无法吊销。
- 管理 Web 端其余 `/api/*` 只有 Cookie + CSRF，脚本无法稳定自动化（会话会过期、需要模拟登录）。

本设计一次解决两件事：把三个端点收进鉴权体系；让脚本/监控用长期凭据调用对外接口，
且与浏览器会话彻底隔离。

## 2. 路由与命名空间（核心）

### 2.1 两个互不相交的命名空间

全部路由仍然挂在入口前缀 `<prefix>` 下；前缀之外依旧在 hyper service 层直接断连（不变）。

| 命名空间 | 路径 | 唯一认证方式 | 中间件 | CSRF |
| --- | --- | --- | --- | --- |
| Web 管理端（页面 + 自用会话接口） | `<prefix>/`、`<prefix>/ui/*`、`<prefix>/favicon.ico`、`<prefix>/api/*` | Cookie 会话 `frl_sid` | `require_session` | 非 GET/HEAD/OPTIONS 必须带 `X-CSRF-Token`（现状不变） |
| 对外接口（自动化） | `<prefix>/v1/*` | `Authorization: Bearer frl_api_...` | `require_bearer` + scope 声明 | 不做 CSRF 校验 |

说明：

- `/api/*` 是 **Web 前端专用**的会话接口（含 `/api/auth/*` 与 SDUI 的 `/api/ui/*`），
  不是对外 API；对外接口一律走 `/v1/*`，不在 `/api` 下开任何位置，避免两组中间件按路径
  前缀混叠。
- 登录前必须可达的只有 `<prefix>/`、`<prefix>/ui/*`、`<prefix>/favicon.ico`、
  `<prefix>/api/auth/login`；其余 Web 接口维持现有 `require_auth`。
- 禁止的共享行为（必须由测试钉死）：
  - Web 路由**完全不读取** `Authorization` 头，不存在「没 Cookie 就拿 Bearer 顶替」的回退；
  - 对外接口**完全不读取** `Cookie` 头、不校验 CSRF、**不设置**任何 Cookie；
  - 两条路径不共用同一个「多模式鉴权中间件」，代码结构上是两个独立 Router 各自
    `route_layer`，在顶层合并后再 `nest` 到前缀下。

### 2.2 对外接口 v1 路由

第一阶段（本次实现，替代三个旧端点）：

| 方法与路径 | scope | 说明 | 替代 |
| --- | --- | --- | --- |
| `GET <prefix>/v1/healthz` | `health:read` | 进程 + DB 健康，返回体与旧 `/healthz` 一致 | 旧 `<prefix>/healthz`（删除） |
| `GET <prefix>/v1/readyz` | `health:read` | 就绪状态，返回体与旧 `/readyz` 一致 | 旧 `<prefix>/readyz`（删除） |
| `GET <prefix>/v1/metrics` | `metrics:read` | Prometheus 文本指标，内容与旧 `/metrics` 一致 | 旧 `<prefix>/metrics`（删除） |

旧路径处理：`<prefix>/healthz`、`<prefix>/readyz`、`<prefix>/metrics` 路由直接删除，
落到前缀内 fallback（JSON 404），不再回任何数据；前缀外行为不变（断连）。

第二阶段（2026-12-19 落地）：只使用 `GET`（读）与 `POST`（修改/动作），不使用 PATCH / PUT / DELETE：

| 方法与路径（均在 `<prefix>/v1` 下） | 所需 scope | 语义 |
| --- | --- | --- |
| `GET /v1/tunnels` | `tunnels:read` | 隧道列表（`{items:[...]}`，与详情同构） |
| `GET /v1/tunnels/{id}` | `tunnels:read` | 单隧道资源 |
| `GET /v1/tunnels/{id}/acl` | `tunnels:read` | 读取来源名单（IP / 国家黑白名单） |
| `POST /v1/tunnels/{id}/enable` | `tunnels:write` | 启用/启动隧道（幂等，返回更新后的隧道） |
| `POST /v1/tunnels/{id}/disable` | `tunnels:write` | 停用/停止隧道（幂等，返回更新后的隧道） |
| `POST /v1/tunnels/{id}/acl` | `tunnels:write` | 全量覆盖来源名单（四字段必填，`""` 清空） |
| `GET /v1/logs/connections` | `logs:read` | 连接日志（`limit/stage/tunnel_id/errors`） |
| `GET /v1/audit` | `audit:read` | 审计日志（`limit`） |
| `GET /v1/security/countries` | `security:read` | 全局来源国家名单 |
| `POST /v1/security/countries` | `security:write` | 全量覆盖全局来源国家名单（两字段必填，`""` 清空） |

约束：
- handler 与 Web 端共用同一业务实现（隧道读/写复用 `TunnelWriter::update` 与来源策略校验，
  全局国家名单复用 `persist_security_patch`），但不复用认证/CSRF 层；`/api/auth/*`（登录、改密、
  登出）与令牌管理**永不进入 v1**（D8）。
- `POST .../acl` 只填来源名单四个字段（其它 `TunnelPatch` 字段为 `None`），未知字段 / 缺字段 400，
  非法 CIDR / 国家码与 GeoIP 库不可用 422；源码不会顺手改动目标、端口或启停。
- `security:write` 当前只覆盖 `/v1/security/countries`，不改其它安全策略字段。
- v1 写操作的审计与配置快照 actor 为 `token:<name>#<id>`，来源 IP 只取对端地址（不信任
  `X-Forwarded-For`）；`POST .../enable|disable` 已是目标状态时不重复写库与审计。
- 后续隧道新能力一律新增 `/v1/tunnels/{id}/<capability>` 子路径，不再加通用 PATCH。

### 2.3 对外接口未匹配路径也要先鉴权

Axum 的 `route_layer` 只作用于已匹配路由，fallback 不经过它。为避免未带令牌也能探测
`<prefix>/v1/*` 下的路径形状，`v1` 子路由用路由表内的兜底路由（`/v1`、`/v1/`、
`/v1/{*rest}`，`any`）承接未匹配路径，并与业务路由一起包在 `.layer(require_bearer)` 之内：

- 未带有效令牌访问任意 `<prefix>/v1/...` → 401（JSON 错误体）；
- 带有效令牌访问未定义路径 → 404（JSON 错误体）。

**不能**把兜底写成 `Router::fallback`：`admin.rs` 顶层还会调用 `app.fallback(not_found)`，
它会覆盖 `merge` 进来的 v1 fallback，未带令牌探测 `/v1/<任意>` 会落到全局 404（绕过
Bearer 且可按 401/404 枚举有效路径）。路由表内兜底不受顶层 fallback 影响，路由单测按
`serve` 同样的 `merge(v1)` + 顶层 fallback 顺序装配并钉住该行为。

## 3. 令牌模型与存储

### 3.1 表结构（迁移 `0006_api_tokens.sql`）

```sql
CREATE TABLE api_tokens (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    name         TEXT    NOT NULL UNIQUE,
    token_hash   TEXT    NOT NULL UNIQUE,
    scopes       TEXT    NOT NULL,           -- JSON 数组，如 ["health:read","metrics:read"]
    created_at   INTEGER NOT NULL,           -- 毫秒时间戳，与现有表一致
    created_by   TEXT    NOT NULL,           -- admin / cli
    expires_at   INTEGER,                    -- NULL = 长期有效
    last_used_at INTEGER,
    last_used_ip TEXT,
    revoked_at   INTEGER                     -- 吊销时间；记录保留
);
CREATE UNIQUE INDEX idx_api_tokens_token_hash ON api_tokens(token_hash);
```

- 只存 `token_hash = sha256_hex(token)`；**不存明文、不存前后缀提示**（与
  `clients.token_hash` 一致，不引入 `token_plain`）。
- 不进入配置快照、`frl config export`、`config import`（bundle 结构不变）；数据库备份
  会包含哈希，哈希本身不能用于认证。
- 名称 `1..=64` 字符，去首尾空白后唯一；`scopes` 必须非空且全部属于已知集合，写入前
  规范化排序去重；未知 scope 返回 400。
- 不设数量硬上限（管理端可查可吊销即可），但列表接口按 `id` 排序稳定输出。

### 3.2 令牌格式与生成

- 格式：`frl_api_` + 32 字节 OS 随机数的 base64url（无填充，43 字符），复用
  `auth::random_secret()` 的随机源；256 位熵，不做可读前缀。
- 只在创建响应/创建命令输出里出现**一次**；列表、审计、日志只出现 `name` 与 `id`。
- 校验：按 RFC 6750 解析 `Authorization`（scheme 大小写不敏感、恰好一个头、token 形状
  合法），失败一律 401，不区分「格式错 / 不存在 / 已吊销 / 已过期」，响应带
  `WWW-Authenticate: Bearer`。

### 3.3 Scope

| scope | 覆盖 |
| --- | --- |
| `health:read` | `GET /v1/healthz`、`GET /v1/readyz` |
| `metrics:read` | `GET /v1/metrics` |
| `tunnels:read` | `GET /v1/tunnels`、`GET /v1/tunnels/{id}`、`GET /v1/tunnels/{id}/acl` |
| `tunnels:write` | `POST /v1/tunnels/{id}/enable`、`/disable`、`/acl` |
| `logs:read` | `GET /v1/logs/connections` |
| `audit:read` | `GET /v1/audit` |
| `security:read` | `GET /v1/security/countries` |
| `security:write` | `POST /v1/security/countries` |

- 默认拒绝：每个 v1 路由必须通过类型化提取器声明所需 scope（如 `Scoped<HealthRead>`），
  handler 不声明 scope 就无法通过编译；**不允许**仅靠一张「路径 → scope」配置表（漏配即
  静默放行）。认证通过但 scope 不足返回 403（`insufficient_scope`）。
- scope 按实体分类、**严格独立不隐含**：`tunnels:write` 不含 `tunnels:read`，`security:write`
  不含 `security:read`，各实体之间互不附带；需要「先读后写」时同时勾选对应 read 与 write。
- 旧的通用 `read` / `write` 已取消且不保留兼容（对外 API 上线前即调整）：库里旧令牌的
  `scopes` JSON 若仍含旧值，按「无权限」处理（默认拒绝），重新创建令牌即可。
- 校验顺序：解析 Bearer → 查哈希 → 判吊销/过期 → 判路由所需 scope。无效令牌一律 401，
  有效令牌缺权限才 403。
- 修改类接口只用 `POST`；定义路径上的其它方法由 axum 返回 405。错误体沿用
  `{code, message}` 并统一 `Cache-Control: no-store`；状态码 400 / 401 / 403 / 404 /
  409 / 422 / 500。

## 4. 令牌管理与使用记录

### 4.1 管理入口（仅 Cookie 会话 + 本机 CLI）

Web 端（沿用 `/api/*` 前缀，全部在 `require_session` + CSRF 之后）：

| 方法与路径 | 说明 |
| --- | --- |
| `GET /api/api-tokens` | 列表：`id/name/scopes/created_at/created_by/expires_at/last_used_at/last_used_ip/status`，不返回哈希与明文 |
| `POST /api/api-tokens` | 创建 `{name, scopes, expires_at?}`（省略 `expires_at` 默认 90 天，传 `null` 表示长期有效并需前端二次确认）；响应 `{token, item}`，`Cache-Control: no-store`，`token` 只出现这一次 |
| `POST /api/api-tokens/{id}/revoke` | 吊销（幂等；已吊销不报错） |

SDUI 管理面新增「API 令牌」页（位置在设置/安全区，具体卡片布局实现时按 16/18 册规范）。

CLI（服务器本机直接读写同一 SQLite，不经过 HTTP，审计 actor 记 `cli`）：

- `frl api-token create --name <name> --scope <scope> [--scope ...] [--expires-days N]`
  （省略 `--expires-days` 默认 90 天；`N=0` 表示长期有效并打印风险提示）→ 标准输出仅打印
  一次令牌与提示；
- `frl api-token list`
- `frl api-token revoke <id|name>`

CLI 与运行中的服务端共享同一数据库文件（WAL）；因为鉴权**每次查库**，新建/吊销
**无需重启即刻生效**。

### 4.2 使用记录与审计

- `last_used_at` / `last_used_ip`：鉴权成功时更新；进程内按令牌节流（同一令牌最多每
  60 秒写一次库），写失败不影响请求；来源 IP 取连接对端地址（`ConnectInfo`），**不信任
  `X-Forwarded-For`**。
- 审计（`audit` 表）：记录令牌生命周期动作 `api_token.create`（名称、scope、过期策略）、
  `api_token.revoke`；v1 写操作同样入审计（`tunnel.enable` / `tunnel.disable` /
  `tunnel.update` / `security.update`，actor 为 `token:<name>#<id>`，IP 为对端地址）；
  逐请求使用不写审计（量太大）。
- 访问日志：记录认证身份 `token:<name>#<id>`（与 `admin` 区分），**任何日志不得出现
  `Authorization` 头或令牌原文**；认证失败只记状态码与对端 IP。
- 令牌吊销后：下一次请求立即 401；不做「长连接已建立即放行」。

## 5. 错误与响应约定

- v1 错误体沿用 `{ "code": "...", "message": "..." }`，状态码：400（JSON/字段/查询参数非法、
  未知字段、路径 `{id}` 非整数）、401（缺失/无效/过期/吊销）、403（`insufficient_scope` /
  `forbidden`）、404、405（方法不允许，仅允许 GET/POST；由 axum 直接返回，带 `Allow`、无
  JSON 体）、409（冲突）、422（语义校验失败，如非法 CIDR / 国家码、GeoIP 库不可用）、500；
  401 带 `WWW-Authenticate: Bearer`。
- `GET /v1/metrics` 的 `Content-Type` 沿用 Prometheus 文本类型（`text/plain; version=0.0.4`），
  其余 JSON。
- v1 响应统一 `Cache-Control: no-store`；不设置 Cookie。
- 管理面请求体上限（1 MiB）等通用层继续适用。

## 6. 安全审查（重新审查记录）

### 6.1 已覆盖的威胁与对应约束

| 威胁 | 处置 |
| --- | --- |
| 公网扫到管理面后读取 `/metrics`、`/healthz` | 三个端点迁入 v1，仅 Bearer；旧路径删除 |
| 浏览器会话与脚本令牌混用导致 CSRF/回退漏洞 | 两套 Router/中间件完全独立，互不读取对方凭据；测试矩阵钉死 |
| 令牌泄露后被用于提权（再签发新令牌） | 令牌管理只允许 Web 会话/本机 CLI，v1 不暴露令牌管理 |
| 令牌泄露后长期有效 | 支持过期与即时吊销；`last_used_at/ip` 可追踪；scope 最小化 |
| 令牌出现在日志/备份/导出里 | 仅存哈希；访问日志与审计脱敏；不进 config bundle |
| 暴力猜令牌 | 256 位随机数 + 哈希查库，不可行；无效请求成本与查一次 SQLite 相当 |
| 探测 v1 未定义路径 | `/v1/*` fallback 也在鉴权之后（§2.3） |
| 前缀被当作安全边界 | 文档与配置注释明确前缀只降低可发现性；鉴权不依赖前缀 |
| 明文传输泄露令牌（D5 已接受） | 不强制；保留 `bind` 公网且 `tls=false` 的启动 `warn`；部署文档明确建议 HTTPS/反代；新建令牌 UI 提示 |
| 伪造来源 IP | 不信任 `X-Forwarded-For`，仅记录对端地址；不用于鉴权（D6） |
| 入口前缀与 `/v1` 关键字冲突 | 前缀校验保留字列表加入 `v1`（与现有 `api`/`healthz` 等同列） |

### 6.2 接受的风险（明确不处理）

1. **明文 HTTP 接受 Bearer**（D5）：网络路径可被窃听；用户可自行启用 `[admin] tls = true`
   或在反代终止 TLS。服务端不做拦截，仅告警与文档提示。
2. **无 IP 绑定**（D6）：令牌被窃后可从任意来源使用；依靠 scope、过期、吊销与使用记录缓解。
3. **`tunnels:write` / `security:write` 令牌可改来源策略**：可启停隧道、改隧道来源名单
   或全局国家名单（全局只允许某国 / 拒绝某国会影响全部公网连接）；创建时必须让操作者
   明确选择 scope，UI 提示与 CLI 帮助逐项列出能力。
4. **公网管理面自身的连接洪泛 / 登录爆破**：登录已有账号级失败锁定；按 IP 的管理面
   fail2ban 不在本次范围（需另行决策）。
5. **`/metrics` 仍会显示隧道名等业务标签**：授权后可见，属于预期；无权限者 401。

### 6.3 复审中发现并已修正的设计点

- 初稿「`/api/*` 同时支持 Cookie 与 Bearer」与 D3/D4 冲突，改为独立 `/v1/*` 命名空间；
- `route_layer` 不覆盖 fallback，补「v1 fallback 也要先鉴权」约束（§2.3）；
- 初稿曾考虑在 Bearer 与 Cookie 并存时以 Bearer 优先，改为两个命名空间互不读取，杜绝歧义；
- 初稿的「非 TLS 非环回拒绝」与 D5 冲突，移除，只保留告警与文档提示；
- 初稿考虑内存缓存令牌，改为每次查库：换取吊销/新建即时生效与实现简单，指标抓取频率下开销可忽略。

## 7. 兼容性与影响面

1. **破坏性变更**：`<prefix>/healthz`、`<prefix>/readyz`、`<prefix>/metrics` 不再返回 200；
   仓库内全部调用方同批修改：
   - 10 个 e2e 脚本（`tcp/admin-path/admin-tls/config/guard/geo/recovery/sni/local/access-point`
     中对三个端点的等待与断言）、`tests/perf/perf-ci.sh`、`tests/ui/sdui.spec.ts`；
   - `.github/workflows/ci.yml` 容器冒烟：改为容器内 `docker exec frl api-token create ...`
     后带 Bearer 访问 `/v1/healthz`；
   - 测试脚本统一通过 CLI 现场创建临时令牌（不把令牌写进脚本文件或仓库）。
2. **文档同步**：`docs/implementation-plan/03-server-design/02-forwarding-api-and-observability.md`
   与 `09-revisions-m5-m8.md` 中「免鉴权」表述、`docs/deployment.md` 公网管理面与令牌使用
   章节、`docs/next-steps.md` F4 条目指向本文、`tests/e2e/README.md`；
   历史 `docs/changes/*` 不回改，实现时新增当日变更记录。
3. **数据库**：新增 `0006_api_tokens.sql`；旧库升级自动建表；`reject_legacy_schema` 逻辑
   自然把旧二进制打开新库视为「不认识的版本」拒绝，符合既有策略。
4. **UI**：新增令牌管理页（列表、创建一次性展示、吊销）；不动现有登录与其它页面。

## 8. 测试与验收

单元/路由测试至少钉住：

| 用例 | 期望 |
| --- | --- |
| 令牌创建 | 明文只在创建响应出现；库中仅有 SHA-256；名称重复 400；未知 scope 400 |
| 鉴权矩阵 | Web `/api/overview` 无 Cookie + 有效 Bearer → 401；Web 写接口有 Cookie 无 CSRF → 403（不受 Bearer 影响） |
| 鉴权矩阵 | `/v1/metrics` 仅 Cookie 无 Bearer → 401；有效 Bearer 无 CSRF → 200 |
| 鉴权矩阵 | `/v1/healthz` 用 `health:read` 令牌 → 200；用 `metrics:read` 令牌 → 403；用 `tunnels:write` 令牌 → 403（scope 不隐含） |
| 实体 scope | `tunnels:read` 不能调用 `POST .../enable|disable|acl` → 403；`tunnels:write` 不能 `GET /v1/tunnels*` → 403；`logs:read` 与 `audit:read` 互不可读对方接口；`security:read` / `security:write` 互不可用对方方法 |
| 隧道接口 | enable/disable 幂等、写库并记审计（actor `token:<name>#<id>`）；ACL 四字段必填、未知/缺字段 400、非法 CIDR/国家码 422、GeoIP 缺库 422（空名单清空不受缺库影响）；`PATCH` → 405 |
| 路径参数 | `/v1/tunnels/abc` → 400 JSON（`code = bad_request`）且 `Cache-Control: no-store`，不是 axum 默认纯文本 400 |
| 日志/审计接口 | 连接日志筛选与 stage 校验（非法 422）；审计返回写入记录；查询参数解析失败 400 |
| 全局国家名单 | GET/POST 往返、归一化、冲突 `warnings`、空串清空、未知/缺字段 400、非法国家码 422 |
| 失效令牌 | 不存在 / 格式错 / 已吊销 / 已过期 → 均 401，带 `WWW-Authenticate`，错误体不区分原因 |
| fallback | 完整装配（`merge(v1)` 后再挂顶层 `fallback`）下，无令牌访问 `/v1/anything`、`/v1`、`/v1/` → 401；有令牌 → v1 404 JSON（不被全局 fallback 覆盖） |
| 旧端点 | `<prefix>/healthz`、`/readyz`、`/metrics` → 404，且不泄露任何状态数据 |
| 吊销即时性 | 吊销后下一次请求立即 401，无需重启 |
| 日志与审计 | 访问日志/审计中不出现令牌原文与 `Authorization`；创建/吊销审计 actor 正确 |
| 明文 | 非 TLS 且非环回地址携带 Bearer → 正常 200（D5） |
| last_used 节流 | 连续请求只按窗口写库；记录的 IP 为对端地址，忽略 `X-Forwarded-For` |

验收口径：`cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test --all`
通过数不降低；`bash -n` 覆盖改动的 e2e 脚本；e2e 全部改走新路径后通过；文档四件套同步。

## 9. 实施拆分（建议顺序）

1. 迁移 `0006_api_tokens.sql` + `store/api_tokens.rs`（创建/查哈希/列表/吊销/更新使用记录）+ 单测；
2. `api_token.rs`：生成、格式校验、scope 集合、Bearer 提取器与独立中间件、错误映射；
3. `admin.rs` 拆出 `web_router` 与 `v1_router`；把 healthz/readyz/metrics handler 挪入
   v1 路由组，删除旧路由；补 fallback 鉴权与测试矩阵；
4. Web 管理接口 `/api/api-tokens*` + SDUI 页面 + 审计；
5. CLI `frl api-token …`；
6. 更新 e2e / perf / UI 测试 / CI 冒烟 / 文档；
7. 第二阶段运维接口于 2026-12-19 按修订范围实现（`admin/v1.rs`，8 个按实体 scope，仅 GET/POST）；
   其余资源（overview / clients 等）暂不开放，需要时按实体新增 scope 与路由。

## 10. 评审结论

- §0 的 D1–D13 已全部拍板，无待决事项；实现按本文执行。
- 实现时如发现与代码现状冲突，按「安全的默认值只收紧不放宽」原则处理并回写本文与变更记录。

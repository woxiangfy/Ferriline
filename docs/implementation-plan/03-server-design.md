# 方案与实施计划 · 服务端设计

> 本文件是 [方案与实施计划](../implementation-plan.md)（v4）的分册，正文按章节原样拆出，内容未改写。

## 6. 服务端设计

### 6.1 模块划分

```
crates/server/src/
├─ main.rs            # 装配：配置 → DB → 证书 → 承载 → 隧道监督 → 管理面 → 信号
├─ cli.rs             # 命令行参数定义（仅描述，不含行为）
├─ commands.rs        # 管理子命令：client / endpoint / setting / tunnel / admin / config
├─ tools.rs           # 内置自测：echo / bench / udp-bench（不依赖 DB）
├─ timefmt.rs         # 时间格式化（不引入日期库）
├─ config.rs          # 最小 TOML（4 项）+ env 覆盖
├─ bridge.rs          # 接入面：接入点监听注册（同端口 TCP+UDP 双 socket）、并发限流、握手鉴权、控制循环
├─ registry.rs        # 在线会话注册表（数据面与管理面共享）
├─ confighub.rs       # 配置版本 + 快照 + 推送（隧道/策略变更共用）
├─ tunnel.rs          # 隧道 supervisor：与 DB diff、起停监听、计数
│  └─ tcp.rs          # 公网监听、accept 限速、单连接转发
├─ udp.rs             # UDP 会话表与转发
├─ allocator.rs       # 端口区间；TunnelWriter 把「分配 + 写库」放进同一临界区
├─ security.rs        # 预设/策略矩阵、连接与探测限流
├─ policy.rs          # 单客户端策略（目标白名单 / 类型 / 流上限）
├─ enroll.rs          # 接入码生成（端点 × 方式拆 tcp/udp 条目，顺序取自 frl_proto::carrier::rank）
├─ auth.rs            # 管理面登录、会话、口令
├─ cert.rs            # 自签证书与 SPKI 指纹
├─ connlog.rs         # 连接日志批量落盘 + 保留期清理
├─ stats.rs           # 客户端上报统计的聚合
├─ store.rs           # 仓储根：类型、打开/迁移、种子
│  └─ clients / tunnels / endpoints / settings / logs / audit / bundle / tests
└─ admin.rs           # 路由装配、鉴权中间件
   ├─ error.rs        # 领域错误 → HTTP 状态码（可映射 409 的错误统一登记）
   └─ login / overview / clients / tunnels / endpoints / settings / policy_api
      / health / logs / audit
```

依赖方向：`main → admin/tunnel/bridge`；`admin → store/security/confighub/registry`；
`tunnel → store/registry/confighub/connlog`；`bridge → store/registry/security`；
`store/proto` 不依赖任何上层模块。承载与隧道类型的名称、加密属性、默认端口、
接入码顺序统一来自 `frl_proto::carrier` / `frl_proto::stream::StreamKind`。

引导顺序：读 TOML → 打开/迁移 DB → 首次启动生成管理员 → 读接入点配置并监听 → 读隧道配置并监听 → 启动管理面。

### 6.2 数据模型

```sql
CREATE TABLE clients (
  id               INTEGER PRIMARY KEY,
  name             TEXT    NOT NULL UNIQUE,
  token_hash       TEXT    NOT NULL,            -- SHA-256(token)，hex
  token_prev_hash  TEXT,                        -- 轮换宽限期
  enroll_expires_at INTEGER,                    -- 首次接入截止（NULL=不限）
  enrolled_at       INTEGER,                    -- 首次成功接入时间
  token_expires_at  INTEGER,                    -- 凭据有效期（NULL=不限）
  policy_json      TEXT    NOT NULL DEFAULT '{}',
  enabled          INTEGER NOT NULL DEFAULT 1,
  remark           TEXT,
  client_version    TEXT,
  client_hostname   TEXT,
  last_carrier     TEXT,
  online           INTEGER NOT NULL DEFAULT 0,
  last_seen_at     INTEGER,
  created_at       INTEGER NOT NULL
);
CREATE INDEX idx_clients_token ON clients(token_hash);
CREATE INDEX idx_clients_prev_token ON clients(token_prev_hash);

CREATE TABLE tunnels (
  id           INTEGER PRIMARY KEY,
  client_id    INTEGER NOT NULL REFERENCES clients(id) ON DELETE CASCADE,
  name         TEXT    NOT NULL,
  kind         TEXT    NOT NULL CHECK (kind IN ('tcp','udp')),
  public_port  INTEGER NOT NULL,
  target_host  TEXT    NOT NULL,
  target_port  INTEGER NOT NULL,
  enabled      INTEGER NOT NULL DEFAULT 1,
  state        TEXT    NOT NULL DEFAULT 'stopped',
  last_error   TEXT,
  created_at   INTEGER NOT NULL,
  UNIQUE (kind, public_port),
  UNIQUE (client_id, name)
);

-- ADR-014：接入面按接入点建模，管理员决定 0..N 个（迁移 0008）。
-- ADR-015：接入点 = 一个 ip:port + 该端口允许的接入方式列表（迁移 0010）。
-- 同端口同时勾 TCP 族与 quic 时服务端 bind 两个 socket（UDP 先、TCP 后）。
CREATE TABLE IF NOT EXISTS bridge_endpoints (
  id        INTEGER PRIMARY KEY,
  name      TEXT    NOT NULL UNIQUE,
  transport TEXT    NOT NULL,            -- 迁移 0010 后恒为 'tcp'（族由方式决定），保留列仅为兼容
  listen    TEXT    NOT NULL,            -- 如 0.0.0.0:8024
  path      TEXT    NOT NULL,            -- ws/wss/httpupgrade 升级路径，自动生成 /ws/<hex>
  methods   TEXT    NOT NULL,            -- 逗号分隔，如 tls,wss,httpupgrade,quic
  enabled   INTEGER NOT NULL DEFAULT 1
);
-- 原 carriers 表（承载元数据的 DB 副本）已随迁移 0010 删除；方式是否可用由端点 methods 决定。

CREATE TABLE connection_logs (
  id INTEGER PRIMARY KEY, tunnel_id INTEGER NOT NULL, client_id INTEGER NOT NULL,
  remote TEXT NOT NULL, started_at INTEGER NOT NULL, ended_at INTEGER,
  bytes_in INTEGER NOT NULL DEFAULT 0, bytes_out INTEGER NOT NULL DEFAULT 0, error TEXT
);
CREATE INDEX idx_conn_logs_time ON connection_logs(started_at DESC);

CREATE TABLE audit_logs (
  id INTEGER PRIMARY KEY, at INTEGER NOT NULL, actor TEXT NOT NULL,
  action TEXT NOT NULL, target TEXT, detail TEXT, ip TEXT
);
CREATE INDEX idx_audit_at ON audit_logs(at DESC);

CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
-- 管理面会话保存在进程内内存（重启即失效），不落库；0003 迁移已删除预留的 sessions 表
```

写入策略：连接日志**批量异步写**（环形队列 + 每 500ms/200 条刷盘），保留期默认 7 天；审计日志同步写（量小且必须可靠）。

### 6.3 端口分配器

- 状态：`HashSet<(kind, port)>` + 区间 + 保留端口集合。
- 分配：从区间尾部递增游标扫描，跳过占用与保留；TCP/UDP 分别 `bind` 试探（防系统占用）。
- 冲突：显式指定已占用端口返回 `409`，错误信息带占用者隧道名。
- 回收与自愈：删除/禁用即释放；启动以 DB 为准重建，绑定失败标 `state=error` 与 `last_error`，不阻塞其它隧道。

### 6.4 监听器与承载生命周期

- 接入点：**监听由接入点（`bridge_endpoints`）决定，热重建**。`bridge::Bridge` 持有会话上下文与运行中的监听集合，`reload()` 按 DB 差量启停：改端口/启停/增删接入点、改方式集合（signature = `listen|path|methods`）都立即生效，写操作返回 `applied` 与 `started/stopped/failed`，**不再返回 `restart_required`**。方式集合只替换协商集合，新连接按新集合协商、在线会话不受影响；停掉或改端口的接入点会断开其上的会话（客户端自动重连到其余接入点）。`POST /api/endpoints/reload` 供 CLI 改库后手动重载。证书首次启动生成后固定使用（换证书仍需重启，ADR-013）。
- 隧道：写库 → 广播 `ConfigChanged{revision}` → diff：
  - 新增 → bind + spawn；删除 → cancel；目标变化 → 只更新内存路由（不重建监听）；端口变化 → 删除 + 新增。
- 全量 `ConfigSync` 推给在线 客户端 ，收到 `ConfigAck` 后更新 `state`。
- 单隧道崩溃只影响自身，5s 后重试一次并记 `last_error`。

### 6.5 TCP 转发要点

- `accept` → 每 IP 连接上限 + 每隧道 accept 速率 → 查路由 → 取会话句柄。
- **取会话 = 选路**：`registry.session_of(client_id)` 在该客户端的多条会话里按 `settings.data_plane` 选一条——`primary_backup`（默认）取最早建立的那条，`round_robin` 轮转。选路只发生在新连接上，已在转发的流不会被搬走（TCP 迁移不可行）。
- 客户端离线：直接关闭（可配置 RST 或立即 FIN），指标记 `client_offline`。
- 每连接 span 携带 `tunnel_id / client_id / remote / stream_id / carrier`。
- `copy_bidirectional` 返回后写字节数；实时活动流计数入指标。

### 6.5.1 多会话注册表口径（ADR-014）

- 结构：`HashMap<client_id, Vec<SessionSlot>>`，插入顺序即建立顺序；`SessionGuard` 只摘自己那一条，摘空才算客户端离线（`set_online(false)` 与统计清理只在此时发生）。
- **同承载顶替**：同一客户端在同一承载上只保留最新会话。客户端进程被强杀时旧会话可能还挂着（QUIC 要等空闲超时），留着它会让主备选路指向对端已死的会话，新连接全被吞——新会话接入即顶掉旧会话并取消其控制面。
- 按客户端聚合的量：配置推送（每条会话各发一份，备线接管不能拿旧配置）、`kick`（取消全部会话）、`max_streams`（配额按客户端共享，否则并行接入等于把上限翻倍）、在线数（`sessions_online` 是会话数，`frl_clients_online` / `/api/overview` 的 `clients_online` 才是客户端数）。
- `/api/clients` 的每行带 `carriers`（该客户端当前各条会话的承载名），UI 承载列据此显示「wss + quic」这类多路状态。
- **`routed` 计数**：每条会话记录被 `session_of` 选中的次数，`/api/sessions` 带出。它是「这条线到底有没有在干活」的唯一直接证据——主备下备线应长期为 0，轮转下两条都该 > 0；若「在线但 `routed` 恒为 0」，说明对端已死而空闲超时还没到。
- **健康复位**：客户端重新接入时（`serve_session` 拿到会话后）调 `Supervisor::reset_health`，把该客户端名下所有 `down` 的隧道退回 `unknown`。不回退的话，掉线那 20s 里探测拿到的是「已死未收」的旧会话，会把目标误判成 down，客户端刚回来就吃「隧道不可用、快速拒绝」。

### 6.6 管理 REST API

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| POST | `/api/auth/login` / `/api/auth/logout` / `/api/auth/password` | 登录 / 注销 / 改口令（会话 Cookie） |
| GET | `/api/auth/me` | 当前用户 |
| GET | `/api/overview` | 在线数、隧道数、活动连接、流量、承载分布（在线数取自内存注册表） |
| GET | `/api/sessions` | 当前在线会话（客户端、承载、对端、接入时间、`routed` 选路次数）；同一客户端可有多行 |
| GET / POST | `/api/clients` | 列表 / 新建（**返回接入码**） || GET | `/api/clients/{id}/enroll` | 重新生成接入码（可选重签 token） |
| PATCH / DELETE | `/api/clients/{id}` | 改名/启停/删除 |
| POST | `/api/clients/{id}/token` | 轮换 token（含宽限期、是否立即踢出） |
| POST | `/api/clients/{id}/kick` | `GoAway` 踢下线 |
| GET / PUT | `/api/clients/{id}/policy` | 单客户端策略 |
| GET / POST | `/api/tunnels` | 列表 / 新建（`public_port` 可空 = 自动分配） |
| PATCH / DELETE | `/api/tunnels/{id}` | 改目标/启停/改端口 |
| GET | `/api/tunnels/{id}/stats` | 实时流数、字节数 |
| GET | `/api/logs/connections` | 连接日志查询 |
| GET / PATCH | `/api/security` | 全局策略与预设 |
| GET/POST/PUT/DELETE | `/api/endpoints` | 接入点列表与增删改（ADR-014/015：`listen` + `methods` 方式勾选，`path` 自动生成只读）；写操作后立即热重建监听，返回 `applied` / `started` / `stopped` / `failed`；列表额外带 `running` 与 `active_listen`（DB 期望态 vs 实际监听） |
| POST | `/api/endpoints/reload` | 手动重载监听（CLI 改过库、或上次重载有 `failed` 项时） |
| POST | `/api/endpoints/{id}/rotate-path` | 应急更换该端点的握手路径（旧接入码立即失效，需重发） |
| GET | `/api/audit` | 审计日志 |
| GET / PATCH | `/api/settings` | 9 项白名单：`public_host`、`port_range_start`、`port_range_end`、`port_range_reserved`、`log_retention_days`、`udp_session_idle_secs`、`max_udp_sessions_per_tunnel`、`admin_username`、`data_plane`；数值项越界 422、枚举值非法 422，未知键 400 |
| GET | `/metrics` | Prometheus 文本，管理面同端口，**免鉴权** |
| GET | `/api/metrics` | 同一批指标的 JSON 版，走会话鉴权 |

> 原设计的 `/api/ui/schema`（Budding 页面 Schema）随 ADR-006 变更一起放弃，UI 直接消费上述 REST。
> 约定：错误 `{code, message, field?}`；时间戳毫秒。登录失败限流为「同一用户名 5 次 / 5 分钟」，超出 429 并带 `retry_after_secs`。

### 6.7 Web UI

**形态**：`crates/server/src/ui/index.html` 单文件（约 25 KB），`include_str!` 编译进二进制，`GET /` 直接返回整页。无构建步骤、无外部请求、无 CDN 依赖，断网可用；品牌图标以 data URI 内嵌，另有 `/favicon.ico` 路由指向 `assets/brand/favicon.ico`（免鉴权，缓存 1 天）。

**交互**：左侧导航切页（登录 / 总览 / 客户端 / 隧道 / 接入点 / 安全策略 / 审计 / 设置 / 连接日志），每页一个 `render*` 函数；`api()` 统一封装 fetch——自动带 `X-CSRF-Token`、401 回登录页、错误体 `{code,message}` 直接展示。REST 是唯一契约，改字段时 UI 与后端必须同次改。

**页面要点**：

- 客户端页：新增后**一次性**展示接入码 + 复制按钮；列表带「主机 / 版本」列（`client_hostname` / `client_version`）；行内可改策略、轮换 token、踢下线。
- 隧道页：公网端口留空即自动分配；列表含 `state` 与实时 stats（客户端视角 + 服务端视角）。
- 安全策略页：预设切换、IP 白名单强制、伪装响应，以及 13 个数值项。
- 审计页：默认展示 200 条，只读。

**已放弃**：Budding SDUI、`/api/ui/schema`、构建期拉取脚本与 `assets/ui/manifest.json`（原因见 ADR-006；诉求由单文件方案原样满足）。

**已知约束**：单管理员，无多用户与权限位；页面平铺展示策略字段，不区分「只能在 TOML 改」的项（这些项由后端 422 拒绝）。

### 6.8 可观测性

- 日志：`tracing` + 可选 JSON，默认 info；连接级 trace 需 `--log-level debug`。输出到非终端时自动关闭 ANSI 颜色码，便于 grep。
- 指标（`/metrics`，Prometheus 文本，免鉴权）：`frl_up`、`frl_uptime_seconds`、`frl_sessions_online`（会话数）、`frl_clients_online`（客户端数，去重）、`frl_active_streams`、`frl_tunnels_running`、`frl_bytes_in_total` / `frl_bytes_out_total`、`frl_config_revision`、`frl_security_blocked_ips`、`frl_security_blocked_conns_total`、`frl_security_probe_limited_total`、`frl_security_preset{preset}`（三档各一条）、逐隧道 `frl_tunnel_active` / `frl_tunnel_total` / `frl_tunnel_dropped_total{tunnel,kind}`。无 histogram（延迟分位靠外部计时）。
- 健康检查：`/healthz`（进程 + DB）、`/readyz`（承载与监听就绪），均免鉴权。
- 优雅退出：`ready=false` → 取消监听与会话循环（写 `GoAway{retry_after_ms:3000}`）→ 轮询会话数直到 0 或 5s（`SHUTDOWN_GRACE`）→ 留 300ms 给连接日志刷盘 → 退出。Unix 监听 SIGTERM，Windows 只监听 Ctrl-C。

---

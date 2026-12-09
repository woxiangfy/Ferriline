# 方案与实施计划 · 服务端设计

> 本文件是 [方案与实施计划](../implementation-plan.md)（v4）的分册，正文按章节原样拆出，内容未改写。

## 6. 服务端设计

### 6.1 模块划分

```
crates/server/src/
├─ main.rs            # 装配：配置 → DB → 证书 → 承载 → 隧道监督 → 管理面 → 信号
├─ cli.rs             # 命令行参数定义（仅描述，不含行为）
├─ commands.rs        # 管理子命令：client / carrier / setting / tunnel / admin / config
├─ tools.rs           # 内置自测：echo / bench / udp-bench（不依赖 DB）
├─ timefmt.rs         # 时间格式化（不引入日期库）
├─ config.rs          # 最小 TOML（4 项）+ env 覆盖
├─ bridge.rs          # 承载接入：监听注册、并发限流、握手鉴权、控制循环
├─ registry.rs        # 在线会话注册表（数据面与管理面共享）
├─ confighub.rs       # 配置版本 + 快照 + 推送（隧道/策略变更共用）
├─ tunnel.rs          # 隧道 supervisor：与 DB diff、起停监听、计数
│  └─ tcp.rs          # 公网监听、accept 限速、单连接转发
├─ udp.rs             # UDP 会话表与转发
├─ allocator.rs       # 端口区间；TunnelWriter 把「分配 + 写库」放进同一临界区
├─ security.rs        # 预设/策略矩阵、连接与探测限流
├─ policy.rs          # 单客户端策略（目标白名单 / 类型 / 流上限）
├─ enroll.rs          # 接入码生成（端点排序取自 frl_proto::carrier）
├─ auth.rs            # 管理面登录、会话、口令
├─ cert.rs            # 自签证书与 SPKI 指纹
├─ connlog.rs         # 连接日志批量落盘 + 保留期清理
├─ stats.rs           # 客户端上报统计的聚合
├─ store.rs           # 仓储根：类型、打开/迁移、种子
│  └─ clients / tunnels / carriers / settings / logs / audit / bundle / tests
└─ admin.rs           # 路由装配、鉴权中间件
   ├─ error.rs        # 领域错误 → HTTP 状态码（可映射 409 的错误统一登记）
   └─ login / overview / clients / tunnels / carriers / settings / policy_api
      / health / logs / audit
```

依赖方向：`main → admin/tunnel/bridge`；`admin → store/security/confighub/registry`；
`tunnel → store/registry/confighub/connlog`；`bridge → store/registry/security`；
`store/proto` 不依赖任何上层模块。承载与隧道类型的名称、加密属性、默认端口、
接入码顺序统一来自 `frl_proto::carrier` / `frl_proto::stream::StreamKind`。

引导顺序：读 TOML → 打开/迁移 DB → 首次启动生成管理员 → 读承载配置并监听 → 读隧道配置并监听 → 启动管理面。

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

CREATE TABLE carriers (            -- 承载配置在 DB，不在 TOML
  name        TEXT PRIMARY KEY,     -- tls | wss | httpupgrade | quic | ws | tcp
  enabled     INTEGER NOT NULL,
  listen      TEXT    NOT NULL,     -- 如 0.0.0.0:8026
  secure      INTEGER NOT NULL DEFAULT 0,
  path        TEXT                  -- ws/wss/httpupgrade 的升级路径
);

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

- 承载：监听在服务端**启动时按 `carriers` 表一次性建立**，`PUT /api/carriers` 只写库并返回 `restart_required: true`；改监听 / 启停承载需重启进程（热切换承载监听留到 MVP 之后）。证书首次启动生成后固定使用，自定义证书与热重载同样后置（ADR-013）。
- 隧道：写库 → 广播 `ConfigChanged{revision}` → diff：
  - 新增 → bind + spawn；删除 → cancel；目标变化 → 只更新内存路由（不重建监听）；端口变化 → 删除 + 新增。
- 全量 `ConfigSync` 推给在线 客户端 ，收到 `ConfigAck` 后更新 `state`。
- 单隧道崩溃只影响自身，5s 后重试一次并记 `last_error`。

### 6.5 TCP 转发要点

- `accept` → 每 IP 连接上限 + 每隧道 accept 速率 → 查路由 → 取会话句柄。
- 客户端离线：直接关闭（可配置 RST 或立即 FIN），指标记 `client_offline`。
- 每连接 span 携带 `tunnel_id / client_id / remote / stream_id / carrier`。
- `copy_bidirectional` 返回后写字节数；实时活动流计数入指标。

### 6.6 管理 REST API

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| POST | `/api/auth/login` / `/api/auth/logout` / `/api/auth/password` | 登录 / 注销 / 改口令（会话 Cookie） |
| GET | `/api/auth/me` | 当前用户 |
| GET | `/api/overview` | 在线数、隧道数、活动连接、流量、承载分布（在线数取自内存注册表） |
| GET | `/api/sessions` | 当前在线会话（客户端、承载、对端、接入时间） |
| GET / POST | `/api/clients` | 列表 / 新建（**返回接入码**） |
| GET | `/api/clients/{id}/enroll` | 重新生成接入码（可选重签 token） |
| PATCH / DELETE | `/api/clients/{id}` | 改名/启停/删除 |
| POST | `/api/clients/{id}/token` | 轮换 token（含宽限期、是否立即踢出） |
| POST | `/api/clients/{id}/kick` | `GoAway` 踢下线 |
| GET / PUT | `/api/clients/{id}/policy` | 单客户端策略 |
| GET / POST | `/api/tunnels` | 列表 / 新建（`public_port` 可空 = 自动分配） |
| PATCH / DELETE | `/api/tunnels/{id}` | 改目标/启停/改端口 |
| GET | `/api/tunnels/{id}/stats` | 实时流数、字节数 |
| GET | `/api/logs/connections` | 连接日志查询 |
| GET / PATCH | `/api/security` | 全局策略与预设 |
| GET / PUT | `/api/carriers` | 承载列表与启停（证书只能改路径） |
| GET | `/api/audit` | 审计日志 |
| GET / PATCH | `/api/settings` | 8 项白名单：`public_host`、`port_range_start`、`port_range_end`、`port_range_reserved`、`log_retention_days`、`udp_session_idle_secs`、`max_udp_sessions_per_tunnel`、`admin_username`；数值项越界 422，未知键 400 |
| GET | `/metrics` | Prometheus 文本，管理面同端口，**免鉴权** |
| GET | `/api/metrics` | 同一批指标的 JSON 版，走会话鉴权 |

> 原设计的 `/api/ui/schema`（Budding 页面 Schema）随 ADR-006 变更一起放弃，UI 直接消费上述 REST。
> 约定：错误 `{code, message, field?}`；时间戳毫秒。登录失败限流为「同一用户名 5 次 / 5 分钟」，超出 429 并带 `retry_after_secs`。

### 6.7 Web UI

**形态**：`crates/server/src/ui/index.html` 单文件（约 25 KB），`include_str!` 编译进二进制，`GET /` 直接返回整页。无构建步骤、无外部请求、无 CDN 依赖，断网可用；品牌图标以 data URI 内嵌，另有 `/favicon.ico` 路由指向 `assets/brand/favicon.ico`（免鉴权，缓存 1 天）。

**交互**：左侧导航切页（登录 / 总览 / 客户端 / 隧道 / 承载 / 安全策略 / 审计 / 设置 / 连接日志），每页一个 `render*` 函数；`api()` 统一封装 fetch——自动带 `X-CSRF-Token`、401 回登录页、错误体 `{code,message}` 直接展示。REST 是唯一契约，改字段时 UI 与后端必须同次改。

**页面要点**：

- 客户端页：新增后**一次性**展示接入码 + 复制按钮；列表带「主机 / 版本」列（`client_hostname` / `client_version`）；行内可改策略、轮换 token、踢下线。
- 隧道页：公网端口留空即自动分配；列表含 `state` 与实时 stats（客户端视角 + 服务端视角）。
- 安全策略页：预设切换、IP 白名单强制、伪装响应，以及 13 个数值项。
- 审计页：默认展示 200 条，只读。

**已放弃**：Budding SDUI、`/api/ui/schema`、构建期拉取脚本与 `assets/ui/manifest.json`（原因见 ADR-006；诉求由单文件方案原样满足）。

**已知约束**：单管理员，无多用户与权限位；页面平铺展示策略字段，不区分「只能在 TOML 改」的项（这些项由后端 422 拒绝）。

### 6.8 可观测性

- 日志：`tracing` + 可选 JSON，默认 info；连接级 trace 需 `--log-level debug`。输出到非终端时自动关闭 ANSI 颜色码，便于 grep。
- 指标（`/metrics`，Prometheus 文本，免鉴权）：`frl_up`、`frl_uptime_seconds`、`frl_sessions_online`、`frl_active_streams`、`frl_tunnels_running`、`frl_bytes_in_total` / `frl_bytes_out_total`、`frl_config_revision`、`frl_security_blocked_ips`、`frl_security_blocked_conns_total`、`frl_security_probe_limited_total`、`frl_security_preset{preset}`（三档各一条）、逐隧道 `frl_tunnel_active` / `frl_tunnel_total` / `frl_tunnel_dropped_total{tunnel,kind}`。无 histogram（延迟分位靠外部计时）。
- 健康检查：`/healthz`（进程 + DB）、`/readyz`（承载与监听就绪），均免鉴权。
- 优雅退出：`ready=false` → 取消监听与会话循环（写 `GoAway{retry_after_ms:3000}`）→ 轮询会话数直到 0 或 5s（`SHUTDOWN_GRACE`）→ 留 300ms 给连接日志刷盘 → 退出。Unix 监听 SIGTERM，Windows 只监听 Ctrl-C。

---

# 方案与实施计划 · 服务端设计 · 分册一：模块划分与数据模型（§6.1–§6.4）

> 所属索引：[03-server-design.md](../03-server-design.md)（本分册收录 §6.1–§6.4）

## 6. 服务端设计

### 6.1 模块划分

```
crates/server/src/
├─ main.rs            # 装配：配置 → DB → 证书 → 接入点 → 隧道监督 → 管理面 → 信号
├─ cli.rs             # 命令行参数定义（仅描述，不含行为）
├─ commands.rs        # 管理子命令根：只做 mod + 再导出
│  └─ admin / api_token / client / config / db / endpoint / geoip / schedule
│     / service / setting / stats / tunnel
├─ tools.rs           # 内置自测：echo / bench / udp-bench（不依赖 DB）
├─ timefmt.rs         # 时间格式化：UTC / 服务器本地时区（chrono，越界回显原始毫秒）
├─ config.rs          # 最小 TOML（4 组键）+ env 覆盖
├─ bind.rs            # 公网监听套接字：统一 IPv4 / IPv6 双栈语义（v4 对端归一）
├─ bridge.rs          # 接入面装配与热重载：接入点监听注册（同端口 TCP+UDP 双 socket）、差量启停
│  ├─ admit.rs        # 准入（封禁/探测限流/并发上限）、承载协商、accept 循环
│  ├─ auth.rs         # 协议版本闸门 + `Hello` 阶段校验（拒绝原因 → Error 帧）
│  └─ session.rs      # 控制流握手、HelloAck/ConfigSync、会话读循环与收尾
├─ registry.rs        # 在线会话注册表（client_id → 会话槽位集合；选路与配额）
├─ confighub.rs       # 配置版本 + 快照 + 推送（隧道/策略变更共用）
├─ tunnel.rs          # 隧道 supervisor：与 DB diff、起停监听、组装运行期上下文
│  ├─ counters.rs     # 逐隧道计数（连接/字节/丢弃原因）与 accept 限速
│  ├─ policy.rs       # 来源策略 `SourcePolicy`（CIDR / 国家 / 限速 / PROXY 注入）
│  ├─ tcp.rs          # 公网监听、accept 限速、单连接转发
│  ├─ sni.rs          # SNI 分流：端口级监听与路由表（含 `reconcile_sni`）、按端口 accept、按域名 / 协议分流
│  ├─ local.rs        # 本机归属隧道（`kind='local'`）数据面：服务端直接连目标
│  ├─ resolve.rs      # 本机归属隧道的目标地址解析缓存（TTL 30s、上限 256）
│  ├─ reject.rs       # 被拒连接落表（隧道 × 规则 60s 汇总节流）
│  ├─ supervise.rs    # 隧道侧长驻任务崩溃自愈（accept / 收包循环共用）
│  └─ health.rs       # 目标健康状态单元（被动上报：采信 / 过期 / 复位，不做探测）
├─ udp.rs             # UDP 会话表与转发
├─ acl.rs             # 隧道级来源地址过滤（CIDR，deny 优先）
├─ geo.rs             # 来源国家黑白名单：本地 DB-IP CSV 加载、区间匹配与热重载
├─ allocator.rs       # 端口区间；TunnelWriter 把「分配 + 写库」放进同一临界区
├─ schedule.rs        # 隧道定时开关调度器（cron 规则、门闩 + 错过不补）
├─ security.rs        # 预设/策略矩阵（取值、合并、校验、运行时计数）
│  └─ abuse.rs        # fail2ban 与探测限流的滑动窗口状态
├─ client_policy.rs   # 单客户端准入策略（目标白名单 / 类型 / 流上限）
├─ enroll.rs          # 接入码生成（服务器级路径 + 启用端点方式并集；不含地址）
├─ auth.rs            # 管理面登录、会话、口令
├─ admin_prefix.rs    # 管理面入口前缀：解析、生成、校验（`[admin] path`）
├─ api_token.rs       # API 令牌纯数据层：格式、哈希与 scope 集合
├─ cert.rs            # 自签证书与 SPKI 指纹
├─ connlog.rs         # 连接日志三通道有界队列与批量落盘（清理由 `maintenance` 调度）
├─ traffic.rs         # 流量聚合采样器（计数器差值 → 分钟/小时/天；清理由 `maintenance` 调度）
├─ maintenance.rs     # 后台维护任务：串行清理流量聚合 / 连接日志 / 滥用状态，整轮最多一次 WAL checkpoint
├─ stats.rs           # 客户端上报统计的聚合
├─ metrics.rs         # 进程级指标（`/v1/metrics` 文本输出，`Metrics` 单例）
├─ ui/shell.html      # 管理面 SDUI 薄外壳（页面结构由 admin/ui/ 生成，见 16 册）
├─ store.rs           # 仓储根：类型、打开/迁移、种子
│  └─ api_tokens / audit / backup / bundle / clients / endpoints / logs
│     / schedules / settings / snapshots / traffic / tunnels / tests
├─ admin.rs           # 路由装配、鉴权中间件
│  ├─ error.rs        # 领域错误 → HTTP 状态码（冲突 409 / 参数非法 422 统一登记）
│  ├─ api_tokens.rs   # API 令牌管理与 Bearer 鉴权、scope 提取
│  ├─ v1.rs           # 对外接口 v1（Bearer）资源路由
│  ├─ ui/             # SDUI：外壳 / 路由表 / 页面 Schema / 构件（pages/ 每页一份）
│  └─ login / overview / clients / tunnels / endpoints / settings / policy_api
│     / snapshots / health / logs / audit / schedules / traffic
└─ tests.rs           # 跨模块服务端用例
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
  kind             TEXT    NOT NULL DEFAULT 'remote'
                   CHECK (kind IN ('remote','local')), -- 'local' = 服务端自身（本机转发）
  token_hash       TEXT    NOT NULL,            -- SHA-256(token)，hex；local 行用空串占位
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
-- 「服务端自身」只能有一行
CREATE UNIQUE INDEX idx_clients_local ON clients(kind) WHERE kind = 'local';

CREATE TABLE tunnels (
  id           INTEGER PRIMARY KEY,
  client_id    INTEGER NOT NULL REFERENCES clients(id) ON DELETE CASCADE,
  name         TEXT    NOT NULL,
  kind         TEXT    NOT NULL CHECK (kind IN ('tcp','udp','sni')),
  public_port  INTEGER NOT NULL,
  sni_host     TEXT    NOT NULL DEFAULT '',  -- sni 隧道必填，其它类型为空串
  protocol     TEXT    NOT NULL DEFAULT 'tls', -- ADR-019 域名隧道接受协议：tls/http/both（迁移 0005；非 sni 恒为 tls）
  target_host  TEXT    NOT NULL,
  target_port  INTEGER NOT NULL,
  allow_cidrs  TEXT    NOT NULL DEFAULT '',  -- 来源白名单（逗号分隔，空 = 不限）
  deny_cidrs   TEXT    NOT NULL DEFAULT '',  -- 来源黑名单，优先于白名单
  allow_countries TEXT NOT NULL DEFAULT '',  -- 来源国家白名单（逗号分隔，空 = 不限）
  deny_countries  TEXT NOT NULL DEFAULT '',  -- 来源国家黑名单，优先于白名单
  rate_kbps    INTEGER NOT NULL DEFAULT 0,   -- 每方向限速，0 = 不限（UDP 恒 0）
  max_conns    INTEGER NOT NULL DEFAULT 0,   -- 迁移 0002：公网在途连接上限，0 = 不限（UDP 恒 0）
  log_denied   INTEGER NOT NULL DEFAULT -1,  -- 迁移 0003：拒绝入表三态 -1 跟随 / 0 不记 / 1 强制记
  proxy_proto  TEXT    NOT NULL DEFAULT 'none', -- PROXY 注入：none / v1 / v2（仅 tcp / sni）
  enabled      INTEGER NOT NULL DEFAULT 1,
  state        TEXT    NOT NULL DEFAULT 'stopped',
  last_error   TEXT,
  created_at   INTEGER NOT NULL,
  UNIQUE (kind, public_port, sni_host),
  UNIQUE (client_id, name)
);

-- ADR-015：接入点 = 一个 ip:port + 该端口允许的接入方式；ADR-016：握手路径升为服务器级
-- settings.bridge_path，端点表不再有 path 列（ADR-014/015/016 均已并入 0001_init.sql）。
-- methods 是 JSON 数组；quic 走 UDP，其余走 TCP，同一端口号因此可同时 bind 两个 socket。
CREATE TABLE IF NOT EXISTS bridge_endpoints (
  id        INTEGER PRIMARY KEY,
  name      TEXT    NOT NULL UNIQUE,
  listen    TEXT    NOT NULL,            -- 如 0.0.0.0:8024
  methods   TEXT    NOT NULL,            -- JSON 数组，如 ["wss","httpupgrade","quic"]
  enabled   INTEGER NOT NULL DEFAULT 1
);
-- 原 carriers 表（承载元数据的 DB 副本）已删除；方式是否可用由端点 methods 决定。

-- 配置快照：每次配置变更或回滚落一条完整 bundle
CREATE TABLE config_snapshots (
  revision    INTEGER PRIMARY KEY,
  actor       TEXT    NOT NULL,
  reason      TEXT    NOT NULL DEFAULT '',
  bundle_json TEXT    NOT NULL,
  created_at  INTEGER NOT NULL
);

CREATE TABLE connection_logs (
  id INTEGER PRIMARY KEY, tunnel_id INTEGER NOT NULL, client_id INTEGER NOT NULL,
  remote TEXT NOT NULL, started_at INTEGER NOT NULL, ended_at INTEGER,
  bytes_in INTEGER NOT NULL DEFAULT 0, bytes_out INTEGER NOT NULL DEFAULT 0, error TEXT,
  -- 迁移 0003：conn（进过转发）/ denied（被闸门拒绝，字节恒 0）
  stage TEXT NOT NULL DEFAULT 'conn'
);
CREATE INDEX idx_conn_logs_time ON connection_logs(started_at DESC);

CREATE TABLE audit_logs (
  id INTEGER PRIMARY KEY, at INTEGER NOT NULL, actor TEXT NOT NULL,
  action TEXT NOT NULL, target TEXT, detail TEXT, ip TEXT
);
CREATE INDEX idx_audit_at ON audit_logs(at DESC);

CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
-- 管理面会话保存在进程内内存（重启即失效），不落库；预留的 sessions 表在迁移合并进 `0001` 时已删掉
```

写入策略：连接日志**批量异步写**（`denied / failed / ok` 三通道有界队列，容量 4096 / 2048 / 8192，各自满时头丢保留最新，每通道每 500ms 或满 200 条刷盘并分块写库；见 23 册），所有未入库路径（队列满 / 写任务已退出 / 写库失败）计入 `frl_connlog_dropped_total` 与按 `class` / `reason` 拆分的 `frl_connlog_dropped_reason_total`（同类告警限频 10s，避免丢弃高峰把日志打爆）。存储边界是**两道闸**：`log_retention_days`（默认 3 天）+ `log_max_rows`（默认 200 万行，0 为不限，超出按最旧优先削顶）——只按天数约束不住体积（同样 7 天，低频几万行、高频几亿行）。清理时分 5000 条一批删除（单条 DELETE 几千万行会长期占住 SQLite 写锁）；三类清理由后台维护任务（`maintenance::run_once`）串行执行，整轮 DELETE 到行才统一做一次 `wal_checkpoint(TRUNCATE)` 回收 WAL；审计日志同步写（量小且必须可靠），写失败在 `Store::insert_audit` 单点计 `frl_audit_write_failed_total`。**被闸门拒绝的连接也进这张表**（15 册，迁移 `0003`）：`stage` 列区分 `conn`（进过转发）与
`denied`（被来源 ACL / 国家名单拒绝，`bytes_*` 恒 0、起止同一时刻）。默认**关**，由
`settings.log_denied_connections`（全局）与 `tunnels.log_denied`（`-1` 跟随 / `0` 强制关 /
`1` 强制记）合成；开启后每（隧道, 规则）**60s 最多一行**，行内 `error` 的次数是「上一个窗口
被合并掉多少条」（首条立即写，写完不回填），因此记录条数答「被拒过几次窗口」、指标
`frl_tunnel_dropped_reason_total` 答「一共拒了多少次」，两者口径不同不可互相当真。


### 6.2.1 流量聚合（分钟 / 小时 / 天）

三层表 `traffic_minute` / `traffic_hour` / `traffic_day`（0001），主键 `(bucket_start, tunnel_id, client_id)`，`WITHOUT ROWID` 另加 `(tunnel_id, bucket_start)` 索引。**数据来源是每分钟采样隧道计数器的差值，不是逐连接累加**：字节与连接数都是单调计数器，差值累加即精确总量；采样不碰数据面热路径，也不受连接日志队列丢弃影响。计数器回退（隧道重建 / 进程重启）按「本期值即当前值」处理，与 Prometheus 的 counter reset 口径一致。桶按采样时刻回退一分钟对齐整分，每个差值正好对应刚走完的一分钟；三档在同一事务里 UPSERT，层间天然一致，重启最多丢一个采样周期。

保留期是三道独立配置：`traffic_minute_days`（默认 3）、`traffic_hour_days`（默认 60）与 `traffic_day_days`（默认 400，上限 3650 天），三档均由后台维护任务周期清理（`maintenance::run_once`，按桶分批删除，整轮删到行才统一 checkpoint）；`frl stats purge --keep-days N` 是立刻清一次日层的手动入口。查询走 `GET /api/stats/traffic`：按起点自动选最细的可覆盖档位，并限制返回点数，超出部分由服务端 `GROUP BY` 再聚合；响应由服务端按 `step` 补零成稠密点（带 `ts_ms`），附 `totals` 合计与 `axis`（IEC 单位、除数、上限）及缩放后的绘图字段，前端只做声明式绑定。

### 6.3 端口分配器

- 状态：`HashSet<(kind, port)>` + 区间 + 保留端口集合。
- 分配：从区间尾部递增游标扫描，跳过占用与保留；TCP/UDP 分别 `bind` 试探（防系统占用）。
- 冲突：显式指定已占用端口返回 `409`，错误信息带占用者隧道名。
- 回收与自愈：删除/禁用即释放；启动以 DB 为准重建，绑定失败标 `state=error` 与 `last_error`，不阻塞其它隧道。

### 6.4 监听器与承载生命周期

- 接入点：**监听由接入点（`bridge_endpoints`）决定，热重建**。`bridge::Bridge` 持有会话上下文与运行中的监听集合，`reload()` 按 DB 差量启停：改端口/启停/增删接入点、改方式集合（signature = `listen|methods`）都立即生效，写操作返回 `applied` 与 `started/stopped/failed`，**不再返回 `restart_required`**；握手路径是服务器级设置（ADR-016），变化时只更新协商计划、不重绑监听。方式集合只替换协商集合，新连接按新集合协商、在线会话不受影响；停掉或改端口的接入点会断开其上的会话（客户端自动重连到其余接入点）。`POST /api/endpoints/reload` 供 CLI 改库后手动重载。证书首次启动生成后固定使用（换证书仍需重启，ADR-013）。
- 隧道：写库 → 广播 `ConfigChanged{revision}` → diff：
  - 新增 → bind + spawn；删除 → cancel；目标变化 → 只更新内存路由（不重建监听）；端口变化 → 删除 + 新增。
  - **停止监听 = 停服务**：取消令牌同时下发给该隧道的每条在途连接（`TunnelCtx.cancel`），禁用 / 删除 / 改端口时在途连接被强制收尾，不会出现「隧道已经关了，老连接还能继续用」（只有新连接被拒）。
- 全量 `ConfigSync` 推给在线客户端，收到 `ConfigAck` 后更新 `state`。
- 单隧道崩溃只影响自身：`bind` 失败记 `last_error` 并等下一轮对齐；**accept 任务本身被外层监管**（`tcp::spawn_accept`），任务 panic 或非取消退出后按 200ms → 30s 指数退避重建监听（端口被抢时同样退避重试），重建次数进 `frl_tunnel_restarts_total`——这条计数是「DB 还写着 running、端口其实死过」的唯一外部证据。


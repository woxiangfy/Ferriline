# 方案与实施计划 · 服务端设计

> 本文件是 [方案与实施计划](../implementation-plan.md)（v4）的分册；正文按章节拆出，并随实现修订回写，与代码不符时以代码为准。

## 6. 服务端设计

### 6.1 模块划分

```
crates/server/src/
├─ main.rs            # 装配：配置 → DB → 证书 → 接入点 → 隧道监督 → 管理面 → 信号
├─ cli.rs             # 命令行参数定义（仅描述，不含行为）
├─ commands.rs        # 管理子命令根：只做 mod + 再导出
│  └─ client / endpoint / setting / tunnel / config / admin / db
├─ tools.rs           # 内置自测：echo / bench / udp-bench（不依赖 DB）
├─ timefmt.rs         # 时间格式化（不引入日期库）
├─ config.rs          # 最小 TOML（4 组键）+ env 覆盖
├─ bridge.rs          # 接入面装配与热重载：接入点监听注册（同端口 TCP+UDP 双 socket）、差量启停
│  ├─ admit.rs        # 准入（封禁/探测限流/并发上限）、承载协商、accept 循环
│  ├─ auth.rs         # 协议版本闸门 + `Hello` 阶段校验（拒绝原因 → Error 帧）
│  └─ session.rs      # 控制流握手、HelloAck/ConfigSync、会话读循环与收尾
├─ registry.rs        # 在线会话注册表（client_id → 会话集合；选路与配额）
├─ confighub.rs       # 配置版本 + 快照 + 推送（隧道/策略变更共用）
├─ tunnel.rs          # 隧道 supervisor：与 DB diff、起停监听、组装运行期上下文
│  ├─ counters.rs     # 逐隧道计数（连接/字节/丢弃原因）与 accept 限速
│  ├─ policy.rs       # 来源策略 `SourcePolicy`（CIDR / 国家 / 限速 / PROXY 注入）
│  ├─ tcp.rs          # 公网监听、accept 限速、单连接转发
│  ├─ sni.rs          # SNI 分流：端口级监听与路由表（含 `reconcile_sni`）、按端口 accept、读 ClientHello、查路由表
│  └─ health.rs       # 目标健康状态单元（被动上报：采信 / 过期 / 复位，不做探测）
├─ udp.rs             # UDP 会话表与转发
├─ acl.rs             # 隧道级来源地址过滤（CIDR，deny 优先）
├─ allocator.rs       # 端口区间；TunnelWriter 把「分配 + 写库」放进同一临界区
├─ security.rs        # 预设/策略矩阵（取值、合并、校验、运行时计数）
│  └─ abuse.rs        # fail2ban 与探测限流的滑动窗口状态
├─ client_policy.rs   # 单客户端准入策略（目标白名单 / 类型 / 流上限）
├─ enroll.rs          # 接入码生成（服务器级路径 + 启用端点方式并集；不含地址）
├─ auth.rs            # 管理面登录、会话、口令
├─ cert.rs            # 自签证书与 SPKI 指纹
├─ connlog.rs         # 连接日志批量落盘 + 保留期清理
├─ traffic.rs         # 流量聚合采样器（计数器差值 → 分钟/小时/天）
├─ stats.rs           # 客户端上报统计的聚合
├─ metrics.rs         # 进程级兜底计数器（探测丢弃、协议拒绝等）
├─ ui/index.html      # 管理面（当前为单文件内嵌页；SDUI 落地后只剩薄 shell，见 16 册）
├─ store.rs           # 仓储根：类型、打开/迁移、种子
│  └─ clients / tunnels / endpoints / settings / logs / traffic / audit
│     / bundle / snapshots / backup / tests
└─ admin.rs           # 路由装配、鉴权中间件
   ├─ error.rs        # 领域错误 → HTTP 状态码（冲突 409 / 参数非法 422 统一登记）
   └─ login / overview / clients / tunnels / endpoints / settings / policy_api
      / snapshots / health / logs / audit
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
  rate_kbps    INTEGER NOT NULL DEFAULT 0,   -- 每方向限速，0 = 不限
  enabled      INTEGER NOT NULL DEFAULT 1,
  state        TEXT    NOT NULL DEFAULT 'stopped',
  last_error   TEXT,
  created_at   INTEGER NOT NULL,
  UNIQUE (kind, public_port, sni_host),
  UNIQUE (client_id, name)
);

-- ADR-014：接入面按接入点建模，管理员决定 0..N 个（迁移 0008）。
-- ADR-015：接入点 = 一个 ip:port + 该端口允许的接入方式（迁移 0010）。
-- ADR-016：握手路径升为服务器级 settings.bridge_path（迁移 0011 删除 path 列）。
-- methods 是 JSON 数组；quic 走 UDP，其余走 TCP，同一端口号因此可同时 bind 两个 socket。
CREATE TABLE IF NOT EXISTS bridge_endpoints (
  id        INTEGER PRIMARY KEY,
  name      TEXT    NOT NULL UNIQUE,
  listen    TEXT    NOT NULL,            -- 如 0.0.0.0:8024
  methods   TEXT    NOT NULL,            -- JSON 数组，如 ["wss","httpupgrade","quic"]
  enabled   INTEGER NOT NULL DEFAULT 1
);
-- 原 carriers 表（承载元数据的 DB 副本）已随迁移 0010 删除；方式是否可用由端点 methods 决定。

-- 配置快照（迁移 0007）：每次配置变更或回滚落一条完整 bundle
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

写入策略：连接日志**批量异步写**（有界队列 + 每 500ms/200 条刷盘），队列满即丢弃并计入 `frl_connlog_dropped_total`（告警限频 10s，避免丢弃高峰把日志打爆）。存储边界是**两道闸**：`log_retention_days`（默认 3 天）+ `log_max_rows`（默认 200 万行，0 为不限，超出按最旧优先削顶）——只按天数约束不住体积（同样 7 天，低频几万行、高频几亿行）。清理时分 5000 条一批删除（单条 DELETE 几千万行会长期占住 SQLite 写锁），删完执行 `wal_checkpoint(TRUNCATE)` 回收 WAL；审计日志同步写（量小且必须可靠）。**被闸门拒绝的连接也进这张表**（15 册，迁移 `0003`）：`stage` 列区分 `conn`（进过转发）与
`denied`（被来源 ACL / 国家名单拒绝，`bytes_*` 恒 0、起止同一时刻）。默认**关**，由
`settings.log_denied_connections`（全局）与 `tunnels.log_denied`（`-1` 跟随 / `0` 强制关 /
`1` 强制记）合成；开启后每（隧道, 规则）**60s 最多一行**，行内 `error` 的次数是「上一个窗口
被合并掉多少条」（首条立即写，写完不回填），因此记录条数答「被拒过几次窗口」、指标
`frl_tunnel_dropped_reason_total` 答「一共拒了多少次」，两者口径不同不可互相当真。


### 6.2.1 流量聚合（分钟 / 小时 / 天）

三层表 `traffic_minute` / `traffic_hour` / `traffic_day`（迁移 0012），主键 `(bucket_start, tunnel_id, client_id)`，`WITHOUT ROWID` 另加 `(tunnel_id, bucket_start)` 索引。**数据来源是每分钟采样隧道计数器的差值，不是逐连接累加**：字节与连接数都是单调计数器，差值累加即精确总量；采样不碰数据面热路径，也不受连接日志队列丢弃影响。计数器回退（隧道重建 / 进程重启）按「本期值即当前值」处理，与 Prometheus 的 counter reset 口径一致。桶按采样时刻回退一分钟对齐整分，每个差值正好对应刚走完的一分钟；三档在同一事务里 UPSERT，层间天然一致，重启最多丢一个采样周期。

保留期是两道独立配置：`traffic_minute_days`（默认 3）与 `traffic_hour_days`（默认 60），分钟 / 小时层按桶分批删除后 checkpoint；**日层不自动清理**，由 `frl stats purge --keep-days N` 显式删除并写审计。查询走 `GET /api/stats/traffic`：按起点自动选最细的可覆盖档位，并限制返回点数，超出部分由服务端 `GROUP BY` 再聚合。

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
- 全量 `ConfigSync` 推给在线 客户端 ，收到 `ConfigAck` 后更新 `state`。
- 单隧道崩溃只影响自身：`bind` 失败记 `last_error` 并等下一轮对齐；**accept 任务本身被外层监管**（`tcp::spawn_accept`），任务 panic 或非取消退出后按 200ms → 30s 指数退避重建监听（端口被抢时同样退避重试），重建次数进 `frl_tunnel_restarts_total`——这条计数是「DB 还写着 running、端口其实死过」的唯一外部证据。

### 6.5 TCP 转发要点

- `accept` → 准入闸门 → 查路由 → 取会话句柄。闸门顺序固定为「来源 ACL → 国家名单 → 目标健康 → **隧道级并发上限** → accept 速率」：前三道拒绝的流量不消耗 accept 令牌，隧道级上限同样在限速之前判；被上限拒绝计入 `dropped_by_reason.tunnel_limit`（`frl_tunnel_dropped_reason_total{reason="tunnel_limit"}`）。
- **域名隧道路由（ADR-019，`kind='sni'` + `protocol`）**：同一端口的路由表条目为 `Route { ctx, protocol }`。`handle()` 先 peek 1 字节再分配缓冲：`0x16` → TLS 取 SNI（4 KiB），其余 → HTTP/1.x 取 `Host`（8 KiB），共用 3 s deadline；域名归一化后 `route_lookup` 判三种结果——命中 → 进 `admit` 原样转发；域名命中但 `protocol` 不接受该协议 → 按该隧道计 `reason="protocol"`（`RejectKey::Protocol`，受拒绝入表三态控制）；未命中 → 只加 `frl_sni_unmatched_total`（无隧道归属，不入拒绝日志）。`reconcile_sni` 比较 `protocol` 变化时置 `structural`。
- **隧道级并发上限（`tunnels.max_conns`）**：0 = 不限，按公网侧在途连接数（TCP）/ 会话数计，SNI 隧道也各算一份；只拦单条热门隧道吃掉整个客户端 `max_streams_per_client` 的情况。UDP 隧道不用这一列（容量单位是会话，见 `max_udp_sessions_per_tunnel`），写入非 0 会被 422 拒绝。
- **取会话 = 选路**：`registry.session_of(client_id)` 在该客户端的多条会话里按 `settings.data_plane` 选一条——`primary_backup`（默认）取最早建立的那条，`round_robin` 轮转。选路只发生在新连接上，已在转发的流不会被搬走（TCP 迁移不可行）。
- 客户端离线：直接关闭（可配置 RST 或立即 FIN），指标记 `client_offline`。
- 每连接 span 携带 `tunnel_id / client_id / remote / stream_id / carrier`。
- `relay` 返回后写字节数（含每方向限速与半关闭静默兜底）；**失败路径同样结算**——`RelayError` 带回出错前已搬运的字节（RST / 会话中断不能把已传流量记成 0）。隧道停用 / 删除走 `relay_limited_with_cancel`：取消命中返回 `Ok(RelayReport { cancelled: true, .. })`，字节照常结算，`forward` 记一条「隧道已停用或删除，连接被强制关闭」的连接日志。字节统一走 `TunnelCounters::add_in/add_out`：同时更新逐隧道计数与进程级累计；`active`/`total` 只在会话取到且流头写成功后才计数，不再把「客户端离线、配额用尽、开流失败」算成连接。

### 6.5.1 多会话注册表口径（ADR-014）

- 结构：`HashMap<client_id, Vec<SessionSlot>>`，插入顺序即建立顺序；`SessionGuard` 只摘自己那一条，摘空才算客户端离线（`set_online(false)` 只在此时发生）。
- **客户端上报统计按会话归集**：`StatsHub` 以 `(client_id, session_id)` 为键保存快照，会话结束即移除自己那份，查询某隧道时跨会话求和。以 `client_id` 整表覆盖会让 tcp 族与 quic 族的快照每 30s 互相顶掉，重连归零的那条还会覆盖另一条的健康累计值。
- **同承载顶替**：同一客户端在同一承载上只保留最新会话。客户端进程被强杀时旧会话可能还挂着（QUIC 要等空闲超时），留着它会让主备选路指向对端已死的会话，新连接全被吞——新会话接入即顶掉旧会话并取消其控制面。
- 按客户端聚合的量：配置推送（每条会话各发一份，备线接管不能拿旧配置）、`kick`（取消全部会话）、`max_streams`（配额按客户端共享，否则并行接入等于把上限翻倍）、在线数（`sessions_online` 是会话数，`frl_clients_online` / `/api/overview` 的 `clients_online` 才是客户端数）。
- `/api/clients` 的每行带 `carriers`（该客户端当前各条会话的承载名），UI 承载列据此显示「wss + quic」这类多路状态。
- **`routed` 计数**：每条会话记录被 `session_of` 选中的次数，`/api/sessions` 带出。它是「这条线到底有没有在干活」的唯一直接证据——主备下备线应长期为 0，轮转下两条都该 > 0；若「在线但 `routed` 恒为 0」，说明对端已死而空闲超时还没到。
- **会话 RTT**：每条会话记一个 `RttSample`（`registry.rs`），由控制面**旁路在心跳上**实测——回完对端 `Pong` 后再发一个自己的 `Ping`，对端回 `Pong` 时用 `Instant` 求差；`ts` 填会话相对毫秒，不碰两端时钟。会话建立时先探一次，所以列表不用等 15s。`/api/sessions` 给逐会话值，`/api/clients` 给该客户端所有会话的**最小值**（回答「这台机器快不快」）；超过 45s（3 个心跳）没有新采样即视为过期，返回 `null` 让 UI 显示 `-`。存值用 `ms + 1`，因为 0ms 是合法测量值。无 wire 变更、客户端零改动。
- **健康复位**：客户端重新接入时（`serve_session` 拿到会话后）调 `Supervisor::reset_health`，把该客户端名下所有 `down` 的隧道退回 `unknown`。`down` 只对「客户端在线时目标到底通不通」成立；掉线期间客户端不再产生真实连接，也就没有新证据，不复位的话它刚回来就会吃「隧道不可用、快速拒绝」，而它的新连接正是重新判定的唯一途径。
- **健康完全被动**：服务端不再为健康开任何流（v3 删除了 `Probe` 流）。客户端的真实 TCP 数据流在连目标那一步就顺手判定——成功一次即 `up`，连续 2 次「拒绝 / 不可达 / 超时」即 `down`（成功一次清零），从未连接保持 `unknown`，`down` 后 90s 无新证据退回 `unknown`。结论随 `StatsSync` 上报（`TunnelStats.health`），状态变化时客户端额外补发一次（200ms 去抖、最少间隔 5s）。服务端以 `HealthCell` 存「值 + 最近证据时间」：超过两个上报周期（60s）没有更新即视为 `unknown`；客户端离线（会话被移除、不再上报）自然过期。**`unknown` 不采信**：它是「这条会话没有证据」而不是结论——主备选路下备用会话永远分不到流、每 30s 恒报 `unknown`，照单全收会周期性抹掉主会话刚报的 `down` / `up`，快速拒绝就时灵时不灵；`down` 的退场由 60s 过期完成，不需要客户端显式报 `unknown`。`StatsHub` 的跨会话合并同口径（`unknown` 不参与「最新一份」竞争）。`accept` 闸门的 `target_down` 快速拒绝读的就是这个聚合值，零流量隧道不会被判死。

### 6.5.2 本机归属隧道（「服务端自身」）

- **建模**：`clients` 里保留一条 `kind='local'` 的内置行（名称 `server-self`，启动时幂等补齐，部分唯一索引保证只有一行）。隧道的 `client_id` 照常指向它——外键、唯一键、`tunnel_defs`、connlog 与日聚合全都不用改。
- **数据面**：`TunnelCtx.local` 为真时 `forward` 不走 `registry`，直接 `TcpStream::connect(target)` → 可选 PROXY 前缀 → `relay_limited`；UDP 会话的上游换成本地 connected `UdpSocket`（不再向客户端开流、不分帧）。目标存在 `Arc<RwLock<(host, port)>>` 里，改目标不必重建监听，后续连接立刻走新地址。
- **同口径的三件事**：健康判定（成功一次 `up`、连续 2 次网络层失败 `down`，阈值与客户端共用 `frl_proto::HEALTH_FAIL_THRESHOLD`，判据共用 `frl_proto::target`）、PROXY 前缀（复用 `StreamHead::proxy_prefix`）、计数（`active`/`total` 仍从「目标连上」开始记）。**UDP 不产生健康证据**：客户端侧对 UDP 也不判定（UDP 没有「连上」这一步，`connect` 只解析地址），本机侧若判定就会出现「本机恒 `up`、远端恒 `unknown`」的分裂，因此 UDP 隧道的健康一律 `unknown`、不做快速拒绝。
- **不适用**：客户端侧的 `allowed_kinds` 与 `target_allowlist`——本机归属没有客户端配置可依，这类隧道只受服务端侧策略（来源 ACL / 国家名单 / 限速 / accept 速率）约束。创建页与文档必须写明这一点，避免误以为目标白名单也管本机隧道。
- **管理面约束**：`kind='local'` 的行拒绝改名 / 启停 / 删除 / 重置接入码 / 踢下线 / 写入客户端策略（422）——最后一项尤其重要：策略里的 `target_allowlist` / `allowed_kinds` 对它一条都不生效，允许写入只会让人误以为已生效。要停就停它名下的隧道；`client_count` 与新客户端上限不计入这条行（`WHERE kind='remote'`），`config export` 也不导出它（导入端开库时会自动补一条）。
- **并发**：远端隧道的配额按客户端会话结算（`registry::try_acquire_stream`），本机归属没有会话，于是复用同一个设置值 `max_streams_per_client`，只把计数维度换成「这条隧道」（`tunnel/local.rs` 的 `Inflight`，先加后判、超限回滚并发 `drop{reason="quota"}`）。取值来自安全策略快照（`Security::current()`，`PATCH /api/security` 后经 `reload` 生效），不新增设置项，也不让本机形态成为唯一不受并发约束的形态。UDP 会话仍受 `max_udp_sessions_per_tunnel` 约束。

### 6.6 管理 REST API

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| POST | `/api/auth/login` / `/api/auth/logout` / `/api/auth/password` | 登录 / 注销 / 改口令（会话 Cookie） |
| GET | `/api/auth/me` | 当前用户 |
| GET | `/api/overview` | 在线数、隧道数、活动连接、流量、承载分布（在线数取自内存注册表） |
| GET | `/api/sessions` | 当前在线会话（客户端、承载、对端、接入时间、`routed` 选路次数、`rtt_ms`）；同一客户端可有多行 |
| GET / POST | `/api/clients` | 列表 / 新建（**返回接入码**） |
| GET | `/api/clients/{id}/enroll` | 重新生成接入码（可选重签 token） |
| PATCH / DELETE | `/api/clients/{id}` | 改名/启停/删除 |
| POST | `/api/clients/{id}/token` | 轮换 token（含宽限期、是否立即踢出） |
| POST | `/api/clients/{id}/kick` | `GoAway` 踢下线 |
| GET / PUT | `/api/clients/{id}/policy` | 单客户端策略 |
| GET / POST | `/api/tunnels` | 列表 / 新建（`public_port` 可空 = 自动分配）；列表一次性取服务端与客户端统计快照（`StatsHub::snapshot_all`），避免逐行加锁与 O(T²) 查找 |
| PATCH / DELETE | `/api/tunnels/{id}` | 改目标/启停/改端口 |
| GET | `/api/tunnels/{id}/stats` | 实时流数、字节数（客户端视角跨会话求和） |
| GET | `/api/logs/connections` | 连接日志查询 |
| GET | `/api/stats/traffic` | 流量聚合查询：`tier` 取 `auto` / `minute` / `hour` / `day`，`from` / `to`（UTC 秒）、`tunnel_id` / `client_id`、`max_points`；自动选档并按 `step` 降采样 |
| GET / PATCH | `/api/security` | 全局策略与预设。GET 返回 `effective`（三层合并后的生效值）、`baseline`、`presets`（三档预设基线，供 UI 切换前预览）、`overrides`（显式覆盖项，`null` 已剔除）与 TOML 只读项；PATCH 只提交改动字段，另接受 `reset: ["key", ...]` 把指定项恢复为「继承预设基线」（与同名字段的赋值互斥，同时出现返回 422） |
| GET/POST/PUT/DELETE | `/api/endpoints` | 接入点列表与增删改（ADR-014/015：`listen` + `methods` 方式勾选；ADR-016：握手路径为服务器级只读设置，列表额外返回 `bridge_path`）；写操作后立即热重建监听，返回 `applied` / `started` / `stopped` / `failed`；列表额外带 `running` 与 `active_listen`（DB 期望态 vs 实际监听） |
| POST | `/api/endpoints/reload` | 手动重载监听（CLI 改过库、或上次重载有 `failed` 项时） |
| POST | `/api/endpoints/rotate-path` | 应急轮换**服务器级**握手路径（旧接入码立即失效，需重发） |
| GET | `/api/config/snapshots` | 配置快照列表（revision / actor / reason / 时间 / 大小） |
| GET | `/api/config/snapshots/{revision}` | 单条快照（不下发口令哈希与 token 哈希） |
| GET | `/api/config/current` | 与快照同构的当前配置（回滚差异预览） |
| POST | `/api/config/rollback` | 回滚到指定 revision（产生新 revision；口令与版本号不回滚） |
| GET | `/api/audit` | 审计日志 |
| GET / PATCH | `/api/settings` | 12 项白名单：`public_host`、`port_range_start`、`port_range_end`、`port_range_reserved`、`log_retention_days`、`log_max_rows`（0 = 不限）、`traffic_minute_days`、`traffic_hour_days`、`udp_session_idle_secs`、`max_udp_sessions_per_tunnel`、`admin_username`、`data_plane`；数值项越界 422、枚举值非法 422，未知键 400 |
| GET | `/metrics` | Prometheus 文本，管理面同端口，**免鉴权** |
| GET | `/api/metrics` | 同一批指标的 JSON 版，走会话鉴权 |
| GET | `/api/ui/shell` | 外壳 Schema（`admin` 壳 + 品牌 + 主题）；会话鉴权，`no-cache` + `ETag`（命中 304） |
| GET | `/api/ui/routes` | 路由表：菜单 / 页签 / 路由级权限都从它派生，**按账号裁剪**（无权限的页不进表） |
| GET | `/api/ui/pages/{key}` | 单页 Schema，**每次请求实时生成**（`overview`/`clients`/`tunnels`/`endpoints`/`security`/`settings`/`snapshots`/`logs`/`audit`）；未知 key 404、无权限 403 |
| GET | `/api/ui/fragments/{name}` | 抽屉与局部刷新用的片段 Schema（如某客户端的隧道列表） |

> UI 的形态是 Schema 驱动（SDUI）：`GET /` 只下发薄 shell，页面结构由上述 `/api/ui/*` 每请求返回，**数据仍只走本表其余 REST**（Schema 里只写绑定，不嵌数据）。
> 原设计中静态的 `/api/ui/schema`（一次拉全量页面描述）不再存在——每页一个端点、按需拉取。详见 [16-ui-sdui.md](16-ui-sdui.md)。
> 约定：错误 `{code, message, field?}`；时间戳毫秒。登录失败限流为「同一用户名 5 次 / 5 分钟」，超出 429 并带 `retry_after_secs`。

### 6.7 Web UI

**形态**：Schema 驱动（SDUI）。`GET /` 只下发**薄 shell**（约 40 行 HTML：一个挂载点 + 引 `/ui/vendor/budding.js` + 一段 boot 脚本，按 `[admin] path` 注入前缀），
页面结构与交互由 `/api/ui/{shell,routes,pages/*,fragments/*}` **每请求返回的 JSON** 决定；渲染由 Budding 1.9.4 完成。
运行时产物（`budding.js` 1.06 MiB、`budding.css`、图标子集、`manifest.json`）放 `assets/ui-vendor/<版本>/`，`include_bytes!` 编译进二进制、经 `/ui/vendor/*` 下发，
**日常构建不联网、不需要 Node**；品牌图标仍内嵌，`/favicon.ico` 指向内置副本（免鉴权，缓存 1 天）。

**三层结构**：`admin`（后台壳：侧栏 + 顶栏 + 内容区）+ `outlet`（路由出口，按当前路由拉该页 Schema）+ 路由表（`/api/ui/routes`）。
菜单、页签、面包屑、路由级权限**全部是路由表的投影**，不接受第二份菜单配置。见 [16-ui-sdui.md](16-ui-sdui.md)。

**数据契约**：Schema 里**不嵌数据**。表格 / 列表 / 统计走节点 `source` 或 `table.remote`，指回 §6.6 的 REST；
页码、排序、筛选由组件映射为 query string，接口参数名不一致时在 Schema 侧用表达式适配，**不改 REST**。写操作用 `form` + `validateApi` + `confirm` 动作链。

**鉴权与 CSRF**：`/api/ui/*` 全部要会话；同源 fetch 自动带 `frl_sid`。业务请求由内核发出，因此服务端在原「`X-CSRF-Token` 头必须匹配」之外
增加**双提交回退**——头缺失时比对同值 Cookie `frl_csrf`（非 HttpOnly、`SameSite=Lax`），登录与 `/api/auth/*` 不放宽。
`/api/ui/*` 响应 `Cache-Control: no-cache` + `ETag`（输入含 `UiCtx` 全字段与版本），命中 304。

**页面要点**：

- 客户端页：新增后**一次性**展示接入码 + 复制按钮；列表带「主机 / 版本」列（`client_hostname` / `client_version`）；行内可改策略、轮换 token、踢下线。
- 隧道页：公网端口留空即自动分配；列表含 `state` 与实时 stats（客户端视角 + 服务端视角），可编辑来源 ACL、限速与 SNI；「最近连接」抽屉读 `/api/ui/fragments/<name>`。
- 安全策略页：预设与伪装、容量、限流 / 封禁、凭据有效期四组（13 个数值项）；Geo 未启用时国家名单那张卡**不出现在 JSON 里**。
- 配置快照页：历史列表、差异预览与精确回滚。
- 审计页：默认展示 200 条，只读。

**路由模式**：迁移期用 hash（`#/clients`，零服务端改动），收尾期切 `history`（`/clients`）——那时 axum 需对 `GET` + `Accept: text/html` 的未命中路径回退到 shell，
且回退规则不得吞掉 `/api/*` 与 `/ui/*` 的 404。

**已知约束**：单管理员，无多用户与权限位（路由表的 `permission` 先留给后续多角色，当前靠「不进表」实现不可见）；
页面平铺展示策略字段，不区分「只能在 TOML 改」的项（这些项由后端 422 拒绝）。

### 6.8 可观测性

- 日志：`tracing` + 可选 JSON，默认 info；连接级 trace 需 `--log-level debug`。输出到非终端时自动关闭 ANSI 颜色码，便于 grep。
- 指标（`/metrics`，Prometheus 文本，免鉴权）：`frl_up`、`frl_uptime_seconds`、`frl_sessions_online`（会话数）、`frl_clients_online`（客户端数，去重）、`frl_active_streams`、`frl_tunnels_running`、`frl_bytes_in_total` / `frl_bytes_out_total`、`frl_config_revision`、`frl_security_blocked_ips`、`frl_security_blocked_conns_total`、`frl_security_probe_limited_total`、`frl_security_preset{preset}`（三档各一条）、兜底计数 `frl_sni_unmatched_total`（域名端口上没有匹配路由，TLS / HTTP 共用） / `frl_relay_stalled_total` / `frl_admin_miss_total` / `frl_proto_reject_total` / `frl_proto_legacy_total` / `frl_connlog_dropped_total`、按接入方式与失败原因的握手失败计数 `frl_carrier_handshake_failed_total{carrier,reason}`（`carrier` 取已实现方式名或 `unknown`，`reason` 取 `timeout` / `tls` / `http` / `ws` / `http_upgrade` / `rejected` / `io`）、逐隧道 `frl_tunnel_active` / `frl_tunnel_total` / `frl_tunnel_failed_total` / `frl_tunnel_healthy` / `frl_tunnel_dropped_total{tunnel,kind}` 与按原因拆分的 `frl_tunnel_dropped_reason_total{tunnel,kind,reason}`（`rate_limit` / `acl` / `protocol` / `geo` / `target_down` / `table_full` / `queue_full` / `offline` / `quota` / `oversize` / `open_stream` / `tunnel_limit`）。无 histogram（延迟分位靠外部计时）。
- 累计流量的口径：`frl_bytes_in_total` / `frl_bytes_out_total` 与 `/api/overview` 的 `bytes_in` / `bytes_out` 读**进程级**单调计数器；逐隧道 `bytes_in` / `bytes_out` 表示「自该监听建立起」，隧道禁用 / 改端口 / 重建监听会归零，因此不能求和当作累计值。
- 健康检查：`/healthz`（进程 + DB）、`/readyz`（承载与监听就绪），均免鉴权。
- 优雅退出：`ready=false` → 取消监听与会话循环（写 `GoAway{retry_after_ms:3000}`）→ 轮询会话数直到 0 或 5s（`SHUTDOWN_GRACE`）→ 留 300ms 给连接日志刷盘 → 退出。Unix 监听 SIGTERM，Windows 只监听 Ctrl-C。

---

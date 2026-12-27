# 方案与实施计划 · 总体架构与关键设计决策（ADR-001~019）

> 本文件是 [方案与实施计划](../implementation-plan.md)（v4）的分册；正文按章节拆出，并随实现修订回写，与代码不符时以代码为准。

## 3. 总体架构

### 3.1 拓扑

```mermaid
flowchart LR
  U["公网用户 / 运维"]

  subgraph S["服务端 Ferriline（公网主机）"]
    E1["接入点 default · 0.0.0.0:8024<br/>TCP: wss · httpupgrade（按首字节 + ALPN 协商；tls 仅调试）<br/>UDP: quic（同端口号，双 socket）"]
    MUX["会话层<br/>yamux 或 QUIC 原生多流"]
    REG["隧道注册表"]
    L1["TCP 监听 :10001"]
    L2["UDP 监听 :10002"]
    ADMIN["管理面 127.0.0.1:8080<br/>REST + Schema 驱动 UI（SDUI）"]
    DB[("SQLite")]
    E1 --> MUX
    MUX --> REG
    L1 --> REG
    L2 --> REG
    REG --> DB
    ADMIN --> DB
    ADMIN --> REG
  end

  subgraph A["客户端 A（内网主机）"]
    AG1["frlc<br/>--token frl1://…"]
    T1[("127.0.0.1:22")]
    AG1 --> T1
  end

  subgraph B["客户端 B（内网主机）"]
    AG2["frlc"]
    T2[("127.0.0.1:3306")]
    AG2 --> T2
  end

  U --> L1
  U --> L2
  E1 <-->|"会话 1：TCP 面"| AG1
  E1 <-->|"会话 2：UDP 面（同一端口号，同客户端并行）"| AG1
  E1 <-->|"会话 1：TCP 面"| AG2
```

### 3.2 客户端接入时序（零配置）

```mermaid
sequenceDiagram
  participant A as frlc
  participant S as Ferriline 服务端

  A->>A: 解析接入码（token + 路径 + 方式 + SPKI pin）+ `--server` 地址
  A->>S: 对所有接入点并发建连（TCP 面与 UDP 面各一条）
  S-->>A: TLS / QUIC 握手（按 pin 校验服务端证书）
  S->>S: TCP 面按首字节 + ALPN 判定承载（tls / wss / httpupgrade / ws / tcp）
  A->>S: open_stream + Hello{proto_ver, carrier, token}
  S->>S: SHA-256(token) 查表 → 校验启用/过期/白名单/承载策略
  S-->>A: HelloAck{heartbeat, config_revision, carriers}
  S-->>A: ConfigSync{tunnels, policy}
  A-->>S: ConfigAck
  S->>S: 隧道 state=running，UI 显示在线
```

### 3.3 一次公网 TCP 连接的生命周期

```mermaid
sequenceDiagram
  participant U as 公网用户
  participant S as Ferriline 服务端
  participant A as 客户端 
  participant T as 内网服务

  U->>S: connect :10001
  S->>S: 查 tunnel_id → 客户端在线? 配额够?
  S->>A: 按选路策略取会话 → open_stream + 流头 {tunnel_id, kind=tcp}
  A->>A: 校验 tunnel_id 归属 + target_allowlist
  A->>T: connect 127.0.0.1:22
  A-->>S: 流可用（首字节回传即证明）
  S->>U: 双向转发（splice / 用户态拷贝）
  U-->>S: FIN
  S->>A: 半关闭写端，等待对端 EOF
  A->>T: shutdown(Write)
  S->>S: 统计字节、写连接日志、释放 stream
```

### 3.4 进程内任务模型

- 1 个 `tokio` 多线程 runtime（默认 `worker_threads = CPU`）。
- 每个接入点两个 accept/listen 任务（ADR-015：一个接入点一个端口号）：TCP socket 在 accept 后按首字节 + ALPN 分流接入方式（`tls` / `wss` / `httpupgrade` / `ws` / `tcp`），UDP socket 只有 `quic`；每个任务只承诺该端点勾选的方式。
- 每个客户端可同时持有多条会话（典型 TCP 面 + UDP 面各一条）：读控制帧、心跳、下发配置、执行 `GoAway` 各一条任务；数据面选哪条会话按 DB 策略，默认主备。
- 每个 客户端会话一个任务：读控制帧、心跳、下发配置、执行 `GoAway`。
- 每条业务连接 1 个转发任务（TCP）或 1 个 UDP 会话任务。
- 管理面独立 `axum` server，独立端口、独立中间件栈。
- 全局 `CancellationToken` 树：进程 → 承载监听 → 会话 → 隧道监听 → 连接。

---

## 4. 关键设计决策（ADR）

**ADR-001 承载可插拔，默认 `wss` / `httpupgrade` / `quic`，连接时可选**
（原设计默认 `tls`；ADR-016 起裸 `tls` 与明文 `ws` / `tcp` 降为调试方式，不默认勾选、不进接入码。）
两个 trait：`Carrier`（拨号/监听，产出双向字节通道）与 `Session`（`open_stream`/`accept_stream`）。字节通道（tcp/tls/ws/wss/httpupgrade）上跑 yamux；`quic` 直接以 `quinn::Connection` 实现 `Session`，避免双重 mux。
理由：不同环境放行不同形态（只放 80/443、屏蔽 UDP、禁止自定义端口），部署方按环境选。
代价：多一套适配层与测试矩阵。控制：适配层 ≤ 300 行、只做通道转换；统一一致性契约（5.10）+ 矩阵测试；承载可 feature 裁剪。

**ADR-002 代理类型：MVP 只做 TCP + UDP**，`kind` 预留扩展值。
补充（2026-12-09）：新增 `sni` 隧道——同一个公网端口按 ClientHello 的 `server_name` 分流到不同隧道，只读不终结 TLS，仍属端口映射而非 HTTP 代理。

**ADR-003 端口归服务端所有**：`public_port` 可空，空则分配器在区间内分配；显式指定需校验区间、保留端口、冲突（同协议同端口唯一）。

**ADR-004 DB 为唯一真相，服务端配置最小化**
TOML 只保留 `data_dir`、`[admin]`（`bind` / `tls` / `tls_cert` / `tls_key` / `path`，另兼容 `ui` 且仅接受 `sdui`）、`[security]`（`allow_insecure` / `allow_plaintext_token`）、`[log]`（`level` / `format`）；其中 `data_dir`、`admin.bind`、`log.*`、`allow_plaintext_token` 可由 `FRL_*` 环境变量覆盖。接入点与方式勾选、端口区间、保留端口、策略、限额、日志保留期全部存 DB，UI 可改、热生效。
理由：nps 的双来源与「配置改了没生效」是主要运维事故来源；DB 可审计、可回滚、可远程改。
代价：引导顺序固定（读 TOML → 打开 DB → 建管理员 → 读接入点 → 建监听）；DB 损坏时只能靠备份恢复（`frl db restore` 或 `frl config import`）。

**ADR-005 存储：SQLite（`sqlx` + bundled）**，WAL + `busy_timeout`，迁移走 `migrations/`。

**ADR-006 Web UI：Schema 驱动（SDUI），结构每请求由服务端返回**
管理面 = **极薄 shell（约 40 行 HTML）+ 每次请求由服务端生成的页面 JSON**。渲染交给 Budding（JSON Schema 驱动的 SDUI 运行时）：
`GET /` 下发 shell，`GET /api/ui/routes` 给路由表（菜单 / 页签 / 路由级权限都从它投影），`GET /api/ui/pages/{key}` 每页一个端点、**每次请求实时生成**；
Budding 运行时（`budding.js` / `.css` / 图标 / manifest）编译期嵌入二进制、从 `/ui/vendor/*` 下发，**日常构建不联网、不需要 Node**。
数据仍只走 REST：Schema 里只写结构、动作与绑定（`source` / `table.remote`），**不嵌数据**。
理由：UI 结构属于服务端（权限、能力开关本就只存在于服务端），把它放在 HTTP 响应里才不会两边各写一份"哪些字段该出现"；同时页面从 3078 行手写 HTML 降为一个 shell。
**决策轨迹**（保留，不抹掉）：2026-12-09 曾以「构建期要从内部站点拉 `budding.js/css`、环境不可达」为由降级为单文件内嵌 HTML；
2026-12-14 该前提被推翻（站点 200 可达，且 1.9.4 提供零构建发行版与 `embed` 的 `extensions` 白名单，零 Node 也能配路由表与平台适配），因此恢复 SDUI。
代价：改 Schema 要编译（无前端热更新）；「加一个字段」仍是 REST + Schema 两处（用共享列常量 + 快照测试压低）；排障多一跳。
风险外部化：Budding 内部开发中，锁 1.9.4 + `manifest.json` sha256 + UI 冒烟。详见 [16-ui-sdui.md](16-ui-sdui.md)。

**ADR-007 安全策略三层模型**
`preset` 基线 → DB `settings.security`（UI 可改、热生效）→ `clients.policy_json`（单客户端覆盖）。字段级合并；**弱化安全的开关（`allow_insecure`）只能在 TOML 改**；`strict` 下单客户端只能收紧不能放宽。

**ADR-008 协议演进**：帧头带 `proto_ver`；不兼容直接 `Error{protocol_mismatch}`；小版本忽略未知消息类型。

**ADR-009 不自研加密与混淆协议**：加密只用 TLS 1.3 / QUIC 的 AEAD；混淆仅限流量整形（帧大小抖动、pad 到固定块）、伪装响应（未授权探测返回可配置假 404）、伪装路径（`path`/`Host` 可配）。

**ADR-010 客户端零配置：一条接入码 + 一组有序地址**
接入码是单个字符串，内嵌 token、**服务器级握手路径与方式并集**、服务端证书 SPKI 指纹、可选显示名：
`frl1://<base64url({"v":3,"t":"<token>","p":"/ws/abc123","m":["wss","httpupgrade","quic"],"pin":"sha256:…"})>`
理由：客户端不需要「CA 路径、传输类型」等配置项，也不需要在自签证书时关校验。**地址不进接入码**——服务端的公网 IP 与端口映射（NAT / 反代）由客户端 `--server host:port[,port]` 显式给出，避免把错误的公网地址固化进凭据；多个地址是**有序故障切换候选**（同一时刻只用一个，故障或不稳定才切下一个，切走不主动切回）。一条码的 token/pin 只属于一台服务器，多台独立服务器各发一条码；要一个进程连多台时重复 `--token`/`--server` 按顺序配对。
代价：客户端从「一条码」变成「码 + 地址」；所有接入点共用同一条握手路径（ADR-016），换路径会作废全部已发出的码。为调试仍支持 `--token <裸 token>` + `--pin`/`--carrier`/`--path`，此时可使用未写进接入码的 `tls` / `ws` / `tcp`；其中 `ws` / `wss` / `httpupgrade` 必须显式给 `--path`（固定路径 `/__frl/bridge` 已删除，没有兜底）。
有效期以服务端为准（不进接入码，避免客户端可篡改或与服务端漂移）；接入码内仅保留可选 `exp` 提示，供 客户端本地提前告警。

**ADR-011 管理面默认不启用 TLS**
默认只监听 `127.0.0.1:8080`；远程运维走 SSH 隧道或前置 Nginx（文档给出配置）。若绑定非 loopback，启动 WARN + UI 横幅。理由：管理面 TLS 需要额外证书生命周期管理，而单管理员场景用隧道/反代更简单；等有多人协作再考虑。
补充（2026-12-10，第二梯队 D）：提供**可选**自签 TLS——`[admin] tls = true` 后只监听 HTTPS，证书落 `data_dir/admin_tls/`；默认行为不变。

**ADR-012 认证用 Bearer token over TLS，不做 HMAC 挑战应答**
服务端只存 token 的 SHA-256，无法对挑战做验签（验签需要持有明文密钥）；若为此把 token 加密存库，就多了一套密钥管理，收益却不如直接上 mTLS。因此：token 随 `Hello` 在 TLS 通道内传输，服务端按 `SHA-256(token)` 查库比对，配合限速与 fail2ban。
补充：明文承载（`tcp`、`ws`、明文 `httpupgrade`）默认拒绝携带 token（`allow_plaintext_token=false`），避免 token 明文过网。

**ADR-013 证书：MVP 用自签自动生成 + 接入码内 SPKI pin**
首次启动在 `data_dir/tls/` 用 `rcgen` 生成自签证书（SAN 含主机名与监听 IP，权限 0600），所有加密承载共用；接入码内嵌 SPKI 指纹，客户端只认 pin，不依赖系统 CA，也不需要传递任何 CA 文件。
理由：证书申请/续期/上传私钥/吊销是独立的复杂工程，先挪出 MVP 关键路径；SPKI pin 的强度足够。
代价：换证书或换机器后需重新发放接入码；不支持用户自带证书。
后续：自定义证书（DB 只存路径）、热重载、mTLS、内置 CA 签发。

**ADR-014 接入面按传输族建模，族内承载自协商，客户端多会话并行**
接入面不是「一承载一端口」，而是**管理员配置的接入点集合**（0..N，存 DB，热生效）。每个接入点只绑定一个**传输族**（`tcp` 或 `udp`）：
1. **TCP 接入点内部承载协商**：accept 后 peek 首字节 —— `0x16` 走 TLS 并按 ALPN 分流（`frl/1` → 裸 `tls`；`http/1.1` → 读 HTTP Upgrade，按 `Sec-WebSocket-Key` 区分 `wss` / `httpupgrade`）；明文 `GET` 走明文 `ws` / `httpupgrade`；其余按 yamux 帧当 `tcp` 承载。**UDP 接入点只有 `quic`**，无协商。
2. 承载是否在该接入点被接受由接入点的 `methods` 集合决定（ADR-015 前是 `carriers.enabled`；`strict` 下明文承载即使识别出来也直接关闭）；准入仍只走唯一的 `admit()`，分流器只做识别、不做协议实现（≤120 行）。
3. **客户端可同时接入多个接入点**（典型：一个 TCP + 一个 UDP），即同一 `client_id` 持有多条已注册会话。客户端不设族限定，见到接入点就并发接入（单个接入点失败即放弃，不永久排除）。
4. **数据面选路进 DB，默认主备**：一条会话主用、其余热备；主会话断开时新连接落备用，已建立连接不迁移（TCP 无法迁移，口径同 `10-tier2-design.md` §1.6）。

理由：环境放行是按**传输族**分的（TCP 端口 / UDP 端口），不是按承载分的。把承载绑死在端口上，会逼管理员为「TLS 化的一次协议变体」各开一个端口，并把接入码塞满本网络里不可达的候选。
wire 影响：接入码 `e` 元素由「承载」改为「接入点（`x`: transport、`a`: addr）」，`INVITE_VERSION` → 2；客户端保留 v1 双读（v1 走旧回退链）。**v3（2026-12-10）再进一步**：去掉 `e` 与 `a`，扁平为 `{v,t,p,m,pin,name?}`（`p` 服务器级路径、`m` 方式并集），地址由客户端 `--server` 显式给；v1/v2 明确拒绝（项目未发布，无存量）。流头、`Hello`、`PROTO_VER` 不变（`Hello.carrier` 仅作观测，服务端以自己判定为准）。
注册表影响：`registry` 由 `HashMap<client_id, SessionSlot>` 改为按 `(client_id, session_id)` 的集合；`session_of` 改为按策略选会话；`config_revision` ack、`StatsSync`、`max_streams` 预算、`kick`、在线数与 `max_clients` 全部按「客户端」聚合；`SessionGuard` 结束只删自己的槽（现状按 `client_id` 删会串台）。
代价：接入面是客户端第一跳，分流器出错影响全部接入；多会话使注册表、confighub、统计、踢线全部改口径。控制：每种承载组合各一条 e2e + 多会话 e2e；过渡期**不保留**「按承载多端口」并存模式，避免出现第二套入口。

**落地状态（2026-12-10）**：四条全部实现。

- 第 1 条：`transport::endpoint::negotiate` 做判定，`bridge::serve_endpoint` 只拿「协商结果」，不再按承载名分叉。
- 第 2 条：`bridge_endpoints` 表 + `frl endpoint list|add|remove|enable|disable|listen` + `GET|POST|PUT|DELETE /api/endpoints`；分流器里承载是否可用查该端点的 `methods`（ADR-015 后），准入仍只走 `admit()`。
- 第 3 条：接入码 v2 用 `x` 写传输族（v1 双读）；客户端按**接入点分组**并发，组内按 `rank` 回退、组间并行。
- 第 4 条：`registry` 为 `HashMap<client_id, Vec<SessionSlot>>`，`settings.data_plane`（`primary_backup` 默认 / `round_robin`）决定 `session_of` 选哪条；`config_revision` ack、`StatsSync`、`max_streams`、`kick`、配置推送按客户端聚合并覆盖全部会话；`SessionGuard` 只删自己那条。同一客户端在**同一 `(传输族, slot)`** 上只保留最新会话（新会话顶掉旧槽位会话并取消其控制面；不同槽位 / 不同族共存，见 [22 册](22-client-multi-session.md)）——否则进程被强杀后残留的 QUIC 会话会成为主会话，把新连接全吞掉。客户端可配 `sessions`（默认 1、1..=16）在同族并行开多个槽位，服务端 `max_sessions_per_client`（默认 `min(CPU 核数, 8)`、1..=16）经 `HelloAck.max_sessions` 通告并限制新握手。
- 落地后的两处补强（2026-12-10 第二轮）：① `bridge` 变成监管器（`Bridge::reload`），改接入点/改承载开关不再需要重启——见下条「热重建」；② QUIC 显式设 `max_idle_timeout = 20s` + `keep_alive_interval = 8s`（两端同设，真空闲超时取较小者），让被强杀的客户端能在 20s 内被回收，会话数与在线数不再短时虚高。

**热重建（接入点）**：`Bridge` 持有「会话上下文 + 运行中的监听集合」，`reload()` 读 DB 与运行态做差量——先停（被删/停用/改端口/改传输族）再启（新增与变更）。停掉的接入点上的在线会话会被断开，客户端自行重连到其余接入点，所以文档口径是「先加新接入点、再停旧的」。承载开关同一机制：`routing` 整块替换，**新连接**按新集合协商，在线会话不受影响。管理面 `POST /api/endpoints/reload` 提供手动重载（CLI 只写库，跑着的服务端点一次即可生效，不必重启）。

**ADR-015 接入点 = 一个 `ip:port` + 该端口允许的接入方式列表**
ADR-014 的「传输族接入点」仍然把 tcp/udp 建成两行（`default-tcp` / `default-udp`），UI 上还出现了「承载页 + 监听列」这种没人能理解的遗留。ADR-015 把概念收敛成一句话：**管理员自定义接入点 = 一个监听地址 + 一个勾选的接入方式集合**。
1. **方式自带传输族**：`tls` / `wss` / `ws` / `httpupgrade` / `tcp` 走 TCP，`quic` 走 UDP。同一接入点同时勾了 TCP 族与 `quic` 时，服务端在**同一个端口号**上分别 bind TCP 与 UDP（先绑 UDP 再绑 TCP，避免半开状态被探测）。「TCP 和 UDP 可以同端口」不再是开关或特判，而是勾选方式后的自然结果。
2. **`carriers` 表整张删除**（迁移 0010）。它存的本就是 `proto::carrier::CARRIERS` 常量的副本（secure / path / implemented / rank 全是编译期事实），真正只能存 DB 的只有 enabled 开关；开关挂到端点之后（每端口一个方式集合），这张表失去存在理由。全局「关掉某种承载」= 把所有端点上的该方式取消勾选。
3. **握手路径自动生成，不暴露为配置项**：用 `random_path()` 生成 `/ws/<hex>` 随机升级路径，取代固定 `/__frl/bridge`——固定路径本身就是指纹，与伪装初衷相悖。路径只随接入码走，管理员与客户端都不需要感知它；`frl endpoint rotate-path` 提供应急换路径（会使旧接入码失效，需重发）。注：ADR-016 起路径升为**服务器级** `settings.bridge_path`（迁移 0011），所有接入点共用，`rotate-path` 轮换全局路径。
4. **接入码 v3 字段（历史形态，已被 ADR-016 取代）**：ADR-015 当时把同一接入点按族拆成两条 `e` 元素（`x=tcp` / `x=udp`），各带 `m` 与 `p`。ADR-016 起改为扁平 `{v,t,p,m,pin,name?}`：`p` 是服务器级路径、`m` 是启用端点方式并集，`e` 与 `x` 删除，旧码明确拒绝（见下一节）。

理由：管理员的心智模型是「在防火墙上开一个口子」，不是「为每种协议开一个口子」。方式集合挂在端口上之后，UI 只需要一个勾选列表，CLI 一个参数（`--methods tls,wss,quic`），没有第二层概念。
wire 影响：接入码 payload 多了 `m` / `p` 字段（ADR-016 后为顶层扁平 `p` / `m`）；`carriers` 相关的 REST（`/api/carriers`）与 CLI（`frl carrier *`）删除。流头、帧、`Hello` / `HelloAck` 语义不变（`HelloAck.carriers` 只承诺**本端点**勾选的方式）。
代价：`bridge` 的协商集合按端点聚合（`EndpointPlan`），reload 的 signature = `listen|methods`（路径为服务器级设置，不触发重绑）。控制：`access-point-e2e.sh` 覆盖「同端口 TCP 三方式 + UDP quic + 未勾选方式被拒 + 热重建」。

**落地状态（ADR-015，2026-12-10）**：迁移 0010 合并 tcp/udp 端点并删除 `carriers`；`bridge_endpoints` 加 `path` / `methods`；播种改为单端点 `0.0.0.0:8024`（默认勾 `wss`+`httpupgrade`+`quic`，同端口双族；裸 `tls` 与明文方式仅调试、需显式勾选）；管理面接入点页支持自定义增删改与方式勾选；`frl endpoint add/listen/methods/rotate-path`；导出快照升 v3（`carriers` → `endpoints`，ADR-016 后为 v4，端点不带 `path`）。注：`path` 列已由 ADR-016 移除，`rotate-path` 改为轮换服务器级路径。

**ADR-016 握手路径服务器级、地址有序故障转移、TCP 接入面统一 ALPN**

ADR-015 之后仍有两个问题：① 路径挂在每个接入点上，客户端切换端口后路径可能不同，而接入码只能带一条路径；② 客户端把 `--server` 的多个地址当成「多个接入点」并行接入，实际运维更需要「同一服务器多个入口，平时只用一个，坏了才切」。

1. **握手路径升为服务器级设置**：迁移 0011 用现有端点里监听地址最小的一条初始化 `settings.bridge_path`，然后删除 `bridge_endpoints.path`。所有接入点共用同一条 `/ws/<hex>`，`bridge::read_routing` 统一取它；`frl endpoint rotate-path`（无 `id`）与管理面 `POST /api/endpoints/rotate-path` 轮换全局路径，换完旧接入码全部失效。路径仍不进普通设置编辑器（它是状态而非可调参数）。
2. **接入码 v3 扁平**：`{v,t,p,m,pin,name?}`。`p` 为服务器级路径；`m` 为所有启用接入点方式的并集，只声明 `wss` / `httpupgrade` / `quic`（`carrier::advertised`）——裸 `tls`（ALPN `frl/1`）与明文 `ws` / `tcp` 降为调试方式，可显式启用但不进码。没有可用方式时拒绝发码，避免发出「连不上」的码。
3. **客户端地址监督器**：`--server host:port[,port]` 是有序候选，同一时刻只使用一个地址，地址内 TCP/UDP 两族并行。切换条件：8s 内无任何会话建立、该地址全部承载被拒、连续 3 次建连失败、60s 内断开 3 次；鉴权失败或协议不兼容不切换，分别按 60s→30min / 5min 长退避；地址上仍有会话在线时，另一族重连失败不触发切换；全部地址失败后退避 1s→30s 从第一个重来。切到后面的地址后不主动切回。
4. **ALPN 与指纹**：TCP 接入面只声明 HTTP 类承载，ALPN 用标准 `http/1.1`，ClientHello 与普通 HTTPS 一致；QUIC 保留 `frl/1`（UDP 上可识别，属可接受的显式代价）。不承诺抗强 DPI，默认推荐 WSS + 真域名 / CDN；不自研混淆（ADR-009）。

理由：接入码应当只描述「这台服务器怎么握手」（一条路径 + 方式提示），而「从哪个地址进得来」属于运维/DNS 知识，放进 `--server` 才能按 NAT 与故障域自由调整。把地址收敛为有序主备，也避免客户端同时打多个入口、在服务端制造多份在线会话。

wire 影响：接入码 v3 payload 变为扁平 `p` / `m`；`PROTO_VER`、帧、`Hello` / `HelloAck`、流头不变。服务端 `bridge_endpoints.path` 删除（迁移 0011），`bridge_path` 进入 settings 快照。

落地状态（2026-12-10）：迁移 0011、扁平 v3 编解码、`settings.bridge_path`、客户端地址监督器与切换策略单测、管理面 `/api/endpoints/rotate-path`、CLI `frl endpoint rotate-path` 全部完成；门禁 164 passed / 6 ignored，PowerShell 冒烟覆盖「不可达首地址约 3s 自动切到下一地址」与「双服务器各 wss+quic 两条会话，8MB 校验一致」。

**ADR-017 客户端配置化（`frlc.toml`）与二进制改名 `frlc`**

存在两处不一致：① 客户端只有命令行——`--token-file … --server …` 在 `service install` 时被抄进 SCM 参数 / systemd unit，改一个地址要重装服务；服务端却早就是「exe 旁 `frl.toml` + `--config` + `--check-config`」；② `frl-client` 与 `frl` 不成组，脚本里的变量其实早已叫 `FRLC`。

1. **默认配置 `frlc.toml` 在 exe 目录**：`--config` → `FRLC_CONFIG` → 可执行文件目录，与服务端 `frl.toml` 的「exe 目录 + `--config` 覆盖」同一套规则（客户端多一层环境变量；服务端没有配置路径的变量，只有 `FRL_*` 覆盖具体配置项）。文件不存在**不算错误**（可能走命令行或 `FRL_TOKEN`）；「三条来源都没有」的报错必须同时给出三条出路。配置里的相对路径（`token_file`）按**配置文件所在目录**解析，不按进程 cwd。
2. **`[[server]]` 数组表**：一台服务器一个块（`name` / `token` 与 `token_file` 互斥 / `addresses` / `enabled`），顺序即启动顺序。数组表天然保序，取代「重复 `--token` 与 `--server` 按顺序配对」这条最容易错、错了也不报错的约定。文件里的地址必须写全 `host:port`——命令行「只写端口复用前一个 host」是省字技巧，不进文件。
3. **来源整块选择**：命令行 / `FRL_TOKEN` 一旦提供接入码，文件里的 `[[server]]` 全部忽略（日志级别、格式仍按字段覆盖）。逐字段合并会造出「token 来自 A、地址来自 B」这种组合。
4. **`service install` 只写 `--config`**，并在安装前解析一遍配置（不合法直接拒绝安装）：token 不再进服务参数，也不会再出现「服务装好了但每次启动都失败」。
5. **改名 `frl-client` → `frlc`**：包名 / bin / 服务名 / unit 名 / 日志名 / 配置名一并改，目录仍 `crates/client`（与 `crates/server` → 包名 `frl` 完全对称）；不出兼容别名（0.1.x 未发布，一次改净）。服务端不改 `frls`：`frl` 同时是项目名与 `frl.toml` / `frl1://` / `frl.db` 的前缀。
6. **负向约束**：配置文件只描述「怎么连」。隧道、目标端口、策略、限额一律留在服务端 DB——客户端一旦能写映射就会变成第二套策略面。不做配置热重载（客户端重启只影响自己），也不支持用环境变量表达多台服务器。

理由：客户端的真实痛点是「没有持久化的默认值」，不是「参数太多」。所以文件是持久默认、命令行是本次覆盖，两者都留——七个 e2e 脚本与临时排查全靠命令行，一行都不用改。

代价：`frl.toml` 与 `frlc.toml` 只差一个字母，靠 `--check-config` 首行打印实际路径、以及两条「文件不存在」报错互相指名来区分；改名会让文档与脚本一次性失效（未发布，一次改净更省事）。

落地状态（2026-12-13）：`crates/client/src/config.rs`、`--config` / `--check-config`、`FRLC_CONFIG`、`frlc.toml.example`、`service install` 只写 `--config`、改名（Cargo / 服务名 / unit / Dockerfile / NSSM 脚本 / 7 个 e2e / 当前行为文档）全部完成；门禁 287 passed / 6 ignored（客户端 25 → 45 条），`tcp-e2e.sh` 通过。详见 [12-client-config-and-rename.md](12-client-config-and-rename.md)。

**ADR-018 命令通道：能力协商先行，消息语义最多一次**（设计稿，未实施）

`00-overview.md` 1.2 曾把「远程命令下发 / 脚本执行」列为非目标；真要做时，协议层不是难点——难点是三条容易被忽略的语义：

1. **先协商，再发命令**：`Hello` / `HelloAck` 各加 `caps: [String]`（v1 只定 `command.v1`），缺失即「不支持」。原因：两侧对未知 `MsgType` 都是「忽略 + debug」（ADR-008），老客户端收到命令不会报错也不会做事，服务端无从区分「没执行」与「执行失败」。`caps` 本身不改变任何现有行为，可独立先上线。
2. **命令即 argv，最多一次、不重试**：`Command{id, argv, timeout_ms, issued_at}` → 客户端立即 `CommandAccepted{id}`（拒绝则直接 `CommandResult{rejected}`）→ 终态 `CommandResult{id, status, reason?, exit_code?, signal?, duration_ms, stdout?, stderr?, stdout_bytes, stderr_bytes, truncated, omitted_bytes}`；同一客户端同时只允许 1 条在途。命令是参数数组、直接 exec 不经 shell，`argv[0]` 以 `@` 开头为内置快捷命令（`@restart` / `@reboot`，先回执再动作）。结果丢失、断连、服务端重启都是合法终态（`lost`），任何重试逻辑都不允许。失败走 `CommandResult` 而非 `Error`（后者无关联 id，且语义是会话级异常）。
3. **客户端有权否决**：客户端 `[commands] enabled` 默认关、可回 `rejected`（含 `disabled` / `busy` / `allow` 白名单拒绝）；仅加密承载可下发，明文直接 422；输出按流各自保留头尾 32 KiB 并标 `truncated`；下发与终态各记审计。

不升 `PROTO_VER`（仍 3）：新增消息号 10/11/12 + 可选字段，属小版本演进；不加流类型、不动 `ConfigSync` / `StatsSync`。完整设计、验收与复审记录见 [14-command-channel.md](14-command-channel.md)。

**ADR-019 域名隧道：单域名白名单，HTTP 按 Host、HTTPS 按 SNI**（已实施，2026-12-15）

一条隧道绑定一个域名：首字节 `0x16` 走 TLS 取 SNI、否则按 HTTP/1.x 取 `Host`，命中则**原样转发**，未命中 / 非所选协议 / 非 HTTP(S) 一律直接断开。这是「单域名白名单 / 隐藏入口」，同一端口放多条不同域名才形成分流（副产品，不是设计目标）。仍不终结 TLS（ADR-013），只读不消费字节。

1. **不新增 `kind`**：复用 `kind='sni'`，新增 `protocol`（`tls` / `http` / `both`）。`tunnels.kind` 的 CHECK 改动要重建表且 `tunnel_schedules` 有外键，风险不划算（见 4.2 迁移策略）。
2. **默认值**：存量 `sni` 保持 `tls`（行为不变）；新建域名隧道默认 `both`。
3. **80 / 443 不特殊处理**：一条隧道一个公网端口，需要两者就建两条，由用户决策。
4. **未命中直接断开**：不返回 404 / 421，不写响应字节。未命中**没有隧道归属**（`connection_logs.tunnel_id` 非空），只加 `frl_sni_unmatched_total`；域名命中但协议不符才按该隧道计 `reason="protocol"`，并受拒绝入表开关控制（19 册 §2 / §6）。
5. **限制**：HTTPS 仅 SNI（ECH / 无 SNI 失效）；明文仅 HTTP/1.x（h2c 丢弃）；连接级路由而非请求级；通配符本轮不做；HTTP 解析上限 8 KiB / 3 s。

完整语义、参数、验收与实施清单见 [19-domain-tunnel.md](19-domain-tunnel.md)。

---

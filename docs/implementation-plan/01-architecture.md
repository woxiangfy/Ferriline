# 方案与实施计划 · 总体架构与关键设计决策（ADR-001~013）

> 本文件是 [方案与实施计划](../implementation-plan.md)（v4）的分册，正文按章节原样拆出，内容未改写。

## 3. 总体架构

### 3.1 拓扑

```mermaid
flowchart LR
  U["公网用户 / 运维"]

  subgraph S["服务端 Ferriline（公网主机）"]
    C1["carrier: tls :8024"]
    C2["carrier: wss :8026 /__frl/bridge"]
    C3["carrier: quic :8027/udp"]
    MUX["会话层<br/>yamux 或 QUIC 原生多流"]
    REG["隧道注册表"]
    L1["TCP 监听 :10001"]
    L2["UDP 监听 :10002"]
    ADMIN["管理面 127.0.0.1:8080<br/>REST + 内嵌单页 UI"]
    DB[("SQLite")]
    C1 --> MUX
    C2 --> MUX
    C3 --> MUX
    MUX --> REG
    L1 --> REG
    L2 --> REG
    REG --> DB
    ADMIN --> DB
    ADMIN --> REG
  end

  subgraph A["客户端 A（内网主机）"]
    AG1["frl-client<br/>--token frl1://…"]
    T1[("127.0.0.1:22")]
    AG1 --> T1
  end

  subgraph B["客户端 B（内网主机）"]
    AG2["frl-client"]
    T2[("127.0.0.1:3306")]
    AG2 --> T2
  end

  U --> L1
  U --> L2
  C2 <-->|"一条长连接 / 多流"| AG1
  C1 <-->|"一条长连接 / 多流"| AG2
```

### 3.2 客户端接入时序（零配置）

```mermaid
sequenceDiagram
  participant A as frl-client
  participant S as Ferriline 服务端

  A->>A: 解析接入码（token + 端点列表 + SPKI pin）
  A->>S: 按序尝试端点（wss → tls → quic）
  S-->>A: TLS / QUIC 握手（按 pin 校验服务端证书）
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
  S->>A: 会话 open_stream + 流头 {tunnel_id, kind=tcp}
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
- 每个承载一个 accept/listen 任务：`tcp`/`tls` 直接握手；`ws`/`wss`/`httpupgrade` 走 Upgrade；`quic` 走端点 accept。
- 每个 客户端会话一个任务：读控制帧、心跳、下发配置、执行 `GoAway`。
- 每条业务连接 1 个转发任务（TCP）或 1 个 UDP 会话任务。
- 管理面独立 `axum` server，独立端口、独立中间件栈。
- 全局 `CancellationToken` 树：进程 → 承载监听 → 会话 → 隧道监听 → 连接。

---

## 4. 关键设计决策（ADR）

**ADR-001 承载可插拔，默认 `tls`，连接时可选**
两个 trait：`Carrier`（拨号/监听，产出双向字节通道）与 `Session`（`open_stream`/`accept_stream`）。字节通道（tcp/tls/ws/wss/httpupgrade）上跑 yamux；`quic` 直接以 `quinn::Connection` 实现 `Session`，避免双重 mux。
理由：不同环境放行不同形态（只放 80/443、屏蔽 UDP、禁止自定义端口），部署方按环境选。
代价：多一套适配层与测试矩阵。控制：适配层 ≤ 300 行、只做通道转换；统一一致性契约（5.10）+ 矩阵测试；承载可 feature 裁剪。

**ADR-002 代理类型：MVP 只做 TCP + UDP**，`kind` 预留扩展值。

**ADR-003 端口归服务端所有**：`public_port` 可空，空则分配器在区间内分配；显式指定需校验区间、保留端口、冲突（同协议同端口唯一）。

**ADR-004 DB 为唯一真相，服务端配置最小化**
TOML 只保留 `data_dir`、`[admin] bind`、`[security] allow_insecure`、`[log] level` 四项（其余可由 env 覆盖）。承载、端口区间、保留端口、策略、限额、日志保留期全部存 DB，UI 可改、热生效。
理由：nps 的双来源与「配置改了没生效」是主要运维事故来源；DB 可审计、可回滚、可远程改。
代价：引导顺序固定（读 TOML → 打开 DB → 建管理员 → 读承载 → 建监听）；DB 损坏时只能靠备份恢复（提供 `frl config export` 导出为文件）。

**ADR-005 存储：SQLite（`sqlx` + bundled）**，WAL + `busy_timeout`，迁移走 `migrations/`。

**ADR-006 Web UI：单文件内嵌 HTML（零构建、零外部请求）**
`crates/server/src/ui/index.html` 用 `include_str!` 编译进二进制，原生 JS + 原生 CSS 手写，`GET /` 直接返回整页；数据全部走 REST，`api()` 统一注入 CSRF 头、遇 401 自动回登录页。
放弃原方案（构建期从内部站点拉取 `budding.js/css` + Schema 驱动）的原因：构建期依赖内网站点，无法离线构建，且 Schema 层让「加一个字段」变成两处改动。诉求（零构建、单二进制、离线可用）由单文件方案原样满足。
代价：页面要手写 DOM 渲染，样式与交互能力有限。缓解：所有能力先有 REST；UI 只有这一个文件，替换成本低；将来若确有需要，再按「REST → Schema」增量引入，不推翻现有契约。

**ADR-007 安全策略三层模型**
`preset` 基线 → DB `settings.security`（UI 可改、热生效）→ `clients.policy_json`（单客户端覆盖）。字段级合并；**弱化安全的开关（`allow_insecure`）只能在 TOML 改**；`strict` 下单客户端只能收紧不能放宽。

**ADR-008 协议演进**：帧头带 `proto_ver`；不兼容直接 `Error{protocol_mismatch}`；小版本忽略未知消息类型。

**ADR-009 不自研加密与混淆协议**：加密只用 TLS 1.3 / QUIC 的 AEAD；混淆仅限流量整形（帧大小抖动、pad 到固定块）、伪装响应（未授权探测返回可配置假 404）、伪装路径（`path`/`Host` 可配）。

**ADR-010 客户端零配置：一条接入码**
接入码是单个字符串，内嵌 token、端点列表（含承载、地址、path）、服务端证书 SPKI 指纹、可选显示名：
`frl1://<base64url({"v":1,"t":"<token>","e":[{"c":"wss","a":"ferriline.example.com:8026","p":"/__frl/bridge"},{"c":"tls","a":"ferriline.example.com:8024"}],"pin":"sha256:…"})>`
理由：客户端不需要「服务端地址 + 端口 + path + CA 路径 + 传输类型」五个配置项，也不需要在自签证书时关校验；一条码即可上线，且能承载多端点回退。
代价：接入码等同凭据（与 token 同级敏感），且改端点需重新发放；UI 提供「查看/重置接入码」。为兼容调试，仍支持 `--token <裸 token>` + `--server <addr>`。
有效期以服务端为准（不进接入码，避免客户端可篡改或与服务端漂移）；接入码内仅保留可选 `exp` 提示，供 客户端本地提前告警。

**ADR-011 管理面不启用 TLS**
默认只监听 `127.0.0.1:8080`；远程运维走 SSH 隧道或前置 Nginx（文档给出配置）。若绑定非 loopback，启动 WARN + UI 横幅。理由：管理面 TLS 需要额外证书生命周期管理，而单管理员场景用隧道/反代更简单；等有多人协作再考虑。

**ADR-012 认证用 Bearer token over TLS，不做 HMAC 挑战应答**
服务端只存 token 的 SHA-256，无法对挑战做验签（验签需要持有明文密钥）；若为此把 token 加密存库，就多了一套密钥管理，收益却不如直接上 mTLS。因此：token 随 `Hello` 在 TLS 通道内传输，服务端常量时间比对，配合限速与 fail2ban。
补充：明文承载（`tcp`、`ws`、明文 `httpupgrade`）默认拒绝携带 token（`allow_plaintext_token=false`），避免 token 明文过网。

**ADR-013 证书：MVP 用自签自动生成 + 接入码内 SPKI pin**
首次启动在 `data_dir/tls/` 用 `rcgen` 生成自签证书（SAN 含主机名与监听 IP，权限 0600），所有加密承载共用；接入码内嵌 SPKI 指纹，客户端只认 pin，不依赖系统 CA，也不需要传递任何 CA 文件。
理由：证书申请/续期/上传私钥/吊销是独立的复杂工程，先挪出 MVP 关键路径；SPKI pin 的强度足够。
代价：换证书或换机器后需重新发放接入码；不支持用户自带证书。
后续：自定义证书（DB 只存路径）、热重载、mTLS、内置 CA 签发。

---

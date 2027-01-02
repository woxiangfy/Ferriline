# 方案与实施计划 · 协议与承载

> 本文件是 [方案与实施计划](../implementation-plan.md)（v4）的分册；正文按章节拆出，并随实现修订回写，与代码不符时以代码为准。

## 5. 协议与承载

### 5.1 分层

```
Carrier     tls | wss | httpupgrade | quic | ws | tcp
              ↓ 产出一个双向字节通道（或原生多流）
Mux          yamux（tcp/tls/ws/wss/httpupgrade） | QUIC 原生多流
              ↓ 产出逻辑流
Framing      控制流：长度前缀帧（JSON）
             数据流：6 字节流头（+ 可选 PROXY 地址块）+ 原始字节（TCP）/ [u16 len] 分帧（UDP）
```

- **控制流**：客户端在通道建立后立即 `open_stream` 并发 `Hello`；服务端把首条入站流固定为控制流。
- **数据流**：服务端在公网连接到达时 `open_stream`，先写流头再转发；客户端永不开数据流。
- **yamux 惰性建流（实现约束）**：`open_stream()` 只在本地登记，SYN 帧随第一条数据发出。因此拿到流后**必须立刻写**（本项目的 `StreamHead`），否则对端 `accept_stream` 永远看不到它。
- 换承载只换最底层，帧格式、消息、错误码、流语义完全一致。

### 5.2 承载矩阵

| 名称 | 底层 | mux | 能穿过 | 适用场景 | 加密 | 默认 |
| --- | --- | --- | --- | --- | --- | --- |
| `tls` | TCP + TLS 1.3（ALPN `frl/1`） | yamux | 任意出网端口 | 调试 / 直连排障（不进接入码） | 是 | 关 |
| `wss` | TLS + WebSocket（ALPN `http/1.1`） | yamux | Nginx/CDN 反代、只放 443 | 公网默认、最易穿透 | 是 | 开 |
| `httpupgrade` | TLS + HTTP/1.1 Upgrade（无 WS 帧） | yamux | Nginx / 支持 Upgrade 的网关 | 比 wss 更省 | 是（固定） | 开 |
| `quic` | QUIC（ALPN `frl/1`） | 原生多流 | UDP 可达 | 弱网、移动网络 | 是 | 开 |
| `ws` | 明文 WebSocket | yamux | 内网代理 | 隔离网调试（不进接入码） | 否 | 关 |
| `tcp` | 裸 TCP | yamux | 任意端口 | 内网/已有加密链路（不进接入码） | 否 | 关 |

> ADR-016：接入码只声明 `wss` / `httpupgrade` / `quic`。TCP 接入面的 ALPN 统一为 `http/1.1`，避免 ClientHello 里出现自定义协议名；裸 `tls` 保留 `frl/1`，只用于本地排障。



预期开销（M8 实测校准）：

| 承载 | 建连额外 RTT | 每字节开销 | 相对裸 TCP 吞吐 |
| --- | --- | --- | --- |
| `tcp` | 0 | yamux 帧头 | 100% |
| `tls` | +1（1.3 可 0-RTT） | AEAD + TLS 记录头 | 92–97% |
| `httpupgrade` | +1（Upgrade） | HTTP/1.1 头（仅建连） | 93–97% |
| `wss` | +1（Upgrade） | WS 帧头 + 客户端掩码 | 88–95% |
| `quic` | +1（可 0-RTT） | QUIC 包头 | 90–96%；5% 丢包下反超 TCP |

注：`httpupgrade` 比 `wss` 省在「无 WS 掩码与 ping/close 帧」，因此大流量场景优先 `httpupgrade`，兼容性要求高时优先 `wss`。

### 5.3 接入码、端点回退与能力探测

- 接入码结构见 ADR-010 / ADR-016。v3 是**扁平**载荷：`{v,t,p,m,pin,name?}`。`p` 是服务器级握手路径（所有接入点共用）；`m` 是所有启用接入点方式的并集，只声明 `wss` / `httpupgrade` / `quic`（裸 `tls` 与明文方式仅调试，不进码）。**不含地址**，客户端用 `--server host:port[,port]` 给出有序候选。v1/v2 是「端点数组 + 地址」的旧形态，明确拒绝（项目未发布，无存量码）。
- 客户端把 `m` 按族展开：`udp` 族即 `quic`；`tcp` 族为 `wss → httpupgrade`（顺序按 `m`，即 `frl_proto::carrier::rank`）。**同一地址内两族并行持有**会话；同一服务器同一传输族可按 `[[server]].sessions` 并行开多条会话（槽位 `0..sessions-1`，上限 16，见 5.5 与 [22-c 多会话](22-client-multi-session.md)）。地址列表是有序故障切换候选，同一时刻只使用一个地址。
- 多台独立服务器：token/pin 各不相同，必须各持一条码；一个进程要同时接入时重复 `--token` / `--server`，按出现顺序一一配对，数量不一致直接报错。
- 地址切换阈值（ADR-016）：8s 内没有任何会话建立、该地址全部承载被拒、连续 3 次建连失败、或 60s 内断开 3 次 → 切到下一个地址；鉴权失败或协议不兼容不切换（分别 60s→30min / 5min 长退避）；地址上仍有会话在线时，另一族失败不触发切换；全部地址都失败 → 退避 1s→30s 后从第一个地址重来。**切到后面的地址后不主动切回**。多会话下断开事件按**地址级在线会话归零**才记一次，`NetworkFailure` / `AllRejected` 只由槽位 0 上报，避免 N 倍放大；任一槽位收到 `unauthorized` / `protocol_mismatch` 即收敛为地址级终态并停同族全部槽位。
- 会话稳定 10 分钟后重置退避与失败计数，避免偶发抖动导致长期降级。
- **探测端点未实现**：`GET /__frl/probe` 未落地，端点顺序完全由接入码决定。服务端只在 accept 层按 IP 限制**新建连接速率**（`probe_rate_per_min`，默认 60 次/分钟）以挡住扫描；超限计入 `frl_security_probe_limited_total`。
- 服务端不按承载分别监听：一个接入点（`bridge_endpoints`）一个端口号，TCP socket 上按握手内容协商方式（ADR-014），UDP socket 上只有 `quic`（ADR-015：同端口双族是勾选方式的自然结果）。端点没勾的方式直接拒（不静默降级成别的方式）。
- ws / wss / httpupgrade 的升级路径是**服务器级设置** `bridge_path`（ADR-016；原 `bridge_endpoints.path` 已删除）：所有接入点共用 `/ws/<hex>`，随接入码 `p` 下发，不做普通配置项；`frl endpoint rotate-path` 应急轮换（轮换后旧码全部失效）。
- `Hello` 携带 `carrier`，写入审计与指标；`HelloAck.carriers` 回传该端点勾选的全部方式（含 UDP 的 `quic`，不按当前会话所在传输族裁剪），客户端据此停掉未启用的传输族。

### 5.4 控制帧格式

```
+--------+--------+------------------+---------------------+
| type   | flags  | payload_len (u32)| payload (JSON)      |
| u8     | u8     | 大端              | payload_len 字节     |
+--------+--------+------------------+---------------------+
```

- `payload_len` 上限 1 MiB（`ConfigSync` 上限 4 MiB，超出拒绝并断开）。
- 数据流流头固定 6 字节：`tunnel_id: u32 BE | kind: u8 | flags: u8`（`kind`：`1=tcp`、`2=udp`）。`sni` 隧道在线上仍是 `tcp`（分流只发生在服务端监听侧）。`3` 曾是健康探测流，**v3 起删除**：健康改由客户端用真实数据连接被动判定，随 `StatsSync` 上报，不占用流类型。
- `flags` 低 2 位是 PROXY protocol 模式（`0=关闭`、`1=v1`、`2=v2`），第 2/3 位标记源/目的地址是否为 IPv6。模式非 0 时流头后紧跟地址块 `[src addr][dst addr][src port: u16][dst port: u16]`（v4 各 4 字节、v6 各 16 字节，共 12~36 字节）。客户端据此在连上内网目标后写入一段标准 PROXY 前缀，见 5.6。
- **v2 起流头从 5 字节变 6 字节，属于不兼容变更**：窗口收紧为严格相等，两端必须同次发布（旧客户端会多读到 1 字节并把地址块当成业务数据）。当前 `PROTO_VER=3`（v3 删除 `kind=3` 探测流 + `TunnelStats.health`），同样要求两端同版本。

### 5.5 控制消息

| type | 方向 | 载荷 | 说明 |
| --- | --- | --- | --- |
| `Hello` | client→ server | `{proto_ver, client_ver, hostname?, carrier, token, name?, slot?, caps?}` | 首帧；`name` 仅接入码标签，`hostname` 单独上报（P1-8 拆开，避免语义冲突）；`slot`（`u8`，缺省 `0`）是该传输族槽位号（身份 = `(服务端实际协商承载所属族, slot)`，不信任 `Hello.carrier`）；`caps` 为客户端声明支持的能力名数组（缺省空 = 不支持，未知能力忽略） |
| `HelloAck` | server → client| `{server_ver, heartbeat_secs, config_revision, max_streams, carriers:[...], max_sessions?, caps?}` | 鉴权通过后下发。`max_streams` 是合并后的策略值，**服务端强制执行**，客户端当前不使用（P2）；`max_sessions`（`u8`，**缺省 `0` = 旧服务端不支持槽位**，新端 `1..=16` 始终显式下发）是该客户端每传输族生效上限；`slot >= max_sessions` 在写 `HelloAck` 与任何在册副作用前回 `LimitExceeded`（6，`message` 注明上限与槽位），不建会话、不计 fail2ban，**不用 `ProtocolMismatch`**；`caps` 为服务端支持集与客户端声明的交集（v1 仅 `command.v1`，缺省空） |
| `Ping` / `Pong` | client → server / server → client | `{ts}` | **双向**：客户端按心跳周期发 `Ping`（服务端只回 `Pong`）；服务端回完 `Pong` 后也会顺手发一个自己的 `Ping`，仅用于实测会话 RTT（客户端照常回 `Pong`，`ts` 原样回显）。两侧均以「90s 未收到任何消息」判死 |
| `ConfigSync` | server → client| `{revision, tunnels:[{id, kind, target_host, target_port, enabled, proxy_proto}], policy}` | 全量快照 + 生效策略；`kind` 为 `tcp` / `udp` / `sni`，`proxy_proto` 为 `none` / `v1` / `v2`（缺省 `none`） |
| `ConfigAck` | 客户端 → server | `{revision, applied, failed:[{id, code}]}` | 服务端只把 `failed` 逐条 WARN，**不据此回写 `state`** |
| `StatsSync` | 客户端 → server | `{ts, per_tunnel:[{tunnel_id, open_streams, bytes_in, bytes_out, health}]}` | 30s 一次，供 UI 展示。`health`：`0=unknown`、`1=up`、`2=down`（旧客户端缺该字段按 `unknown`），状态变化时客户端会额外补发一次 |
| `GoAway` | server → client| `{reason, retry_after_ms}` | 维护/踢下线 |
| `Error` | 双向 | `{code, reason?, message, tunnel_id?}` | `reason` 供 客户端输出可操作提示，见 5.8 |
| `Command` | server → client | `{id, argv, timeout_ms, issued_at}` | 命令通道（type 10，ADR-018）：`argv` 直接 exec 不经 shell，`argv[0]` 以 `@` 开头为内置（`@restart` / `@reboot`）；`timeout_ms` 缺省 30000、合法 `1..=300000`；`id` 即 `command_logs.id`；仅在 `caps` 协商出 `command.v1` 且会话加密时下发 |
| `CommandAccepted` | client → server | `{id}` | 客户端校验通过、决定开始执行（type 11）；校验不通过则直接回 `CommandResult{rejected}` |
| `CommandResult` | client → server | `{id, status, reason?, exit_code?, signal?, duration_ms, stdout?, stderr?, stdout_bytes, stderr_bytes, truncated?, omitted_bytes?}` | 命令终态（type 12）：`status` 为 `ok` / `failed` / `rejected` / `timeout`；每流头尾各 16 KiB 截断，`truncated` / `omitted_bytes` 缺省省略；**最多一次**、同客户端单在途 |

**命令通道（已实施，2027-01-02）**：`Hello` / `HelloAck` 的 `caps` 协商 `command.v1`（缺失即不支持）；`Command` → 立即 `CommandAccepted`（拒绝则直接 `CommandResult{rejected}`）→ 终态 `CommandResult`；失败走 `CommandResult` 而非 `Error`。不升 `PROTO_VER`、不加流类型。完整定义见 [14-command-channel.md](14-command-channel.md)（ADR-018）。

### 5.6 TCP 数据流

1. 服务端为公网连接分配 `stream = session.open_stream()`。
2. 写流头 `tunnel_id + kind (+ PROXY 地址块)`。地址块只在隧道 `proxy_proto != none` 时出现：`dst` 取公网 socket 的 `local_addr()`，`src` 取 accept 得到的 `peer`（`::ffff:` 先归一化为 v4）。
3. 客户端读流头后连内网目标；若模式非 0，先写一段标准 PROXY 前缀再 `relay`：
   - `v1`：`PROXY TCP4/TCP6 <src> <dst> <sport> <dport>\r\n`
   - `v2`：12 字节签名 + `[0x21][0x11|0x21][len u16]` + 地址（不带 TLV）
   客户端会比对流头模式与本机 `ConfigSync` 到的 `proxy_proto`，不一致直接拒绝该流（服务端被改坏也写不进伪造来源）。
4. `relay` 双向转发（每方向缓冲 4 KiB 起、连续读满 2 次倍增、上限 32 KiB；支持每方向限速）：语义同 `copy_bidirectional`，另在一侧半关闭后对静默的另一侧做 60s 兜底收尾；两端均为用户态拷贝（未用 splice）。
5. 半关闭：一侧 EOF 后 `shutdown(Write)` 对端，反方向继续传输；若 60s 内既无新字节也无 FIN，强制结束。
6. 任一侧错误即关闭流，并按已传字节结算统计（错误路径同样带回计数）。

> PROXY 前缀只对连接式协议成立：`udp` 隧道禁止配置该模式（写库即拒绝），`probe` 流恒不携带。目标监听没开 `proxy_protocol` 时，前缀会被当成请求行/TLS 记录，表现为立刻 400 或握手失败——属于配置错误，且是 fail-fast。

### 5.7 UDP 封装

- 会话表 `key = (tunnel_id, 源 IP:端口)` → `{ stream, last_active, bytes }`。
- 新源地址首次发包即开新流，流头 `kind=udp`，随后每包 `[u16 len][payload]`。
- 会话空闲 60s 关闭；表容量默认 8192/隧道，超限丢包并计数。
- 客户端侧每条流对应一个 **connected** `UdpSocket`（`connect(target)`），地址固定，避免被当作放大器。
- 单包上限 65507 字节；超限丢弃并告警。`quic` 承载也走流内分帧（不用 QUIC datagram，保持语义一致）。

### 5.8 超时、重连与错误码

| 项 | 取值 |
| --- | --- |
| 承载建连超时 | 10s（每种）；`quic` 单独 3s，用于 UDP 受限场景快速失败 |
| Hello 超时 | 5s |
| 心跳 | 15s / 90s 判死 |
| 网络类重连 | 1s→30s 指数退避，±20% 抖动 |
| `unauthorized` | 60s 起步、上限 30min，日志明确「token 无效/过期/已停用」 |
| `GoAway` | 按 `retry_after_ms` |

错误码：`1=internal`、`2=unauthorized`、`3=protocol_mismatch`、`4=tunnel_not_found`、`5=target_unreachable`、`6=limit_exceeded`、`7=server_draining`、`8=policy_denied`。

`reason` 取值：`enroll_expired`（超过首次接入截止）、`token_expired`（凭据到期）、`disabled`、`ip_denied`、`carrier_denied`、`plaintext_denied`、`quota_exceeded`。客户端对 `unauthorized` 一律长退避，并按 `reason` 打印具体指引（如「接入码已过期，请重新签发」）。

`limit_exceeded`（6）还用于多会话握手槽位越界（见 5.5）：客户端只在握手首帧见到它时映射为内部 `SlotLimited`——下调认知上限后等待慢探测，不换承载 / 地址、不发策略事件；绝不复用 `protocol_mismatch`，以免上限调小后被判服务器不兼容而停掉整个地址。

### 5.9 流控与背压

- yamux 每流窗口默认 64 KiB（可配 16–1024 KiB），用内存换并发密度；窗口耗尽即 `poll_write` pending，背压传到公网 socket。
  - 实现备注（M0 实测）：yamux 0.14 的初始窗口固定 256 KiB 并自动调节，不暴露单流窗口配置；会话级接收窗口上限改为显式 4 GiB，`max_num_streams` 提到 16384（M8 压测时 8192 会拒流）。
- `quic` 复用 quinn 流控参数，量级对齐。
- 会话级并发流上限默认 16384，超出直接关闭新连接并计数；单客户端在途流另受策略 `max_streams` 限制（服务端 `Registry::try_acquire_stream` 执行）。

### 5.10 承载一致性契约（每个适配层必须满足）

1. `open_stream`/`accept_stream` 可用，**半关闭（单向 FIN）语义一致**。
2. 单次 32 KiB 写入不因分片出错；WS 用 binary 帧，单帧 ≤ 64 KiB。
3. 空闲保活依赖应用层 15s 心跳（规避中间设备 60–100s 空闲超时）。
4. 单流异常隔离：一条流报错不影响会话与其它流。
5. 取消语义：drop 流等价于 RST，对端可感知。
6. 不泄漏承载特有逻辑到协议层；适配层 ≤ 300 行，仅做通道转换与连接参数处理。

---

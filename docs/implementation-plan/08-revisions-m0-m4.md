# 方案与实施计划 · 实现修订（M0–M4）

> 本文件是 [方案与实施计划](../implementation-plan.md)（v4）的分册；正文按章节拆出，并随实现修订回写，与代码不符时以代码为准。
>
> 注（2026-12-12）：文中出现的 `tunnel add` / `client add` 已于该日从 CLI 移除，
> 建客户端与建隧道只经管理面；以下保留当时的实现记录与命令名，不再回改。

## 15. 审查后的实现修订（M0 之后）

本节记录「重新审查架构与实现」一轮的修复结果，以及与 v4 正文的偏差。

### 15.1 已修复

| 编号 | 问题 | 处理 |
| --- | --- | --- |
| P0-1 | presence 竞态：旧会话收尾把刚上线的新会话写成离线 | `Registry` 增加 `latest[client_id]`；`SessionGuard::finish()` 在同一把锁内「移除会话 + 判断是否最新」并返回布尔值，只有最新会话才写 `online = 0` |
| P0-2 | yamux 单点驱动写成阻塞式 `await`，建流可把入站读取饿死 | driver 改为「挂起建流请求 + 每轮先推进入站再尝试建流」，任何 Pending 都立即让出 |
| P0-3 | 会话生命周期没有统一所有权，异常路径泄漏任务与 FD | `YamuxSession` 持有 driver `JoinHandle` 并在 `Drop` 中 `abort`；新增 `ConnectionGuard` 管连接槽位 |
| P0-4 | 心跳超时/断链被当成「连接失败」，退避越滚越大且乱切端点 | 新增 `Outcome::Disconnected { uptime }`，只累加网络失败计数；`uptime >= 10min` 时退避复位 |
| P0-5 | 迁移用 `include_str!` + `raw_sql`，没有版本记录 | 改为 `sqlx::migrate!` + `static MIGRATOR` |
| P1-6 | 策略 JSON 解析失败静默回退默认值（等于放宽安全约束） | 解析失败直接拒绝接入，返回 `PolicyDenied` |
| P1-7 | 承载是否加密靠名字推断 | `carriers.secure` 入库，监听器与鉴权都以它为准 |
| P1-8 | 主机名占用 `Hello.name`，语义与接入码里的 `name` 冲突 | 新增 `Hello.hostname`，`name` 只保留接入码标签 |
| P1-9 | 依赖 rustls「单 provider 自动安装」的隐式行为 | 服务端与 客户端启动时显式 `install_crypto_provider()` |
| P1-10 | sqlx 默认 feature 带入 `sqlite-load-extension` | 收窄为 `runtime-tokio + sqlite-bundled + derive + macros + migrate` |
| P1-11 | 无连接上限，可被打满 FD | 全局 4096 / 单 IP 128，未鉴权连接也计入 |
| P1-12 | 接入码里 pin 可选，客户端可能漏掉指纹校验 | `Invite.pin` 改必填，`parse` 时即校验格式 |
| P1-13 | 未使用依赖 | 清掉 `subtle`、`thiserror`、`serde_json`、`rand`、`env_logger` 等 |

另在端到端冒烟中发现并修复：拒绝接入时服务端写完 `Error` 帧就返回，`YamuxSession` 随即被 drop，帧还没被 driver 取走就丢了，客户端只看到 EOF 因而按「网络抖动」退避。现在拒绝后会等待 `REJECT_FLUSH_DELAY`（150ms）再断开，客户端能正确进入 60s→30min 长退避。

### 15.2 与正文的偏差（实现为准）

- **yamux 惰性建流**：`open_stream()` 只在本地登记，SYN 帧随第一条数据发出；调用方拿到流后必须立刻写（本项目的 `StreamHead`），否则对端不会 `accept_stream` 到它。
- **`ConstantTimeEq` 未用于 token 比较**：token 查找是「SHA-256 后按哈希查库」，不涉及逐字节比较，`subtle` 因此移除（后续仅为 `transport` 的 SPKI pin 比对重新引入，与 token 无关）。
- **心跳方向**：客户端单向发 `Ping`，服务端只回 `Pong`；服务端侧用「90s 无消息」判死，客户端侧同样以「90s 未收到任何消息」判死。
- **`frl_proto::VERSION` 同时充当 server/客户端版本**，M0 阶段二者同版本发布；拆分版本号属 P2。
- **`max_streams` 只下发不执行**：`HelloAck.max_streams` 目前是策略值，客户端未据此限制并发流，属 P2（服务端侧已强制执行，见 `Registry::try_acquire_stream`）。
- **SIGTERM 已补齐**（M7 落地，原「只监听 Ctrl-C」的说明作废）：`server/src/main.rs` 的 `wait_for_shutdown` 在 Unix 下同时监听 `SIGTERM`，Windows 仍只监听 Ctrl-C。

### 15.3 M1 单隧道 TCP 端到端（已实现）

落地内容：

| 位置 | 内容 |
| --- | --- |
| `store.rs` | `TunnelRow` 与 `tunnels/tunnels_for_client/tunnel_defs/add_tunnel/set_tunnel_enabled/set_tunnel_state`、`client_by_name/client_by_id`、`config_revision/bump_config_revision`；端口与同名冲突先显式查再插入，错误信息带占用者 |
| `tunnel.rs`（新） | 隧道 supervisor：每 2s 与 DB diff，起停公网监听、回写 `state`（`running`/`stopped`/`error`+`last_error`）、变更后递增 revision 并推送；每条公网连接 `open_stream` → 立即写 `StreamHead` → `copy_bidirectional` → 双侧 `shutdown`；内存计数 `active/total/bytes_in/bytes_out` |
| `bridge.rs` | `Registry` 增加 `client_id -> {Arc<YamuxSession>, 配置推送通道}`；控制面循环拆成读写两半，在同一 `select` 里读控制帧与写 `ConfigSync`；握手时下发该客户端的真实隧道快照 |
| `admin.rs` | 新增 `GET /metrics`：在线会话、在途连接总数、各隧道计数 |
| `client/src/session.rs` | 会话改 `Arc`；独立数据面任务 `accept_stream` → 读流头 → 查本地隧道表 → 连目标 → 双向转发；`ConfigSync` 全量替换本地表并回 `ConfigAck`；控制面结束时取消数据面任务 |
| `main.rs` | `tunnel add/list/enable/disable`；内置 `frl echo` 与 `frl bench`（替代 `nc`，按位置校验字节） |

Windows 端到端验收（本机实测）：

- 单连接 100 MB（`bench --bytes 104857600`）：校验一致，约 60 MiB/s。
- 100 并发 × 1 MB：校验一致，约 88 MiB/s；`/metrics` 中 `active_streams` 回到 0，`total_streams = 101`。
- 运行中新增隧道：`revision` 递增并推送，客户端无需重连即生效（`tunnels=2`）。
- 禁用隧道：监听 2s 内关闭，端口立即拒绝连接，`state=stopped`。
- 目标不可达：公网连接快速失败、`active_streams` 不残留、客户端记 WARN。
- 客户端被杀：公网连接立即失败，`sessions_online=0`；客户端重启后自动恢复转发。

本里程碑的偏差与未做项：

- **端口未做自动分配**：`tunnel add` 必须显式 `--port`（ADR-003 的区间分配器随 M2 的 REST 一起做）。
- **supervisor 是 2s 轮询 DB 的 diff**，不是变更事件广播；M4 换成显式 `ConfigChanged` 事件。
- **UDP 未实现**：`kind=udp` 的隧道可入库，但只告警不监听（M3）。
- **连接日志只在 tracing（`debug` 级）**，入库与批量刷盘在 M2。
- **`ConfigAck` 不回写隧道状态**：`state` 目前只反映「是否绑定成功/在监听」。
- **目标不可达不向控制面报 `Error{tunnel_id}`**：客户端只在数据流上关闭并记日志，避免把控制帧塞进原始 TCP 流；面向公网表现为连接被关闭。

### 15.4 M2 多客户端 + DB + 热更新（已实现）

落地内容：

| 位置 | 内容 |
| --- | --- |
| `store.rs` | 客户端 `update_client/delete_client/reset_client_token`；隧道 `tunnel_by_id/update_tunnel/delete_tunnel/used_ports`；连接日志 `insert_connection_logs`（`QueryBuilder` 批量插入）/`recent_connection_logs`/`prune_connection_logs`；`setting_i64`；新增类型化冲突 `TunnelConflict`、`ColumnConflict`（REST 据此返回 409） |
| `allocator.rs`（新） | 端口区间与保留端口从设置项读取（`port_range_start`/`port_range_end`/`port_range_reserved`，默认 10000–20000）；显式端口校验区间与保留；自动分配按「DB 已占用 + 保留 + bind 试探」扫描 |
| `connlog.rs`（新） | 连接日志批量落盘：有界通道（8192）+ 每 200 条或 500ms 刷盘，满了丢弃并告警；退出前 drain；每 10min 按 `log_retention_days`（默认 7 天）清理 |
| `stats.rs`（新） | `StatsHub`：内存保存每个客户端最近一次 `StatsSync` 全量快照，会话结束即清除；供 `/api/tunnels/{id}/stats` 展示 客户端视角 |
| `tunnel.rs` | supervisor 改为「`Notify` 事件 + 兜底轮询」（现行 15s，见 `docs/changes/2026-12-12.md` §14：事件是主路径，轮询只为兜住外部直接改库，每轮要全量读两张表）；diff 覆盖目标/归属变化（只更新内存路由并推送配置，不重建监听）与端口变化（重建监听）；每条连接结束写一条连接日志；修正 `bytes_in/bytes_out` 方向（此前把两者写反：`copy_bidirectional` 的返回值顺序是 a→b、b→a） |
| `bridge.rs` | 处理 `StatsSync`；`ConfigAck.failed` 逐条 WARN（含 tunnel_id 与 code）；`Registry::kick` 改为取消会话级 `CancellationToken`——**不能**用 `session.close()`，yamux 优雅关闭会等所有流关闭，而控制流正被会话循环持有，互等会让会话变僵尸（仍在注册表计数、却不再响应）；会话结束时清除该客户端的统计，`close()` 加 2s 超时兜底 |
| `admin.rs` | REST：`/api/overview`、`/api/clients`（GET/POST）、`/api/clients/{id}`（PATCH/DELETE）、`/api/clients/{id}/enroll`、`/api/tunnels`（GET/POST）、`/api/tunnels/{id}`（PATCH/DELETE）、`/api/tunnels/{id}/stats`、`/api/logs/connections`；统一错误体 `{code, message}`；`/api/*` 暂只允许 loopback 来源（M5 才有登录态） |
| `client/src/session.rs` | 隧道表改为「定义 + 计数」，`ConfigSync` 替换时按 id 保留计数句柄；数据面统计开流数与双向字节；每 30s 上报一次 `StatsSync` |
| `main.rs` | 接线 connlog/stats/端口分配；`tunnel add --port` 可省略（自动分配）；日志在非终端输出时关闭 ANSI 颜色码 |

Windows 端到端验收（本机实测，脚本见 `docs/milestone-acceptance.md`）：

- 2 个客户端、3 条隧道并行：`sessions_online=2`、`tunnels_running=3`，三条隧道各自回环校验通过。
- 改目标：PATCH 后服务端递增 revision 并推送，客户端日志中同 revision 的应用时间差 **0.5ms**；新连接立即走新目标，其它隧道不受影响。
- 端口冲突：显式复用已有端口返回 **409**，消息带占用者隧道与客户端；未指定端口时自动分配 10000–20000 内空闲端口。
- 自愈：杀 客户端后公网连接立即失败，重启 客户端自动恢复；杀服务端并重启后 客户端自动重连、隧道恢复。
- 连接日志：批量落库可查，`bytes_in/bytes_out` 与回环数据量一致。
- 停用客户端：会话在 1 个轮询周期内断开，客户端重连被拒并返回 `reason=disabled`，进入 60s 长退避。

本里程碑的偏差与未做项：

- **REST 还没有鉴权**：`/api/*` 仅允许 loopback 来源；远程运维走 SSH 隧道。登录/会话/CSRF 在 M5。
- **`state` 只表示服务端监听状态**：客户端侧应用失败只记 `last_error`/日志，不改变 `state`（避免与 supervisor 的「监听成功」互相覆盖）；等 M5/M6 再引入独立的 客户端错误列。
- **端口分配的并发保护是进程内的 `Mutex`**：CLI 与 REST 跨进程仍可能撞端口，最终由 `UNIQUE(kind, public_port)` 与 supervisor 的 `state=error` 兜底。
- **`ConfigAck` 仍不回写数据库状态**：只在日志里体现，M6 的策略执行结果通知会一并设计。
- **停用/删除客户端只踢会话，不做 IP 级封禁**：重连会被拒绝（`disabled`），但连接仍会建立到 TLS 握手阶段，fail2ban 在 M6。
- **连接日志只按时间清理，无导出与分页游标**：`/api/logs/connections` 只支持 `limit`（1–1000）。

### 15.5 M3 UDP 端口映射（已实现）

落地内容：

| 位置 | 内容 |
| --- | --- |
| `proto/stream.rs` | UDP 分帧 `[u16 len BE][payload]`（`encode_udp_frame`/`decode_udp_len`），上限 65507，空包拒绝；含往返与边界用例 |
| `server/udp.rs`（新） | 每隧道一个公网 `UdpSocket` + 会话表 `源 IP:端口 → {发送端, 计数, 最后活跃}`；首包开流（流头 `kind=udp`）；每 1s 巡检回收空闲会话与已关闭会话；表容量、队列满、超长包均计入 `dropped`；会话结束时写连接日志 |
| `server/tunnel.rs` | supervisor 按 `kind` 绑定 TCP/UDP；UDP 参数从设置项读取（`udp_session_idle_secs` 默认 60、`max_udp_sessions_per_tunnel` 默认 8192）；统计新增 `kind` 与 `dropped` |
| `client/src/session.rs` | 按流头 `kind` 分流；UDP 用 `connect` 后的目标 socket（地址固定，不做反射放大器），上下行各一个任务，任一方向结束即收尾 |
| `server/main.rs` | `frl echo --udp`（UDP echo）与 `frl udp-bench --addr --count --size --sessions`（带序号与内容校验的收发工具） |

Windows 端到端验收（实测）：

- 单会话 1000 包 × 512B：**0 丢失、0 乱序、内容一致**。
- 50 并发会话 × 20 包：全部按序返回，无串流。
- 空闲回收（测试配置 3s）：`active_streams` 归零，会话总数累计正确。
- 容量上限（`max_udp_sessions_per_tunnel=2` + 6 个源地址）：`dropped=12`、在途会话 `=2`，指标可见。

偏差与未做项：

- **UDP 只做了请求-响应式映射**：没有做「单包多目标」与分片重组，单包上限即 UDP 载荷上限 65507。
- **丢包不重传**：队列满/表满直接丢并计数，符合 UDP 语义；客户端需要自己重试。
- **会话回收精度 1s**：空闲判定以 1s 巡检为粒度，最坏多占 1s。
- **没有按源 IP 限速**：UDP 放大/扫描防护在 M6 的策略里统一做。

### 15.6 M4 承载矩阵（已实现）

落地内容：

| 位置 | 内容 |
| --- | --- |
| `transport/session.rs`（新） | `AsyncStream`/`BoxStream` 与 `Session` trait（`open_stream`/`accept_stream`/`close`），上层不感知承载与 mux 差异 |
| `transport/ws.rs`（新） | `ws`/`wss`：`tokio-tungstenite` 握手 + 自定义 `WsStream` 适配成 tokio 字节流（binary 帧，单帧 ≤ 64 KiB），校验请求路径 |
| `transport/httpupgrade.rs`（新） | `httpupgrade`：手写 HTTP/1.1 Upgrade（逐字节读头，上限 8 KiB、10s 超时），之后是裸字节通道 |
| `transport/quic.rs`（新） | `quic`：quinn 端点（ALPN `frl/1`），证书校验复用同一套 SPKI pin；`QuicStream` 用 `futures-io` 兼容层包成 tokio 流；`QuicClientSession` 持有端点避免被 drop；客户端 3s 握手超时用于 UDP 受限场景快速失败 |
| `transport/tls.rs` | 抽出 `certs_from_pem`/`key_from_pem`/`client_config_with_pin`，TLS 与 QUIC 共用 pin 校验器 |
| `server/bridge.rs` | 按承载名分派：`tcp/tls/ws/wss/httpupgrade` 走 TCP（可选 TLS + 可选应用层握手）再套 yamux；`quic` 用原生双向流；新增 QUIC accept 循环与统一的 `carrier_secure` 表 |
| `server/store.rs` | 默认承载改为 6 个并幂等补齐（`INSERT OR IGNORE`）：`tls:8024`、`wss:8026/__frl/bridge`、`httpupgrade:8028/__frl/bridge`、`quic:8027/udp` 默认开启，`tcp:8025`、`ws:8029` 默认关闭。**ADR-015 后改为只播种一个接入点 `0.0.0.0:8024`（勾 `tls`+`wss`+`httpupgrade`+`quic`）；ADR-016 后默认改为 `wss`+`httpupgrade`+`quic`（裸 `tls` 仅调试）** |
| `server/enroll.rs` | 接入码端点排序改为 wss → tls → httpupgrade → quic → ws → tcp（减少 UDP 受限网络的试错） |
| `client/src/session.rs` | 按端点 `carrier` 逐种拨号；不支持的承载明确报错；QUIC 单独 3s 超时 |

Windows 端到端验收（本机、单连接 100MB 校验一致）：

| 承载 | 吞吐 | 备注 |
| --- | --- | --- |
| tcp | 101.6 MiB/s | 明文，默认关闭 |
| tls | 85.1 MiB/s | 默认 |
| wss | 55.0 MiB/s | 默认，含 WS 帧开销 |
| httpupgrade | 97.3 MiB/s | 默认，开销最小 |
| quic | 52.0 MiB/s | 默认，UDP |
| ws | 64.2 MiB/s | 明文，默认关闭 |

- 端点回退：接入码含 `wss`+`tls`，服务端只开 `tls` 时，客户端在 wss 连续失败 3 次后切到 tls 并转发正常。
- QUIC 快速失败：quic 端点不可达时 **3053ms** 内失败（3s 握手超时），不会挂死。

偏差与未做项：

- **`httpupgrade` 固定走 TLS**：设计表里「加密 可配」，这里为了不引入明文 token 风险固定加密；如需明文由 `ws`+`allow_plaintext_token` 承担。
- **未提供 Nginx/CDN 前置示例的实机联调**：配置样例在手册中给出，回退与 ALPN 行为已在直达场景验证。
- **QUIC 未做 0-RTT 与连接迁移**：默认参数已满足穿透与吞吐，迁移能力后续再加。
- **`ws` 单帧上限 64 KiB**：写入 32 KiB 块，避免触发库的分片逻辑。

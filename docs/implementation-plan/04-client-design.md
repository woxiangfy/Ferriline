# 方案与实施计划 · 客户端设计

> 本文件是 [方案与实施计划](../implementation-plan.md)（v4）的分册，正文按章节原样拆出，内容未改写。

## 7. 客户端设计

### 7.1 零配置

```bash
# 唯一必需参数
frl-client --token "frl1://eyJ2IjoxLCJ0Ijoi..."

# 可选
frl-client --token-file /etc/frl-client/client.token   # systemd EnvironmentFile 更省事
frl-client --log-level debug --log-format json
frl-client --server 10.0.0.5:8024 --token <裸token>   # 调试用，绕过接入码
```

- 无配置文件；所有隧道与策略由服务端下发。
- 环境变量 `FRL_TOKEN` 等价于 `--token`。
- 不持久化任何状态（token 即身份）；仅内存中缓存「每个接入点的最近成败」以加速重连（ADR-014 后：接入码只给接入点，承载在接入点内协商）。
- 需要覆盖的只有日志级别/格式；并发上限等由服务端策略决定（本地硬上限防止误配）。

### 7.2 会话状态机

```mermaid
stateDiagram-v2
  [*] --> Parsing: 读取 token
  Parsing --> Connecting: 解析接入码成功
  Parsing --> Fatal: 格式非法
  Connecting --> Handshaking: 承载通道建立
  Connecting --> NextEndpoint: 失败（连续 3 次）
  NextEndpoint --> Connecting: 切换端点
  Handshaking --> Ready: HelloAck
  Handshaking --> NextEndpoint: 握手失败/超时
  Handshaking --> BackoffLong: unauthorized
  BackoffLong --> Connecting: 60s 起退避（上限 30min）
  Ready --> Applying: ConfigSync
  Applying --> Ready: ConfigAck
  Ready --> Connecting: 心跳超时/连接错误（同端点退避）
  Ready --> Draining: Ctrl-C
  Draining --> [*]
```

- 同一端点内退避重试；连续 3 次失败降级下一个端点；全部失败回到第一个端点。
- **接入码 v2（ADR-014/015）的候选展开**：接入码按端点拆条目（`x`: `tcp|udp`，各带 `m` 方式列表与 `p` 握手路径）。客户端优先用条目里的 `m` 展开候选（顺序即列表顺序）；`m` 缺失（旧服务端）时回退——`udp` 端点即 `quic`，`tcp` 端点按 `frl_proto::carrier::rank` 依次试 `wss → tls → httpupgrade → ws → tcp`（顺序仍由 `carrier.rs` 单点定义）。这些候选共用**同一个端口**，服务端按连接内容判定方式，所以「换候选」只是换一种握手方式；升级路径直接用条目里的 `p`（不再依赖固定路径）。
- **握手被拒即换下一个**：`Error::CarrierRejected`、TLS/WS/HTTP 握手失败属于确定性结果，立刻换下一种，
  不像网络故障那样等「连续 3 次」；一轮候选全被拒后仍按指数退避，避免空转。
  真·网络故障（连接被拒、超时、读失败）保留原有的 3 次 + 退避。
- **多接入点并行（ADR-014 第 4 条）**：候选按「接入点」**分组**——组内是回退链（同一端口上换握手方式），
  组间是并行（每个接入点一个监督任务，互不影响）。`--server` 调试模式就是只有一个组的退化情形。
  客户端侧不设族限定：接入码给了几个接入点就连几个，单个接入点整轮被拒只影响它自己。
- 选路在**服务端**（`settings.data_plane`，默认主备）：客户端只负责把会话维持在线，不猜「这次该用哪条」。
  一个接入点最终只保留一条会话；同一承载上重复接入（客户端重启）时新会话顶掉旧会话。
- `unauthorized` 不做快速重试（避免持续打服务端），并打印可操作的提示。
- 退出：Ctrl-C 后立即结束进程，**不做 drain**（在途流转发会被中断）；服务端下发 `GoAway` 时按 `retry_after_ms` 重连。「等在途流完成再退出」的优雅 drain 未实现，属 P2。
- 重连以 `HelloAck.config_revision` 对齐配置，避免下发丢失。

### 7.3 流处理

- 读流头 → 校验 `tunnel_id` 归属 → 执行 `target_allowlist`（策略下发时编译为 CIDR/端口集合）→ `connect`。
- `target_host` 支持域名（每次连接解析）与 IPv6。
- 并发流上限当前**由服务端强制**（`Registry::try_acquire_stream`，超出直接关闭新流）；客户端虽收到 `HelloAck.max_streams` 但尚未据此自我限制，属 P2。
- 连接失败关闭流；服务端表现为连接立即断开，指标记 `target_unreachable`。

### 7.4 部署形态

- Linux（主）：systemd unit（`Restart=always`、`LimitNOFILE=1048576`、`EnvironmentFile` 存接入码），或 Docker（`network_mode: host`）。
- Windows：`packaging/windows-service.ps1` 用 **NSSM** 注册（`AppStdout` 收集 stdout 并轮转、`AppStopMethodConsole` 把停止转成 Ctrl-C、`AppExit Default Restart` 自动重启、带卸载分支）；**不能用 `sc.exe create`**——`frl` 是控制台程序，没有 SCM 的 service dispatcher，`Start-Service` 报 1053 并杀掉进程。控制台模式排障；无 splice，走用户态拷贝。客户端本身没有 `--install-service` 参数。详见 `docs/deployment-windows.md`。
- 单实例承载全部隧道；不实现 nps 的「单隧道单进程」模式。

---

# 方案与实施计划 · 客户端设计

> 本文件是 [方案与实施计划](../implementation-plan.md)（v4）的分册，正文按章节原样拆出，内容未改写。

## 7. 客户端设计

### 7.1 零配置

```bash
# 必需：接入码 + 该服务器的地址（接入码不含地址）
frl-client --token "frl1://eyJ2IjozLCJ0Ijoi..." --server 1.2.3.4:8024

# 同一服务器的多个候选入口（逗号分隔，按优先级；只用第一个，故障才切下一个）
frl-client --token "frl1://..." --server 1.2.3.4:8024,8025

# 多台独立服务器：重复 --token / --server，按顺序一一配对
frl-client --token "frl1://A..." --server 1.1.1.1:8024 \
           --token "frl1://B..." --server 2.2.2.2:8443

# 可选
frl-client --token-file /etc/frl-client/client.token --server 1.2.3.4:8024
frl-client --log-level debug --log-format json
frl-client --server 10.0.0.5:8024 --token <裸token> --pin sha256:...   # 调试用，绕过接入码
```

- 无配置文件；所有隧道与策略由服务端下发。
- 环境变量 `FRL_TOKEN` 等价于一条 `--token`。
- 一条码的 token/pin 只属于一台服务器；地址由 `--server` 显式给，避免 NAT 场景写错公网 IP。
- 不持久化任何状态（token 即身份）；仅内存中缓存「每个候选的最近成败」以加速重连（ADR-014 后：承载在接入点内协商）。
- 需要覆盖的只有日志级别/格式；并发上限等由服务端策略决定（本地硬上限防止误配）。

### 7.2 会话状态机

```mermaid
stateDiagram-v2
  [*] --> Parsing: 读取 token
  Parsing --> Connecting: 解析接入码成功
  Parsing --> Fatal: 格式非法
  Connecting --> Handshaking: 承载通道建立
  Connecting --> NextAddress: 连续 3 次失败 / 8s 无会话
  NextAddress --> Connecting: 切换地址
  Handshaking --> Ready: HelloAck
  Handshaking --> NextAddress: 全部承载被拒
  Handshaking --> BackoffLong: unauthorized / 协议不兼容
  BackoffLong --> Connecting: 60s 起退避（上限 30min）
  Ready --> Applying: ConfigSync
  Applying --> Ready: ConfigAck
  Ready --> Connecting: 心跳超时/连接错误（同地址退避）
  Ready --> Draining: Ctrl-C
  Draining --> [*]
```

- 同一地址内退避重试；8s 无会话建立、全部承载被拒、连续 3 次失败、或 60s 内断开 3 次 → 切下一个地址；鉴权失败/协议不兼容不切换（长退避）；地址上仍有会话在线时，另一族失败不触发切换；全部地址失败 → 退避 1s→30s 后从第一个地址重来。切到后面的地址后不主动切回。
- **接入码 v3 的展开**：扁平的 `p` 是服务器级握手路径，`m` 是启用接入点方式并集（只含 `wss` / `httpupgrade` / `quic`，见 `frl_proto::carrier::advertised`）。客户端按族拆成两组（tcp / udp），族内按 `m` 顺序展开承载；`--server` 给出的每个地址共享同一份方式与路径，组成有序故障切换列表。v1/v2 旧码明确拒绝。
- **握手被拒即换下一个**：`Error::CarrierRejected`、TLS/WS/HTTP 握手失败属于确定性结果，立刻换下一种，
  不像网络故障那样等「连续 3 次」；一轮候选全被拒后仍按指数退避，避免空转。
  真·网络故障（连接被拒、超时、读失败）保留原有的 3 次 + 退避。
- **多服务器 / 多族并行**：每台服务器一个地址监督器（按 `--server` 顺序切地址），同一地址内 tcp / udp 两族并行持有会话；
  族内候选回落只换承载，不跨地址。多台服务器之间互不影响。`--server` 调试模式是只有一个服务器、一个承载的退化情形。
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

# 方案与实施计划 · 客户端设计

> 本文件是 [方案与实施计划](../implementation-plan.md)（v4）的分册；正文按章节拆出，并随实现修订回写，与代码不符时以代码为准。

## 7. 客户端设计

### 7.1 配置与启动

客户端读 `frlc.toml`（默认在可执行文件同目录，`--config` / `FRLC_CONFIG` 可改），**零参数即可启动**；
命令行参数保留为「本次覆盖」。两者共用同一份连接计划展开逻辑（`cli::ServerSpec` → `ServerPlan`）。

```toml
[log]
level = "info"          # --log-level 可单次覆盖
format = "text"

[[server]]              # 一台服务器一个块：顺序即启动顺序，多台就写多个块
name = "home-nas"       # 日志标识；省略时用接入码里的客户端名称
token_file = "/etc/frlc/home-nas.token"   # 与 token 二选一（都写即启动失败）
addresses = ["203.0.113.5:8024", "198.51.100.7:8443"]   # 有序故障切换候选
#enabled = false        # 临时摘除而不删配置
#sessions = 1           # 每传输族并行会话数（1..=16，默认 1；实际取 min(本值, 服务端上限)）
```

- **来源整块选择**（ADR-017）：命令行 `--token` / `--token-file` / `--server`（或 `FRL_TOKEN`）一旦给出，
  文件里的 `[[server]]` 全部忽略。逐字段合并会造出「token 来自 A、地址来自 B」这种组合，
  排障成本远高于多打一个参数。
- **地址不进接入码**：由 `addresses`（或 `--server`）显式给，避免 NAT 场景写错公网 IP。
  配置文件里每个地址必须写全 `host:port`（没有「只写端口复用前一个 host」的简写），
  多个候选写多个元素；命令行仍支持 `--server 1.2.3.4:8024,8025`。
- **命令行形态**（e2e 与临时排查用，行为与配置文件完全一致）：

```bash
frlc --token "frl1://..." --server 1.2.3.4:8024
# 多台独立服务器：重复 --token / --server，按顺序一一配对
frlc --token "frl1://A..." --server 1.1.1.1:8024 --token "frl1://B..." --server 2.2.2.2:8443
# 调试：裸 token 绕过接入码（ws / wss / httpupgrade 必须显式给 --path）
frlc --server 10.0.0.5:8024 --token <裸token> --pin sha256:... --carrier tcp
```

- **自检**：`frlc --check-config` 打印实际读取的配置文件、连接来源、每个地址展开后的
  `tcp[…] udp[…]`，token 一律掩码；接入码文件尚未就位只告警不失败（「先装服务、后放凭据」是常见顺序）。
  服务安装（`frlc service install`）复用同一条校验路径，不合法直接拒绝安装。
- **负向约束**：配置文件**只描述「怎么连」**。隧道、目标端口、策略、限额一律由服务端下发；
  这里一旦能写映射，就会出现第二套策略面与服务端 DB 打架（ADR-017）。
- 不持久化任何运行时状态（token 即身份）；仅内存中缓存「每个候选的最近成败」以加速重连（ADR-014 后：承载在接入点内协商）。
- 客户端侧需要覆盖的只有日志级别/格式与连接信息；并发上限等由服务端策略决定（本地硬上限防止误配）。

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
- **接入码 v3 的展开**：扁平的 `p` 是服务器级握手路径，`m` 是启用接入点方式并集（只含 `wss` / `httpupgrade` / `quic`，见 `frl_proto::carrier::advertised`）。客户端按族拆成两组（tcp / udp），族内按 `m` 顺序展开承载；同一台服务器的每个地址共享同一份方式与路径，组成有序故障切换列表。v1/v2 旧码明确拒绝。
- **握手被拒即换下一个**：`Error::CarrierRejected`、TLS/WS/HTTP 握手失败属于确定性结果，立刻换下一种，
  不像网络故障那样等「连续 3 次」；一轮候选全被拒后仍按指数退避，避免空转。
  真·网络故障（连接被拒、超时、读失败）保留原有的 3 次 + 退避。
- **多服务器 / 多族并行**：每台服务器一个地址监督器（按 `addresses` / `--server` 顺序切地址），同一地址内 tcp / udp 两族并行持有会话；
  族内候选回落只换承载，不跨地址。多台服务器之间互不影响。裸 token 调试模式是只有一个服务器、一个承载的退化情形。
- **多会话（`sessions`，默认 1，1..=16）**：每台服务器每传输族按 `min(sessions, 服务端 HelloAck.max_sessions)` 开槽位 `0..N-1`；
  每族一个监督器 + 每槽位一个循环（共享 `known_max` / `slot0_up` / 候选索引，仅槽位 0 拨号与上报网络失败，槽位 >0 需
  `known_max > slot && slot0_up`，每 300s 至多一个探测槽位；`LimitExceeded` 只降界不判不兼容）。旧服务端（`max_sessions=0`）只开槽位 0。
  详见 [22-client-multi-session.md](22-client-multi-session.md)。
- 选路在**服务端**（`settings.data_plane`，默认主备）：客户端只负责把会话维持在线，不猜「这次该用哪条」。
  每条 `(传输族, slot)` 独立注册，同槽位重复接入（客户端重启）时新会话顶掉旧会话；`primary_backup` 下只有最早建立的一条接新流，
  多会话吞吐叠加需服务端 `data_plane = round_robin`。
- `unauthorized` 不做快速重试（避免持续打服务端），并打印可操作的提示。
- 退出：Ctrl-C 后立即结束进程，**不做 drain**（在途流转发会被中断）；服务端下发 `GoAway` 时按 `retry_after_ms` 重连。「等在途流完成再退出」的优雅 drain 未实现，属 P2。
- 重连以 `HelloAck.config_revision` 对齐配置，避免下发丢失。

### 7.3 流处理

- 读流头 → 校验 `tunnel_id` 归属 → 执行 `target_allowlist`（策略下发时编译为 CIDR/端口集合）→ `connect`。
- `target_host` 支持域名（每次连接解析）与 IPv6。
- 并发流上限当前**由服务端强制**（`Registry::try_acquire_stream`，超出直接关闭新流）；客户端虽收到 `HelloAck.max_streams` 但尚未据此自我限制，属 P2。
- 连接失败关闭流；服务端表现为连接立即断开，指标记 `target_unreachable`。

### 7.4 部署形态

- Linux（主）：systemd unit（`Restart=always`、`LimitNOFILE=1048576`、`--config /etc/frlc/frlc.toml`），或 Docker（`network_mode: host`）。凭据在配置里用 `token_file` 指向 0600 文件，不要内联进 unit。
- Windows：两个二进制都用 `service install` 注册为 SCM 服务（进程内 service dispatcher，`Start-Service` 不再报 1053）；客户端的服务参数只有 `--config`，接入码留在配置文件里。`packaging/windows-service.ps1`（NSSM）只在需要外部 stdout 轮转或旧版本二进制没有 `--run-as-service` 时作为兜底。**不要手工 `sc.exe create`**。控制台模式排障；无 splice，走用户态拷贝。详见 `docs/deployment-windows.md`。
- 单实例承载全部隧道；不实现 nps 的「单隧道单进程」模式。

---

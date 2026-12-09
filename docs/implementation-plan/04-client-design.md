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
- 不持久化任何状态（token 即身份）；仅内存中缓存「上次成功的端点」以加速重连。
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
- Windows：`packaging/windows-service.ps1` 用 `sc.exe create` 注册（带 failure 自动重启与卸载分支），控制台模式排障；无 splice，走用户态拷贝。客户端本身没有 `--install-service` 参数。
- 单实例承载全部隧道；不实现 nps 的「单隧道单进程」模式。

---

# 第五梯队设计 · 命令通道（服务端 → 客户端下发）

> 状态：**设计稿，未实施**（2026-12-13）。本文只定协议与控制面口径，不含实现。
> 进入实现前必须先把本文的 §2/§3 复审一遍，并按 §4 的顺序落地（第 1 步可独立上线）。
>
> 前置阅读：[02-protocol.md](02-protocol.md)（帧格式与消息集）、
> [05-security.md](05-security.md)（三层策略与审计）、
> [01-architecture.md](01-architecture.md) 的 ADR-008（协议演进）与 ADR-018。

## 0. 结论

- 协议层**能承载**：帧格式与消息号都有余量，未知消息类型两侧均「忽略 + debug」，新增一对消息不会打断老版本。
- 但「能承载」不等于「可以发」：**静默兼容是最大的坑**——老客户端收到命令只会打一行日志，服务端却以为已经发了。所以必须先有能力协商，再谈命令本身。
- 命令语义定为 **最多一次（at-most-once）**：`restart` 成功后连接就没了，结果包永远到不了。谁加「重试」就是一个重启风暴。
- 动作是**枚举 + 具名脚本**，不是自由命令行；脚本体只存在于客户端本地配置文件，服务端 DB 里没有脚本文本。这样即使服务端库被拿下，也改不了客户端要执行什么。
- 仅在**加密承载**上下发；客户端有本地开关（默认关），有权回 `rejected`。
- **不升 `PROTO_VER`**，不加流类型，不动 `ConfigSync` / `StatsSync`：全部是「加字段 + 加消息号」，属 ADR-008 的小版本演进。
- 命令通道只做「按需一次动作」：RTT / TTL / 跳数这类**遥测不进命令通道**（周期采集归 `StatsSync`），一次性网络诊断作为具名脚本即可，见 §2.5。

## 1. 现状审查（只站在协议角度）

### 1.1 现有账面

| 项 | 现状 | 位置 | 对命令通道的意义 |
| --- | --- | --- | --- |
| 帧格式 | `[type u8][flags u8][len u32 BE][payload]`，控制面 JSON | `proto/src/frame.rs:1-22` | 够用；`flags` 明确写着「保留位，留给后续协商，读侧忽略」 |
| 载荷上限 | 普通帧 1 MiB，`ConfigSync` 4 MiB | `frame.rs:11-13` | 命令体量远小于上限；**结果必须截断**否则 stdout 一多就撑爆帧 |
| 消息号 | `MsgType` 只占 1–9（`Hello`…`Error`） | `proto/src/msg.rs:10-20` | 10 以后全空，`from_u8` 未知返回 `None` |
| 未知类型 | 服务端 `None =>` 只 `debug`，客户端同 | `server/src/bridge/session.rs:315-320`、`client/src/session/control.rs:127` | 老版本不会断连、不会报错——**也不会做事** |
| 字段兼容 | 控制消息结构体没有 `deny_unknown_fields`（只有 TOML 配置有） | `proto/src/msg.rs:116-135` | 加字段对旧端是「读不到就忽略」，双向安全 |
| 请求-应答 | 唯一成对的是 `ConfigSync{revision}` / `ConfigAck{revision}`，靠业务键关联 | `msg.rs`、`session.rs:328-338` | **没有通用 `req_id`**，命令必须自带 |
| 单向指令 | `GoAway{reason, retry_after_ms}` 服务端单向下发，无应答 | `session.rs:221-230` | 已有的先例，但它不需要结果，不能照抄 |
| 写侧所有权 | 控制流 `writer` 由 `session_loop` 的 `select!` 独占；配置推送靠 `config_rx` 通道注入 | `session.rs:213-216`、`:328` | 命令结果**必须异步回灌**，不能占着 writer 等脚本 |
| 错误通道 | `Error{code, reason?, message, tunnel_id?}` 无关联 id | `msg.rs:44-55` | 命令失败不该走这里（见 §2.3） |
| 审计 | `audit_op(...)` 统一记录管理面动作 | `server/src/admin/clients.rs` | 命令下发与结果都要落审计 |
| 文档口径 | `00-overview.md:55` 把「远程命令下发」列为**非目标** | `00-overview.md` 1.2 | 本文即改口依据，实施时同步该条 |

### 1.2 缺口清单

| 级别 | 缺口 | 后果 |
| --- | --- | --- |
| P1 | 没有能力协商 | 老客户端静默丢弃命令，服务端无法区分「没执行」和「执行失败」 |
| P1 | 没有关联 id 与在途表 | 无法把结果对回命令，也无法判超时 |
| P1 | 没有「结果可能永不返回」的语义约定 | 实现者会自然加上重试，`restart` 被重试就是灾难 |
| P2 | 没有承载加密的硬门槛 | 明文 `httpupgrade` / `tcp` 上下发命令 = 可被中间人的 RCE |
| P2 | 没有客户端本地开关与脚本白名单 | 服务端单方面拥有执行权，等于后门 |
| P3 | 结果没有落库位置 | 事后只能回答「发过」，答不出「执行成什么样」 |

## 2. 设计

### 2.1 能力协商（`caps`）

`Hello` 与 `HelloAck` 各加一个 `caps: Vec<String>`（`#[serde(default)]`，缺省为空数组 = 不支持任何可选能力）：

| 能力名 | 含义 |
| --- | --- |
| `command.v1` | 支持 `Command` / `CommandResult` 这一对消息 |
| `command.script` | 支持 `action=run_script`（只有 `command.v1` 时仅内置动作可用） |

规则：

1. 客户端在 `Hello` 里声明自己能做什么；服务端 `HelloAck` 回**交集**，客户端据此知道服务端支持哪些。
2. 服务端把 `Hello.caps` 与会话绑定写入内存注册表；管理面按钮与 REST 依据它放行——**没有 `command.v1` 就直接 422，不下发帧**。
3. 缺失 `caps` 一律按「不支持」处理，不报错、不降级告警。

> 这一步可以**独立于命令先上线**：它不改变任何现有行为，却是后续所有「服务端要求客户端做点什么」的能力（含延迟上报、客户端自检）的共同前提。

### 2.2 消息定义（type 10 / 11）

| type | 名称 | 方向 | 载荷 |
| --- | --- | --- | --- |
| 10 | `Command` | server → client | `{id, action, script?, argv?, timeout_ms, issued_at}` |
| 11 | `CommandResult` | client → server | `{id, status, reason?, exit_code?, duration_ms, stdout?, stderr?, truncated}` |

`Command`：

| 字段 | 类型 | 约束 |
| --- | --- | --- |
| `id` | u64 | 会话内单调递增，从 1 开始；跨会话不要求唯一（持久 id 见 §2.4） |
| `action` | string | 只允许 `restart` / `run_script`，其他值客户端回 `rejected{unknown_action}` |
| `script` | string? | `run_script` 必填；是客户端本地白名单里的**名字**，不是路径 |
| `argv` | [string]? | 可选，≤16 项、每项 ≤256 字节、总计 ≤4 KiB；**不经 shell**，逐项传参 |
| `timeout_ms` | u32 | 默认 30000，服务端下发前 clamp 到 `1..=300000` |
| `issued_at` | i64 | 服务端毫秒时间戳，**只用于审计展示**，客户端不得据此算任何时间 |

`CommandResult`：

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `id` | u64 | 原样回传 |
| `status` | string | `ok` / `failed` / `rejected` / `timeout` |
| `reason` | string? | `rejected` / `failed` 时的机器可读原因：`not_allowed` / `disabled` / `unknown_action` / `unknown_script` / `busy` / `plaintext_carrier` / `probe_blocked` / `probe_timeout` |
| `exit_code` | i32? | `ok` 时通常 0；被信号杀死等平台相关值见客户端日志 |
| `duration_ms` | u32 | 客户端侧执行耗时（不含网络） |
| `stdout` / `stderr` | string? | **各截断到 32 KiB**，合计不超过帧上限 |
| `truncated` | bool | 任一输出被截断即 true——缺了它，运维会把半截日志当全量 |

### 2.3 语义

1. **最多一次**：服务端不重发、客户端不重放。结果丢失是合法终态。
2. **同一会话同一时刻最多 1 条在途命令**：再来一条直接回 `rejected{busy}`，在服务端侧表现为 429。理由：脚本本身可能跑几十秒，排队的语义没人能解释清楚。
3. **超时**：服务端以 `timeout_ms + 5s` 为宽限判 `timeout` 并释放槽位；**宽限后 30s 内迟到的结果仍接受**，覆盖 `timeout` 并标 `late=true`（否则会出现「其实跑成功了，界面显示超时」）。
4. **断连**：会话结束时在途命令一律标 `lost`，界面显示「结果未知」，**不得重发**。`restart` 的正常成功路径就是这样：`Command` 发出 → 客户端自行重启 → 连接断开 → 重新 `Hello`。观测成功的方式是「断连 + 在新会话里看到同一客户端重新在线」，不是等结果包。
5. **失败走 `CommandResult`，不走 `Error`**：`Error` 没有关联 id，且它现有语义是会话级异常（会触发告警）；命令失败是正常业务结果，不该污染会话状态。
6. **命令不占数据流**：走控制流，不新增流头 `kind`，避免动 `tunnel_id` 分配与流配额（`max_streams`）的账。

### 2.4 安全边界

| 边界 | 规则 | 理由 |
| --- | --- | --- |
| 承载 | 仅 `secure == true` 的承载下发；明文直接拒（422，不下发） | 鉴权路径已能判定「通道是否实际加密」（`bridge/auth.rs`，`strict` 不看方式名只看事实）；命令是最高危能力，不能靠客户端拒 |
| 服务端开关 | 策略层新增 `commands_enabled`（默认 false），落在 05 的三层模型里，单客户端可收紧不可放宽 | 与现有 `allow_insecure` 同构 |
| 客户端开关 | `frlc.toml` 的 `[commands] enabled = false`（默认关）+ `[[commands.scripts]] name/path/args/timeout_ms` 白名单 | 客户端必须能否决；否则服务端单方面持有执行权 |
| 脚本体 | **只存在客户端本地**，服务端 DB 只存脚本名与执行记录 | 服务端被拿下也改不了执行内容 |
| 执行身份 | 客户端进程所在账户（Windows 服务账户 / systemd 用户），**不做降权** | 降权需要平台特定配置，MVP 明确不做，文档写清风险 |
| 参数 | `argv` 数组、无 shell、长度受限 | 把注入面留在协议之外 |
| 审计 | 下发 `client.command`、结果 `client.command_result`，两条都带 `command_id` | 与现有 `audit_op` 一致 |

### 2.5 适用边界：一次性诊断 vs 周期性遥测

命令通道是「按需触发一件事并等一个结果」，**不是**「让客户端持续上报」。以最常见的误用为例——「测客户端 ↔ 服务端之间经过几跳 / TTL 多少」：

- **不要**把它做成命令通道的周期轮询：在途槽位 = 1、超时判死、结果可能丢，这三条在周期性场景下全是负担；几十台客户端同时轮询就是 429 洪水。持续采集属于 `StatsSync` 的职责（30s 一次、被动上报），要做就单独出 telemetry 设计。
- **一次性诊断**用 `action=run_script, script="net-diag"`：客户端向服务端地址发 1 个 ICMP Echo，读回复包的 TTL，`跳数 = 初值 − TTL`，结果走 `stdout`（JSON）或 `exit_code`。不需要新消息、不需要提权（Windows `IcmpSendEcho` 非特权；Linux 走 ping socket，受 `net.ipv4.ping_group_range` 影响）。
- **不能**从现有连接里读 TTL：TLS + yamux（或 QUIC）之后拿不到 IP 头；`setsockopt(IP_TTL)` 只设置自己发出的包，读入站 TTL 需要 raw socket / eBPF / pcap（Windows 的 `SIO_RCVALL` 要管理员）。这是物理限制，不是协议没设计。

三条前置条件，缺一条就会「点了没反应」：

1. **服务端必须放通 ICMP echo request**（云安全组 / 防火墙）。不通时客户端回 `failed{reason: probe_blocked}`，不要静默超时到 `timeout`。
2. **服务端在 CDN / Nginx 反代之后时，ICMP 打到的是边缘节点**，跳数不等于实际连接的路径；此时结论只对「到边缘」成立，UI 必须标注。
3. **TTL 初值取决于服务端 OS**（Linux 64 / Windows 128 / 老设备 255），「观测 TTL」与「推算跳数」是两个字段，不能混成一个 `hops`。

另外提醒：链路质量优先用 RTT 而不是 TTL。RTT 可以由服务端在回 `Pong` 时顺手发一个自己的 `Ping` 测出来（零权限、零客户端改动），只有需要定位「绕路 / 多级 NAT / 运营商链路」时 TTL 才有额外信息量。**RTT 已于 2026-12-13 按此方式落地**（`/api/clients` 的 `rtt_ms`，见 [03-server-design.md](03-server-design.md) §6.5），可作为「不改协议就能拿到指标」的参照实现。

**本项目的取舍（2026-12-13 定）**：TTL **只做按需**——运维在客户端详情页点一下，复用已建立的控制流发一条 `net-diag` 命令，客户端发 1 个 ICMP 包就把数带回来；**不做周期采集**。理由：周期 TTL 要么加一个常驻探测任务 + 提权分支，要么为了一个数持续产生 ICMP 包，收益与负担不成比例。若将来确实需要持续观测链路质量，走 RTT 搭心跳（客户端本来每 15s 就在 `Ping`，服务端回 `Pong` 时顺带一个自己的 `Ping` 即可，不新建连接、不加常驻任务）。

## 3. wire 兼容性

- **不升 `PROTO_VER`（仍为 3）**：新增消息号 + 新增可选字段，旧端按 ADR-008 忽略 → 属小版本演进。反过来说，任何「改现有字段语义」的改动都必须升版本，命令通道不要顺手夹带。
- 老客户端 + 新服务端：`Hello` 无 `caps` → 服务端判定不支持 → 界面按钮置灰，永远不发 type 10。
- 新客户端 + 老服务端：`Hello.caps` 被 serde 忽略（控制消息无 `deny_unknown_fields`）；老服务端不会发 type 10，客户端 `None =>` 分支照旧 debug 忽略。
- 帧上限：`Command` 与 `CommandResult` 都在 1 MiB 内；截断逻辑在客户端侧做，服务端仍需按 `MAX_PAYLOAD` 校验，超限按协议错误处理（断开），不做「宽容截断」。

## 4. 实施清单（按顺序，每步独立可交付）

1. **`caps` 协商**：`Hello` / `HelloAck` 加字段、服务端注册表存 caps、`/api/clients` 暴露 `caps`、UI 显示。无命令功能，纯铺路。单测：交集、缺省、旧端空数组。
2. **`Command` / `CommandResult` 消息 + 在途表**：`id` 分配、超时宽限、`busy` 拒绝、`lost` 收尾。可先用 `action=restart` 单一路径验通（客户端重启不需要脚本白名单）。
3. **客户端本地开关 + 脚本白名单**：`frlc.toml` 解析（`deny_unknown_fields` 已有）、`rejected` 各原因、`argv` 无 shell 执行、输出截断。
4. **管理面与审计**：客户端详情页「重启 / 运行脚本」、`command_log` 表（迁移）、`frl_*` 指标、`stats purge` 纳入保留期。
5. **文档改口**：`00-overview.md` 非目标条目、`02-protocol.md` 消息表、`AGENTS.md` 当前状态。

## 5. 验收

- 单测：`caps` 交集与缺省；未知 `action` / `script` 的 `rejected`；`argv` 超限拒绝；`stdout` 截断与 `truncated`；超时判 `timeout` 且迟到结果覆盖；会话结束在途转 `lost`；`busy` 拒绝第二条。
- e2e（新增 `tests/e2e/command-e2e.sh`）：`restart` 走「断连 + 重连」路径且新会话可见；`run_script` 回 `ok` + 正确 `exit_code`；`failed` 带非零 `exit_code`；明文承载下发被 422 拒；客户端 `enabled = false` 时回 `rejected{disabled}`；脚本跑超 `timeout_ms` 时服务端先判 `timeout`、随后被迟到结果覆盖；**`net-diag` 回 `ok` 且 JSON 里 `observed_ttl` 在 1–255**，服务端封 ICMP 时回 `failed{probe_blocked}` 而不是静默超时。
- 回归：`tcp-e2e.sh`、`access-point-e2e.sh` 全绿（命令通道不改数据面，应当零影响）。

## 6. 明确不做

- 自由命令行 / shell 拼接、管道、重定向。
- 批处理（一次下发多条）与命令历史重放。
- 交互式流式输出（要新的流类型与背压设计，另立文档）。
- 客户端自升级、插件加载（同属高危，各自单独评审）。
- 明文承载上的命令通道（调试用途也不行）。
- 命令结果的全量日志归档（只存截断后的头部）。

## 7. 风险

| 风险 | 缓解 |
| --- | --- |
| 命令通道 = 服务端持有客户端主机的 RCE | 本地开关默认关 + 脚本白名单 + 仅加密承载 + 双层审计；文档明确「信任模型变化」 |
| 重启风暴 | 最多一次语义写进协议注释与 ADR，代码里不出现重试 |
| 运维把 `lost` 当失败去重试 | UI 文案固定为「结果未知」，与 `failed` 分开配色 |
| 结果截断被当成全量 | `truncated` 字段 + UI 显式提示 |
| 脚本长时间占用会话 | 在途槽位 = 1、`timeout_ms` 上限 300s、超时即释放 |

## 8. 复审记录

- **R1**：`Command` 若走 `Error` 回失败，会污染会话级告警语义且无关联 id → 改为专用 `CommandResult`。
- **R2**：`restart` 成功必然丢结果，早期草案要求「等结果确认成功」→ 改为「断连 + 新会话」为成功判据。
- **R3**：草案允许 `action` 传任意字符串 → 收紧为枚举，脚本只能按名字引用。
- **R4**：草案把超时直接判死 → 加 30s 迟到窗口，避免「执行成功却显示超时」。
- **R5**：草案允许在明文承载下发 → 改为服务端直接 422，不下发帧（客户端拒是第二道防线，不是第一道）。
- **R6**：曾考虑给 `Command` 加一等字段 `action=probe`（探 TTL / 跳数）→ 否决：一次性诊断用具名脚本已经够用，协议里多一个动作就多一套超时、权限与平台分支；周期性采集归 `StatsSync`，并补 §2.5 把边界写死。

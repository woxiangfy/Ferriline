# 第五梯队设计 · 命令通道（服务端 → 客户端执行命令）

> 状态：**设计稿，未实施**（2026-12-13 初稿；2026-12-16 R8 按产品口径重写，R9 复审优化）。
> 定位：服务端向在线客户端提交命令，客户端立即回受理回执、执行完返回终态。重启客户端、重启主机、跑脚本、跑诊断都是**普通命令**：前两者是 `@` 前缀内置快捷命令，其余由 argv 直接启动进程，协议不为动作类型开分支。
> 前置：[02-protocol.md](02-protocol.md)、[05-security.md](05-security.md)、[01-architecture.md](01-architecture.md) 的 ADR-008 / ADR-014 / ADR-018。

## 0. 结论

- 控制流新增 3 条消息：type 10 `Command`（S→C）、type 11 `CommandAccepted`（C→S）、type 12 `CommandResult`（C→S）；不升 `PROTO_VER`（仍 3），不加流类型，不动 `ConfigSync` / `StatsSync`。
- 命令 = **argv 字符串数组**（`argv[0]` 为可执行文件），直接 exec、不经 shell；要 shell 显式发 `["sh","-c",…]` / `["cmd","/C",…]`。`argv[0]` 以 `@` 开头为保留命名空间：v1 仅 `["@restart"]` 与 `["@reboot"]`。
- 交互三段：`Command` → 立即 `CommandAccepted`（不通过则直接 `CommandResult{rejected}`）→ 终态 `CommandResult`（状态/原因/退出码/信号/耗时/双流截断输出/原始字节数/截断标记）。
- **最多一次**：不重发、不重放，断连/服务端重启/回执丢失均为合法终态 `lost`；同客户端仅 1 条在途，不排队、不取消、不流式；仅加密承载可下发。
- 两端开关默认关：`settings.commands_enabled`（默认 `0`，热生效）+ 客户端 `[commands] enabled`（默认 `false`）；单机策略 `commands_disabled` 只能收紧；下发与终态记审计。`id` 统一用 `command_logs.id`（自增永不复用），REST id 即 wire id。
- 多会话（ADR-014）：在途槽按客户端；选「在线 ∧ 实际加密 ∧ `caps` 含 `command.v1`」中最早建立的一条下发，不广播；选中会话收尾即 `lost`，不换会话补发。同客户端同族可有多槽位（[22 册](22-client-multi-session.md)），选会话仍按上述规则、不受 `data_plane` 影响。
- 管理面：`POST /api/clients/{id}/commands` 返 `202` → 轮询 `GET /api/commands/{id}`；历史走 `GET /api/clients/{id}/commands`；落库 `command_logs`（迁移 `0006`），保留期并入 `connlog::prune_expired`（由 `maintenance::run_once` 调度）固定 30 天。

## 1. 现状基础（对照 0.1.13）

| 项 | 现状 | 位置 | 对命令通道的意义 |
| --- | --- | --- | --- |
| 帧 | `[type][flags][len u32 BE][payload]`，控制面 JSON；读侧普通消息 1 MiB、`ConfigSync` 4 MiB，**写侧未校验上限** | `proto/src/frame.rs`、`transport/src/frameio.rs` | 够用；`flags` 恒 0；写侧上限随本能力补齐 |
| 消息号 / 未知类型 | `MsgType` 1–9，未知类型 `from_u8` 返 `None`，两侧仅 debug 忽略 | `proto/src/msg.rs`、两侧 session 循环 | 10/11/12 空位；老端静默丢弃，必须 `caps` 协商 |
| 字段兼容 | 控制消息结构无 `deny_unknown_fields` | `proto/src/msg.rs` | 新字段一律可选，旧端忽略 |
| 写侧所有权 | 服务端 `session_loop` 的 `select!` 独占 writer；客户端 `ready_loop` 持有 split 后 writer | 同上两处 | 下发与结果回写经通道注入，不能占 writer 等进程 |
| 请求关联 / 错误通道 | 无通用 req_id；`Error` 无关联 id 且是会话级异常 | `proto/src/msg.rs` | 命令自带 `id`；拒绝/失败走 `CommandResult` |
| 心跳 | `HEARTBEAT_SECS` 心跳、`DEAD_AFTER_SECS` 判死；客户端单循环收帧 | `proto/src/lib.rs`、`client/src/session/control.rs` | 命令必须异步执行，否则长命令触发判死 |
| 多会话 | `client_id → Vec<SessionSlot>`（插入序）；槽无 `secure`/`caps`/命令通道；`session_of` 受 `data_plane` 影响 | `server/src/registry.rs` | 槽需补字段；命令选会话不看 `data_plane` |
| 客户端配置 | 顶层只有 `log` / `[[server]]`，`deny_unknown_fields` | `client/src/config.rs` | 新增顶层 `[commands]` |
| 审计 / 清理 | `audit_op` 需管理面 `SessionInfo`+IP，异步可用 `store.insert_audit`；日志清理由 `maintenance::run_once` 调度 `connlog::prune_expired`，`stats purge` 只清流量日层 | `server/src/admin/audit.rs`、`server/src/connlog.rs` | 终态审计走仓储；清理并入 `connlog::prune_expired` |

## 2. 协议设计

### 2.1 命令表达：argv 与 `@` 内置快捷命令

- `Command.argv` 为非空字符串数组；`argv[0]` 是程序名（按 `PATH` 查找）或含路径分隔符的路径。客户端直接 exec、不经 shell；管道、重定向、通配由调用方交给 shell（`["/bin/sh","-c","df -h | tail -1"]` 或 `["cmd","/C","dir"]`）。
- 约束：1–64 项；每项 ≤4 KiB UTF-8；合计 UTF-8 字节 ≤16 KiB；不得含 NUL；`argv[0]` 非空（其余位置允许空串）。服务端 REST 与客户端各自校验，客户端不通过回 `rejected{invalid_args}`。
- `argv[0]` 以 `@` 开头为**保留命名空间**，不启动进程。v1 只认精确的两条：

| argv | 含义 | 客户端动作 |
| --- | --- | --- |
| `["@restart"]` | 重启客户端 | `CommandAccepted` → 回 `ok` 并等写侧确认写出（有界）→ 重启（退出交服务管理器拉起 / 重新执行自身 / 进程内重建全部会话均可，协议不约束；重启后以新会话上线并重读配置） |
| `["@reboot"]` | 重启主机 | `CommandAccepted` → 查平台/权限并提交系统重启请求（不支持 `failed{unsupported}`、权限不足 `failed{permission_denied}`）→ 受理成功回 `ok` 并尽量写出（有界）→ 系统重启；回执未写出网络已断时终态为 `lost` |

- 内置命令不得绕过 `enabled`，不受 `allow` 约束。`argv[0]` 以 `@` 开头但不在上表 → `rejected{unknown_builtin}`；是已知内置但非单元素数组 → `rejected{invalid_args}`。
- 管理面的「重启客户端 / 重启主机」按钮只是预填上述 argv 的快捷入口，协议上与其他命令无区别。

### 2.2 消息与字段（type 10 / 11 / 12）

| type | 名称 | 方向 | 载荷 |
| --- | --- | --- | --- |
| 10 | `Command` | server → client | `{id, argv, timeout_ms, issued_at}` |
| 11 | `CommandAccepted` | client → server | `{id}` |
| 12 | `CommandResult` | client → server | `{id, status, reason?, exit_code?, signal?, duration_ms, stdout?, stderr?, stdout_bytes, stderr_bytes, truncated?, omitted_bytes?}` |

`Command`：

| 字段 | 类型 | 必填 | 约束 |
| --- | --- | --- | --- |
| `id` | u64 | 是 | `command_logs.id`，全局唯一递增；客户端原样回传 |
| `argv` | string[] | 是 | 见 §2.1 |
| `timeout_ms` | u32 | 否 | 缺省 30000；合法 `1..=300000`；越界客户端回 `invalid_args` |
| `issued_at` | i64 | 是 | 服务端墙钟毫秒，仅展示/审计；客户端不据此计时 |

`CommandAccepted` 仅 `{id}`：校验通过、决定开始执行时**立即**发出，不等进程结束。

`CommandResult`：

| 字段 | 类型 | 出现条件 / 说明 |
| --- | --- | --- |
| `id` | u64 | 总是；原样回传 |
| `status` | string | 总是；`ok` / `failed` / `rejected` / `timeout` |
| `duration_ms` | u64 | 总是；开始执行到结束/被杀（内置为到动作判定）；`rejected` 为 0 |
| `stdout_bytes` / `stderr_bytes` | u64 | 总是；截断前原始字节总数（含非法字节），无输出为 0 |
| `reason` | string? | `rejected` 必有；`failed` 仅下列启动/内部类原因有；`ok`/`timeout` 省略 |
| `exit_code` | i64? | 仅真实进程正常退出：`ok` 为 0、`failed` 非零；内置、信号、超时、拒绝省略 |
| `signal` | u32? | 仅 Unix 真实进程被信号结束（`failed`）；客户端超时杀进程与内置省略 |
| `stdout` / `stderr` | string? | 截断后 lossy UTF-8 文本；为空或 `rejected` 省略 |
| `truncated` | bool? | 任一截断为 true；缺省 false，false 省略 |
| `omitted_bytes` | u64? | 两流合计被省略原始字节数；缺省 0，0 省略 |

| status | 含义 |
| --- | --- |
| `ok` | 退出码 0（带 `exit_code=0`），或内置成功（无 `exit_code`/`signal`） |
| `failed` | 启动/等待/内置失败；非零退出带 `exit_code`，信号结束带 `signal`，均无 `reason` |
| `rejected` | 未执行，必带下列 `reason` |
| `timeout` | 客户端本地超时杀进程（无 `exit_code`/`signal`，带已捕获输出）；或服务端看门狗判定（§2.3） |

- `rejected`：`insecure`（会话实际未加密，第二道防线）、`disabled`（`[commands] enabled = false`，含内置）、`busy`（本地已有执行中命令）、`invalid_args`（argv 结构/限长/NUL 非法、`timeout_ms` 越界、内置带参或多元素）、`unknown_builtin`（`@` 开头但未识别）、`not_allowed`（非内置 `argv[0]` 不在非空的 `allow` 中）。
- `failed`：`spawn_failed`（找不到程序、无执行权限、创建进程失败）、`wait_failed`（等待进程失败）、`unsupported`（内置动作当前平台不支持）、`permission_denied`（内置动作权限不足）、`internal`（其他内部错误）；非零退出与信号结束不带 `reason`。

判定顺序固定：`insecure` → `disabled` → `busy` → 参数/内置（`invalid_args` / `unknown_builtin`）→ `not_allowed`。失败与拒绝都走 `CommandResult`，不走 `Error`。

### 2.3 交互时序与状态机

```
POST /api/clients/{id}/commands → 校验 → 选会话 → 占槽 → 落库(sent) → 入命令通道 → 202 {id, session_id, status}
客户端收 Command → 不通过：CommandResult{rejected}；通过：CommandAccepted → 独立任务 → CommandResult
sent ──Accepted──▶ running ──Result──▶ ok / failed / timeout
  ├──Result(rejected)──────────────▶ rejected
  ├──看门狗 timeout_ms+5s──────────▶ timeout（30s 内迟到结果可改判，late=1）
  └──会话收尾 / 入队失败 / 启动恢复─▶ lost
```

- **原子受理**：单把客户端锁内完成「查在途 → 选会话 → 占槽 → 落库 → 入通道」。在途槽按客户端跨会话共用；已有在途 `POST` 返 409、不落库不发帧；客户端再检查一次，回 `rejected{busy}`。入通道失败（选中会话刚好收尾）置 `lost` 并仍返 `202 {id, session_id, status:"lost"}`，不重选会话。
- **看门狗**：从入队起 `timeout_ms + 5s` 无终态 → 置 `timeout`、释放在途槽（5s 覆盖客户端本地超时 + 2s 杀进程宽限 + 0.5s 管道排空）。其后 30s 内到达的同 `(session_id, id)` 首个 `CommandResult` 覆盖 `timeout` 为实际终态并置 `late=1`（只改库与审计）；其他终态后的重复结果忽略；`CommandAccepted` 只在 `sent` 时置 `running`、记 `accepted_at`，终态后忽略。
- **断连 / `lost`**：选中会话收尾（断开、同 `(传输族, slot)` 被新会话顶替、踢下线，走 `SessionGuard::finish`）→ 在途命令置 `lost`、释放槽，**不换另一条会话补发**。服务端启动把库中 `sent`/`running` 批量置 `lost`（`finished_at=now`，只记汇总日志，不逐条补审计）。客户端控制流断开即终止子进程/进程组、丢弃结果，不重放。
- **不排队、不取消**：同客户端最多 1 条在途；无取消命令，终止只靠 `timeout_ms` 或断连。
- **串行化**：状态迁移、写库、审计由统一命令服务串行处理（或等价锁内迁移），不占会话读循环，避免 SQLite 写入阻塞心跳与结果读取。

### 2.4 输出捕获与截断

- 每条流（stdout / stderr 分别）最多保留 **32 KiB**（32768 原始字节）：≤32768 全量保留；超过时保留**头 16 KiB + 尾 16 KiB**，头边界落多字节字符中间时向前收缩到字符边界，尾边界向后收缩。
- `omitted_bytes = (stdout_bytes - 保留 stdout 原始字节数) + (stderr_bytes - 保留 stderr 原始字节数)`，未截断为 0；`truncated = true` 当且仅当任一流截断前原始字节数 >32768。保留字节再按 lossy UTF-8 解码（非法字节替换为 `U+FFFD`，不影响 `*_bytes` 与 `omitted_bytes`）。
- 边读边写有界缓冲（头 16 KiB + 尾环形 16 KiB），stdout/stderr 必须**并发排空**，不能等进程退出才读管道，否则管道写满卡死子进程、超时永不触发。进程结束或被杀后最多再收集 500ms 管道残留即停读并产出结果，不能被占着管道的孙进程（尤其 Windows `TerminateProcess` 后）拖到永不返回。
- 两流各 32 KiB 最坏 JSON 转义约 6 倍（约 384 KiB），仍在 1 MiB `MAX_PAYLOAD` 内；写侧按同限校验（`ConfigSync` 4 MiB，其余 1 MiB），超限按协议错误断开，不宽容截断。`timeout` 也带被杀前输出；`rejected` 不带输出。

### 2.5 能力协商与多会话归属

- `Hello` / `HelloAck` 各加可选 `caps: Vec<String>`（serde 缺省空、空则省略；缺省 = 不支持，未知能力名忽略）。v1 只定义 `command.v1`（支持 type 10/11/12）。客户端二进制支持即声明，**与 `[commands] enabled` 无关**；`HelloAck.caps` 回服务端支持集与客户端声明的交集。
- 注册表：`SessionSlot` 补 `secure: bool`、`caps: Vec<String>`、命令发送端。`secure` 取承载协商真实结果（`serve_session` 已收到 `secure` 参数），**不按承载名反推**（同名 `httpupgrade` 有明文与加密形态）；客户端按实际拨号分支记录。
- **只选一条会话下发**：候选 = 在线 ∧ `secure` ∧ `caps` 含 `command.v1`；多条取**建立最早**（`Vec` 插入序，不受 `settings.data_plane` 主备/轮转影响）。`Command` 只写选中会话；`CommandAccepted` / `CommandResult` 只认选中会话且 `id` 匹配的，其余会话、未知或已结束 `id` 按 debug 丢弃。
- **选中会话收尾即 `lost`**：另一族会话在线不代表客户端没死或重启过。`@restart` 的终态是自身写出的 `CommandResult{ok}`，不依赖「断连+重新在线」；`@reboot` 在回执写出前断网则终态为 `lost`。
- 管理面对外暴露每客户端可下发状态（§2.7 `command_ready` / `command_block_reason`），由注册表、在途表、全局开关与单机策略共同计算。

### 2.6 客户端执行契约

```toml
[commands]                 # frlc.toml 顶层，对本进程连接的所有服务器生效
enabled = false            # 默认关；关闭时一律 rejected{disabled}（含内置）
max_timeout_ms = 300000    # 本地硬上限 1..=3600000；实际超时 = min(请求 timeout_ms, 本值)
allow = []                 # 非内置命令 argv[0] 可选白名单；空 = 不限制
```

- 配置：`max_timeout_ms` 越界启动失败；`allow` 每项非空、不含 NUL，按 `argv[0]` 原文或最终路径文件名精确匹配（区分大小写），只是可选收口不是沙箱；`--check-config` 打印生效值，模板同步，`ClientConfig` 已有 `deny_unknown_fields`。
- `ready_loop` 收 `Command` 不同步执行：校验、拒绝/`CommandAccepted` 在循环内立即写出；非内置命令交独立任务，结果经内部 mpsc 交回写侧（writer 仍由 `ready_loop` 独占）。`Ping`/`Pong`、`ConfigAck`、`StatsSync` 不受影响。
- 任务绑定会话：持取消令牌，`ready_loop` 退出（断连/重连/顶替）即取消 → 终止进程组 → 丢弃结果；同一时刻仅一个执行任务，其余 `rejected{busy}`。
- 执行环境：`stdin` 接空设备（`/dev/null` / `NUL`）；工作目录为配置文件所在目录（默认即 exe 目录，非进程 cwd）；继承环境变量；`argv[0]` 含路径分隔符按相对工作目录处理，否则按 `PATH`/平台默认搜索；不经 shell。
- 进程控制：Unix 独立进程组（`process_group(0)`），超时/断连先 `SIGTERM` 整组、2s 后 `SIGKILL` 整组，`WIFEXITED` 取 `exit_code`、`WIFSIGNALED` 取 `signal`；Windows 空 `stdin` 创建进程，超时/断连 `TerminateProcess` 杀直接子进程（不保证清扫其子进程，由 §2.4 有界排空兜底）。
- 本地超时用单调时钟从启动起算；到点按上述终止，回 `timeout`、`duration_ms` 为实际耗时、带已捕获输出。客户端 crate `#![forbid(unsafe_code)]`：Unix `kill(-pgid, …)` 需纯 Rust 安全封装依赖（`rustix`/`nix`，无 CGO）或降级仅杀直接子进程；新增依赖按 AGENTS 4.4 实施前确认。
- 内置命令在控制流循环内同步处理、不 spawn，仍受 `insecure`/`disabled`/`busy` 约束、不受 `allow` 约束：`@restart` 写出 `ok` 并等写侧 flush 确认（最多 1s）再重启，写不出去仍重启、由看门狗/`lost` 收尾；`@reboot` 先提交重启请求拿到同步结果（失败直接回 `failed`），受理后写出 `ok` 并尽量 flush，再让系统重启。

### 2.7 管理面接口、持久化与审计

- **开关**：`settings.commands_enabled`（`"0"` 默认关 / `"1"` 开），进 `SETTING_KEYS` 与 `0/1` 校验，`frl setting set` 与设置页可改，热生效。`clients.policy_json` 增 `commands_disabled: bool`（默认 `false`，只能收紧，`true` 拒绝下发；策略表单加「禁止命令下发」）。
- **就绪字段**：`GET /api/clients` 每项新增 `command_ready: bool` 与 `command_block_reason: string|null`，原因按优先级取 `server_disabled` / `policy_disabled` / `offline` / `no_secure_session` / `no_capability` / `busy`；就绪为 `null`。
- **下发**：`POST /api/clients/{id}/commands`，body `{"argv":["systemctl","restart","frlc"],"timeout_ms":30000}`（`timeout_ms` 可省，缺省 30000）。同步校验、占槽、落库、入通道后返 `202 {id, client_id, session_id, status}`（`sent`，或入通道失败为 `lost`）。错误：`400` body/argv 超限/`timeout_ms` 越界；`404` 客户端不存在；`409` 已有在途；`422` 全局关/策略禁用/离线（含「服务端自身」）/无加密会话/无 `command.v1`。
- **查询**：`GET /api/commands/{id}` 返全字段（含 `stdout`/`stderr` 文本、`*_bytes`、`truncated`、`omitted_bytes`、`late`、`actor`、三时间戳），未终态输出为 `null`，不存在 `404`。`GET /api/clients/{id}/commands?limit=&offset=` 按 `id` 倒序（默认 `limit=50`、上限 `200`）返 `{items:[…]}` **元数据，不含 `stdout`/`stderr` 文本**，`argv` 还原为数组。
- **表 `command_logs`**（新迁移 `0006_command_logs.sql`，`0001` 冻结不动）：

```sql
CREATE TABLE IF NOT EXISTS command_logs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  client_id INTEGER NOT NULL, session_id INTEGER,
  argv TEXT NOT NULL, timeout_ms INTEGER NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('sent','running','ok','failed','rejected','timeout','lost')),
  reason TEXT, exit_code INTEGER, signal INTEGER, duration_ms INTEGER,
  stdout TEXT, stderr TEXT,
  stdout_bytes INTEGER NOT NULL DEFAULT 0, stderr_bytes INTEGER NOT NULL DEFAULT 0,
  truncated INTEGER NOT NULL DEFAULT 0 CHECK (truncated IN (0,1)),
  omitted_bytes INTEGER NOT NULL DEFAULT 0,
  late INTEGER NOT NULL DEFAULT 0 CHECK (late IN (0,1)),
  actor TEXT, issued_at INTEGER NOT NULL, accepted_at INTEGER, finished_at INTEGER
);
CREATE INDEX IF NOT EXISTS idx_command_logs_client ON command_logs(client_id, id DESC);
```

- `id` 自增永不复用；不建外键（同 `connection_logs`，删客户端不级联，随保留期清理）；`session_id` 为选中会话内部 id，仅本进程有效；`argv` 存 JSON 原文；`actor` 为下发操作者。清理并入 `connlog::prune_expired`（由 `maintenance::run_once` 统一调度）：固定保留 30 天、分批删除（`frl stats purge` 仍只管流量日层）。
- **审计**：`audit_logs` 不加列。下发入队写 `client.command`（`audit_op`，`target="client:{id}"`，`detail` JSON 含 `command_id`/`argv`/`timeout_ms`/`session_id`）；终态写 `client.command_result`（异步用 `store.insert_audit`，`actor` 取原操作者、`ip=None`，`detail` 含 `command_id`/`status`/`reason`/`exit_code`/`late`）；迟到改判再写一条 `late=true`；启动批量 `lost` 不补审计。
- **UI（SDUI，遵循 16/18 册）**：客户端页加「命令」入口，按 `command_ready` 置灰并用 `command_block_reason` 说明；弹窗含 argv 输入（仅本地引号分词，不执行 shell）、「重启客户端」`["@restart"]` 与「重启主机」`["@reboot"]` 快捷按钮（均二次确认，后者更高危）；提交后轮询 `GET /api/commands/{id}` 到终态并展示输出与截断标记，同时展示历史（状态/原因/退出码/耗时/截断；`lost` 固定文案「结果未知，未重试」且样式区别于 `failed`）。客户端本地 `enabled`/`allow` 服务端不可预知，以 `rejected` 呈现。`tests/ui` 补置灰、确认、轮询、`lost` 用例。

### 2.8 安全边界

- 仅加密承载可下发：服务端 `422` 不发帧；客户端在未加密会话收到 `Command` 回 `rejected{insecure}`（第二道防线）。
- 两端默认关：`commands_enabled` 默认 `0` 热生效、`commands_disabled` 只能收紧、客户端 `[commands] enabled=false` 不可绕过。开启即允许服务端以客户端账户权限执行任意命令，风险由开启者承担。
- 执行身份为客户端进程账户（Windows 服务 / systemd 用户），不降权、不做沙箱；`allow` 仅可选收口。
- `argv` 与截断输出按敏感数据对待：落库并入审计，列表不返回输出文本、仅详情返回；无流式输出与全量归档。

## 3. wire 兼容性

- 不升 `PROTO_VER`（仍 3）：新增消息号 10/11/12 + 可选 `caps` + 新消息可选字段，属 ADR-008 小版本演进，不改现有字段语义。
- 老客户端 + 新服务端：`Hello` 无 `caps` → 不协商 `command.v1`，管理面 422/UI 置灰，永不发 type 10。
- 新客户端 + 老服务端：`Hello.caps` 被 serde 忽略；老服务端不发 type 10；type 11/12 在老端按未知类型 debug 忽略。
- 扩展规则：新字段一律可选并 `#[serde(default)]`；新内置命令只占 `@` 前缀（旧客户端回 `rejected{unknown_builtin}`）；新能力名经 `caps` 协商；状态/原因只发本节枚举值。

## 4. 实施清单（按顺序，每步独立可交付）

1. **`caps` 与就绪态铺路**：`Hello`/`HelloAck` 加 `caps`（proto 常量 `CAP_COMMAND_V1` + 交集 helper）；`SessionSlot` 补 `secure`/`caps`/命令发送端（`Registry::insert` 增参）；`Registry` 增 `command_ready` 计算；`GET /api/clients` 增就绪两字段；`ClientPolicy` 增 `commands_disabled`；`settings` 增 `commands_enabled`（白名单与 `0/1` 校验）。可独立上线。单测：交集/缺省、多会话聚合、各 block reason、设置校验。
2. **proto 消息与帧上限**：`MsgType` 加 10/11/12；三消息结构与可选字段省略规则；状态/原因校验与 argv 校验（项数、单项/合计字节、NUL、`argv[0]` 非空、`timeout_ms` 范围）；`frameio` 写侧按 `limit_for` 校验（当前仅读侧有）。单测：roundtrip 与缺省、未知字段容忍、argv 非法形态、超限结果帧写/读均拒。
3. **服务端命令服务与存储**：新增模块建议 `command_hub.rs`（避开 CLI 子命令模块 `commands/`）：在途槽、选会话、原子受理、`session_loop` 的 `command_rx` 与 11/12 分支、会话收尾钩子（`SessionGuard::finish`）、看门狗与迟到改判、启动置 `lost`；迁移 `0006_command_logs.sql` 与 store 方法；`connlog::prune_expired` 30 天清理（由 `maintenance::run_once` 调度）；REST 与审计；可选 `frl_commands_total{status}` 指标。单测覆盖 §5。
4. **客户端执行**：`frlc.toml` 加 `[commands]`（模板、`--check-config`、校验）；`ready_loop` 分发与结果回写通道；argv 直启、stdio/cwd/环境、进程组与终止、退出码/信号；头尾截断与 UTF-8 边界、并发排空与 500ms 收尾；超时/断连取消；内置 `@restart`/`@reboot`。Unix 进程组信号所需安全依赖按 AGENTS 4.4 实施前确认。
5. **管理面 UI（SDUI）**：客户端页命令入口与置灰原因、命令弹窗、快捷按钮与确认、轮询详情、历史表与 `lost` 文案；策略表单加「禁止命令下发」；设置页加 `commands_enabled` 开关；`tests/ui` 用例。
6. **文档同步**：`02-protocol.md` 消息表与预留段、`01-architecture.md` ADR-018 摘要、`00-overview.md` 非目标句、`implementation-plan.md` 索引行、`AGENTS.md` 状态句（实施后）、`frlc.toml.example`、`tests/e2e/README.md`、本册状态句。

## 5. 验收

- **协议单测**（`proto`）：三消息 roundtrip 与可选字段缺省/省略；`caps` 缺省/交集/未知能力；argv 空/超项/超长/NUL/`argv[0]` 空被拒；`timeout_ms` 边界；状态与 reason 校验；超 `MAX_PAYLOAD` 结果帧写/读均拒。
- **客户端单测**：头尾截断与 `omitted_bytes` 精确、UTF-8 不切半、非法字节替换计数不变；超时 TERM→KILL 进程组并回 `timeout` 带输出；`spawn_failed`、非零退出 `failed`+`exit_code`、信号 `failed`+`signal`；内置带参 `invalid_args`、未知 `@x` `unknown_builtin`、`enabled=false` 含内置 `disabled`、`busy`、`allow` 拒绝 `not_allowed`、明文 `insecure`；执行中心跳正常；断连杀子进程丢结果；`max_timeout_ms` 越界启动失败；缓冲内存有界。
- **服务端单测**：`sent→running→ok`、直接 `rejected`、看门狗 `timeout`、30s 内迟到改判 `late`、超 30s 丢弃、重复结果忽略、断连/顶替/踢下线 `lost` 不换会话补发、启动置 `lost`、已有在途 409 不发帧、入通道失败 `202 lost`、多会话只选最早 `secure`+`command.v1` 不广播、非选中会话结果丢弃、422 各条件、`command_logs` 写入/列表无输出/详情有输出/30 天清理、审计与 `late`、`command_ready` 各原因。
- **e2e**（新增 `tests/e2e/command-e2e.sh`，HTTP + 真 `frl`/`frlc`，就绪按 AGENTS：`frl_clients_online` + 日志 `本地隧道表已更新`）：`["/bin/sh","-c","printf hello"]`（Windows 对应）回 `ok`/`exit_code=0`/`stdout=hello`；`exit 7` 回 `failed`+`exit_code=7`；不存在程序 `spawn_failed`；1 MiB 输出 `truncated=true`、`omitted_bytes>0` 且头尾都在；`sleep` 超时 `timeout`；`enabled=false` → `rejected{disabled}`；`@restart` 先 `ok` 后重连上线；`@reboot` 无权限 `failed{permission_denied}`（真重启仅在安全环境验）；明文承载 422 且无帧；tcp+udp 族同时在线只下发一次、命中最早会话，断开选中会话 → `lost` 且不补发；管理面 `202`→轮询→终态；两条审计。
- **回归**：`tcp-e2e.sh`、`access-point-e2e.sh` 全绿（不改数据面）。

## 6. 明确不做

- 流式/增量输出（v1 终态一次返回，超限头尾截断）；新流类型与背压设计另立。
- 交互式 stdin、PTY、取消/中止命令、排队与批处理、历史重放。
- 客户端自动升级、插件加载。
- 明文承载上的命令通道（调试也不行）。
- 全量输出归档与下载。

## 7. 风险与缓解

| 风险 | 缓解 |
| --- | --- |
| 开启后等价于服务端对客户端主机的远程执行 | 两端默认关 + 仅加密 + 单机可禁用 + 审计；属产品预期 |
| 重启/关机命令导致失联 | 先回执/先提交再动作；`lost` 不重试；UI 二次确认 |
| 长命令阻塞控制流被误判掉线 | 独立任务执行，收帧与心跳不阻塞 |
| 输出爆量撑爆帧或管道卡死 | 头尾各 16 KiB 有界缓冲 + 并发排空 + 结束后 500ms 有界排空 + 写侧帧上限 |
| 多会话重复下发或结果错配 | 在途槽按客户端；只写最早 `secure`+`command.v1` 会话；按会话+`id` 匹配；收尾即 `lost` |
| 断连/重启导致「执行成功却显示超时/丢失」 | 看门狗 `timeout` + 30s 迟到改判；`lost` 文案「结果未知，未重试」与 `failed` 区分 |
| Unix 杀进程组受 `forbid(unsafe_code)` 约束 | 引入纯 Rust 安全封装（`rustix`/`nix`）或降级仅杀直接子进程；有界排空兜底 |
| Windows 孙进程在 `TerminateProcess` 后存活并占管道 | 文档注明不保证清扫；结果收集不等待管道 EOF，最多 500ms |

## 8. 复审记录

- **R1–R6**：失败改走 `CommandResult`（R1）；先回执后动作、结果丢失合法（R2）；命令统一 argv、删 action/脚本（R3、R8）；超时加宽限与 30s 迟到改判（R4）；明文不下发，422 + 客户端第二道（R5）；否决 `probe`/TTL（R6）。
- **R7（12-16）**：对照 0.1.13 补多会话归属、管理面/持久化契约、注册表 `secure`/`caps`、截断 UTF-8 边界；当时仍保留小范围 v1 与 D1–D5。
- **R8（12-16，按产品口径重写）**：命令统一 argv；新增 type 11 `CommandAccepted`；`@restart`/`@reboot` 内置；终态带退出码/信号/耗时/双流输出与字节/截断/省略字节；一次性终态、不流式、不取消、单在途；重排管理面/状态机/`command_log`；删待决策表。
- **R9（12-16，复审优化）**：
  1. 统一标识为 `command_logs.id`（`AUTOINCREMENT` 永不复用），删会话内序号与 `wire_id`。
  2. 明确 `CommandResult` 字段必填/省略条件（内置、拒绝、信号、超时边界），补 `insecure` 与固定判定顺序，`duration_ms` 对拒绝为 0。
  3. 修正内置时序：`@reboot` 先查权限并提交请求（失败回 `failed`）再回 `ok`；`@restart` 先回 `ok` 等写侧确认再重启；写不出按 `lost`。
  4. 表名 `command_logs`、迁移 `0006_command_logs.sql`；清理并入 `connlog::prune_expired` 固定 30 天；列表接口不带输出、详情才返回；终态审计改走 `store.insert_audit`。
  5. 补 `command_ready`/`command_block_reason`、`commands_disabled`、`settings.commands_enabled` 白名单与「先提交后回执」；补 stdout/stderr 并发排空、结束 500ms 有界排空、写侧帧上限待补与 `omitted_bytes` 原始字节公式。
  6. 压缩重排（仍在 30KB / 500 行红线内）；协议与产品口径无待决项；Unix 进程组信号的安全封装依赖按 AGENTS 4.4 实施前确认（默认引入 `rustix`/`nix`，不写 unsafe）。

# 客户端多会话（同承载并行会话 + 服务端轮转选路）

> 状态：**设计稿，未实施**（2026-12-26；同日三轮修订。第三轮补：族级共享与单探测槽位、`known_max` 降界、拒绝位置/实际承载口径、鉴权失败全族收敛）。
> 关联：ADR-014 第 4 条、`02-protocol.md`、`03-server-design/02-forwarding-api-and-observability.md`、`04-client-design.md`、`performance-and-stability.md` §4.2.1。
>
> 一句话：客户端对同一服务器、同一传输族可并行开 N 条会话（`sessions`，默认 1）；服务端每客户端每族上限由设置项 `max_sessions_per_client` 控制（默认 `min(CPU 核数, 8)`、可配 1..=16）并经 `HelloAck.max_sessions` 通告，`data_plane = round_robin` 时新流在这些会话间轮转——单客户端吞吐从「一条会话单核」抬到「多条会话多核」，不改转发路径、不新增迁移、不改流/连接配额口径。

## 1. 目标与非目标

**目标**

- 客户端 `[[server]]` 可配 `sessions = N`（默认 1，1..=16）：该服务器每传输族各开 N 条会话。
- 服务端普通设置项 `max_sessions_per_client`（1..=16）：未设置默认 `min(available_parallelism, 8)`；管理面 / `frl setting` 可改，**下一次握手生效**（握手直读 DB，不缓存）。
- `Registry` 接受同客户端同族多条会话；`round_robin` 时新连接轮转分发；选路只在服务端数据面（`pick_session_and_acquire`），客户端不参与均衡。
- 上限变更不打断存量（调小只拒新、不踢旧；调大靠握手/慢探测收敛）；旧/新端混跑无互踢风暴（§6）。

**非目标**

- 不拆单条流：一条长连接/长流永远只走一条会话；多会话只叠加「多条并发连接」的聚合吞吐。
- 不做会话内多 driver、不改 yamux / QUIC 承载、不改 `PROTO_VER`（D2）。
- 不自动多开：客户端默认 1；服务端默认跟核数只是**放行上限**，不要求客户端多开。
- 不改 `max_streams_per_client`、`max_conns_per_ip/global`、`max_udp_sessions_per_tunnel` 语义与默认；无迁移 / 新表 / 按客户端覆写；硬顶 16、**默认仍封顶 8**。
- 不加 `--sessions`（调试路径恒 1，要 N 条写 `frlc.toml`）；不改管理面页面结构（设置卡加一数值项、`/api/sessions` 增量字段）。
- 本机归属隧道（`kind='local'`）无客户端会话，每条公网连接独立任务直连目标，天然吃多核，不受本设计影响（`sessions` / `max_sessions_per_client` / `round_robin` 均不适用）。

## 2. 现状核对（改前的事实）

| 位置 | 现状 | 对本方案的含义 |
| --- | --- | --- |
| `server/src/registry.rs` | `HashMap<client_id, Vec<SessionSlot>>` 按建立序；`insert` 同客户端同 `carrier` 顶替；`Selection` 读 `data_plane`（默认 `primary_backup`）；`pick_session_and_acquire` 一次读锁选路 + 配额；`push_config` 广播每 slot；`kick` 取消全部；`finish` 仅最后一条 `offline=true` | 多会话结构/选路/配额/广播/踢线/离线置位**均已完成**，只改顶替键与身份；`primary_backup` 取最早建立者 |
| `server/src/tunnel/tcp.rs`、`udp.rs:524` | `open_tunnel_stream` 选会话 → 开流/写流头失败 `mark_failed` 再试，**固定最多 2 次**；TCP/UDP 共用 | 坏会话可能多于一条，尝试上限需调（§5-5） |
| `server/src/stats.rs` | 键 `(client_id, session_id)`，健康按 `(received_at, session_id)` 取新 | 统计/健康天然兼容 |
| `server/src/bridge/session.rs` | 每会话独立 `session_loop`：15s 心跳、30s 重校验、60s `touch_client`；鉴权 → `HelloAck` → `ConfigSync` → `mark_enrolled` → `set_online` → `insert` → `reset_health` | 每会话一份 DB 访问（×N）；槽位检查须在 `HelloAck` 与在册副作用前 |
| `server/src/bridge/admit.rs`、`security.rs` | `admit()` 在鉴权前：`max_conns_per_ip` 128（compat 256）、`max_conns_global` 4096 / 8192（默认值在 `security.rs`）；`allow_probe` 按每 IP 每分钟计数**全部准入连接**（默认 60、compat 关）；`Hello.carrier` 仅观测，服务端以实际协商 `carrier` 为准 | N 条会话 = N 条接入连接，N 倍消耗上限（§5-6）；族取实际协商承载 |
| `server/src/store/settings.rs` | `SETTING_KEYS: [&str; 15]` + `validate_setting_value`（管理面/CLI 共用）；`frl setting list` 仅 `data_plane` 特判默认 | 新键进白名单与校验（15→16）；CLI 补默认显示 |
| `server/src/admin/settings.rs` | `GET /api/settings` 的 `items` 只列显式项，顶层另有 `port_range` / `password_set`；`PATCH` 整批校验落库，个别键有热更新钩子 | 握手直读 DB → 页面/CLI 自动生效；顶层可增量 `max_sessions` |
| `server/src/admin/ui/pages/settings.rs` | `plane_card` 仅 `data_plane` 下拉且用 `card`；`number_field` 字符串进出；`card_with` + `dataExp` 可并入生效值（端口区间先例） | 数据面卡加数值项并改 `card_with`；旧 `dataExp == "${items}"` 断言更新 |
| `proto/src/msg.rs` | `Hello{proto_ver, client_ver, carrier, token, name?, hostname?}`（无 `deny_unknown_fields`）；`HelloAck{server_ver, heartbeat_secs, config_revision, max_streams, carriers}`；`LimitExceeded = 6` 未使用 | 新增两个可选字段；复用 `LimitExceeded`；`Hello.carrier` 不可信 |
| `client/src/cli.rs`、`supervisor.rs`、`session.rs` | `ServerSpec` / `ServerPlan` 无 `sessions`；`run_address` 每族一个 `family_loop`（候选 `index`、失败计数、退避均为循环局部）；`AddressPolicy` 按 `sessions_up`/`disconnects`/`consecutive_failures`/`rejected_families` 判切地址；`connect_once(config, target, on_ready(&[String]))`；`reject()` 把 `ProtocolMismatch` 映射 `Incompatible`、其余 `RetryLater{30s}` | 改「族监督（共享状态）+ N 槽位循环」；事件口径防 N 倍放大；`LimitExceeded` 单独非致命映射 |
| `tests/e2e/access-point-e2e.sh` | 多会话用例 = 同客户端 tcp + udp 族各一条，`round_robin` 下两道 `bench` 一致 | 新用例地基；新增同族 N 条 + 上限热改 |

## 3. 方案

### 3.1 协议字段（additive，不升 `PROTO_VER`）

| 消息 | 新字段 | 序列化 | 语义 |
| --- | --- | --- | --- |
| `Hello`（c → s） | `slot: u8` | `#[serde(default)]`，缺省 `0` | 槽位 `0..=上限-1`；身份 = `(传输族, slot)`，族由**服务端实际协商的 `carrier`**（`serve_session` 入参 / 写入 `Registry` 的同一值）按 `carrier::is_udp` 推出，不信任 `Hello.carrier` |
| `HelloAck`（s → c） | `max_sessions: u8` | `#[serde(default)]`，**缺省 `0`** | 生效上限（`1..=16`）；**`0` 专表「旧服务端，不认识槽位」** |

- **缺省必须是 0 而非 1**：旧端无该字段；新端即使上限=1 也明确写 `1`。客户端见 `0`（旧端）**绝不发 `slot > 0`**；见 `1..=16` 则 `slot > 0` 即使被拒也只会得 `LimitExceeded`，可慢速探测之后的调大。
- 超限沿用 `ErrorCode::LimitExceeded`（6，当前未用），**不新增错误码 / `Reason`**；**绝不用** `ProtocolMismatch`（客户端映射 `Outcome::Incompatible` → 整地址停数据面，调小后旧槽位重连会被误判服务器不兼容，§5-2）。`Error.message` 写明 `M` 与 `slot` 仅作排障（`"每客户端每传输族会话上限为 {M}，槽位 {slot} 超出上限"`），客户端不解析文案。
- `MAX_SESSIONS_PER_FAMILY: u8 = 16` 定义在 `proto/src/msg.rs`，两端共用；`slot` 为 `u8`，`slot >= 生效上限` 一律归超限，不另设协议违例分支。
- 不升版本依据同预留命令通道 `caps` 先例（带缺省可选字段，旧端忽略未知字段）；仍属 wire 变更，两端同次发布并写入 `02-protocol.md` 与变更记录。

### 3.2 服务端

1. **设置项 `max_sessions_per_client`**（`store/settings.rs`）
   - 进 `SETTING_KEYS`（`[&str; 16]`）；`validate_setting_value` 要求整数 `1..=16`（`0`/`17`/空串/非数字拒绝），`frl setting set` 走同一校验。
   - 默认 `max_sessions_default_for(cpus) = cpus.clamp(1, 8)`（0/1/4/8/16/64 → 1/1/4/8/8/8）；**默认封顶 8 与配置范围 1..=16 独立**。
   - `Store::max_sessions_per_client() -> Result<u8>`：握手直查 `settings`；未设置取默认；非法值 warn 回落默认；**不缓存**，DB 是唯一真相。
   - `GET /api/settings` 增顶层 `"max_sessions": {"default": d, "effective": e}`（`effective` = 显式合法值否则 `default`；`items` 不变）；`frl setting list` 未设置时打印 `{default}（默认，CPU 核数 ≤8）`。
2. **握手**（`bridge/session.rs`）
   - `authorize` 通过后、**写 `HelloAck` 及任何在册副作用前**（`ConfigSync` / `mark_enrolled` / `set_online` / `reset_health` / `insert` 均不发生）读 `M`（读库失败按默认并 warn，不拒合法客户端）。
   - `hello.slot >= M` → 回 `ErrorMsg{code: LimitExceeded, ...}`，沿用既有拒绝收尾（写完 `REJECT_FLUSH_DELAY` 再断开）；不插入注册表、不写在线/名册/健康、不计 fail2ban、`debug!`（慢探测会周期触发，不刷 warn）；只计入入口 `allow_probe` / 连接数准入（§5-6）。
   - 通过则 `HelloAck.max_sessions = M`，`registry.insert(..., slot)`。旧端 `slot=0`、`M ≥ 1` 永不触发；`slot=0` 不会被 `slot >= M` 命中。
3. **注册表与生命周期**（`registry.rs`）
   - `SessionSlot` / `OnlineSession` 加 `slot: u8`（`/api/sessions` 增量输出）。
   - `insert` 增参数 `slot`，顶替键改为 `同族 && old.slot == slot`（族：`if is_udp(carrier) { "udp" } else { "tcp" }`，`carrier` 取实际协商值）；同槽位重连（含 `tls → wss`）顶旧并取消；不同槽位/族互不影响；每客户端上界 32。
   - **上限变更**：调小只拒新握手、不踢已在线会话（在途流不受影响），断开重连被拒并收敛；调大对新握手立即生效。注册表只认 `(family, slot)`，不拿存量数比上限，避免全表扫描。
4. **设置页**（`admin/ui/pages/settings.rs`）
   - `plane_card` 改 `card_with` + `dataExp`（同端口区间）并入生效值，字段 `number_field("max_sessions_per_client", "每客户端每传输族会话上限", "默认 CPU 核数（≤8）")`，保持 `data_plane` 为首字段（既有测试取 `body[0]`）；hint 写明 1–16、未设置取 CPU 核数最多 8、只对新握手生效不踢存量、吞吐叠加需 `round_robin` + 客户端 `sessions > 1`。
   - `dataExp` 加 `"max_sessions_per_client": "${items.max_sessions_per_client || (max_sessions ? max_sessions.effective : '')}"`；未改不提交，保存后刷新；更新 `every_settings_card_patches_only_dirty_items`。
5. **不改**：选路、配额、`push_config`、`kick`、`mark_failed`、`stats`、`set_online`、`guard.finish`、`reset_health`、指标口径。

### 3.3 客户端配置（`frlc.toml`）

```toml
[[server]]
name = "example"
token = "frl1://…"
addresses = ["203.0.113.5:8024"]
# 每传输族并行会话数：1（默认）..=16；实际取 min(本值, HelloAck.max_sessions)
#sessions = 1
```

- `ServerEntry` 增 `sessions: u32`（`#[serde(default = "one")]`，保留 `deny_unknown_fields`），`validate` 要求 `1..=16`（`MAX_SESSIONS_PER_FAMILY`），`describe()` 打印 `sessions=N`；`ServerSpec` / `ServerPlan` 透传（命令行/环境变量来源恒 1）；`frlc.toml.example`、`04-client-design.md`、`README.md` 示例补键。
- 每服务器每族各 `min(sessions, ack.max_sessions)` 条（两族最多 2N 条）；默认上限不使客户端自动多开；本地 `sessions` 超过服务端当前上限不报错，按 §3.4 慢探测补齐。
- 仅 `data_plane = round_robin` 时多会话叠加吞吐；`primary_backup` 下 N 条只是热备（只选最早建立的那条）。

### 3.4 客户端监督器（`supervisor.rs`）

每族从单条 `family_loop` 改为「族监督 + N 槽位循环」：`run_address` 仍每族一个任务，传入 `desired = config.sessions`；族监督持有共享状态与取消令牌，起 `0..desired-1` 个槽位任务（复用既有「拨号 → 握手 → 维持 → 退避重连」主体并带 `slot`）；槽位不共享连接，只经通道上报、读 `watch`。

**族级共享状态**

- `known_max: watch<u8>`：对服务端上限的认知，新地址初值 `0`（兼表旧端 / 未 ack）。任一槽位 `HelloAck` 成功 → 置 `ack.max_sessions`（精确值，可升可降，唤醒全部槽位）；握手被拒 `LimitExceeded` → `known_max = min(known_max, slot)`（**只降界**，不解析文案）。`slot=0` 不会命中（`M ≥ 1`）。
- `slot0_up: watch<bool>`：槽位 0 是否有在线会话（`Established` 置真，任意结束置假）。
- 候选承载 `target_idx` 族级共享：仅槽位 0 按现有规则推进（`CarrierRejected` / 连续失败换候选、`AllRejected` 上报）；槽位重连读当前候选，已建立槽位不因切换断开。
- 族取消令牌：`stop_unsupported_families` / 策略切地址取消族令牌即停全部槽位；`run_address` 退出 `cancel.cancel()` + 2s 排空不变。

**拨号门闩**（每次拨号前重读；`slot == 0` 恒允许，受族取消约束）

- 槽位 `i > 0` 须 `known_max > i` **且** `slot0_up` 才拨号；首次获准错开 `i × 500ms`；正常重连沿用 `1s..30s` 退避 + ±20% jitter；不满足门闩只等待，不拨号、不放策略事件。
- 旧端（`known_max == 0`）仅槽位 0 拨号，槽位 >0 永不发 `Hello{slot>0}`；换地址后重等 slot 0 ack。
- 服务端整体不可达时每族只有槽位 0 探测/退避；恢复后槽位 0 先建连，再错开放行。

**慢探测（`SLOT_PROBE_INTERVAL = 300s`）**

- `i < known_max`：正常连接/维持/退避重连；`i == known_max`（且 `known_max > 0`、`desired > known_max`）：**唯一**探测槽位，每 300s 至多拨号 1 次；`i > known_max`：纯等待不拨号（仅值变化或 `slot0_up` 恢复后重判）。
- 探测返回 `SlotLimited` 则等下一个 300s 点，不发策略事件、不换承载/地址、不进网络失败退避。
- 并发被拒只会把 `known_max` 降到最小被拒槽位号，探测权随之落到该槽位 → **每族至多 1 个探测槽位、每 300s 至多 1 条探测连接**，不随 N 放大。
- 调大：探测成功，其 `HelloAck` 带回新精确上限，其余槽位被唤醒并错开拨号（≤300s 补齐，或重启客户端立即）。调小：已建立槽位不主动断；断开后按新 `known_max` 重判（`i < known_max` 正常重连，`i ≥ known_max` 仅 `i == known_max` 探测）。

**结果与事件**

- `connect_once(config, target, slot, on_ready: FnOnce(&HelloAck))`（`Hello.slot = slot`，回调传整个 `HelloAck`）；日志带 `slot`（接入 info、探测 debug）。
- `Outcome` 增 `SlotLimited { message }`：仅握手首帧 `LimitExceeded` 映射（其余不变，`ProtocolMismatch → Incompatible` 保留）；处理为回报降界 + 300s 等待。
- `Unauthorized` / `Incompatible`：任一槽位收到即取消本族全部槽位并上报一次——防同族其余槽位 `Established` 清掉 `blocked`，也不让 N 条各自长退避。
- **`AddressPolicy` 口径**（防 N 倍放大）：
  - `Established { family, slot }`：`sessions_up += 1`、`ever_established = true`、清「全被拒」标记（同现有）。
  - `Disconnected { family, slot, uptime }`：`sessions_up -= 1`；**仅地址级 `sessions_up` 归零时**才记一次断开（60s 内 3 次切地址），个别槽位抖动不影响地址判定。
  - `NetworkFailure`、`AllRejected { family }`、`CarrierRejected` 只由槽位 0 上报（槽位 >0 的承载握手被拒只做本地退避，不推进候选、不发事件）；`Carriers` 只由槽位 0 首连成功上报。

### 3.5 选路与运维语义（不变，但要写进文档）

- `data_plane` 逐台热生效：`round_robin` 用全局 `AtomicUsize` 游标 `cursor++ % 可用数`，只影响**新开流**，已转发流不迁移；断一条会话只影响其上流；`mark_failed` 摘坏会话再试。
- `primary_backup` 取**最早建立**的会话（非固定槽位 0：槽位 0 重连后插入序靠后）；两族并存时同一时刻可有 tcp + udp 各一条主用。
- 仍受 `max_streams_per_client` 客户端级合计上限约束；多开不放大流配额与内存上限。
- 推荐：服务端上限保持默认或按需调小；叠加吞吐的客户端配 `sessions > 1` 且服务端切 `round_robin`。

## 4. 关键决策

| 编号 | 决策 | 理由 |
| --- | --- | --- |
| **D1** | 客户端 `[[server]].sessions`，默认 1、1..=16、按每传输族计；不加 CLI 参数 | 默认 1 零行为变化；每族独立与 `families` 模型一致、实现最小 |
| **D2** | 不升 `PROTO_VER`；`Hello.slot` 缺省 0、`HelloAck.max_sessions` 缺省 **0** | 可选字段双向兼容；0 哨兵区分「旧服务端」与「新服务端限 1」，防对旧端发槽位被顶替 |
| **D3** | 上限做成普通设置项（1..=16），默认 `min(available_parallelism, 8)`（默认仍封顶 8），握手直读 DB 不缓存 | 跟实际并行能力（Tokio worker）走，低核不虚高；可显式配到 16；复用既有白名单/校验/UI/CLI，改完下一次握手生效 |
| **D4** | 顶替键改「同客户端 + 实际承载所属族 + 同槽位」 | 兼容旧语义（旧端 slot=0，双族独立）；修复族内换承载残留；上界 32（2 族 × 16 槽） |
| **D5** | 选路只由服务端按 `data_plane` 决定，不改默认 | 保持三段式边界；收益需配 `round_robin`，写进配置/部署说明 |
| **D6** | 超限用 `LimitExceeded`（非致命），不用 `ProtocolMismatch`；客户端映射 `SlotLimited` | `ProtocolMismatch` 令客户端停整地址，调小后误杀；`LimitExceeded` 既有未用、语义准确 |
| **D7** | 上限变更不踢存量、不加配置/心跳广播字段；靠握手与 300s 慢探测收敛 | 不中断在途流、不扩大 wire 面、不触发全量 ConfigSync |
| **D8** | 上限认知用族级 `known_max`（ack 置精确值 / 被拒 `min(known_max, slot)` 降界）；仅 `slot == known_max` 慢探测，`slot > 0` 拨号需 `slot0_up` | 调小自降界并收敛为单一探测者，不依赖文案/新字段；故障期只有槽位 0 重连 |
| **D9** | 候选索引族级共享、仅槽位 0 推进；`Unauthorized` / `Incompatible` 取消同族全部槽位 | 防各槽位换承载漂移与竞态清 `blocked` |

**已确认（2026-12-26 两轮拍板）**：① 上限为设置项，未设默认 `min(CPU 核数, 8)`；② **「不超过 8」只约束默认值，配置范围可大于 8**（如 10）→ 硬顶 `1..=16`（常量两端共用）。16 覆盖常见机器（含 10/12），双族 32 条；>8 边际收益递减，仅显式配置、不改默认；再提高只改常量与两端校验。

## 5. 审查发现与边界

1. **旧服务端互踢**：旧端不认 `slot`、仍按同 `carrier` 顶替，多条同承载会轮流互顶成重连风暴。`HelloAck.max_sessions` 缺省须 `0`，客户端见 `> 0` 才允许发 `slot > 0`；新端上限=1 也写 1，慢探测才可用。
2. **超限绝不能用 `ProtocolMismatch`**：上限可配后调小会让在线槽位（如 slot 2）重连收到它 → `Incompatible` → 整地址判死，打掉正常 slot 0/1。改 `LimitExceeded` + 内部 `SlotLimited`：不阻断地址、不发策略事件、只该槽位慢探测；拒绝点须在 `authorize` 后、`HelloAck` 及 `mark_enrolled`/`set_online`/`reset_health`/`insert` 前，不触发 fail2ban。
3. **同族换承载残留**：原顶替键是 `carrier` 字符串，族内 `tls → wss` 不顶旧 slot；改 `(family, slot)` 覆盖；族取实际协商承载（`Hello.carrier` 仅观测），否则可被伪造/漂移。
4. **`AddressPolicy` 的 N 倍放大**：原每条断开各记一次，N 条遇重启记 N 次（`DISCONNECT_LIMIT=3` 在 N≥3 误切地址；单族 2 × 双族 = 4 次）；改为地址级在线数归零才记一次。`NetworkFailure` / `AllRejected` / `CarrierRejected` 只由槽位 0 上报。
5. **`open_tunnel_stream` 重试上限**：现 `for _ in 0..2`；坏会话可能不止一条。改循环上限 3（实际 `min(3, 可用会话数)`，`PickError::Offline` 提前结束）；最坏时延 ≤ `3 × STREAM_OPEN_TIMEOUT` = 30s，更多坏会话留给后续连接摘除。
6. **连接/探测上限被 N 倍消耗**：`max_conns_per_ip` 128（compat 256）、`max_conns_global` 4096 / 8192；4 核机默认 4 条/族，同 NAT 出口十几个客户端撞 128；显式配 10 / 16 时单客户端每族占 10 / 16 条（双族 20 / 32）。`probe_rate_per_min`（默认 60，按每 IP 每分钟全部准入连接计数）收敛后每客户端每族 ≤1 条/300s；故障期门闩只让槽位 0 重连，不随 N 放大。不改默认值，写入部署文档由运维调高。
7. **每会话 DB 访问 ×N**：30s 重校验读、60s `touch_client` 写、15s 心跳；N≤16（双族 ≤32）仍轻量，不合并（每条独立判活，停用/到期 30s 内全断）；后续成热点再评估「仅槽位 0 续期」。
8. **统计/健康/在线已兼容**：`stats` 键含 `session_id`；`finish` 仅最后一条置离线；`set_online(true, …)` 每握手重复写同行（既有双族行为）；`reset_health` 每握手复位，不改。
9. **配置广播 N 份**：`push_config` 给每 slot 发相同 `ConfigSync`，客户端按 revision 全量替换幂等；仅配置变更时发生（必须都收到，否则热备线拿旧配置）。
10. **默认 `primary_backup` 下 N>1 不加速**：只有最早建立的会话接新流，其余热备；吞吐叠加需 `round_robin`。单条长连接/长流永远只走一条会话。
11. **上限下调后的收敛（第三轮补）**：`HelloAck` 只在成功握手时下发，调小后旧槽位被拒拿不到新 `M`；若被拒槽位各自慢探测会成多个探测者且认知永不更新。改 `known_max = min(known_max, slot)` 自降上界，探测权唯一落到 `slot == known_max`（≤300s 收敛，每族每 300s ≤1 条）。
12. **初始风暴与门闩**：槽位 0 先连；其余等 `known_max > i` 且 `slot0_up`，首次错开 `i × 500ms`（16 时最晚 7.5s）；正常重连 `1s..30s` 退避 + ±20% jitter；服务端重启时单族只有槽位 0 立即探测，其余等其恢复在线后错开放行；已建立槽位不主动断。
13. **握手多一次 DB 读取**：每次握手直读 `settings` 主键行，相对既有 token 查表可忽略；换取 CLI/页面写入即生效、无跨进程缓存问题。
14. **族级候选与鉴权失败收敛（第三轮补）**：原 `family_loop` 的候选 `index`/失败计数为循环局部变量，复制成 N 个循环会各自换承载并重复上报；候选推进权归族监督、仅槽位 0 上报。鉴权/协议不兼容是地址级终态，任一槽位命中即取消同族全部槽位，防竞态清 `blocked`。
15. **不涉及面**：无迁移、无表字段、无新 CLI；`/api/sessions.slot` 与 `/api/settings.max_sessions` 均 additive；`SETTING_KEYS` 15→16；`M8`/`perf-ci` 单客户端 `sessions` 缺省 1，结果可比今日。管理面 `clients.carriers` 同族多槽会重复承载名，本期不改 UI（去重/显示另议）。

## 6. 兼容矩阵

| 客户端 ↔ 服务端 | `Hello.slot` / `HelloAck.max_sessions` | 结果 |
| --- | --- | --- |
| 旧客户端 ↔ 新服务端 | 不发 `slot` → 取 0；忽略 `max_sessions` | 每客户端每族至多 1 条，与今日一致 |
| 新客户端（`sessions=1`）↔ 旧服务端 | 发 `slot=0`；旧 `HelloAck` 缺字段 → 0 | 单会话；槽位 >0 永不拨号 |
| 新客户端（`sessions>1`）↔ 旧服务端 | 槽位 0 的 ack 取 0 → 不启动/不探测槽位 >0 | 降级单会话 + 一条 info；不发 `slot>0`，无互踢 |
| 新客户端（`sessions=N`）↔ 新服务端（上限 M） | 首连槽位 0；`0..min(N,M)-1` 正常；`i ≥ known_max` 仅 `i == known_max` 300s 慢探测 | 每族 `min(N,M)` 条；`round_robin` 轮转；上限热改无需重启，≤300s 或重连/重启收敛 |

## 7. 测试与验收

**协议**：`Hello.slot` 往返 + 缺省 0；`HelloAck.max_sessions` 缺省 **0**、`=2` 往返；未知字段双向容忍；`LimitExceeded` 数值往返。

**服务端（`crates/server`）**
- 设置项：校验接受 1..=10/16、拒 0/17/空串/非数字；`max_sessions_default_for`（0/1/4/8/16/64 → 1/1/4/8/8/8）；`Store::max_sessions_per_client` 未设置取默认、显式 10 取 10、写 3 取 3、坏值回落默认；`frl setting list` 打印默认；设置页 schema 含字段/`dataExp` 且旧断言更新。
- 握手：`slot >= M` 回 `LimitExceeded`（**断言不是** `ProtocolMismatch`）、不建会话、不写在线/名册/健康、不计 fail2ban；`slot < M` 成功且 `HelloAck.max_sessions == M`；`M=1` 时 slot 0 正常 / slot 1 被拒；调小后既有 slot 仍在、重连被拒；调大后新槽位接入；读库失败回落默认仍放行 slot 0。
- 注册表：同 `(实际承载族, slot)` 顶替并取消旧 `kick`；不同 slot / 族共存；同 slot 换承载（`tls → wss`）顶替；用 `Hello.carrier` 撒谎不改变族归属。
- 选路：`round_robin` 覆盖各槽位；`primary_backup` 只选最早建立的会话；`mark_failed` 摘指定会话并重试另一槽位。
- 生命周期：`push_config` 送达所有槽位；`kick` 取消全部；`finish()` 尚有其他会话返回 `false`；`open_tunnel_stream` 坏会话 ≥2 时最多尝试 3 次、只剩 1 条可用时只尝试 1 次。

**客户端（`crates/client`）**
- 配置：`sessions` 缺省 1、0/17 报错、10/16 接受、模板可解析、`--check-config` 打印；CLI/环境变量服务器恒 1。
- `Outcome`：`LimitExceeded → SlotLimited`（无策略事件）；`ProtocolMismatch` 仍 `Incompatible`。
- `AddressPolicy`：N=1 旧用例不变；N 条中 1 条断开不记切地址；N 条同时断只记 1 次；`consecutive_failures` 只由槽位 0 累加；任一槽位 `Unauthorized` / `Incompatible` 取消同族全部槽位并只报一次。
- 族监督（假 conn/事件驱动）：`known_max=0` 仅槽位 0 拨号（断言无 `slot>0` 尝试）；`known_max=2, sessions=4` 时 0/1 正常、2 只在 300s 点探测、3 不拨号（断言无 `slot=3` 尝试）；探测成功 ack 带回 `max_sessions=4` 后 3 才拨号；`known_max=4` 时 slot 3/2 被拒依次降为 3/2，仅 slot 2 每 300s 探测、slot 3 不再拨号；`SlotLimited` 不改策略状态；`known_max` 调小不取消已建立槽位；槽位 0 离线时其余等待、恢复后放行；取消令牌停全部槽位；候选索引只随槽位 0 推进。

**e2e（`tests/e2e/access-point-e2e.sh`）**
- `GET /api/settings` 有 `max_sessions.default` ∈ 1..=8、未显式设置时 `effective == default`（不写死核数）；`PATCH` `"0"`/`"17"` 返回 422；`PATCH` `"10"` 成功、`effective == 10` 且下次握手 `HelloAck.max_sessions == 10`。
- 新增：单客户端仅 `wss`、`sessions=2`、`PATCH {"max_sessions_per_client":"2"}`、`data_plane=round_robin`；断言同客户端同承载 2 条（`slot` 0/1）、`routed` 均 >0、多连接 `bench` 一致；上限改 1 后已有 2 条仍在线且 `routed` 继续增长；重启客户端只建 1 条（slot 0），槽位 1 被拒且不判不兼容；恢复 2 后 ≤300s（或重启客户端立即）恢复 2 条，日志可见槽位 1 至多一条探测。既有双族步骤保持通过。
- 本地不在 Windows 开发机常驻拉起，放 Linux VM / CI 跑。

**门禁**：`cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test --all`，通过数不得降低。

## 8. 影响面与文档同步

| 文件 | 改动 |
| --- | --- |
| `crates/proto/src/msg.rs` | `MAX_SESSIONS_PER_FAMILY`、`Hello.slot`、`HelloAck.max_sessions`（缺省 0）及兼容单测 |
| `crates/server/src/store/settings.rs`（`store.rs` 导出） | `SETTING_KEYS` 加键（16）、校验 1..=16、默认/生效辅助、`Store::max_sessions_per_client` 与单测 |
| `crates/server/src/registry.rs` | `SessionSlot` / `OnlineSession` 加 `slot`、`insert` 签名与顶替键（实际承载族 + 槽位）、快照透出 `slot` |
| `crates/server/src/bridge/session.rs` | `authorize` 后读上限、`slot` 越界在 `HelloAck` 及在册副作用前回 `LimitExceeded`、`HelloAck.max_sessions`、`insert(..., slot)` |
| `crates/server/src/admin/settings.rs`、`admin/ui/pages/settings.rs`、`admin/clients.rs` | `/api/settings` 顶层 `max_sessions{default,effective}`；设置页字段 + `card_with`/`dataExp` + 测试；`/api/sessions` 增 `slot` |
| `crates/server/src/commands/setting.rs` | `frl setting list` 显示默认；`set` 后下一次握手即生效 |
| `crates/server/src/tunnel/tcp.rs` | `open_tunnel_stream` 尝试上限 3（有效次数 `min(3, 可用会话数)`） |
| `crates/client/src/config.rs`、`cli.rs`、`frlc.toml.example` | `ServerEntry.sessions`、校验、`describe()`、`ServerSpec`/`ServerPlan` 透传（CLI 恒 1）、模板 |
| `crates/client/src/session.rs`、`supervisor.rs` | `connect_once(..., slot, on_ready(&HelloAck))`、`Outcome::SlotLimited`、族监督（`known_max`/`slot0_up`/候选共享）+ 槽位循环、慢探测、策略事件口径 |
| `docs/implementation-plan/02-protocol.md`、`03-server-design/02-forwarding-api-and-observability.md`、`04-client-design.md`、`01-architecture.md` | 消息表与 `LimitExceeded` 握手语义（不升版本）；设置白名单 15→16；`sessions` 语义；「同承载顶替」改「同 `(传输族, slot)` 顶替」 |
| `docs/implementation-plan/14-command-channel.md` | 设计稿同句改「同 `(传输族, slot)` 被顶替」 |
| `docs/performance-and-stability.md`、`docs/next-steps.md`、`docs/implementation-plan.md` | §4.2.1 验收结果回填（实现后）；索引/阅读顺序同步 |
| `docs/deployment.md`、`docs/deployment-windows.md` | 多会话 × `max_conns_per_ip` / `max_conns_global` / `probe_rate_per_min` 与上限提醒（默认封顶 8、可配 1..=16） |
| `docs/changes/YYYY-MM-DD.md` | 实现当日记录：wire 变更、门禁与 e2e 结果 |

**验证口径**：本地只跑 fmt / clippy / test 与单测，不本地起常驻服务；Linux 固定 VM 跑 e2e 新场景与同机 A/B（`tests/perf/ab-bench.sh` 可选：`sessions=2` + `round_robin` 看聚合吞吐，不作基线）。

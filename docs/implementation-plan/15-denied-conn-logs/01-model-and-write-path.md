# 可观测性设计 · 拒绝连接入表（全局 + 隧道两级开关） · 分册一：结论、模型与记录点（§0–§4）

> 所属索引：[15-denied-conn-logs.md](../15-denied-conn-logs.md)（本分册收录 §0–§4）

## 0. 结论

- 现状：**被规则拒绝的连接在数据库里一条记录都不落**。`admit()` 拒绝时只做三件事——
  `drop_inc(gate.reason())`、一条日志、返回 `false`；其中 ACL / 目标不可用 / 并发上限是
  `debug!`，accept 限速是 `warn!`，国家拒绝另行走 `note_country_denied()`（指标 + 60s 节流）。
  界面上能看到的只有隧道列表里那句小字「来源规则 3」，外加 Prometheus 里的
  `frl_tunnel_dropped_reason_total{reason}` 计数——「谁、被哪一条规则拒的」答不出来。
- 目标：让「谁、在什么时候、被哪一条规则拒了」可查，但**默认不产生任何新日志**——由用户显式打开。
- 开关做成 **全局 + 隧道两级三态**：全局默认关；隧道取值 `-1 跟随全局 / 0 强制关 / 1 强制记`。
  隧道只能覆盖自己，不能反向放宽全局。
- **必须节流**。逐条入表在扫描流量下会分钟级打满 200 万行上限，把正常连接记录挤出保留窗口——
  这正是当初故意不记录的原因（§1.2）。本文采用「每（隧道, 规则）每 **60s** 最多一行」：
  窗口第一条立即落库，**行内写的次数是「上一个窗口被合并掉多少条」**（与 `policy.rs::DenyLog`
  的 `Summary { suppressed }` 同构），因此单条记录的数字最多滞后一个窗口（§4.1）。
- **窗口取 60s 而不是 10s**，三个理由：与既有的 `DENY_LOG_WINDOW_MS` 同值（全产品只有一个
  「拒绝汇总窗口」概念）；风险从「2.3 天顶到行数上限」变成约 14 天、3 天保留期内根本到不了上限
  （§9）；e2e 不再被窗口边界打 flaky，不必为一个统计字段引入运行期测试开关（§8.2）。
  代价只有「持续洪水时的汇总频率」从 6 行/分钟降到 1 行/分钟——而排查要的是「有没有被拒、被哪条
  规则拒」，不是频率精度。
- **国家拒绝不另起节流器**：`note_country_denied` 已经有一道无锁 60s 窗口，让它顺手返回一条记录
  即可（§3.4）。收益是控制台那行与库里那行**严格同源**，且 UDP 侧的国家拒绝零成本顺带覆盖。
- 拒绝记录与转发失败记录共用 `connection_logs`，用新增的 `stage` 列区分（`conn` / `denied`），
  不靠 `error` 文本前缀猜类型。
- 迁移只增不改：新增 `0003_denied_conn_logs.sql`，`0001` / `0002` 一个字节都不动。

## 1. 现状审查

### 1.1 拒绝路径的账面

| 闸门 | 判定位置 | 现有可观测性 | 能否回答「哪条规则」 |
| --- | --- | --- | --- |
| 来源 ACL | `tunnel/tcp.rs::gate()` → `SourcePolicy::permits()` | `DropReason::Acl` 计数 + `debug!` | ❌ `permits` 只返回 `bool`，`Acl` 不暴露命中项 |
| 国家名单 | 同上 → `country_gate()` | 计数 + 60s 节流的 `warn`/`info`（`policy.rs::note_country_denied`） | ✅ 已带 `scope` + 国家码 |
| 目标不可用 | `gate()` → `health.is_down()` | `DropReason::TargetDown` + `debug!` | ✅ 原因是固定的 |
| 隧道并发上限 | `gate()` → `ConnLimit::exceeded()` | `DropReason::TunnelLimit` + `debug!` | ✅ 固定 |
| accept 限速 | `gate()` → `rate.allow()` | `DropReason::RateLimit` + `warn!`（**逐连接，无节流**） | ✅ 固定 |
| UDP 来源 ACL / 国家 | `udp.rs` 每包（建会话前） | ACL：计数 + `debug!`；国家：计数 + 节流 `warn`/`info` | ❌ / ✅ |

`DropReason` 的 11 个变体里，只有 `RateLimit` / `Acl` / `Geo` / `TargetDown` / `TunnelLimit`
这 5 个属于「规则/闸门拒绝」；`TableFull` / `QueueFull` / `Offline` / `Quota` / `Oversize` /
`OpenStream` 是**容量与链路**问题，已经在「转发失败」或会话回收路径上体现，不在本文范围。
「这 5 个里到底记哪几个」见 §7 待拍板 #4。

### 1.2 为什么当初不记（这条约束仍然成立）

`connlog.rs` 的存储边界是「`log_retention_days` 默认 3 天 + `log_max_rows` 默认 200 万行」。
按连接速率算，正常业务通常只有几千行/天；而一次 1 万 pps 的 UDP 端口扫描，逐条记就是
**60 万行/分钟**——3 分钟打满上限，随后 `trim_connection_logs` 按最旧优先删，把真正的业务
记录一起削掉。所以「默认关 + 汇总」不是保守，是必须。

### 1.3 相邻能力：转发失败已有主语

`RelayError { direction, op }`（2026-12-11 落地）与 `tunnel.rs::describe_relay_failure()` 已经把
`os error 10054` 翻译成「访客侧读取失败：连接被对端重置（os error 10054）」——认得出的错误码
带中文主语 + 系统原文，认不出的码保留原文与错误码。本文的记录是它的前置形态：
**连接连 `forward()` 都没进**。两类记录在 UI 上必须一眼可分（§5.3）。

### 1.4 顺带暴露的一处既有问题：`RateLimit` 是唯一没节流的拒绝分支

第二轮复审发现的存量问题，不属于本文范围但不该继续留着：

```rust
// tunnel/tcp.rs::admit()，现在长这样
Gate::RateLimit => tracing::warn!(
    tunnel_id = ctx.tunnel_id, %peer, per_sec,
    "公网 accept 速率超限，已丢弃连接"
),
```

ACL / 目标不可用 / 并发上限都是 `debug!`，国家拒绝有 60s 窗口，**只有限速在逐连接 `warn!`**。
它比看起来更容易被打到：`accept_rate_per_tunnel` 默认 200（`Balanced` / `Strict`，只有最宽松的
预设才是 0 = 不限），而 ACL 未配置时任何来源都能走到这一档——一次 1 万 pps 的端口扫描就会
**每秒刷 200 行以上的 `warn`**，正好是新方案要防的那种日志放大器。本文上线后，最吵的那条路径
反而不在新节流覆盖内，口径上讲不通。

建议顺手改成 `debug!`（与 `TargetDown` / `TunnelLimit` 同档），告警交给
`frl_tunnel_dropped_reason_total{reason="rate_limit"}`。这是**行为变更（只改日志级别）**，
单独拍板（§7 #5），不混进拒绝入表的批次。

## 2. 数据模型

### 2.1 迁移 `0003_denied_conn_logs.sql`

```sql
-- 隧道级：是否把「被规则拒绝的连接」写入连接日志
--   -1 = 跟随全局（默认）  0 = 强制不记  1 = 强制记录
ALTER TABLE tunnels ADD COLUMN log_denied INTEGER NOT NULL DEFAULT -1;

-- 连接阶段：conn = 进过转发的真实连接；denied = 未进转发、被闸门拒绝
ALTER TABLE connection_logs ADD COLUMN stage TEXT NOT NULL DEFAULT 'conn';
```

- SQLite 的 `ADD COLUMN ... NOT NULL DEFAULT <常量>` 会为历史行回填默认值：老记录一律 `conn`，
  语义正确，不需要数据迁移脚本。
- 列名 `stage` 而不是 `kind`：`connection_logs` 里将来若再加「隧道类型快照」之类的列，
  `kind` 一定会撞；且 `stage` 直接对应「连接走到了哪一阶段」。
- `stage` 的索引：本文做展示时**不建**。但注意与第一轮的说法不同——`stage` 过滤已下推到 SQL
  （§5.1），所以这条取舍要写进 SQL 旁边的注释：「走 `idx_conn_logs_time` 边扫边筛，被扫隧道多
  时扫得深，等出现真实慢查询再补 `(stage, started_at)` 或部分索引」。别让它看起来是漏了。
- 不给 `log_denied` 建索引：隧道表是千级小表，reconcile 全量读。
- `stage` 存 TEXT（`'conn'` / `'denied'`）而不是 INTEGER：与 `tunnels.state` / `last_error`
  的风格一致，直接 `SELECT` 出来就能读，排查时不依赖任何码表。代价是每行多 3~5 字节，
  相对 200 万行的 `remote` / `error` 字段总量可以忽略。

### 2.2 全局开关

沿用现有设置体系，不新造机制：

| 项 | 值 |
| --- | --- |
| 键名 | `log_denied_connections` |
| 取值 | `"0"`（关，默认）/ `"1"`（开） |
| 落点 | `store/settings.rs::SETTING_KEYS`（13 → 14 项，**数组类型 `[&str; 13]` 也要改成 14**）+ `validate_setting_value` 校验 `0\|1` |
| 默认 | `0`——升级后行为与现在完全一致 |

不放进 `Security`：它不影响准入判定，只影响可观测性。放进 `settings` 才能随
`config export/import` 与配置快照一起回滚（`bundle.settings` 是整表导出，自动覆盖；
升级**之前**拍的旧快照不含这个键，边界见 §5.2）。

> `SETTING_KEYS` 是定长数组，漏改长度编译期就报错——这一点比「记得改」可靠，别把它改成 `Vec`。

### 2.3 隧道级三态

| `tunnels.log_denied` | 含义 |
| --- | --- |
| `-1`（默认） | 跟随全局开关 |
| `0` | 本条隧道永不记录（即使全局开） |
| `1` | 本条隧道总是记录（即使全局关） |

生效值 = `log_denied == -1 ? global : log_denied`。三态而不是两态：两态无法表达「跟随」，
全局切换后所有隧道会被钉死在旧值上。

`TunnelPatch` 增加 `log_denied: Option<i64>`，校验范围 `-1..=1`；写入走独立的
`set_tunnel_log_denied()`，与 `set_tunnel_max_conns()` 同构（单独一条 UPDATE，返回是否变化）。

> **2026-12-30 收敛**：以下「独立 UPDATE / 尾部提前 return」已全部移除，`patch_tunnel`
> 改为 `BEGIN IMMEDIATE` 事务内合并校验 + 单条 UPDATE；保留此段仅作历史记录。

> **实现坑（必读）**：`Store::patch_tunnel` 的尾部现在是
> `if patch.touches_limits() { return self.set_tunnel_max_conns(id, patch.max_conns).await; }`
> ——直接 `return`。若照搬「再加一条独立 UPDATE」，同一请求里同时带 `max_conns` 与
> `log_denied` 时后者**一定被跳过**（顺序反过来则是前者被跳过）。
> 落地时必须把尾部改成「顺序写两组、任一为 false 才 `return Ok(false)`，最后 `Ok(true)`」，
> 并把判定拆成 `touches_max_conns()` 与 `touches_log_denied()` 两个，而不是再挂一个提前返回。

> **取值校验要落在 store**：`-1..=1` 的范围检查写进 `TunnelPatch` 的预检（`patch_tunnel` 开头
> 那三组 `check_*` 旁边），不要只在 REST 层做。CLI 与快照导入都绕不过 store，
> 「HTTP 拒绝、库里却有 -7」是这套代码里反复踩过的坑（见 `set_tunnel_max_conns` 的注释）。

### 2.4 记录形态

| 列 | 拒绝记录取值 |
| --- | --- |
| `stage` | `'denied'` |
| `tunnel_id` | 该隧道（拒绝必然属于某条隧道） |
| `client_id` | **该隧道的归属客户端**（`ctx.client_id`）。漏了它，日志页「客户端」列全是 0 |
| `bytes_in` / `bytes_out` | `0` / `0`（没进转发，不可能有字节） |
| `remote` | **触发这一行的**来源 `ip:port`（窗口第一条；不追「最近」，理由见 §4.1） |
| `started_at` = `ended_at` | 同一时刻（拒绝是瞬时事件） |
| `error` | `被来源规则拒绝（隧道 deny 命中 10.0.0.0/8）：上一窗口另有 36 次` |

关于 `error` 里的次数，语义必须钉死（第一轮初稿在这里自相矛盾）：这一行是在窗口**第一条**拒绝
时立即写的，此刻 `suppressed` 已被清零，所以本窗口内它之后的拒绝数当下无从得知。行内写的只能是
**上一个窗口**合并掉的条数，形如「上一窗口另有 36 次」；上一个窗口没有合并过（`suppressed == 0`）
时整段不出现。代价是数字最多滞后一个窗口（60s），换来的是「现在就被拒了」立刻可见、
且不必新增定时任务。**不要**写成「60s 内 37 次」——那是窗口结束时的口径，与「首条立即写」互斥。

拒绝记录**不参与**任何业务计数：`total_streams` / `failed` / `bytes_*` 都不变（它们只在
`ActiveGuard` 之后累加，见 `tunnel/tcp.rs::forward`），`drops` 计数照旧由 `drop_inc` 负责。
两者分工是「指标答多少，记录答谁和为什么」。

`ConnLogEntry.stage` 用 `&'static str`（常量 `STAGE_CONN` / `STAGE_DENIED`）而不是 `String`：
它只在两种取值间摆动，`&'static str` 让记录结构保持 `Clone` 且零分配，`push_bind` 直接可用。
读出侧 `ConnLogRow.stage` 仍是 `String`（`FromRow` 要拥有数据）。

## 3. 记录点

### 3.1 TCP：`admit()`

`tunnel/tcp.rs::admit()` 是唯一入口，SNI 分流也经过它（`sni.rs::handle` 里那次 `admit` 调用），
所以只改这一处：

```text
admit(ctx, peer)
  ├─ gate(...) == None            → 放行（不记录）
  └─ Some(gate)                   → drop_inc(gate.reason())
                                    + 原有分类日志
                                    + 拒绝归因（见下）
```

拒绝归因分两条路，别写成一个大 `match`：

```rust
// 国家拒绝：日志与记录共用同一道 60s 窗口（§3.4）
Gate::Geo(verdict) => {
    let note = ctx.policy.note_country_denied(ctx.tunnel_id, peer, &verdict);
    if ctx.reject_log.enabled() && let Some(note) = note {
        ctx.connlog.record(denied_entry(ctx, peer, note.text()));
    }
}
// 其余闸门：RejectLog 节流，返回「要不要落这一行 + 文案」
other => {
    if let Some(text) = ctx.reject_log.note(other, peer, now_ms()) {
        ctx.connlog.record(denied_entry(ctx, peer, text));
    }
}
```

`denied_entry(ctx, peer, text)` 是个 8 行的小函数（`stage: STAGE_DENIED`、`bytes_*: 0`、
`started_at == ended_at == now_ms()`、`client_id: ctx.client_id`），两个分支共用。

三个必须遵守的实现约束：

1. **`Gate::Acl` 要携带判定结果**，改成像 `Gate::Geo(CountryGate)` 那样：
   `Gate::Acl(AclVerdict)`。现成先例就在旁边——Geo 早已把「谁拦的、什么国家」一起带出来。
   如果只在 `admit()` 里再调一次 `policy.acl_verdict(peer)`，一个被拒连接会**多拿一次
   `Mutex` + 多查一遍规则表**，而 `gate()` 刚刚才判过。`Gate::reason()` 里
   `Self::Acl(_) => DropReason::Acl` 一行即可。
2. **`AclVerdict` 必须保持 `Copy`**。`Gate` 今天派生 `Copy`，且 `gate()` 按值返回、`admit()` 里
   两次按值使用（先 `gate.reason()` 再 `match gate`）。所以 `AclVerdict` **不能带 `String`**——
   第一轮把它列为「更省事的选项」是错的：带 `String` 会连锁触发「`Gate` 去掉 `Copy` → 两处按值
   使用报 move → 全改引用」。正确做法是 `hit: Net`（`Copy`），文案在真正要写库时才 `Display`。
3. **`RejectLog` 不自己写库**。`note()` 只返回文案（`Option<String>`），由 `admit()` 组装
   `ConnLogEntry` 交给 `ctx.connlog`。这样复用三通道有界队列（23 册：`denied` 独立 4096 容量 +
   全路径丢弃计数）这条既有边界，不新开第二条写库路径，也不让拒绝洪水绕过背压。

`admit()` 是同步函数、热路径上是「异常分支」。关闭时 `RejectLog` 只多一次
`AtomicBool::load(Relaxed)`——说「零开销」不准确，准确说法是「与 `gate()` 本来就要做的若干次
原子读同量级，且只发生在已经被拒的连接上」。开启时才进一次 `Mutex`。
`ConnLogger::record()` 内部是短临界区入队（不跨 `await`），同步函数里调用不会阻塞转发路径。

> `Gate` 是 `tunnel/tcp.rs` 内的 `pub(super)` 枚举，`AclVerdict` 因此也要能被 `tunnel` 模块
> 看见（`pub(crate)` 即可，见 §3.3）。
>
> 本机归属隧道（`tunnel/local.rs`）同一条 `admit` 路径，自动覆盖，不需要额外改动——
> 它的 `debug!` 说「没有客户端会话」但 `client_id` 仍指向内置的 `server-self` 记录。

### 3.2 UDP

`udp.rs` 有两处需要处理：`policy.permits`（ACL，每个包都判）与 `country_gate`（国家）。
其余 `DropReason`（`TableFull` / `QueueFull` / `Oversize` / `Offline` / `Quota` / `OpenStream`）
不在范围。

国家拒绝这一支**阶段 1 就做**（第一轮把它整个放到阶段 3，是低估了复用的价值）：
`note_country_denied` 本来就在每个 UDP 包上被调用、本来就有一道无锁 60s 窗口，
所以只需在那三行后面接一句「拿到 note 就记一条」，零新增热路径成本、零新增节流状态。
落地形态与 TCP 完全一致（`ctx.reject_log.enabled()` + `note`），`UdpCtx` 因此也要带
`reject_log`。

ACL 这一支留在**阶段 3**：`policy.permits` 在 UDP 上是每包一次 `Mutex`，拒绝率可能到万级 pps，
`Mutex` 会成热点。届时改用「每规则 `AtomicU64` 计数 + 10s 巡检落库」的形态，不共用 TCP 的
`Mutex` 实现。阶段 1/2 只做 TCP 的 ACL 也能覆盖绝大多数排查场景。

> 阶段 1 仍然要改 `udp.rs`：`ConnLogEntry` 是普通 struct 字面量（`udp.rs::finish_session`
> 的尾部，**不是** `forward`——这个文件里没有 `forward`），加 `stage` 字段后那里编译不过，
> 先填 `STAGE_CONN` 即可。这也顺带说明「阶段 1 只碰 TCP」不等于「阶段 1 不碰 udp.rs」。

### 3.3 规则名从哪来：`Acl` 要能说出命中项

`Acl::permits(ip) -> bool` 改造成：

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum AclVerdict {
    Allow,
    /// 命中 deny 列表里的这一条（`Net` 实现 Display，输出归一化后的 `a.b.c.d/len`）
    Deny { hit: Net },
    /// allow 非空且未覆盖该来源
    NotAllowed,
    /// 规则解析失败时的兜底
    DenyAll,
}

impl Acl {
    pub(crate) fn check(&self, peer: IpAddr) -> AclVerdict;
    /// 保留原签名，内部转发到 `check`，避免改几十个调用点
    pub fn permits(&self, peer: IpAddr) -> bool { matches!(self.check(peer), AclVerdict::Allow) }
}
```

- **`check()` 必须先 `normalize(peer)`**（`::ffff:1.2.3.4` → v4），与今天的 `permits` 一致。
  这是 `acl.rs` 里一个真实的历史 bug 的修复点（`v4_mapped_v6_peer_matches_v4_rules` 用例），
  重构时漏掉它，双栈监听下 v4 规则会重新开始漏判。
- `NotAllowed` **不带 `rules: usize`**（第一轮设计里有）：文案多一句「allow 列表有 N 条」
  对排查没有增量信息——用户要看的是列表内容，那在隧道详情里；而多一个字段就多一个
  `RejectKey` 维度（§4.2），得不偿失。
- `Net` 增加 `Display`（`10.0.0.0/8`、`2001:db8::/32`）与 `Hash`（§4.2 的 key 要 `Hash`）。
  因为 `Net::parse` 里已经 `normalize` 过地址，`Display` 天然输出归一化形式。

> **可见性坑**：`Net` 现在是 `acl.rs` 里的私有 `struct`，`Acl` / `Acl::parse` / `permits` /
> `deny_all` 是 `pub`。若把 `AclVerdict` 写成 `pub` 并在公开变体里放 `hit: Net`，会触发
> `private_interfaces`（`clippy -D warnings` 直接红）。做法：`AclVerdict` 与 `Net` 一起降到
> `pub(crate)`（`Acl` 本来就只在本 crate 用，`pub` 只是历史遗留），`permits` / `parse` /
> `deny_all` 的签名一个字都不动。

`Acl` 藏在 `SourcePolicy` 的 `Mutex<Option<Acl>>` 里，所以 `SourcePolicy` 也要透一个
`acl_verdict(ip) -> Option<AclVerdict>`（`None` = 无规则），`permits()` 保留并转发到它。
UDP 侧的 `policy.permits` 调用点原样可用（`tunnel/tcp.rs` 一处、`udp.rs` 一处）。

### 3.4 国家拒绝复用既有 `DenyLog`，不建第二套节流

第一轮方案让 Geo 也进 `RejectLog` 的 `windows`，会得到两条互不相关的 60s 窗口：控制台那条
（`note_country_denied` 的 warn/info）说「首次」，库里那条说「上一窗口 N 次」。同一事件两个
口径，排查时一定有人问「为什么日志说 1 次、库里说 36 次」。

改成让既有窗口顺手产出记录：

```rust
/// 一次国家拒绝要不要落一条记录（`None` = 本窗口内被合并了）
pub(crate) struct DenyNote {
    pub scope: DenyScope,
    pub class: Class,
    pub suppressed: u64,
}

impl SourcePolicy {
    pub(crate) fn note_country_denied(
        &self, tunnel_id: i64, peer: SocketAddr, gate: &CountryGate,
    ) -> Option<DenyNote>;   // 原来返回 ()
}
```

- `First` 与 `Summary` 都返回 `Some`（一个窗口一条），`Skip` 返回 `None`。调用方
  （`admit` / `udp.rs`）决定要不要落库，`SourcePolicy` 仍然不认识 `ConnLogEntry`。
- 控制台日志保持原样（`First` → `warn`，`Summary` → `info`），只是多了返回值。
  `udp.rs` 的调用点在阶段 1 就接上（§3.2）；若某次只想做 TCP，写 `let _ = ...` 也能编译——
  返回值不是 `#[must_use]`，不会因为没接而报错。
- 标签仍用现有的 `CountryGate::Deny { scope, class }`，文案为 `global:CN` / `tunnel:US`。
- 提交前的判定顺序不变：`note_country_denied` 里已经调了 `geo_denied_inc()` 等三个指标，
  拒绝入表**不碰任何指标**，不存在重复计数。

于是 `RejectLog` 只管 ACL（以及将来若拍板要记的 `TargetDown` / `TunnelLimit`），
key 空间从「任意规则 × 任意命中项」缩到 4 种形态（§4.2）。

## 4. 节流：`RejectLog`

### 4.1 结构

```text
RejectLog {
    setting: AtomicI8,                   // 库里的 -1/0/1（reconcile 用它判「字段变了没」）
    enabled: AtomicBool,                 // 与全局合成后的生效值（热路径只读它）
    windows: StdMutex<HashMap<RejectKey, Window>>,
    other_noted: AtomicBool,             // 「其余规则不再单独归因」只提示一次（§4.3）
}
Window {
    next_at: i64,     // 下次允许写行的时刻（ms），0 = 还没写过
    suppressed: u64,  // 本窗口内已合并掉的条数（不含已写出的那条）
}
```

`note()` 与 `policy.rs::DenyLog` **语义**同构，但实现上更简单：`windows` 已经在一把 `Mutex`
里，判定与更新都在锁内完成，不需要 `DenyLog` 那套 CAS 抢输出权（那是给「无锁 + 单个
`AtomicI64`」准备的）。规则是：

1. `enabled == false` → 直接返回 `None`（只花一次 relaxed load）；
2. `now >= window.next_at` → **立即**产出一条记录：
   `suppressed = window.suppressed`（上一个窗口合并掉的），`window.suppressed = 0`，
   `next_at = now + 60_000`；记录里的 `remote` 就是**调用方传进来的这个 `peer`**；
3. 否则 `window.suppressed += 1`，返回 `None`（不落库，连 `peer` 也不保存）。

也就是：**每条记录写的是「上一个窗口被合并的次数 + 触发本行的那一个来源」**。
窗口里只维护一个计数、一个时刻，不存地址——「窗口内的最近来源」这种说法在第一轮初稿里出现过，
但它既写不出准确次数，又要在锁里多存一个 `String`，一并去掉。

这条规则有个很好的副作用值得写进文档：**零星拒绝会一条一条记，只有持续洪水才被合并**。
`next_at` 是「上次写行 + 60s」，一小时只被拒一次的话每次都命中第 2 条分支，不产生任何合并。

> 为什么不写「本窗口 37 次」：这一行是窗口开头的第一条，此刻后面 36 条还没发生；
> 而 `connection_logs` 只有批量 INSERT、没有 UPDATE 路径，写完无法回填。
> 想要「窗口结束再写准确汇总」就必须起一个周期任务，而 `connlog` 的刷盘 / 清理循环
> 已经够多了，为一个统计字段再加一个不值（取舍见 §9）。

选「首条立即写」而不是「窗口结束时写汇总」：排查现场要的是「现在就被拒了」，不能等窗口结束。

### 4.2 键：紧凑 `Copy` 枚举，`note()` 零分配

第一轮写的是 `RejectKey = (gate 种类, 命中项标签)` 两个 `String`。这在被扫时是
**每个被拒连接一次 `format!` 分配**（1 万 pps = 1 万次/秒），而且为了 `HashMap::get`
还得先构造 key 才能查。改成按语义值派生 `Hash`：

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum RejectKey {
    AclDeny(Net),        // Net 已 Copy + Hash
    AclNotAllowed,
    AclDenyAll,
    Other,               // 超出基数上限的归这里（§4.3）
}
```

- 零分配：`AclVerdict` → `RejectKey` 是纯值映射，`HashMap::get` 用栈上的 key。
- 文案只在真要写库时才拼（`Option<String>` 返回路径上），热路径不碰字符串。
- 国家拒绝不进这个枚举（§3.4），`TargetDown` / `TunnelLimit` 待拍板（§7 #4），
  所以形态只会有这三种 + `Other`。

### 4.3 基数上限

手工配几千条 CIDR 时，`windows` 会随「被命中的不同 deny 规则数」增长。给 `HashMap` 设上限
（**8 个 key**，第一轮写的 64 太宽）：

- 超出后统一归到 `Other`，并在该 key 的首条记录里写明「其余规则不再单独归因」；
- 一条连接只会命中一条 deny 规则，一个窗口内要攒够 8 种不同规则，意味着至少有 8 个不同来源
  各撞一条规则——那时候「具体是哪条」已经不是主要矛盾了。

`other_noted` 那个 `AtomicBool` 就是为这句提示服务的：`Other` 这个 key 的窗口会反复输出，
若不记住「已经提示过」，一小时后你会看到一堆「其余规则不再单独归因」。提示只出一次，
之后 `Other` 行只报次数与来源。

### 4.4 热更新

`Running` / `TunnelCtx` 增加 `reject_log: Arc<RejectLog>`，与 `max_conns` 同一套路——
注意 `max_conns` 之所以能就地生效，是因为 `Running.limit` 与 `TunnelCtx.max_conns` 是同一个
`Arc<AtomicUsize>`；`reject_log` 要照此复制，且必须落到 **`CtxParts`**（`tunnel.rs::CtxParts`），
否则 SNI 那条构造路径拿不到它。`UdpCtx` 也要加（§3.2）。

`reconcile()` 开头读一次 `settings.log_denied_connections`（一次查询，别放进 per-tunnel 循环），
对每条隧道：

```text
reject_log.align(row.log_denied, global_on) -> bool   // 返回「DB 字段是否变了」
   ├─ setting.store(row.log_denied)
   ├─ enabled.store(setting == -1 ? global_on : setting == 1)
   └─ 返回 setting 是否变化
```

**为什么要单独存 `setting`**：`enabled` 是合成结果，全局开关一改，所有隧道的 `enabled` 都会变，
但它不是「隧道配置变更」，不该每轮都触发快照与广播。reconcile 需要「只由 DB 字段变化驱动
`config_changed`」，所以必须留一份未经合成的原值来比较——`max_conns` 能直接拿 `AtomicUsize`
的现值比，是因为它的生效值就是 DB 值；这里不行。

> 三处调用点都要对齐：`reconcile()` 的「已在监听」分支、新建监听的构造处、以及
> `reconcile_sni()` 的「已存在」分支（SNI 隧道不在 `running` 表里，走的是 `sni` 表）。
> 漏掉第三处，SNI 隧道的开关要等它被重建才生效。

全局开关变化由 **新增的** `PATCH /api/settings` 里的 `notify_as(&session.user)` 触发即时对齐。

> 现状核对：`admin/settings.rs::patch_settings` 今天只在 `data_plane` 变更时调
> `registry.set_selection`，**没有任何** supervisor 通知。这一句要当新功能加，不是既有行为。
> 用 `notify_as` 而不是 `notify()`：设置变更也会落配置快照，快照要记对操作人。
> 另外 `frl setting set log_denied_connections 1` 走 CLI 不会 notify（CLI 是另一个进程，
> 无法唤醒服务端内的 supervisor），只能等 15s 兜底轮询（`RECONCILE_INTERVAL`），
> 可接受但要在命令行输出里说一句「最迟 15s 生效」。

热路径开销：关闭时 1 次 relaxed load；开启时 1 次 `Mutex` + 1 次 hash——且只发生在拒绝上。


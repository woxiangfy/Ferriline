# 可观测性设计 · 拒绝连接入表（全局 + 隧道两级开关）

> 状态：**阶段 1 + 2 + 3 已全部实施**（阶段 1+2 内核 2026-12-14 上午；UI 四处与阶段 3
> UDP ACL 2026-12-14 晚，见 §12.7）。`tests/e2e/guard-e2e.sh` 全程（含第 5 段）已跑通。
>
> 本文定数据模型、开关语义与节流口径。前置阅读：[03-server-design.md](03-server-design.md)
> （隧道 supervisor 与数据模型）、[05-security.md](05-security.md)（三层准入策略）、
> [13-global-geo-acl.md](13-global-geo-acl.md)（拒绝日志的节流先例）。
>
> 关联改动：`crates/transport/src/relay.rs` 的失败方向标注（`RelayError { direction, op }`，
> 2026-12-11 随字节结算一起落地，见 `docs/changes/2026-12-11.md`）与
> `tunnel.rs::describe_relay_failure()` 的主语翻译，为「转发失败」提供了主语；本文补的是
> 「连转发都没进」的那一类。
>
> 复审说明：本文的数字与字段已**两轮**对照当时代码核过（`acl.rs`、`tunnel/{tcp,policy,sni,counters}.rs`、
> `udp.rs`、`connlog.rs`、`store/{logs,tunnels,bundle,settings}.rs`、`store.rs`、`allocator.rs`、
> `admin/{tunnels,settings,logs}.rs`、`ui/index.html`、`migrations/`）。第一轮（上午）修的是
> 「说法与代码不符」；第二轮（下午）改的是**方案本身**——窗口从 10s 提到 60s、国家拒绝复用既有
> 节流、key 改成零分配枚举、查询下推移到阶段 1。逐条明细见 §11。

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
   `ConnLogEntry` 交给 `ctx.connlog`。这样复用「8192 有界通道 + 队列满记
   `frl_connlog_dropped_total`」这条既有边界，不新开第二条写库路径，也不让拒绝洪水绕过背压。

`admit()` 是同步函数、热路径上是「异常分支」。关闭时 `RejectLog` 只多一次
`AtomicBool::load(Relaxed)`——说「零开销」不准确，准确说法是「与 `gate()` 本来就要做的若干次
原子读同量级，且只发生在已经被拒的连接上」。开启时才进一次 `Mutex`。
`ConnLogger::record()` 内部是 `try_send`，同步函数里调用没有阻塞风险。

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

## 5. 展示与接口

### 5.1 REST

| 接口 | 改动 |
| --- | --- |
| `GET /api/logs/connections` | 响应多 `stage`；新增 `stage` / `tunnel_id` / `errors` 三个可选过滤；**查询必须改**（见下） |
| `GET /api/tunnels` | 隧道对象多 `log_denied`（`tunnel_json()` 里加一行） |
| `PATCH /api/tunnels/:id` | 接受 `log_denied`（`-1/0/1`），越界 422；审计 detail 加一项 |
| `POST /api/tunnels` | 同样接受，缺省 `-1`（要动 `NewTunnel` → `TunnelSpec`，见 §6）；审计 detail 同步 |
| `GET/PATCH /api/settings` | 白名单与校验加 `log_denied_connections`；PATCH 另加 `notify_as` |

**「无需改查询」是个错误预期**：`store/logs.rs` 的 `insert_connection_logs` 与
`recent_connection_logs` 都是显式列清单，`ConnLogRow` 走 `sqlx::FromRow`，少一列会在运行期报
`ColumnNotFound`。两处 SQL 都要补 `stage`。

**过滤参数为什么必须在阶段 1 就做**（第一轮放在阶段 2，与自己 §5.1 的论证矛盾）：
`admin/logs.rs::connection_logs` 现在只认 `limit`，日志页（`ui/index.html` 的 `renderLogs`）
与隧道抽屉（`openTunnelConnections`）都是「先取最近 200 / 500 条，再在前端过滤」。拒绝洪水下
（每隧道每 key 1 行/分钟），几十条被扫的隧道几分钟就能把这 200 条占满——**行数上限还差两个
数量级，界面已经看不到正常记录了**。所以 `stage` / `tunnel_id` / `errors` 要能下推给 SQL，
`limit` 才有意义。

> 「结果」筛选（全部 / 正常 / 失败 / 拒绝）是**两个维度**，第一轮没区分，落地会卡住：
> 「正常 / 失败」是 `stage = 'conn'` 下的 `error` 有无，「拒绝」才是 `stage = 'denied'`。
> 只加 `stage` 的话，选「失败」仍会是「200 条里前端筛出 N 条」。所以多一个 `errors: bool`
> 参数，前端四态映射成三组请求参数（§5.3）。

不要复制成四份 SQL。一条带可选参数的查询就够：

```sql
SELECT id, tunnel_id, client_id, remote, started_at, ended_at,
       bytes_in, bytes_out, error, stage
  FROM connection_logs
 WHERE (?1 IS NULL OR stage = ?1)
   AND (?2 IS NULL OR tunnel_id = ?2)
   AND (?3 IS NULL OR (error IS NOT NULL) = ?3)
 ORDER BY started_at DESC, id DESC
 LIMIT ?4
```

> 编号参数在「同一编号出现多次」时，sqlx 的 SQLite 后端按参数下标绑定；若实测报
> 「参数个数不匹配」，退回「每个值重复绑定」的朴素写法（占位符共出现 7 次就 bind 7 次）即可。
> 关键是**只有一条 SQL**，而不是按筛选组合写四份。
>
> 三条 `WHERE` 都能走 `idx_conn_logs_time` 的前缀扫描（`ORDER BY started_at DESC` 命中索引，
> 过滤在扫描时进行），所以先不建索引也能用。被扫隧道多时会扫得深——那时补
> `(stage, started_at)` 或部分索引，把判断依据（要看到多深的扫描）写进注释。

`admin/logs.rs::LogQuery` 加三个 `Option` 字段；`stage` 取非 `conn|denied` 时返回 422
（与设置项、隧道字段一样「不猜」），`limit` 维持现在的 `clamp(1, 1000)`。

> `recent_connection_logs` 签名变化会打断 `store/tests.rs` 里 4 处 `recent_connection_logs(10)`
> 调用（§6 清单已列），改测试时顺手加一两个新参数组合的断言（§8.1）。

### 5.2 配置导出 / 快照

`TunnelExport` 加 `log_denied: i64`（`#[serde(default = "default_log_denied")]`，缺省 `-1`），
`ConfigBundle.version` 由 `8` → `9`：

- 旧 v8 文件导入时该字段缺省 `-1`（跟随全局），**不改变旧配置的行为**；
- **必须用自定义 default**：裸 `#[serde(default)]` 对 `i64` 给的是 `0`，语义是「强制不记」，
  正好与「跟随全局」相反。`max_conns` 用裸 default 是对的（`0` = 不限，中性值），
  这里不能照抄；
- 导入时 `.clamp(-1, 1)`，与 `max_conns` 的处理同口径：越界按默认落库，不因一个可选字段
  丢掉整条隧道；
- 不写进 bundle 的后果是「导出再导入后开关回到跟随全局」，等于静默改配置——这条必须做。

> 边界：全局开关本身走 `settings` 整表导出，不需要版本号；`import_config_on` 是 **upsert、
> 不删缺失键**，所以「随快照一起回滚」只对**升级之后**拍的快照成立——回滚到 v8 旧快照时
> 库里没有这个键，开关保持现值。可接受，但别在文档里承诺成「任何快照都能回滚开关」。
>
> 顺手订正一处存量不一致：`store.rs::TunnelExport` 的注释写「v7 新增：max_conns」，
> 而 `bundle.rs` 的 `version` 与 export 注释都是 8。改 v9 时一并把这条注释改成 v8。

### 5.3 界面

| 位置 | 改动 |
| --- | --- |
| 隧道抽屉「最近连接」 | 请求改成 `?tunnel_id=<id>&limit=200`，**不带 `stage`**（单隧道视图要同时看到正常与拒绝）；`stage === "denied"` 显示 `拒绝 · 来源规则`（warn 色），悬浮看完整原因；入/出列保持 `0 B` |
| 连接日志页 | 四态筛选（全部/正常/失败/拒绝）→ `(stage, errors)` 查询参数；CSV 多一列「阶段」；错误列复用已落地的 `.tag.conn` 省略号 |
| 隧道编辑抽屉 | 「来源与国家限制」组下方加 `拒绝入表：跟随全局 / 记录 / 不记录` 下拉（`proxy_proto` 那个 `select` 是现成写法） |
| 新建隧道弹窗 | 同名表单项，缺省「跟随全局」 |
| 设置页「日志与 UDP」组 | 加 `select` 字段 `拒绝连接入表：关闭（默认）/ 开启`，提示写明「首条立即记录，其后同一条规则每分钟最多一行，行内次数为上一窗口合并数」 |

四态到参数的映射（`state.logFilter.result` 现有 `all/ok/err` 三态，加 `denied`）：

| 选中 | 请求参数 |
| --- | --- |
| 全部 | 不带 `stage`、不带 `errors` |
| 正常 | `stage=conn&errors=false` |
| 失败 | `stage=conn&errors=true` |
| 拒绝 | `stage=denied` |

默认视图要不要排除 `denied`：**要**。理由是 §5.1 那条——拒绝记录是「异常洪水」，
默认混在正常记录里会让人以为隧道在正常服务。落地口径：**默认选中「正常」**（即首屏就带
`stage=conn&errors=false`），「全部」是用户显式点的选项。这样既不掩盖历史拒绝，也不让默认页
被洪水刷满。

文案要点：不要把拒绝标成「失败」——失败是「连上了但中断」，拒绝是「根本没放行」，
两者的排查方向相反（查目标/链路 vs 查规则/来源）。

## 6. 实施顺序

| 阶段 | 内容 | 可独立验收 | 状态 |
| --- | --- | --- | --- |
| 1 | 迁移 `0003`、`stage` 列、`AclVerdict`（`Gate::Acl` 携带）、`RejectLog`、TCP `admit()` 落库、**Geo 复用 `DenyLog`（TCP + UDP）**、全局开关（隧道恒跟随）、**`stage`/`tunnel_id`/`errors` 查询下推** | 是 | **已实施**（UI 见 §12.7） |
| 2 | 隧道三态 + `TunnelPatch` / 建隧道 / bundle v9 | 是 | **已实施**（UI 见 §12.7） |
| 3 | UDP ACL 拒绝入表（无锁计数槽 + 窗口首条落库，见 §12.7 与设计差异） | 是 | **已实施**（§12.7） |

阶段 1 落地后即使阶段 2 不做也有完整价值：全局一个开关就能回答「这条隧道是不是被规则拒了」，
而且日志页能真的看到正常记录（因为过滤已经下推）。

> **阶段 1 别只改后端**：拒绝记录带 `error` 文本，而两处 UI 现在都是「有 `error` 就渲染成
> **失败**」。阶段 1 若不顺手按 `stage` 分一下标签，新记录会以「失败」的样子出现——
> 正好踩中文案要点里说不能犯的那个错（§5.3）。

**阶段 1 清单**（逐个核过，容易漏的标 ★）：

- `migrations/0003_denied_conn_logs.sql`
- `crates/server/src/acl.rs`：`AclVerdict`、`Net` 的 `Display`/`Hash`/`pub(crate)`、`check()`
- `crates/server/src/tunnel/policy.rs`：`acl_verdict()`、`note_country_denied` 返回值、
  `RejectLog`（可放这里或新建 `tunnel/reject.rs`，别塞进 `tcp.rs`）
- `crates/server/src/tunnel.rs`：`Running` / `CtxParts` / `TunnelCtx` 加 `reject_log`；
  `reconcile` 读全局开关并对齐三处（普通 / 新建 / SNI）
- `crates/server/src/tunnel/tcp.rs`：`Gate::Acl(AclVerdict)`、`admit()` 落库、`denied_entry()`
- `crates/server/src/udp.rs`：`UdpCtx.reject_log`、Geo 分支落库、★ `finish_session` 的
  `ConnLogEntry` 字面量补 `stage`
- `crates/server/src/store.rs`：`ConnLogEntry.stage`、`ConnLogRow.stage`
- `crates/server/src/store/logs.rs`：`insert_connection_logs` 补列、`recent_connection_logs`
  改成带三个可选参数
- `crates/server/src/store/settings.rs`：`SETTING_KEYS`（13 → 14，★ 定长数组类型同时改）、
  `validate_setting_value`
- `crates/server/src/admin/logs.rs`：`LogQuery` 三个字段 + 422 校验
- `crates/server/src/admin/settings.rs`：`notify_as`
- `crates/server/src/ui/index.html`：`renderLogs` 四态与参数、`openTunnelConnections` 带
  `tunnel_id`、两处结果列按 `stage` 分标签、CSV 列
- ★ `crates/server/src/store/tests.rs`：`ConnLogEntry` 字面量 **4 处**、
  `recent_connection_logs(10)` **4 处**
- ★ `crates/server/src/connlog.rs`：自己的 `entry()` 测试辅助补 `stage`

**阶段 2 清单**：

- `crates/server/src/store/tunnels.rs`：`TunnelRow.log_denied`、★ **3 处** `SELECT ... FROM tunnels`
  （`tunnels()` / `tunnels_for_client()` / `tunnel_by_id()`）、`add_tunnel_full` 的 INSERT、
  `patch_tunnel` 尾部（§2.3 的提前 return 坑）、`set_tunnel_log_denied()`
- `crates/server/src/store.rs`：`TunnelRow` / `TunnelSpec` / `TunnelExport`
- `crates/server/src/allocator.rs`：`NewTunnel` → `TunnelSpec`（否则 `POST /api/tunnels` 的
  缺省 `-1` 永远走列默认值——结果碰巧一样，但显式传值时会静默失效）
- `crates/server/src/store/bundle.rs`：`version` 8 → 9
- `crates/server/src/admin/tunnels.rs`：`CreateTunnel.log_denied`、`update_tunnel` 的 body 解析、
  `tunnel_json`、两处审计 detail
- ★ `crates/server/src/store/tests.rs`：`TunnelSpec` 字面量 **8 处**、`TunnelPatch` 字面量
  **8 处**（第一轮写的 7 / 4 是错的，按这两个数字准备）
- `crates/server/src/ui/index.html`：编辑抽屉与新建弹窗的 `select`

阶段 1/2 按现在的接口做下来，`frl tunnel add` 这类 CLI 不需要动——CLI 只有
`list` / `enable` / `disable`（`cli.rs::TunnelAction`），新增一律走管理面；唯一的 CLI 面
是 `frl setting set log_denied_connections`，它靠 15s 兜底轮询生效。

## 7. 待拍板（**2026-12-14 已全部拍板，按「建议」列执行**）

| # | 问题 | 结论 |
| --- | --- | --- |
| 1 | 全局默认值 | **关**（不改变现有日志量），已落地为 `settings.log_denied_connections` 缺省 `0` |
| 2 | 隧道维度 | **三态**，已落地为 `tunnels.log_denied`（`-1` / `0` / `1`） |
| 3 | 汇总窗口 | **60s**（`tunnel/reject.rs::WINDOW_MS`，与 `DENY_LOG_WINDOW_MS` 同值） |
| 4 | 记哪几道闸门 | 只记 **`Acl` + `Geo`**；`TargetDown` / `TunnelLimit` 不记（理由见下） |
| 5 | `RateLimit` 的逐连接 `warn!` | **已降为 `debug!`**（与 `TargetDown` / `TunnelLimit` 同档），告警交给 `frl_tunnel_dropped_reason_total{reason="rate_limit"}` |

第 4 项值得单独拍：§10 排除 `TableFull` / `QueueFull` / `Offline` / `Quota` 的理由是
「容量与链路问题，已有失败记录或计数覆盖」，而 `TargetDown` 与 `TunnelLimit` 恰恰也是
容量/可用性问题——目标挂掉或上限打满时，拒绝是**全局性**的（一条目标全挂 × 上百条隧道
= 每个窗口一行 × 上百），噪声大且排查方向是「查目标/调上限」，不是「查规则/来源」。
真要做，建议放到阶段 3 之后单独加，而不是混在第一批里让默认打开时就把日志页刷满。

另有一个不属于本文、但同源的展示问题：`0 B / 0 B + 正常` 的空连接（浏览器预连接、
keep-alive 池里被丢弃的连接）现在看起来像记错账。可选做法是把结果列标成
`正常 · 空连接`，纯展示、不动数据。是否要做，单独拍板。

## 8. 验收

### 8.1 单测

- `Acl::check`：deny 命中返回具体 `Net`（含 v4/v6 与 `/0`）；allow 未覆盖返回 `NotAllowed`；
  解析失败返回 `DenyAll`；★ **`::ffff:a.b.c.d` 归一化后仍命中 v4 规则**（改造后必测，
  这是既有用例 `v4_mapped_v6_peer_matches_v4_rules` 的回归点）；
  `permits` 行为与改造前逐条对齐（`acl.rs` 现有 10 个用例原样必须过）。
- `Net` 的 `Display`：`10.0.0.0/8`、`203.0.113.9/32`、`2001:db8::/32`、`0.0.0.0/0`；
  输入 `::ffff:203.0.113.9/24` 输出为 v4 形式。
- `RejectLog`：关闭时零写入；同一 key 60s 内只产出一条且返回 `None`；跨窗口那条带
  **上一个窗口**的 `suppressed`（不是本窗口）；`suppressed == 0` 时文案不含次数；
  不同 key 互不影响；超过 8 个 key 归入 `Other` 且提示只出现一次；
  ★ 时钟从 `note(now)` 传入，不用 sleep。
- `RejectLog::align`：`-1` 跟随全局（全局翻转时 `enabled` 跟着变、`setting` 不变）；
  `0` / `1` 覆盖全局；返回值只在 DB 字段变化时为 `true`（否则每轮 reconcile 都会记快照）。
- `Gate::Acl` 携带的 verdict 与 `drop_inc` 的原因一致（`reason()` 仍映射到 `DropReason::Acl`）。
- `validate_setting_value("log_denied_connections", ..)`：`0`/`1` 通过，其余拒绝。
- store：带 `stage` 的批量 INSERT、`recent_connection_logs` 返回 `stage`、
  `stage` / `tunnel_id` / `errors` 三种过滤单独与组合生效、`trim_connection_logs`
  按 id 削顶不受影响。

### 8.2 e2e（`tests/e2e/guard-e2e.sh` 扩一段）

阶段 1 能跑完的是 1、2、3、6（第 4、5 条要隧道三态，属阶段 2，别把它们塞进阶段 1 的验收）。
60s 窗口让这些断言都变得确定，不需要运行期开关：

1. 全局开、隧道跟随 → 把 `allow_cidrs` 配成不含来源的网段 → 连一次 →
   `GET /api/logs/connections?stage=denied` 出现 **1 条**，`error` 含命中的 CIDR，
   `bytes_in/out` 均为 0，`client_id` 不为 0；
2. 同一 IP 在窗口内快速再连 5 次 → 记录数**仍为 1**（连 5 次耗时远小于 60s）；
3. `?stage=conn&errors=false` 不返回这条记录；不带参数时能同时查到它与正常记录
   （验证过滤下推，不必等第二波）；
4. 隧道改 `0` → 再连 5 次 → 记录数不增（**阶段 2 之后**）；
5. 全局关、隧道改 `1` → 记录继续增长（**阶段 2 之后**）；
6. 重启服务端 → 开关与记录都还在。

> 第一轮担心的 flaky（10s 窗口与「连 5 次」同量级）在 60s 下消失，所以这里可以断言
> 「恰好 1 条」。跨窗口的 `suppressed` 语义**不要**在 e2e 里等 60s，交给单测（8.1）。
> 也**不要**为测试引入 `FRL_REJECT_LOG_WINDOW_MS` 之类的运行期开关：那会让「产品行为」
> 与「测试行为」分叉，而窗口本身不是需要现场调整的参数。

### 8.3 门禁

`cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test --all`，
基线只升不降（当前 316 passed / 6 ignored）；`tests/e2e/guard-e2e.sh` 必须过一个完整来回。

## 9. 风险与取舍

| 风险 | 影响 | 缓解 |
| --- | --- | --- |
| 扫描流量仍然可观 | 每隧道每规则 **1 行/分钟**；百条隧道各被一类规则扫 = **6,000 行/小时 ≈ 14.4 万行/天**，3 天保留期稳态约 43 万行（占 200 万上限的 22%），**不会**先撞上限 | 默认关；60s 汇总；上限 8 个 key（被 8 类规则同时命中时才会到 8 行/分钟/隧道，那已是异常现场） |
| 拒绝洪水挤占连接日志通道 | `connlog` 是 8192 条的有界通道，拒绝记录与正常记录**抢同一个队列**；被打时队列满会连正常记录一起丢（`frl_connlog_dropped_total` 增长） | 比行数上限早得多就发作，必须在 UI 提示与文档里写清；60s 窗口把入队速率压到「每分钟每隧道几条」，实际很难打满；阶段 3 把 UDP ACL 粒度压到「巡检落库」而不是逐条 |
| 记录数字滞后一个窗口 | 行内次数是「上一窗口合并数」，本窗口最后一批若不发生新拒绝就只留在内存里 | 语义写死（§2.4 / §4.1）；不引入定时任务；排查看的是「有没有被拒、哪条规则」，不是精确次数 |
| 拒绝路径加锁 | UDP 万级 pps 时 `Mutex` 争用 | 阶段 1 的 UDP 只走 Geo（已有无锁节流）；ACL 留到阶段 3 改原子计数；TCP 侧拒绝率天然低 |
| 两条节流窗口不同步 | 「日志说 1 次、库里说 36 次」 | 国家拒绝**共用同一道窗口**（§3.4）；ACL 只有一套窗口；全产品窗口值统一为 60s |
| `stage` 列语义混淆 | 误以为拒绝也计入连接数 | 文档 + UI 文案明确「拒绝不进 total/failed/bytes」，且入/出固定 `0 B` |
| bundle 版本漏升 | 导出再导入后开关静默回落到跟随全局 | v9 + 自定义 serde default（缺省 `-1`，不是 0）+ 导入侧 `clamp`，e2e 覆盖一次导出/导入 |
| 与 `drops` 指标口径混淆 | 同一事件两处数字对不上 | 记录条数是「窗口数」，指标是「次数」，UI 文案与文档都写清楚 |
| SNI 隧道的开关延迟生效 | 改了 `log_denied` 但 SNI 还在用旧值 | `reconcile_sni()` 的「已存在」分支必须对齐（§4.4 的实现坑） |

## 10. 不做的事

- 不记录 `TableFull` / `QueueFull` / `Offline` / `Quota` / `Oversize` / `OpenStream`——
  它们是容量与链路问题，已有失败记录或计数覆盖。
- `TargetDown` / `TunnelLimit` **不默认记**（与上一条同一理由，待 §7 #4 拍板）：
  它们答的是「服务不可用/太挤」，不是「规则不让进」，混进「拒绝」会让排查方向跑偏。
- 不记录 **SNI 没有匹配路由**的连接（`sni.rs` 里 `unmatched.fetch_add` 那一支）：
  它不是「规则拒绝」，而且没有归属隧道，写进 `connection_logs` 会让 `tunnel_id` 无从填。
  那个数已经有 `/api/overview` 的累计值与 `debug!`，够用。
- 不做采样（1/N）——汇总比采样更能回答「多少」，且不会漏掉低频规则。
- 不给拒绝记录单独建表 / 单独设保留期——复用 `connection_logs` 的清理与导出链路，
  避免第二套边界。
- 不在拒绝记录里存完整报文或头部——只存来源地址与规则，避免把日志变成抓包。
- 不为「窗口结束时补一条精确汇总」新增周期任务——代价见 §9 第三行，收益只是一个统计字段。
- 不为测试引入窗口时长的运行期开关（§8.2 的说明）。

## 11. 复审修订摘要

### 11.1 第一轮（2026-12-14 上午，对照代码修说法）

1. **次数语义钉死**（§0 / §2.4 / §4.1）：从「窗口内 37 次 + 首个/最近来源」改为「上一个窗口
   合并次数 + 触发本行的来源」。原写法在「首条立即写」前提下拿不到数据，且 §2.4 与 §4.1
   对「首个 / 最近」各说一套。
2. **`Gate::Acl` 携带 `AclVerdict`**（§3.1）：照 Geo 的既有形状，避免为一条被拒连接再拿一次锁。
3. **`AclVerdict` 可见性**（§3.3）：`Net` 是私有类型，公开枚举里带它会触发 `private_interfaces`。
4. **`note()` 返回可选记录内容**（§3.1）：初稿没说拒绝记录怎么落库，`RejectLog` 既无
   `ConnLogger` 也无返回值，实现时会卡住；现在明确复用 `connlog` 那一条有界通道。
5. **`PATCH /api/settings` 的 notify 是新增**（§4.4）：`patch_settings` 今天没有任何
   supervisor 通知。
6. **`patch_tunnel` 尾部提前 return**（§2.3）：照抄 `max_conns` 的独立 UPDATE 会让同请求里的
   `log_denied` 被静默跳过。
7. **「无需改查询」是错的**（§5.1）：`insert_connection_logs` / `recent_connection_logs` 都是
   显式列清单，`FromRow` 缺列直接报错；并且 `stage` / `tunnel_id` 必须能下推。
8. **文件清单补齐**（§6）：`udp.rs`（字面量）、`store/tests.rs`（fixture）、`allocator.rs`
   （`NewTunnel`）、`store.rs`（`TunnelRow` + 3 处 SELECT）、`tunnel.rs::CtxParts`。
9. **风险数字修正**（§9）：百条隧道「数千行/小时」应为「约 3.6 万行/小时」，并新增
   「拒绝洪水挤占 8192 条连接日志通道」与「数字滞后一个窗口」两行。
   （3.6 万是按当时 10s 窗口算的；第二轮改成 60s 后是 6,000 行/小时，见 §9。）
10. **待拍板加第 4 项**（§7）：`TargetDown` / `TunnelLimit` 是否算「拒绝」。
11. **e2e 与阶段对齐**（§8.2）：隧道三态是阶段 2 的能力。
12. **事实订正**：`RelayError` 落地日期 12-11（不是 12-14）、失败文案带 `（os error 10054）`、
    `admit()` 的日志级别分档、UDP ACL 侧也有 `debug!`、`TunnelExport` 注释里的 v7/v8 不一致。

### 11.2 第二轮（2026-12-14 下午，改方案本身）

1. **窗口 10s → 60s**（§0 / §4.1 / §7 #3 / §9）：与 `DENY_LOG_WINDOW_MS` 同值；风险从
   「2.3 天顶到 200 万行上限」降到「3 天稳态 43 万行」；e2e 不再 flaky，可以从方案里删掉
   `FRL_REJECT_LOG_WINDOW_MS` 这个本来要新造的运行期开关。同时补上一条此前没说清的性质：
   **稀疏拒绝不会被合并**，只有持续洪水才汇总。
2. **国家拒绝不进 `RejectLog`**（§3.4 新增）：复用 `DenyLog` 的既有窗口，`note_country_denied`
   返回 `Option<DenyNote>`。消掉「同一事件两个窗口两套数字」的隐患，并让 UDP 国家拒绝在
   阶段 1 就零成本覆盖（阶段 3 只剩 UDP ACL）。
3. **`RejectKey` 改成 `Copy` 枚举**（§4.2）：第一轮的 `(String, String)` 会在每个被拒连接上
   分配一次字符串，被扫时是万级次/秒；且 `HashMap::get` 要先构造 key 才能查。改成按语义值
   派生 `Hash`，`Net` 加 `Hash`。
4. **`AclVerdict` 必须 `Copy`**（§3.1 约束 2）：第一轮把「带 `String` 更省事」列为选项是错的，
   会让 `Gate` 丢 `Copy` 并连锁改动所有按值使用处；明确选 `hit: Net` 并在写库时才 `Display`。
5. **基数上限 64 → 8**（§4.3）：`RejectLog` 只管 ACL 后，key 空间本来就只有 4 种形态；
   一条连接只命中一条 deny 规则，8 已远超实际。
6. **查询下推移到阶段 1**（§5.1 / §6）：第一轮把它放在阶段 2，与自己「不下推就看不到正常
   记录」的论证矛盾，「阶段 1 可独立上线」因此不成立。
7. **「结果」筛选拆成两个维度**（§5.1 / §5.3）：`stage` 与 `errors` 是两件事，
   只加 `stage` 时「失败」仍会被 200 条截断。给出四态到参数的映射表。
8. **`RejectLog` 要存 `setting` 与 `enabled` 两份**（§4.4）：只用合成值无法判断「DB 字段变了没」，
   要么每轮 reconcile 都记快照，要么改了永不生效。同时点出 SNI 那条容易漏的对齐点。
9. **拒绝记录必须带 `client_id`**（§2.4）：第一轮的记录形态表漏了这一列，落地后日志页
   「客户端」列会全是 0。
10. **`check()` 必须先 `normalize(peer)`**（§3.3）：这是 `acl.rs` 的历史 bug 修复点，
    重构时最容易漏，漏了双栈监听下 v4 规则重新开始漏判。
11. **新增 §1.4：`RateLimit` 是唯一没节流的拒绝分支**（`warn!` 逐连接），列为 §7 #5 单独拍板。
12. **事实与清单订正**：`store/tests.rs` 的 `TunnelSpec` 是 **8 处**、`TunnelPatch` 是 **8 处**
    （第一轮写的 7 / 4 偏低）；`recent_connection_logs(10)` 有 **4 处**调用要跟着改签名；
    `udp.rs` 的字面量在 `finish_session` 而不是不存在的 `forward`；`store/tunnels.rs` 的函数叫
    `tunnels_for_client`（不是 `tunnels_of_client`）；`SETTING_KEYS` 是定长数组，长度也要改；
    审计 detail 要带 `log_denied`；`stage` 过滤非法值返回 422。

## 12. 实施记录（2026-12-14，阶段 1 + 2 内核）

### 12.1 实际改动

| 文件 | 落点 |
| --- | --- |
| `migrations/0003_denied_conn_logs.sql` | `tunnels.log_denied`（默认 `-1`）+ `connection_logs.stage`（默认 `'conn'`）；`stage` 不建索引，注释里写明取舍依据 |
| `crates/server/src/acl.rs` | `Net` 降 `pub(crate)`、加 `Display` / `Eq` / `Hash`、**`parse` 时清主机位**；`AclVerdict`（`Copy`）；`Acl::check()` 先 `normalize(peer)` |
| `crates/server/src/tunnel/reject.rs`（新增） | `RejectKey`（`Copy` 枚举）、`RejectLog`（`setting` + `enabled` + `windows` + `other_noted`）、`WINDOW_MS = 60_000`、`MAX_KEYS = 8`、`align()` |
| `crates/server/src/tunnel/policy.rs` | `acl_verdict()`（`permits()` 转发到它）；`note_country_denied` 返回 `Option<DenyNote>`；私有 `DenyNote` 枚举改名 `DenyEvent` 给结构体让位 |
| `crates/server/src/tunnel/tcp.rs` | `Gate::Acl(AclVerdict)`；`admit()` 两条拒绝归因分支；`denied_entry()`；`RateLimit` 的 `warn!` 降 `debug!` |
| `crates/server/src/tunnel.rs` | `Running` / `CtxParts` / `TunnelCtx` 加 `reject_log`；`reconcile()` 只读一次全局开关，三处对齐（已在监听 / 新建 / SNI 已存在） |
| `crates/server/src/tunnel/sni.rs` | `reconcile_sni` 接收 `denied_global`，路由条目构造与「已存在」分支都带上它 |
| `crates/server/src/udp.rs` | `UdpCtx.reject_log`；Geo 分支落库；`finish_session` 的字面量补 `stage` |
| `crates/server/src/store.rs` | `STAGE_CONN` / `STAGE_DENIED`；`ConnLogEntry.stage: &'static str` + `ConnLogEntry::denied()`；`ConnLogRow.stage`；`TunnelRow.log_denied`；`TunnelExport.log_denied`（自定义 default `-1`） |
| `crates/server/src/store/logs.rs` | INSERT 补列；`recent_connection_logs(limit, ConnLogFilter)`——一条 SQL、三个「参数为空即不过滤」的 WHERE |
| `crates/server/src/store/settings.rs` | `SETTING_KEYS` 13 → 14（数组长度同时改）+ `validate_setting_value` 只认 `0`/`1` |
| `crates/server/src/store/tunnels.rs` | 3 处 `SELECT` 补列、INSERT 补列；`TunnelPatch.log_denied`；`check_log_denied()`；`set_tunnel_log_denied()`；尾部两组独立 UPDATE 顺序写（修掉提前 `return`） |
| `crates/server/src/store/bundle.rs` | `version` 8 → 9；新增 `TunnelExportRow`（15 → 16 列后元组的 `FromRow` 到上限，且逐位解构读不出列名）；导入侧 `clamp(-1, 1)` |
| `crates/server/src/allocator.rs` | `NewTunnel.log_denied` → `TunnelSpec` |
| `crates/server/src/admin/{logs,settings,tunnels}.rs` | `LogQuery` 三字段 + `stage` 非法 422；`patch_settings` 命中开关时 `notify_as`；`CreateTunnel.log_denied`、`update_tunnel` 解析、`tunnel_json`、两处审计 detail |
| `crates/server/src/commands/setting.rs` | `frl setting set log_denied_connections` 输出「最迟 15s 生效」（CLI 唤不醒服务端 supervisor） |
| `tests/e2e/guard-e2e.sh` | 新增第 5 段：开关打开 → `deny_cidrs=127.0.0.1/32` → 连 5 次 → `?stage=denied` 恰好 1 行、含 CIDR、字节 0、`client_id` 非 0；再用「不加过滤有、加 `stage=conn&errors=false` 变空 items」这组对照证明过滤下推 |

`store/tests.rs` 的字面量改造前是 `ConnLogEntry` 4 处、`TunnelSpec` 8 处、`TunnelPatch`
8 处，加上本册新增用例后为 **6 / 9 / 10 处**；`crates/server/src/tests.rs` 的 `TunnelSpec`
**2 处**（设计稿清单漏了这两处）也已同步。`connlog.rs` 的测试辅助补 `stage`。

### 12.2 实现期与设计稿不同的五个决定

1. **`RejectKey::of_acl(verdict)` 返回 `Option<Self>`**：`AclVerdict::Allow` 映射成 `None`。
   `Gate::Acl` 只在拒绝时构造，所以 `None` 分支实际走不到；写成 `Option` 是让「放行的判定
   不该进节流器」在类型上成立，而不是在 `Other` 里塞一个永远不会出现的键。
2. **查询过滤收成一个 `ConnLogFilter` 结构体**，而不是三个裸 `Option` 参数：
   4 处测试调用写成 `recent_connection_logs(10, ConnLogFilter::default())` 比
   `(10, None, None, None)` 能读懂，且 SQL 里只有一条语句（重复绑定，不用编号参数）。
3. **`Acl::permits` 降为 `#[cfg(test)]`**：生产路径统一走 `check()`，`permits` 只剩用例
   在用（`bin` crate 里 `pub` 不等于「有人用」，留着会 `dead_code` 挡住门禁）。
   10 个既有用例逐字未改——它们钉的正是这条语义。
4. **拒绝记录用 `ConnLogEntry::denied(...)` 统一构造**（TCP / UDP 共用），避免两处各抄
   一遍「字节 0 + 起止同时刻 + client_id」。
5. **`Net::parse` 顺带把主机位清零**（实现后复审补的，见 §12.6）。`10.9.1.2/16` 与
   `10.9.0.0/16` 从此是同一个值：`Display` 给出配置里那份写法，`Hash` / `Eq` 也把它并成
   一个 `RejectKey`。不清零时，拒绝记录会写「命中 `10.9.1.2/16`」而运维按 `10.9.0.0/16`
   去搜；同一规则的两种写法还会各占一个 60s 窗口、记成两行。

另：`store/bundle.rs` 的导出查询从 15 元组换成 `TunnelExportRow`。这不是风格偏好——
加到第 16 列时元组的 `FromRow` 已经到实现上限，且逐位解构看不出哪一位是哪一列。

### 12.3 未做的部分（各自需要单独动）

> 2026-12-14 晚更新：本节所列三项均已落地（见 §12.7），此节保留作历史记录。

- **UI**：16 册正在把管理面改成 SDUI，本册 §5.3 的四处界面改动（拒绝标签、四态筛选、
  隧道的三态下拉、设置页开关）等它落地后按新结构再做。**当前后端已经能给全 UI 需要的字段**：
  `/api/tunnels` 的 `log_denied`、`/api/logs/connections` 的 `stage` 与三个过滤参数、
  `/api/settings` 的 `log_denied_connections`。
- **阶段 3（UDP ACL）**：UDP 的 ACL 判定本身早已存在（`udp::run` 里逐包 `permits()`，
  复审 R2 补的），缺的只有「拒绝后落一行」。真正的障碍不是口径——`RejectLog` 就是
  「窗口首条立即写」，可以直接用——而是**成本**：UDP 拒绝率能到万级 pps，而 `note()`
  每个包都要进一次 `StdMutex` + `HashMap` 查找，那才是要改的地方（先做无锁计数、
  窗口到点再落库）。UDP 的**国家**拒绝已经覆盖（复用 `note_country_denied` 的窗口）。
- **`TargetDown` / `TunnelLimit` 入表**（§7 #4 的备选）：按结论不记。真要做得单独加，
  否则默认打开时一条目标全挂就能把日志页刷满。

### 12.4 验证

- 单测新增 12 个：`acl` 2（规则归因、`Display` 归一化）、`reject` 6（关闭零写入、首条立即写
  与跨窗口次数、稀疏不合并、不同键互不影响、基数溢出归 `Other` 且提示只一次、`align`
  只在字段变化时报 true）、`policy` 1（`DenyNote` 文案）、`settings` 1（只认 0/1）、
  `store` 2（三态写入 + 同请求双字段 + 导出；`stage` / `tunnel_id` / `errors` 三过滤单独与组合）。
  复审又补 1 个（`acl::equivalent_spellings_are_the_same_net`），共 13 个。
- 门禁：`cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test --all`
  → **343 passed / 6 ignored，0 告警**（基线 316/6；本册贡献 13 个，其余来自并行的 UI 改造）。
  复审时 `cargo fmt --check` 唯一失败点是并行的 `admin/login.rs`（CSRF 改动），**未动它**。
- `tests/e2e/guard-e2e.sh` 的第 5 段**已写但未运行**：它要起服务端 / 客户端 / echo 三个
  常驻进程，按项目约定先问过再跑。

### 12.5 一个仍然存在的口径问题（留给 UI）

同一事件有两个数字：`frl_tunnel_dropped_reason_total` 是**次数**，拒绝记录是**窗口数**
（60s 一行）。界面文案必须写清「一行 = 一个窗口，行内次数是上一窗口的合并数」，
否则「指标说 500、日志说 8 条」会被当成 bug。

### 12.6 实现后的复审修订（同日第二轮）

用户要求「重新审查下」。逐个读了 `acl.rs` / `tunnel/{reject,policy,tcp,sni}.rs` /
`tunnel.rs` / `udp.rs` / `store{,/logs,/settings,/tunnels,/bundle}.rs` / `admin/{logs,settings,tunnels}.rs`
/ `confighub.rs` / `0003` 迁移 / e2e 脚本后，改掉 4 处、记录 4 处。

**改掉的（都是实现时引入的）**

| # | 问题 | 修法 |
| --- | --- | --- |
| 1 | `Net::parse` 不清主机位：`10.9.1.2/16` 的 `Display` 就是 `10.9.1.2/16`，而这个字符串会写进 `connection_logs.error`；运维拿它去配置里搜不到（配置写的是 `10.9.0.0/16`），同一规则的两种写法还会成为两个 `RejectKey`、各占一个 60s 窗口 | `parse` 里按 prefix 清零主机位（新增 `net_mask` / `clear_host_bits`，`matches_bits` 复用同一份掩码）；补用例 `equivalent_spellings_are_the_same_net` |
| 2 | `admin/settings.rs` 的注释说「设置变更同样落配置快照」，但 `reconcile` 只在 `changed \|\| sni_changed` 时 `broadcast`，全局开关翻转不改变任何隧道字段 → **不落快照**，注释在说谎 | 注释改成实话：本开关不进客户端快照，`notify_as` 只为「本轮恰好还有别的变更」时快照记对人 |
| 3 | `store/bundle.rs` 导入侧注释写「越界按跟随全局落库」，而 `clamp(-1, 1)` 对 `5` 给的是 `1`（强制记录） | 注释改成「夹到最近的合法值（负数 → -1，正数 → 1）」 |
| 4 | e2e 用 `*"$DENY_ID"*` 判断「正常视图里没有 t-deny」——`DENY_ID` 是纯数字，任何含该数字的字段都会命中；而 `tunnel_id` 已把它筛成空数组，断言**永远通过、什么也没证明** | 改成对照实验：不加 `stage` 时能看到这条 denied 记录，加 `stage=conn&errors=false` 后 `items` 必须为空 |

**记录的（不改，但写清依据）**

1. **UDP ACL 不落库的真正障碍是成本，不是口径**（§12.3 已改写）：`RejectLog` 可以直接
   复用，但 `note()` 每包要进一次 `Mutex` + `HashMap`，万级 pps 下不可接受。
2. **`RejectKey::Other` 承担两种语义**（溢出 / 将来新增的闸门）。目前只有 ACL 用，
   走不到第二种；若将来把「目标不可用」也接进来，`text()` 里「命中规则过多」那句会误报，
   届时按 key 细分。
3. **`RejectLog::note` 的 `now_ms()` 在开关关闭时也会求值**——只在被 ACL 拒绝时发生，
   且 `SystemTime::now()` 是几十纳秒，不值得为它加一次分支。
4. **`Net` 的规范化只在 `parse` 做一次**：`Display` 因此天然输出规范写法，热路径
   （`contains`）不用每次清位。

**顺带核对过、确认无问题的**

- 三处对齐齐全（`reconcile` 已在监听 / 新建、`reconcile_sni` 已存在 / 新建），
  `structural` 只触发 `broadcast`，**不会重建 SNI listener**（listener 只在端口集合变化时动）。
- `store/logs.rs` 的三个 `? IS NULL OR ...` 在 SQLite 下语义正确（`Some(false)` 绑成 0，
  `(error IS NOT NULL) = 0` 命中「无错误」），已有用例覆盖。
- `patch_tunnel` 尾部的两组顺序写 + 预检齐全：越界 `log_denied` 在**任何一条 UPDATE 之前**
  就 422，不会留下半更新。
- `TunnelExport.log_denied` 的自定义 default `-1` 与 `max_conns` 的裸 default `0` 各自正确
  （前者语义中性值是「跟随」，后者是「不限」）。

### 12.7 实施记录（2026-12-14 晚：UI 四处 + 阶段 3 + e2e 全程跑通）

16 册 SDUI（P0/P1/P2）已落地，本册剩余三块按新结构收尾。

**UI（§5.3 的 SDUI 版）**

| 文件 | 落点 |
| --- | --- |
| `admin/ui/pages/logs.rs` | 四态筛选 radio（默认「正常」）+ 节流口径提示；source 的 URL 是表达式（`logFilterQuery(logFilter)`），`reloadOn: logFilter` 让改选立刻带着 `stage`/`errors` 参数重取——筛选下推给 SQL，不在前端 200 条里捞 |
| `crates/server/src/ui/shell.html` | `logFilterQuery()` helper：四态 → 参数的映射（正常/失败 = `stage=conn&errors=<bool>`，拒绝 = `stage=denied`，全部 = 不带参数） |
| `admin/ui/pages/tunnels.rs` | 行操作加「连接」抽屉（`?tunnel_id=${record.id}&limit=200`，**不带 stage**；结果列 chip + 完整原因副行）；新建与编辑表单各加 `log_denied` 三态下拉（跟随全局 `-1` / 记录 `1` / 不记录 `0`，值是数字，PATCH 按 i64 校验） |
| `admin/ui/pages/settings.rs` | 「日志与 UDP」卡加 `log_denied_connections` select（字符串 `"0"`/`"1"`，与 `tunnel_schedule_enabled` 同型；提示写明节流口径） |

实现要点：Budding 的 `select`/`radio` `change` 事件载荷 `{ value, item }` 展开进动作作用域，
`setValue` 写页面数据域后，`reloadOn` 盯着这个键重取 source——这是 SDUI 里「服务端筛选」的
正规写法，与旧页的「先取 200 条再前端筛」不同。

**阶段 3（UDP ACL）——与设计稿的一个偏差**

设计稿写的是「每规则 `AtomicU64` 计数 + **10s 巡检落库**」（§12.3），实现改成了
**无锁计数槽 + 窗口首条立即落库**（无巡检任务）：

- `tunnel/reject.rs` 新增 `UdpSlot`（固定 9 槽 = 8 个普通键 + 末位槽专留给 `Other`）与
  `RejectLog::note_udp()`。键（形态 + 前缀长 + 16 字节地址）全部编码成原子量，命中已有槽
  且窗口未过期时只做 `pending.fetch_add`，全程无锁；
- 窗口过期的**第一个**包用 CAS 抢 `end`（唯一裁决字）拿到写行权——落库语义与 TCP 完全一致
  （首条立即写、行内次数是上一窗口合并数、文案共用 `RejectKey::text`），窗口推进由被拒包
  自己驱动，拒绝停止后最后一个窗口的计数留在内存里（§9 既有口径）；
- 不做巡检的理由：巡检形态要另存 peer、另起「本窗口 N 次」的文案（与 §2.4 钉死的口径冲突），
  还要多一个刷库入口；CAS 方案没有这些，代价只是「窗口边界处并发的一个包可能提前一个窗口
  上报计数」——单包级别的口径差，可接受；
- 不做偷槽/淘汰：偷一个活跃窗口的槽会继承它的窗口边界，把别的规则的计数挪进错误的键里。
  槽满且 Other 已占用时放弃这一条（宁可少记一行，也不记错）；
- `Net` 新增 `octets_and_prefix()`（`pub(crate)`）供槽位编码；`SourcePolicy::permits()` 因
  TCP/UDP 均已改走 `acl_verdict()` 而删除（与 §12.2-3 删 `Acl::permits` 同一先例）；
- `udp.rs` 的 ACL 分支改为**一次判定两用**：`acl_verdict` 同时供放行判断与拒绝归因，
  不为文案再进一次 policy 的 Mutex。

**e2e**

- `guard-e2e.sh` 第 5 段首次实际运行，暴露脚本自身一个隐患：`COUNT=$(… | grep -o … | wc -l …)`
  在 `set -euo pipefail` 下，`grep` 无匹配使管道返回 1，赋值语句直接触发 `set -e` 退出
  （失败无 `FAIL-` 消息，只有失败现场横幅）。修法是给 grep 补 `|| true`（§12.4 里
  「已写但未运行」的原因正在于此）；
- 修复后 `guard-e2e.sh` **全程通过**（EXIT=0）：第 5 段断言全中——5 次连接恰好 1 行
  `stage=denied`、文案含 `127.0.0.1/32`、字节 0、`client_id` 非 0、`stage=conn&errors=false`
  视图为空 items。失败现场目录已清理。

**验证**

- 新增单测 7 个：`reject` UDP 侧 6（关闭零写入、首条立即写与跨窗口次数、稀疏不合并、
  槽位互不影响、溢出归 `Other` 且提示只一次、等价写法共槽）+ 页面 schema 3 个
  （logs 筛选与 source、tunnels 连接抽屉与 `log_denied` 下拉、settings 开关默认关）。
- 全量门禁：`cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings &&
  cargo test --all` → **395 passed / 6 ignored，0 告警**（上一记录 343/6）。

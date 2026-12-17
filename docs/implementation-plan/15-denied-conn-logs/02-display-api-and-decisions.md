# 可观测性设计 · 拒绝连接入表（全局 + 隧道两级开关） · 分册二：展示、实施顺序与决策（§5–§11）

> 所属索引：[15-denied-conn-logs.md](../15-denied-conn-logs.md)（本分册收录 §5–§11）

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


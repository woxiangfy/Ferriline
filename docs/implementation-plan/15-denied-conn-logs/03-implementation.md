# 可观测性设计 · 拒绝连接入表（全局 + 隧道两级开关） · 分册三：实施记录（§12）

> 所属索引：[15-denied-conn-logs.md](../15-denied-conn-logs.md)（本分册收录 §12）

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
| `crates/server/src/store/tunnels.rs` | 3 处 `SELECT` 补列、INSERT 补列；`TunnelPatch.log_denied`；`check_log_denied()`（原独立 `set_tunnel_log_denied` 与尾部顺序写已于 2026-12-30 收敛为 `patch_tunnel` 单事务单条 UPDATE） |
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
| `admin/ui/pages/logs.rs` | 筛选全部在表头弹窗（四态结果 + 搜索）；页头不再放节流口径长提示（2026-12-18 移除，口径见本文与设置页字段 hint），工具栏只留「刷新 · 导出 CSV」（统计摘要 2026-12-19 移除）；source 的 URL 是表达式，筛选下推给 SQL，不在前端 200 条里捞 |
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

# 第四梯队设计 · 全局来源国家黑白名单（global + per-tunnel 两级）

> 状态：**已实施（2026-12-13，v3 补日志与写入顺序）**。不改 wire、不加迁移、不升 `PROTO_VER`。
>
> 落地位置：`geo.rs`（`CountrySet` / `Class` / `CompiledRule` / `compose` / `GeoStore::classify`）、
> `security.rs`（`GlobalGeo` 代际持有者 + `Settings/Patch` 两字段）、`tunnel/policy.rs`
> （合成缓存、`country_gate`、`note_country_denied` 节流日志）、`tcp.rs::gate`、`udp.rs`、
> 管理面 `PATCH /api/security`（归一化 + 库校验 + 冲突告警）、`geoip status`、安全策略页 UI。
>
> 前置阅读：[11-geo-ip-acl.md](11-geo-ip-acl.md)（per-tunnel 已实施）、
> [05-security.md](05-security.md) §8.12（执行顺序与规则优先级）。
>
> 现有实现：`crates/server/src/geo.rs`（库/索引/判定）、`tunnel/policy.rs`（`SourcePolicy`）、
> 执行点 `tunnel/tcp.rs::gate` 与 `udp.rs` 收包路径。
>
> v1 的硬错误（快路径绕过代际、校验塞进 `Settings::validate`、会话 memo 只覆盖被放行流量等）
> 已在 §14 逐条列出并修正，评审时按 §14 对照。

## 0. 结论

1. **配置位置**：安全策略（`settings.security`）新增 `allow_countries` / `deny_countries`
   两个字符串字段，写法与隧道**完全一致**（逗号分隔 ISO 3166-1 alpha-2、小写归一、`deny` 优先、
   两侧都空 = 不启用）。管理面「安全策略」页统一编辑，不新增迁移。
2. **两级关系是 AND，不是覆盖**：全局是**下限**，隧道只能**收窄**，永远不能放宽。
   合成规则 = `deny` **并集** + `allow` **交集**（任一侧为空则取另一侧）。
3. **国家只分类一次**：`classify(ip)` 查一次库，全局与隧道规则共享同一结论；
   两条规则在配置变更时各自编译成 676 位比特集，热路径只剩位测试。
4. **热路径不含锁、不含分配、不含字符串比较**：`代际比对`（1 次 relaxed 读）→
   `open 快路径`（1 次 relaxed 读）→ `classify` → 1～2 次位测试。
   两级都空时前两步就走完，等价今天的「规则为空直接放行」，代价是两次原子读。
5. **不变式（v1 的坑）**：必须先比对代际、再读 `open`；否则「先两级都空、后配全局」时
   快路径会把全局配置直接跳过——配置看着生效、实际不拦。
6. 行为兼容：两字段默认空 → 现有部署行为**逐字不变**，不迁移存量隧道。
7. **被拦就要留痕**：国家拒绝首条 `warn`（含来源、国家、`scope`、原因），其后同隧道
   每 60s 一条 `info` 汇总（带被合并条数）；指标按全局/隧道归因。不逐条打——那是日志放大器，
   详见 §8。

## 1. 现状与缺口

### 1.1 现有链条（per-tunnel）

| 环节 | 位置 | 现状 |
| --- | --- | --- |
| 规则解析 | `geo::CountryRule::parse` | 失败 → `deny_all`（fail-closed） |
| 规则持有 | `SourcePolicy.countries`（`std::sync::Mutex`） | 每次判定取锁 |
| 库查询 | `GeoStore::lookup` | 每次判定 `RwLock` 读 + `Arc<GeoIndex>` 克隆 + 二分 |
| 名单命中 | `rule.allow.contains(&country)` | `Vec<Country>` 线性扫描（≤250） |
| 执行点 | `tcp::gate`（TCP/SNI）、`udp::run` 收包 | TCP 每连接一次；UDP **每包一次** |
| 计数 | `DropReason::Geo` + `frl_geo_denied_total` | 单一 `geo` 原因，不区分层级 |

### 1.2 缺口

| 级别 | 问题 | 影响 |
| --- | --- | --- |
| P1 | 只有 per-tunnel | 几十上百条隧道要逐个填；**新建隧道默认不限**，漏配即合规缺口 |
| P2 | 无法表达「整机只对中国大陆开放」 | 同一份名单重复 N 次，改一次改 N 处 |
| P2 | 单次判定成本偏高 | 1 个 `Mutex` + 1 个 `RwLock` + `Arc` 克隆 + ≤250 次逐元素比较；UDP 每包都付 |
| P3 | 两级若各判一次 | 同一次分类查两遍库，正是「每次都要重新算国家」的陷阱 |
| P3 | 无层级归因 | 只有 `geo` 一个原因，分不清「全局拦的」还是「隧道拦的」 |

## 2. 目标 / 非目标

**目标**

- 全局国家黑白名单，覆盖 TCP / SNI / UDP / 本机归属隧道，一处配置对所有隧道生效。
- 与隧道同构：同语法、同合法性校验、同 fail-closed 兜底、同热生效范围。
- 任一侧变更只重编译、不重建监听；热路径无分配、无字符串比较、无常规加锁。
- 语义可穷举：4×4 组合矩阵逐格钉住。

**非目标**

- 接入面 Geo（`bridge` accept / `Hello`）、管理面 Geo、单客户端 Geo。
- 城市 / ASN / 风险评分；PROXY protocol / CDN 真实来源 IP。
- 全局「观察模式（只记不拦）」——列为可选扩展（§6.7），不进 MVP。
- 把全局名单物化进每条隧道行（否决，§12）。

## 3. 数据模型

### 3.1 存哪里

`settings` 表的 `security` 键（JSON）加两个字段，与其余安全策略同源：

```json
{ "preset": "balanced", "max_streams_per_client": 256,
  "allow_countries": "CN,HK", "deny_countries": "RU,KP" }
```

- 走 `security::Patch` / `Settings` / `security_overrides!`，自动获得 `SECURITY_KEYS` 白名单、
  `apply_to` / `merge_from` / `clear`（`reset` 恢复继承）、审计与 `settings` 原样导出。
- **不进** `store::SETTING_KEYS`（那是站点参数，`frl setting set` 可改），写入点只留一个。
- 不新增 DB 列、不新增迁移：k/v 的 `security` 值本来就是 JSON。

### 3.2 归一与校验（v1 在这里踩了坑）

分三段，**不塞进 `Settings::validate()`**：

| 时机 | 做什么 | 失败语义 |
| --- | --- | --- |
| 写入（`patch_security`） | `geo::normalize_list`：去空白/大写/去重/≤250/逐项 ISO 校验；对**合并后**的值做，不只对本次提交 | `422`，不落库 |
| 加载（`load_from_db`） | 只跑原有数值范围校验，**不解析国家码** | 数值越界仍整体回落基线（已知 P3，不动） |
| 运行（`GlobalGeo` 编译） | `CountryRule::parse` | `deny_all` + `error!`（fail-closed） |

理由：`Settings::validate()` 失败会让 `load_from_db` **整体回落到预设基线**
（`05-security.md` §8.12.7 的已知 P3）。把全局名单塞进它会得到最坏的失效方向——
手改库的一个错码，让全局名单连同其它已收紧字段一起被静默清空，等于**自动放宽**。
放进运行期编译则只影响这一项，且方向是拒绝。

`check_strict_tightening` **不涉入**：预设是容量/限流口径，国家名单是来源口径；
耦合会出现「切 strict 被一条与预设无关的字段挡住」，也无法在无库环境升起 strict。
三个预设基线一律空字符串。

### 3.3 快照、导出与回滚

- `config export` 是 `SELECT key, value FROM settings` 原样导出，两个新字段自然带上；
  v7 文件缺字段 → serde default 空串 → 等价未启用，**无需升 `BUNDLE_VERSION`**。
- **回滚/导入必须重载运行时策略**：`admin/snapshots.rs::rollback` 现在只
  `state.tunnels.notify_as(...)`，不碰 `Security`。`settings.security` 在库里变了、
  进程内 `Loaded` 还是旧的——全局名单会「回滚了但没生效」。P1 顺手补
  `state.security.reload(&state.store)`（同时修掉既有「安全策略回滚不生效」的缺口）。
- `config import` 走独立进程（CLI），服务端仍需重启或一次策略 PATCH 才重载，文档写清。
- 审计：`security.update` 的 detail 现在只记 `max_streams_per_client` / `fail_threshold` /
  `decoy`，补上两个国家字段。

## 4. 判定语义

### 4.1 单条规则（与现状等价）

```
classify(ip) -> Country(c) | Local | Unknown
```

| 类别 | 判定 |
| --- | --- |
| `Country(c)` | deny 命中 → 拒；allow 空 → 放；否则 allow 命中 → 放，否则拒 |
| `Local`（私网/回环/链路本地/CGNAT/ULA 且库中无记录） | 恒放（deny 打不到，allow 也不拦） |
| `Unknown`（公网且库中无记录） | allow 空 → 放；否则拒 |

`Local` 只在「查表为空」时成立；库若显式覆盖私网段（e2e 夹具 `127.0.0.0/8 → XK`），
按 `Country` 判，与今天一致。

### 4.2 两级合成（AND）

| 项 | 合成 |
| --- | --- |
| `deny` | `deny_global ∪ deny_tunnel`（任一命中即拒） |
| `allow` | 两侧都非空 → 交集；一侧空 → 取另一侧；都空 → 空 |
| `open` | 两侧都 open |
| `deny_all` | 任一侧 `deny_all` |

结论：**隧道只能收窄，不能放宽**。全局 allow = `CN` 时任何隧道都不能允许 `US`；
全局 deny = `RU` 时隧道即使 allow `RU` 也不生效。

等价性：对任意 `ip`，`compose(G,T).decide(classify(ip))` ≡ `G.decide(..) && T.decide(..)`，
用穷举 + 随机采样钉住（§10）。

### 4.3 4×4 组合矩阵

行 = 全局，列 = 隧道；「空」= 两列都空。

| 全局 \ 隧道 | 空 | 仅 deny | 仅 allow | allow + deny |
| --- | --- | --- | --- | --- |
| **空** | 全放行（零成本，等价今天） | 隧道 deny | 隧道 allow | 隧道两者 |
| **仅 deny** | 全局 deny | deny 并集 | 全局 deny + 隧道 allow（未知公网被 allow 拒） | deny 并集 + 隧道 allow |
| **仅 allow** | 全局 allow | 全局 allow + 隧道 deny | **allow 交集**（可能为空 → 全拒） | allow 交集 + deny 并集 |
| **allow + deny** | 全局两者 | 全局两者 + 隧道 deny | 全局两者 + 隧道 allow（交集） | 两侧全部合并 |

唯一要「人看一眼」的格子是 **allow ∩ allow = ∅**（全局 `CN`、隧道 `US`）：
合成结果 `allow = ∅`，此时**不能**退化成 `open`，必须仍全拒。
实现用 `allow_empty: bool` 区分「两侧都空」与「交集为空」，并用断言覆盖。

### 4.4 逐场景结论

| # | 场景 | 结果 |
| --- | --- | --- |
| 1 | 全局空 + 隧道空 | 完全等价今天：两次原子读后放行，不查表 |
| 2 | 全局空 + 隧道有 | 与 11 号文档语义逐字一致（回归基线） |
| 3 | 全局有 + 隧道空 | 隧道「继承全局」；UI 从「不限」改为「继承全局（当前：仅允许 CN）」 |
| 4 | 全局有 + 隧道有 | AND；隧道只能更严 |
| 5 | 全局 allow `CN` + 隧道 allow `US` | 该隧道全拒；写入返回 warning，不阻断（§9.3） |
| 6 | 全局 deny `RU` + 隧道 allow `CN` | RU 仍拒（deny 并集），CN 通过 |
| 7 | 私网来源同上 | 两级都放行，本地访问不误伤 |
| 8 | 未知公网 + 任一侧 allow 非空 | 拒（AND 下两侧一致） |
| 9 | 全局配置了但库没加载 | 启动失败；运行期写入 422 |
| 10 | 运行期改全局 | 新 TCP 连接、UDP 下一包生效；存量 TCP 不重判（与隧道规则同语义） |
| 11 | SNI 共享端口 | 命中隧道 + 全局，仍只经 `tcp::admit` 单入口 |
| 12 | 本机归属（`kind=local`）隧道 | 同样受全局约束（`gate` 单入口） |
| 13 | 管理面 / 接入面 | 不受影响（本次只做数据面） |
| 14 | 从 v7 快照导入/回滚 | 缺字段 = 未启用；回滚后需重载策略（§3.3 已修） |
| 15 | 全局 allow 非空 + 只放了 v4 库 | **所有 IPv6 访客按未知公网拒绝**；`frl geoip status` 与 UI 需在 `v6_rows=0` 时告警（§13） |

## 5. 执行点与顺序

`05-security.md` §8.12.4 第 3 步从「隧道国家名单」升级为「全局 + 隧道国家名单（一次判定）」：

```
长度/格式(UDP) → 隧道 CIDR → 国家（全局 ∧ 隧道，一次分类） → 目标健康 → accept 限速 → 配额
```

- 单入口不变：TCP/SNI 走 `tunnel::admit → gate`；UDP 走收包路径同一套判定。
- `DropReason` 不扩枚举（仍是 `Geo`），避免 UI 文案、`COUNT`/`ALL`、指标标签连锁改动；
  「谁拦的」用指标维度表达（§8），由拒绝路径的归属逻辑产出。
- 一次连接仍只记一个主原因：国家判定整体是一道闸门。

## 6. 性能设计

### 6.1 代价模型

| 路径 | 现状 | 目标 | 频率 |
| --- | --- | --- | --- |
| 未启用（两级都空） | 1 次 `Mutex` + 规则 `open` 判定 | **2 次 relaxed 原子读** | 每连接/每包 |
| 已启用，TCP 新连接 | `Mutex` + `RwLock` + `Arc` 克隆 + 二分 + ≤250 次比较 | 2 次原子读 + 1 次 `RwLock` 读 + 二分 + 1～2 次位测试 | 每连接（受 accept 限速） |
| 已启用，UDP 每包 | 同上，**每包** | 2 次原子读 + 1 次 `RwLock` 读 + 二分 + 位测试 | 每包 |
| 全局名单变更 | — | 递增代际 + 每条隧道惰性重编译（11×u64 位运算） | 人工操作 |

「2 次原子读」相对「1 次 `Mutex`」已是净收益；`open` 快路径不能省掉代际比对（§0.5 的不变式）。

### 6.2 规则编译成比特集

国家码是两位大写 ASCII，`index = (b0-'A')*26 + (b1-'A')`（0..=675），
`CountrySet([u64; 11])`（704 位）：

```rust
struct CompiledRule { allow: CountrySet, deny: CountrySet,
                      allow_empty: bool, open: bool, deny_all: bool }
```

- `decide` = 1 次 deny 位测试 + 1 次 allow 位测试，取代 ≤250 次逐元素比较。
- 编译在写入 / 重载 / 规则重建时做，热路径只读。
- 合成是位运算：`deny = d1 | d2`、`allow = a1 & a2`，栈上完成，无分配。

### 6.3 一次分类，两级判定

```
class = geo.classify(ip)         // 唯一一次查库
composed.decide(class)           // 或 G.decide && T.decide
```

**不做**「全局判一次、隧道再判一次且各查一次库」——那会把库查询翻倍，正是要消除的浪费。
位测试本身纳秒级，真正贵的是查表，所以「一次分类」是硬要求，「一次 `decide`」只是顺带。

### 6.4 合成缓存与代际（含两条实现不变量）

`Security` 上挂全局规则持有者：

```rust
pub struct GlobalGeo { gen: AtomicU64, rule: RwLock<Arc<CompiledRule>> }  // 每次 reload +1
```

`SourcePolicy` 增三个字段（替换现有 `countries: Mutex<CountryRule>`）：

```rust
own: Arc<CompiledRule>,               // 隧道自身，apply 时重建
effective: RwLock<Arc<CompiledRule>>, // 合成结果
stamp: AtomicU64,                     // 合成时用的全局代际
gate_open: AtomicBool,                // 合成结果是否 open
```

热路径：

```rust
let gen = global.gen();                                       // ① 1 次 relaxed 读
if self.stamp.load(Relaxed) != gen { self.rebuild(global); }  // ② 极少发生
if self.gate_open.load(Relaxed) { return true }               // ③ 必须在 ② 之后
let class = geo.classify(ip);                                 // ④ 唯一一次查表
self.effective().decide(class)                                // ⑤ 归属见 §8
```

**不变量 A（顺序）**：③ 必须在 ② 之后。v1 把 `gate_open` 放在最前面，于是
「两级都空（open=true）→ 管理员配了全局」之后，快路径永远先返回 `true`，
全局规则形同不存在。用例：隧道两级都空 → 写全局 deny → 首个连接必须被拒（§10 R1）。

**不变量 B（重建读取顺序）**：先读 `gen`、再读 `rule`。反过来（先读规则、后读代际）
会把**旧规则钉在新代际上**，此后代际一致、永不纠正。按 A/B 实现，最坏情况只是多重编译一次
（自愈），不会长期陈旧。

- 合成只在代际不一致时做一次，之后每条隧道复用；全局改一次 = N 条隧道各重编译一次。
- 不为每次现算合成（11×u64×3 ≈ 几十 ns）：UDP 高 pps 下没理由每包付。
- 不引入 `arc-swap`：`gate_open` 命中时零锁；真正查表时一次 `RwLock` 读 + `Arc` 克隆
  （几十 ns）相对二分可忽略，不值得为它加运行时依赖。
- `rebuild` 写序必须是 `effective → gate_open → stamp`（`stamp` 最后、用 `Release`）：
  读者以 `stamp == gen` 作为「这份合成结果可用」的唯一判据，`stamp` 之前写的内容都必须
  已经可见。**v2 把 `gate_open` 写在 `stamp` 之后是错的**：读者可能拿到新代际配上旧的
  `open = true`，直接放行一切（§14 R13）。

### 6.5 `GeoStore` 查表去分配

现状每次 `lookup` 除锁外还克隆 `Arc<GeoIndex>`（两次原子增减）。改为读锁内直接二分：

```rust
pub fn classify(&self, ip: IpAddr) -> Class {
    let state = self.state.read().unwrap_or_else(|e| e.into_inner());
    match state.index.as_deref() { Some(idx) => idx.classify(ip), None => /* 未加载 */ }
}
```

读锁在二分期间持有（读者并行，写侧只在热重载那一次），省掉每包两次原子操作。
同时暴露 `GeoStore::generation()`，供热重载后的缓存失效（§6.6 / §10 R5）。

### 6.6 UDP 的「每包查表」怎么处理（v1 方案已修正）

v1 打算在 UDP 会话上挂 `(gen, allowed)` 跳过查表。**复审否掉了**：会话只存在于
「已建立且被放行」的源地址上，而**被拒来源的洪水**（最想省 CPU 的场景）根本没有会话，
每包仍要分类——收益只落在最不缺性能的那一侧，还要多付一次会话表读与写回。

正确形态（**可选，第二阶段，由数据决定是否上**）：**有界 IP → 判定 缓存**，含负结果。

| 项 | 设计 |
| --- | --- |
| 结构 | 每隧道 4 分片 `RwLock<HashMap<IpAddr, bool>>`，容量上限 4096/隧道，满则清该分片 |
| 键 | 规范化 IP（v4-mapped 归一） |
| 失效 | 缓存键必须含 **(规则代际, GeoIndex 代际)**；任一变化整体清空。只认规则代际会在库热重载后沿用旧国家结论（§14 R5） |
| 收益 | 命中 = 1 次读锁 + 1 次哈希；拒绝洪水也不再逐包二分 |
| 门槛 | `udp-bench` 显示「启用全局规则后 pps 下降 > 3%」才上；否则不做 |

主线（P2 必做）只有：比特集 + 单次分类 + 去 `Arc` 克隆 + 代际缓存合成。
按 50 万行库估算，单次分类约 20 次探测、数次 cache miss（百纳秒级）；
10k pps 下约占单核 0.1%～0.4%，100k pps 才值得为缓存加代码。

### 6.7 明确不做 / 可选扩展

| 项 | 结论 | 理由 |
| --- | --- | --- |
| 每连接 `IP → 国家` 缓存（TCP） | 不做 | accept 有 `accept_rate_per_tunnel`，二分相对建连成本可忽略 |
| v4 `/16` 提示表（65536×u32，256 KB） | 可选 P2 | 把二分窗口从 ~30 万行缩到几十行；触发条件：基准 > 300ns/次 |
| 全局「观察模式」（只记不拦） | 可选扩展 | 大范围全局策略需要灰度：`geo_mode: off/observe/enforce` + `frl_geo_global_would_deny_total`。MVP 不做，少一个状态维度 |
| 全局变更主动遍历隧道推送 | 不做 | 惰性重编译 + 代际比对，避免「改配置 = O(隧道数) 锁风暴」 |

### 6.8 基准与验收口径

- 新增 `#[ignore]` 基准（`geo_lookup_bench`）：构造 ~50 万行合成库，跑 100 万次 `classify`，
  打印 `ns/op`；同法测 `compose`。**只作 §6.6 门槛的数据来源，不进 CI 断言**（机器噪声大）。
- 压测：`frl udp-bench` 单隧道 8 会话 / 1 万会话两档，对比改造前后 pps；
  口径：两级都空时 pps 不下降；启用全局 deny 时不低于改造前的启用态。
- 功能断言（进 CI）：规则变更后**第一个**新包/新连接即按新规则判定。

## 7. 写入与失败语义

| 场景 | 行为 |
| --- | --- |
| 启动时全局或任一隧道配了名单，但库缺失/损坏 | 启动失败，报目录与原因（`main.rs::geo_configured` 扩到全局，**用原始字符串判断**，不能用编译结果，否则非法名单时反而不拦） |
| 运行期 `PATCH /api/security` 带国家字段但库未加载 | `422`，不落库，提示放文件后 `frl geoip reload` |
| 运行期重载失败 | 保留上一份可用快照、`frl_geo_load_errors_total` 递增、`error!`，绝不退化成不限制 |
| 全局名单解析失败（手改库） | 全局按 `deny_all` 兜底 + `error`；不影响 `settings` 其余字段（§3.2） |
| 从未成功加载过库但全局 allow 已生效 | 未知公网全拒（fail-closed），私网放行；启动期已拦，此路径仅「启动后库被换坏」 |
| 策略关闭（两列清空） | 立即停止判定；存量 TCP 不断，UDP 下一包起不再判 |
| 回滚 / 导入 | `settings.security` 随快照回写；`admin` 回滚路径补 `security.reload`，CLI 导入需重启（§3.3） |
| 审计 | `security.update` detail 增两个国家字段 |

## 8. 观测（含归属）

| 指标 | 说明 |
| --- | --- |
| `frl_geo_denied_total` | 保留（总量），不破坏既有看板 |
| `frl_geo_global_denied_total`（新） | 被**全局**名单拒绝的次数；与总量之差即隧道名单拦下的 |
| `frl_geo_rule_generation`（新） | 全局规则当前代际，用于确认「改完是否生效」 |
| `frl_geo_gate_open`（新） | 是否有隧道处于「判定开启」状态（0/1） |

**归属怎么来**：合成后的 `decide` 只返回布尔，丢了「谁拦的」。只在**拒绝路径**
（本身低频）上再对全局规则求一次值：

```rust
if !composed.decide(class) {
    if !global.rule().decide(class) { geo_global_denied_inc() }  // 否则只计隧道侧
    return false;
}
```

放行路径仍只有 1 次 `decide`。拒绝洪水下多一次位测试 + 一次原子加，比查表便宜得多。

- 日志：**国家拒绝不再只打 `debug`**（默认级别根本看不到，等于没有记录）。按隧道节流：

  | 情形 | 级别 | 字段 |
  | --- | --- | --- |
  | 该隧道首个（或窗口结束后首个）拒绝 | `warn` | `tunnel_id`、`peer`、`country`（`CN` / `local` / `unknown`）、`scope`（`global` \| `tunnel`）、`cause`（在拒绝名单内 / 不在允许名单内 / 国家未知 / 规则非法） |
  | 窗口内第 N 条 | 不输出 | 只累计 |
  | 满 60s 后下一条 | `info` | 同上字段 + `suppressed`（被合并的条数） |

  实现：`tunnel/policy.rs::DenyLog` — 每包/每连接只做 2 次 `Relaxed` 原子操作，
  到点用一次 CAS 抢占输出权（并发下只打一条），无锁、无分配。
  配置变更仍 `info`；`geo` 丢弃原因与指标不变（一次连接只记一个主原因）。
- `frl geoip status` 追加：全局名单、启用名单的隧道条数；`v6_rows == 0` 且全局 allow 非空时
  输出显式告警（§4.4 #15）。
- `admin/health.rs` 挂住新指标，`dropped_by_reason` 仍只有 `geo` 一格。

## 9. 管理面与 UI

### 9.1 API

- `GET /api/security`：`effective` / `overrides` 自动带两字段。
- `PATCH /api/security`：接受两字段；`reset: ["allow_countries"]` 恢复为空（宏生成的 `clear`）。
- 语义细节：`null` = **不修改**（serde `Option`），清空必须传 `""`。UI 与文档口径一致，
  否则用户会遇到「清空不了」——与 `05-security.md` §8.12.7 已记的同类坑对齐。
- 校验顺序：白名单 → 反序列化 → 归一（对合并后的值）→ 数值校验 → **库可用性**
  （含国家字段时）→ 落库 → `Security::reload`（重建 `GlobalGeo`，代际 +1）→ 审计。
- 已知副作用：`Security::reload` 会清空 fail2ban 状态。改一次国家名单顺手解封所有 IP——
  既有行为，本次不改，写入文档。

### 9.2 UI

- 「安全策略」新增分组「来源与国家」，复用隧道表单的 `ruleEditor("countries")`
  （不限 / 仅允许 / 拒绝 + 快捷国家码 chips），说明：「全局是下限，隧道只能更严；留空不限制」。
- **实现成本要预留**：安全策略页的字段模型是「一字段一键」（`draft` / `overrides` /
  `reset` / `strictConflict` 全按单键写），国家名单是**一对键**。推荐渲染成字段循环之外的
  独立块（改动面最小），不要动通用字段模型。
- 隧道表单：全局非空时，空值提示由「不按国家/地区限制」改为「继承全局（当前：仅允许 CN）」；
  列表摘要同样标「（继承全局）」。
- 安全策略页顶部给生效摘要，避免「全局只在别处生效、这页看不见」。

### 9.3 交集为空的处理

「全局 allow」与「隧道 allow」都非空且交集为空时：**不拒绝写入**，响应带 `warnings: [...]`，
UI 出黄条；`frl tunnel list` 追 `(与全局无交集)`。

理由：全局是逐批收紧的对象，管理员常「先设全局 → 再逐条调隧道」；`422` 会把中间态判成错误，
逼人先放宽全局（更危险）。运行期仍是 fail-closed（全拒），不会误放行。

## 10. 测试

**单元测试**

- 合成穷举 4×4 = 16 格，含 `Local` / `Unknown` 两行；随机 1 万 IP 的等价性
  （`compose.decide` ≡ `G.decide && T.decide`）。
- 边界：`allow ∩ allow = ∅` 不得退化为 `open`；`deny_all` 传染；一侧 allow 空取另一侧。
- 比特集：`XK`、`ZZ` 拒绝、小写归一、索引不越界（676 位上限）。
- **R1 回归**：隧道两级都空 → 写全局 deny → 首个连接被拒（防 `gate_open` 越过代际）。
- **R6 回归**：重建读取顺序不变量（先规则后代际的陈旧缓存必须构造不出来）。
- **R5 回归**：库热重载（GeoIndex 代际 +1）后，IP 缓存/合成结果不得沿用旧国家结论。
- 配置：非法码 422、小写落库大写、`reset` 清空、`null` 不修改、`strict` 不因国家字段报错、
  **非法码不得让 `Settings` 其它字段回落基线**（§3.2）。
- 快照：导出含两字段；导入缺字段 = 空；`admin` 回滚后 `Security::Loaded` 与库一致（R4）。
- 归属：全局拒与隧道拒分别只增对应计数（R3）。

**e2e（`geo-e2e.sh` 扩 4 例）**

1. 全局 `deny_countries=XK` + 隧道空：TCP/UDP 均拒，`frl_geo_global_denied_total` 增长。
2. 全局 `allow_countries=XK` + 隧道 `allow_countries=CN`：拒（交集空），隧道列表带标注。
3. 全局 `allow_countries=XK` + 隧道空：TCP/UDP 正常转发（继承）。
4. 全局 `deny_countries=XK` + 隧道 `allow_countries=XK`：仍拒；清空全局后同一隧道立即放行
   （热生效，覆盖 R1）。

**回归**：`cargo test --all` 不低于当前 287 passed / 6 ignored；`tcp-e2e.sh` /
`access-point-e2e.sh` / `local-e2e.sh` 逐字通过（两级都空 = 零行为变化）。

## 11. 实施顺序（每步可独立合入）

> **2026-12-13：P0–P3 全部落地**，门禁 `cargo fmt/clippy/test --all` 通过（服务端用例 166），
> `tests/e2e/geo-e2e.sh` 增加全局名单四例（含「拒绝必须写日志」「交集为空返回 warnings」）。

1. **P0 · 编译模型（无行为变化）**：`geo.rs` 增 `Class` / `CountrySet` / `CompiledRule` /
   `compose` / `classify` / `generation()`；`SourcePolicy` 改持 `Arc<CompiledRule>`
   （`new()` 签名不变，默认挂 open 的 `GlobalGeo`，supervisor 用 `with_global()` 注入；
   `gate()` 签名不变，单测只需默认句柄）。16 组合与等价性用例；此时全局恒 open。
2. **P1 · 配置面**：`Patch`/`Settings` 两字段 + 基线 + 宏清单 + 写入归一（不动 `validate`）+
   `patch_security` 库可用性 422 + `main.rs::geo_configured` 扩全局 + `Security::GlobalGeo`
   + 审计 + **`snapshots::rollback` 补 `security.reload`（R4）**。
3. **P2 · 执行面与性能**：`SourcePolicy` 合成缓存（不变量 A/B）+ `gate()` / UDP 接入
   + 归属指标 + UI（安全策略分组、隧道表单文案、warning）；`udp-bench` 量一轮，
   据此决定是否上 §6.6 的 IP 缓存。
4. **P3 · 验收与文档**：`geo-e2e.sh` 四例、`05-security.md` §8.12.4/8.12.5、
   `11-geo-ip-acl.md` 的 D6 改为「已实施，见本文」、`deployment.md`（两个库文件都要放）、
   变更记录、`AGENTS.md` 概述一句。

## 12. 决策记录

| 编号 | 决策 | 结论与理由 |
| --- | --- | --- |
| D1 | 两级关系 | **AND**（deny 并集 / allow 交集）；隧道不能放宽全局 |
| D2 | 配置存放 | `settings.security`；不进 `SETTING_KEYS`、不加列/迁移 |
| D3 | 是否物化继承 | 不物化；全局变更只改一处，物化要批量改行、制造快照噪声 |
| D4 | 判定次数 | 一次分类 + 合成后的单条规则；禁止两级各查一次库 |
| D5 | 缓存策略 | MVP 只做「代际缓存合成」，不做 IP 缓存；由 `udp-bench` 数据决定第二阶段 |
| D6 | 交集为空 | 允许写入 + warning，运行期 fail-closed |
| D7 | 预设基线 | 三个预设一律空；`strict` 不强制开启、不参与收紧校验 |
| D8 | 指标 | 保留 `geo` 单一丢弃原因，新增 `scope=global` 计数，不扩 `DropReason` |
| D9 | 校验分层 | 写入严格（422）、加载不解析、运行期 `deny_all`；**不进 `Settings::validate`** |
| D10 | 例外机制 | 本期不做；若业务确需「某隧道豁免全局」，加 `tunnels.geo_exempt`（布尔、默认 false、审计必带），**不做 per-tunnel override** |

**被否决的方案**

| 方案 | 否决理由 |
| --- | --- |
| 隧道覆盖全局（有配置即替换） | 单条隧道就能绕过合规下限，「全局禁止」退化成建议 |
| 三态开关（inherit / override / off） | 语义、UI、测试成本翻倍；例外需求用 D10 的布尔更可控 |
| 全局默认值 + 后台批量写各隧道 | 违背「一处生效」，且制造快照噪声与并发冲突 |
| 每次判定现算合成 | 解决不了「每包算一次」，还白付位运算 |
| 把全局名单下发客户端 | 服务端单侧准入；下发平白改 wire 与 `PROTO_VER` |
| 会话级 `(gen, allowed)` memo（v1） | 只加速被放行的既有会话，拒绝洪水无收益（§6.6） |

## 13. 风险与对策

| 风险 | 对策 |
| --- | --- |
| 误配全局 allow 导致全站不可达 | 生效摘要 + `frl_geo_global_denied_total` 告警 + 回滚路径；文档给「先 deny 后 allow」的推荐流程 |
| 全局 allow 非空但只放了 v4 库 → IPv6 全拒 | `frl geoip status` 在 `v6_rows=0` 时显式告警；部署文档写明两份文件都要放 |
| 非法国家码导致全局 fail-closed 全断 | 只影响该维度、`error!` 告警、`frl geoip status` 显示解析错误；写入侧已 422 |
| 交集为空的隧道「静默全拒」 | 写入 warning + 列表标注 + e2e |
| 全局变更在存量 TCP 上「看起来没生效」 | 与隧道规则同语义；UI 与文档写明「只影响新连接 / UDP 下一包」 |
| 代际顺序写错导致规则永不生效 | 不变量 A/B + 两条回归用例（§10 R1/R6） |
| 改国家名单顺手清空 fail2ban 封禁 | 既有行为，文档写明；如需保留另立议题 |
| 位集索引越界 | `Country::parse_shape` 已保证两位大写字母；`CountrySet::set` 越界忽略 + `debug_assert` |

## 14. 复审记录（v1 → v2）

| 编号 | 级别 | v1 的问题 | 修正 |
| --- | --- | --- | --- |
| R1 | P1 必错 | 热路径先判 `gate_open` 再比代际 → 「先两级都空、后配全局」时全局完全不生效 | 顺序改为「代际 → open」，写入不变量 A + 回归用例 |
| R2 | P1 安全 | 国家码校验塞进 `Settings::validate()` → 加载期一个错码触发 `load_from_db` 整体回落基线，全局名单与其它收紧字段被静默清空（放宽） | 校验拆三段：写入 422、加载不解析、运行期 `deny_all`（§3.2） |
| R3 | P1 观测 | 合成后单一 `decide` 丢失「谁拦的」 | 拒绝路径再求一次全局规则做归属（§8） |
| R4 | P1 生效性 | `snapshots::rollback` 只通知隧道，不重载 `Security` → 回滚后全局名单不生效 | 回滚后补 `security.reload`（顺带修既有安全策略回滚缺口） |
| R5 | P2 正确性 | IP 缓存只认规则代际，库热重载后沿用旧国家结论 | 缓存键含 `(规则代际, GeoIndex 代际)`，暴露 `GeoStore::generation()` |
| R6 | P2 并发 | 重建若「先读规则、后读代际」，把旧规则钉在新代际上且永不纠正 | 不变量 B（先代际后规则）+ 用例 |
| R7 | P2 性能论点 | 会话 memo 只服务被放行的会话，拒绝洪水无收益 | 降级为可选「有界 IP→判定 缓存（含负结果）」，由压测定去留（§6.6） |
| R8 | P2 可用性 | 全局 allow + 只放 v4 库 → 所有 IPv6 被拒且没人知道为什么 | `frl geoip status` / UI 在 `v6_rows=0` 时告警；部署文档写明 |
| R9 | P3 UI | 安全策略页字段模型是单键，国家名单是一对键 | 渲染成字段循环之外的独立块，不改通用模型（§9.2） |
| R10 | P3 API | `null` = 不修改，无法表达清空 | 明确「清空传空串」，与 §8.12.7 同类坑对齐（§9.1） |
| R11 | P3 快照 | `PATCH /api/security` 只 `set_setting`，不递增 revision，变更不进快照序列 | 记录为待议：是否让安全策略变更也走 `record_config`（会带来 revision 噪声） |
| R12 | P3 副作用 | `Security::reload` 清空 fail2ban | 既有行为，文档写明，本次不改 |
| R13 | P1 并发（v3） | v2 §6.4 规定 `rebuild` 写序为 `effective → stamp → gate_open`；`stamp` 先落会让读者「新代际 + 旧 `open=true`」→ 放行一切 | 写序改为 `effective → gate_open → stamp`（`stamp` 用 `Release`、读侧 `Acquire`），并在 `policy.rs::rebuild` 的注释里写死 |
| R14 | P1 可观测（v3） | 被拒来源只打 `debug`：生产默认级别下**零记录**，事后无法回答「谁被拦了、谁拦的」 | 首条 `warn` + 每 60s `info` 汇总（`DenyLog`，CAS 节流），并把 `scope`/`country`/`cause` 一并带出 |

## 15. 实现偏差（v3 落地时与设计稿的三处差异）

| 项 | 设计稿 | 实际 | 原因 |
| --- | --- | --- | --- |
| `frl_geo_gate_open` 指标 | §8 列为新增 | **未实现** | 它需要遍历所有隧道统计「有谁在判定」，管理面每次抓取都做一遍没有收益；判断「改完是否生效」用 `frl_geo_rule_generation` + `frl_geo_global_denied_total` 更直接 |
| 隧道列表标「（继承全局）」 | §9.2 | **未做**：只在隧道表单的「不限」提示里写明「仍受全局名单约束」 | 列表页要为此多拉一次 `/api/security`；语义已由安全策略页的生效摘要覆盖 |
| 交集为空的告警 | §9.3 写入即告警（两侧写入口都算） | **只做了全局侧**：`PATCH /api/security` 返回 `warnings` 列出冲突隧道 | 隧道侧要读全局名单再比一次，且管理员「先建隧道、后设全局」的顺序下隧道侧告警价值低；全局侧一次能看全 |
| 拒绝日志 | §8 只写「来源类拒绝仍 debug」 | 改为首条 `warn` + 每 60s `info` 汇总（§8 / R14） | 生产默认级别下 `debug` 等于零记录，事后无法归因 |

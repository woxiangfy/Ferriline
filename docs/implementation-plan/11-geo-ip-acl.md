# 第三梯队设计 · 数据面来源 IP 地理黑白名单（per-tunnel）

> 状态：**已实施**（2026-12-11）。**范围已收窄：只做数据面**
> （公网访客 → 隧道端口）；**客户端接入面（`bridge` accept / Hello）暂不做 Geo**。
>
> 实现：`crates/server/src/geo.rs`（库加载/索引/热重载）、迁移 `0001_init.sql` 的
> `tunnels.allow_countries` / `deny_countries`、
> 执行点 `tunnel/tcp.rs::gate` 与 `udp.rs` 收包路径；CLI `frl geoip status|reload`。
> 国家名单的写入入口在管理面（`POST /api/tunnels` 与 UI 表单），CLI 已不提供 `tunnel add`。
>
> 前置阅读：[05-security.md](05-security.md)（三层策略与执行点）、
> [10-tier2-design.md](10-tier2-design.md)（第二梯队的写法与验收口径）。

## 0. 结论

- 每条隧道可配置 `allow_countries` / `deny_countries`，决定「哪些国家的访客能访问这个公网端口」。
- 数据源用本地 **DB-IP Lite Country CSV**，放在 `data_dir/geoip/`，由运维下载放置；
  不联网查询、不自动下载、不新增运行时依赖。
- 能力**默认关闭**，两列都为空时热路径完全跳过查表。
- **无 wire 变更**：国家名单只参与服务端准入判断，不写入 `TunnelDef`，不提升 `PROTO_VER`。
- **明确不做**：客户端接入面 Geo、管理面 Geo、单客户端 Geo、城市/ASN、CDN 真实来源 IP。

## 1. 重新审查：数据面现状与缺口

### 1.1 现有控制链

| 能力 | 位置 | 结论 |
| --- | --- | --- |
| 每隧道 CIDR 黑白名单 | `acl.rs`、`tunnel/tcp.rs::admit` | `deny` 优先；空 `allow` 不限；解析失败退化为拒绝一切（fail-closed） |
| TCP accept | `tunnel/tcp.rs::admit` | 当前顺序是 **限速 → 来源 ACL → 目标健康** |
| SNI 分流 | `tunnel/sni.rs` | 路由命中后复用 `tcp::admit`，R1 修复后不再另写一份 |
| UDP | `udp.rs` 收包路径 | **逐包**判 CIDR，R2 修复后不再只判建会话 |
| 流配额 / 目标健康 / 限速 | `tunnel/tcp.rs::forward`、`tunnel/counters.rs` | 与来源判定解耦，Geo 不需要改 |

设计习惯值得保留：**规则解析失败一律拒绝**，而不是静默放行；这是来源类策略最不能出错的地方。

### 1.2 本次审查发现（数据面）

| 级别 | 问题 | 影响 / 建议 |
| --- | --- | --- |
| P2 | **ACL 判定曾位于 accept 限速之后**（`tunnel/tcp.rs::admit`） | 被 ACL 拒绝的来源会消耗 `accept_rate_per_tunnel` 配额。**已按 `05-security.md` §8.12 修复（2026-12-11）**：`gate()` 顺序改为 **CIDR → Geo → 健康 → 限速**，Geo 后续插在 CIDR 之后即可；Geo 与 CIDR 拒绝只计 `acl` / `geo`，不再计 `rate_limit` |
| P3 | **来源策略有两条写入路径**：建隧道走 `TunnelSpec` / `add_tunnel_full`，改策略走 `set_tunnel_net_policy` | 国家字段必须**两条都校验**，否则会出现「UI 建隧道报错、改隧道却写入非法值」或反之；校验逻辑抽成一个函数复用 |
| P3 | **存量 TCP 连接不会重判** | 改国家名单只影响新连接；UDP 因为逐包判定会立即生效。这是现有 CIDR 的固有语义，UI/文档必须写清，避免「改了没生效」的误判 |
| P3 | **拒绝连接不进连接日志** | 当前只进 `dropped_by_reason` 计数与指标。Geo 拒绝用 `debug` 日志（默认级别不输出），不额外做每 IP 采样 |
| P3 | **UDP 逐包查表** | CIDR 是线性比较，代价低；Geo 是二分 + 可能的字符串比较，高 pps 下应加有界缓存（见 §7） |
| P3 | **SNI 共享端口** | 每个 `sni_host` 属于不同隧道，国家名单按隧道判定即可；必须确认仍然只经 `tcp::admit` 一个入口，不得在路由层另判一次 |

### 1.3 与本次 Geo 无关、但仍建议单独修的既有缺口

这些属于客户端接入面或管理面，**不并入本次设计**：

- 单客户端 `ip_allowlist` 走 `frl_proto::rule::IpNet::contains`，没有把 `::ffff:a.b.c.d`
  归一成 v4；双栈监听 `[::]:port` 时按 v4 写的白名单会全部不命中（`acl.rs` 已归一，
  两处口径不一致）。
- `PATCH /api/security` 只重载配置，不踢已有会话；文档 8.2 的 `enforce_now` 语义与实现不一致。
- 管理面在反代后拿不到真实来源 IP（登录限流与审计都用 `ConnectInfo`，没有可信代理/XFF）。

## 2. 目标与非目标

**目标**

- per-tunnel 国家黑白名单，覆盖 TCP、SNI、UDP 三种隧道。
- 判定只依赖本地文件，单次查询亚微秒级，不进入网络 IO。
- 启用即生效、可热重载；库缺失、过期、损坏都有明确且不静默的表现。
- 判定结果可观测：丢弃原因、指标、审计、UI 状态齐全。

**非目标**

- **客户端接入面 Geo**（`bridge::admit` / `Hello`）——本期不做，留给以后单独评估。
- 管理面 Geo、单客户端 Geo、全局数据面默认名单。
- 城市、ASN、经纬度、风险评分；v1 只到国家/地区码。
- PROXY protocol / CDN 真实来源 IP（见 §8）。
- 自动下载/更新 Geo 库。
- 用 Geo 做法律或合规意义上的地理围栏（VPN、Tor、移动出口、IPv6 分配变动都会偏差）。

## 3. 数据源选型

| 方案 | 优点 | 代价 / 限制 | 结论 |
| --- | --- | --- | --- |
| **DB-IP Lite Country CSV** | 免费（CC BY 4.0）、无需账号、按月更新；CSV 直接给「起止 IP + 国家码」；可用三行夹具做单测 | 精度一般；需要运维放文件；IPv4/IPv6 可能分文件 | **采用** |
| MaxMind GeoLite2（mmdb） | 精度与更新更好，生态成熟 | 需要账号/许可证；mmdb 单测需要夹具；多一个 `maxminddb` 依赖 | 后续可作为可选格式 |
| 在线 GeoIP API | 无需本地库 | 每连接一次网络请求：延迟、可用性、隐私、限流都不可接受 | 不做 |
| 边缘防火墙 geoip | 零代码、整机生效 | 无 per-tunnel 粒度；Windows 与容器权限受限 | 文档推荐为并存方案 |

**格式约定（加载器只依赖核心三列）**

- 文件位于 `data_dir/geoip/`，固定基名 `country-v4.csv`、`country-v6.csv`；
  每个文件可以是未压缩 `.csv`，也可以是 `.csv.gz`，两者同时存在时优先 `.csv`。
  两个基名至少存在一个；缺失的那个表示「该地址族全部视为未知」。
- 每行：`起始IP,结束IP,国家码`，允许后续多余列（忽略）；空行与 `#` 开头行跳过；
  首行若第一列不是 IP，视为表头跳过。
- 国家码为 ISO 3166-1 alpha-2 大写；额外允许 `XK`（Kosovo，DB-IP 常见写法）。
  **库文件**只校验「两位字母」：供应商偶尔给未收录的代码，不能因此让整库加载失败；
  **用户名单**仍走严格 ISO 校验，所以库里的未知码永远不会被匹配到。
- 加载时按起始地址排序并校验 `next.start > prev.end`；重叠、跨地址族、起止倒置、
  国家码不是两位字母、文件超过上限（压缩文件 ≤64 MiB、解压后 ≤64 MiB、合计 500 万行）
  一律报错并拒绝加载。
- IPv4 用 `u32` 区间、IPv6 用 `u128` 区间存有序数组，二分查找；
  索引本身不新增依赖；`.gz` 用 flate2（纯 Rust 后端，不链系统 zlib）解压，
  解压后的 32 MB 只在加载瞬间占用，落盘为约 4.7 MB。

## 4. 数据模型

国家名单两列在 `0001_init.sql` 里直接建出（未对外发版，原 `0013_tunnel_countries.sql`
已合并进单一迁移），**只加列不改旧列**：

```sql
allow_countries TEXT NOT NULL DEFAULT '',
deny_countries  TEXT NOT NULL DEFAULT '',
```

- 两列都为空 = 不启用 Geo，热路径跳过查表。
- 存储为逗号分隔的国家码（与 `allow_cidrs` / `deny_cidrs` 写法一致），写入前逐项校验；
  接受小写输入但统一归一成大写落库，不接受空格分隔、通配符或取反；重复项去重。
- 需要同步的位置：
  - `store::TunnelRow`、`allocator::NewTunnel` / `TunnelSpec`；
  - `store::add_tunnel_full`（建隧道校验）；
  - `store::set_tunnel_net_policy`（改策略校验，与 CIDR/限速同一条 UPDATE）；
  - `admin::tunnels`（创建与更新请求体、列表输出）；
  - `commands::tunnel`（列表展示；建隧道入口在管理面，CLI 已无 `tunnel add`）；
  - `ui/index.html`（创建/编辑表单、列表列）；
  - `tunnel::SourcePolicy`（`tunnel/policy.rs`；持有解析后的国家规则，热更新时替换）。
- **进配置快照**：只改国家名单或限速同样是配置变更，`SourcePolicy::apply` 必须上报，
  调用方据此置 `changed` → 落快照/递增 revision；漏报会让「回滚上一版」丢掉这些字段。
- **不进 `TunnelDef`、不下发客户端**：这是服务端单侧准入，客户端无感知。

## 5. 判定语义

### 5.1 单次判定顺序

1. 归一化来源地址：`::ffff:a.b.c.d` → `a.b.c.d`。
2. 查本地库得到国家码；查不到记为 `Unknown`。
3. 若命中 `deny` 名单 → 拒绝。
4. 若 `allow` 名单为空 → 放行；非空且国家码在其中 → 放行；否则拒绝。
5. 与现有 CIDR 规则组合：`deny` 取并集（任一命中即拒），`allow` 取交集（两份名单都要满足）。

### 5.2 特殊地址与未知值

| 来源 | 只配 `deny` | 只配 `allow` | 两者都配 |
| --- | --- | --- | --- |
| 私网 / 回环 / 链路本地 / CGNAT / ULA（库中无记录） | 放行 | 放行 | 放行 |
| 私网但库显式覆盖（测试夹具或特殊库） | 按库判定 | 按库判定 | 按库判定 |
| 已知国家，不在名单 | 放行 | 拒绝 | 拒绝 |
| 已知国家，命中 `deny` | 拒绝 | 拒绝（deny 优先） | 拒绝（deny 优先） |
| 未知公网 IP | 放行 | 拒绝 | 拒绝 |

「私网默认放行」只在**查表结果为空**时生效，而不是先硬编码跳过私网。
这样既不会误伤本地访问，又能让 e2e 用 `127.0.0.0/8 → XK` 的夹具完整验证判定链路。

### 5.3 写入口径

- 两列都为空 = 关闭；只配 `deny` 或只配 `allow` 均合法。
- 国家码非法、数量超限（建议 ≤ 250）→ `422`，字段级报错；重复项去重。
- **配置了国家名单但 Geo 库未加载/不可用 → 创建或修改直接拒绝**，
  提示放置文件并执行 `frl geoip reload`；不允许先落一个永远不生效的配置。
- 手工改库或旧数据导致规则无法解析时，运行期按「拒绝一切」兜底并打 `error`，
  与 `tunnel::parse_acl_or_deny` 的口径一致。

## 6. 执行点与顺序

数据面的完整顺序以 `05-security.md` §8.12 为准；本能力只插入其中的来源判定段：

| 位置 | 时机 | 行为 |
| --- | --- | --- |
| `tunnel::admit()` | **CIDR 之后、目标健康与 accept 限速之前**（本次顺带调整） | 国家判定；拒绝计 `DropReason::Geo`，不消耗 accept 速率配额 |
| `udp.rs` 收包路径 | 长度检查与 CIDR 逐包判定之后、会话查找之前 | 同一份判定；用 IP→国家码缓存，避免每包二分 |
| SNI 分流 | 复用 `tunnel::admit()` | 不另写判断，保持单入口 |

规范顺序为 **CIDR → Geo → 健康 → 限速 → 配额**。当前「限速在前」会让被
CIDR/Geo 拒绝的来源继续消耗 `accept_rate_per_tunnel`，持续扫描可把合法访客挡在
限速之外；调整后 `rate_limit` 只统计真正通过来源检查的连接，丢弃原因也更准确。

`DropReason` 从 9 类增到 10 类（新增 `Geo`），同步更新 `COUNT` / `ALL` /
`dropped_by_reason` / 指标标签 / UI 文案。该枚举是内部类型，不涉及协议。

## 7. 加载、热重载与性能

- **启动**：尝试加载 `data_dir/geoip/`（库文件在就常驻，指标与 `frl geoip status` 因此可见）；
  若扫描到 `tunnels` 两列有非空名单而加载失败则启动失败，报出缺失文件路径与期望格式；
  未配置国家名单时加载失败只记 `debug`，不影响转发。
- **运行中新增配置**：创建/修改隧道时若发现库未加载，先尝试加载；仍失败则拒绝写入
  （`422`），避免「配置落库但永远不生效」。
- **重载**：janitor 每 60s 比较文件 mtime/size；变化时 `spawn_blocking` 解析，
  成功后整体替换 `Arc<GeoIndex>`；失败保留上一份快照、`last_error` 记原因、
  `frl_geo_load_errors_total` 递增并 `error!` 告警——**绝不退化成不限制**。
  启动时库缺失、运行中首次放入文件同样会触发一次加载（文件仍缺失时不轮询，保持能力关闭）。
  `frl_geo_db_ok` 表示「当前是否有一份可用快照在服务」，重载失败时仍为 1（旧快照继续生效）。
- **手动**：`frl geoip status`（打印文件路径、行数、库日期、是否健康）、
  `frl geoip reload`（本地加载并校验，写审计；服务端按文件变化自动热重载，
  所以 CLI 不需要连管理面）。
- **代际**：每次成功替换递增 generation，供状态查询与排障使用。
- **UDP 缓存**：本期**未做**——逐包直接二分；实测开销可接受，若高 pps 场景出现热点再按
  「有界 + TTL + generation 失效」补上。
- **内存**：区间数组 + 缓存，数 MB 级；不把 CSV 原文常驻。
- **同步查表**：纯内存二分，可直接在 async 路径调用，不引入阻塞 IO。

## 8. 失败语义

| 场景 | 行为 |
| --- | --- |
| 启动时发现已有隧道配置了国家名单，但库缺失/损坏 | 启动失败，报出具体文件与原因 |
| 运行中给隧道配置国家名单，但库不可用 | 写入返回 `422`，不落库 |
| 运行中重载失败 | 保留上一份可用快照、`frl_geo_load_errors_total` 递增、`error!` 告警；**绝不退化成不限制** |
| 库文件超过 90 天 | `frl_geo_db_age_seconds` 超阈值，`frl geoip status` 提示；不阻断 |
| 存量规则无法解析（手工改库） | 该隧道按「拒绝一切」兜底并打 `error` |
| 策略关闭（两列清空） | 立即停止判定；存量 TCP 连接不断，UDP 下一包起不再判定 |

## 9. 观测、审计与界面

**指标（`frl_` 前缀）**

- `frl_geo_denied_total`（全局，便于告警）
- `frl_tunnel_dropped_reason_total{tunnel,kind,reason="geo"}`（复用现有标签）
- `frl_geo_db_ok`（1 = 有一份可用快照在服务）
- `frl_geo_db_age_seconds`（库文件距今秒数）
- `frl_geo_db_rows{family="v4"|"v6"}`
- `frl_geo_load_errors_total`（加载/重载失败次数；查表本身不会失败，因此不单设 lookup 错误计数）

**日志**

- 来源类拒绝用 `debug`（默认级别不输出，避免扫描流量打爆日志），计数走指标；
- 重载成功打印文件时间、行数；失败打印原因与「保留旧快照」；
- 连接日志已记录 `remote`，即使不做 Geo 也能离线做国家级分析。

**审计**

- 隧道新增/修改的 detail 增加 `allow_countries` / `deny_countries`；
- `frl geoip reload` 写审计（本地 CLI 也要能追溯）。

**UI / CLI**

- 隧道创建/编辑表单新增两个输入框，并提示「deny 优先、留空不限、只影响新连接」。
- 隧道列表/详情展示国家名单；未配置时明确标注「不限」。
- 建隧道时写入 `allow_countries` / `deny_countries`（管理面表单与 `POST /api/tunnels`；CLI 已无 `tunnel add`）；
  `frl tunnel list` 展示。
- 安全策略页**不新增字段**（本次不动 `settings.security`）。

## 10. 测试与验收

**单元测试（已实现，`crates/server/src/geo.rs` + `tunnel/tcp.rs` + `store/tests.rs`）**

- CSV 解析：表头、空行/注释、多余列、引号、重叠、三位码、缺库；
  库内未知两位码可加载（但名单不可写入该码）。
- 判定语义：deny 优先、allow 为空、allow 命中/不命中、未知公网、私网查表为空放行、
  v4-mapped 归一、IPv6、`deny_all` 兜底。
- 写入校验：非法国家码报 `TunnelInvalid`（REST 映射 422）；小写归一为大写；快照导出/回滚保留国家列。
- 顺序：Geo 拒绝计 `geo`，不消耗 accept 限速令牌（`geo_denial_does_not_consume_accept_rate`）。

**执行点测试**

- 未单独抽 `GeoResolver` trait：执行点直接持有 `Arc<GeoStore>`，用临时 CSV 夹具驱动
  `gate()` / UDP 收包路径，效果等价且少一层间接。

**e2e（`tests/e2e/geo-e2e.sh`，由 `e2e.yml` 触发）**

使用夹具 `127.0.0.0,127.0.0.255,XK`，端口按约定 `18xxx` / `10xxx` / `19xxx`：

1. `frl geoip reload` 校验通过并报告行数；`frl tunnel list` 展示 `allow=XK`（小写输入已归一）。
2. TCP `deny_countries=XK`：被拒；`allow_countries=XK`：正常转发；`allow_countries=CN`：拒绝。
3. UDP `deny_countries=XK`：丢包；`allow_countries=XK`：正常回包（逐包判定）。
4. 指标：`frl_geo_db_ok 1`、`frl_geo_db_rows{family="v4"}`、`frl_geo_denied_total` 有增长。
5. 移走库后重启：非零退出，日志含 `GeoIP 库不可用`。
6. 写坏库后 `frl geoip reload`：非零退出并报出解析错误（不静默）。
7. 未配置 Geo 的存量场景：`tcp-e2e.sh` / `access-point-e2e.sh` 逐字通过。
8. SNI 共享端口按隧道判定：由 `admit` 单入口保证，SNI e2e 不重复造轮子。

**回归基线**

`cargo test --all` 不得低于当前基线（2026-12-25：543 passed / 6 ignored）；新增用例只增不减。

## 11. 实施顺序（已完成）

1. **Phase 0（前置小修）**：来源地址归一化（`geo::normalize_ip`）；`tunnel::admit` 顺序
   调整为 **CIDR → Geo → 健康 → 限速**。
2. **Phase 1（数据层）**：CSV 解析 + 区间索引 + 加载/热重载 + `frl geoip status|reload` + 单测。
3. **Phase 2（执行面）**：迁移 0013、store/allocator/API/UI 字段（CLI 只保留列表展示）、`SourcePolicy`、
   TCP/SNI/UDP 执行点、`DropReason::Geo`、指标、审计。
4. **Phase 3（验收与文档）**：`tests/e2e/geo-e2e.sh`、`docs/deployment.md` 的库放置说明、
   `05-security.md` 执行点、变更记录。

## 12. 已定决策

| 编号 | 决策 | 结论 |
| --- | --- | --- |
| D1 | 作用面 | 只做数据面 per-tunnel；接入面 Geo 不做 |
| D2 | 数据源 | DB-IP Lite CSV；后续需要更高精度时再加 mmdb 适配器 |
| D3 | 私网/未知语义 | 私网「查表为空则放行」，未知公网 allow 拒 / deny 放 |
| D4 | 库不可用时写入 | 直接 `422`；启动时已配置则启动失败 |
| D5 | ACL 与限速顺序 | 来源检查在前；`rate_limit` 只统计通过来源与健康检查的连接（已有用例） |
| D6 | 全局数据面默认名单 | **已实施（2026-12-13）**：进 `settings.security`，与隧道两级合成（deny 并集 / allow 交集，隧道只能更严），见 [13-global-geo-acl.md](13-global-geo-acl.md) |
| D7 | 反代/CDN | 本期明确不支持；需要时单独立项 PROXY protocol v2 |

## 13. 风险与对策

| 风险 | 对策 |
| --- | --- |
| 误伤 VPN / 移动出口 / 企业跨境出口 | 默认关闭、per-tunnel 显式开启；先观察 `geo_denied` 指标再收紧 |
| 库过期导致误判 | `frl_geo_db_age_seconds` + `frl geoip status` 提示库日期（90 天），不阻断 |
| 手工改库写入非法规则 | 运行时按「拒绝一切」兜底并打 error，不静默放行 |
| UDP 逐包查表拖慢高 pps | 本期直接二分；出现热点再补「有界 + TTL + generation 失效」缓存 |
| 反代 / CDN 下源 IP 失真 | 文档写明限制；不要在 CDN 场景宣传该能力 |
| 调整「限速 → ACL」顺序引发统计口径变化 | 单列用例钉住 `acl` / `geo` / `rate_limit` 三类计数，并在变更记录写明 |
| 迁移不可逆 | 只加列，回滚忽略新列即可；`TunnelDef` 不下发，协议不受影响 |

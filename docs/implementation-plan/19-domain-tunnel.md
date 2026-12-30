# 域名隧道（HTTP / HTTPS 按域名匹配）设计稿（ADR-019）

> **状态：已实施（2026-12-15，迁移 `0005_tunnel_protocol.sql`，bundle v10）。**
> 四项关键决策已拍板（§3），D5 拍板选 **B（允许 PATCH 改 protocol）**（§3.1）。
> 本文定义语义、参数与落地清单；实现记录见 §12。
>
> 2026-12-15 复审修订：补齐**默认值双轨**（DB 与 API 不同默认）、bundle v10、
> 「未命中」与「协议不符」的可观测性差异、HTTP 解析契约（缓冲 / 结束条件 / 归一化）、
> `reconcile_sni` 的结构变更标记以及验收脚本落点（复用现有 `sni-e2e.sh`）。
>
> 关联：[01-architecture.md](01-architecture.md)（ADR-002 / ADR-013 / ADR-019）、
> [03-server-design.md](03-server-design.md)（隧道 supervisor / 指标）、
> [11-geo-ip-acl.md](11-geo-ip-acl.md)（数据面闸门顺序）、
> [15-denied-conn-logs.md](15-denied-conn-logs.md)（拒绝入表语义）、
> [18-ui-interaction-alignment.md](18-ui-interaction-alignment.md)（SDUI 表单作用域）。

## 1. 定位

一条隧道绑定**一个域名**：服务端从公网连接里解出域名，命中则**原样转发**，
未命中或不属于所选协议则**直接断开**。

- 本质是「**单域名白名单**」：一个入口只服务一个域名，其余一律拒绝。
- 同一端口放多条（不同域名）自然形成「分流」，但**分流不是设计目标**，只是副产品；
  因此不引入负载均衡、默认后端等分流专用参数。
- 覆盖两种协议：
  - **HTTPS**：从 TLS ClientHello 取 `SNI`（复用现有 `sni` 能力，**不终结 TLS**）；
  - **HTTP**：从 HTTP/1.x 请求头取 `Host`（本轮新增）。
- 明确不做：TLS 终结、L7（改 Header / 按路径 / 证书卸载）、按请求路由、
  未命中转发到默认后端、通配符（本轮）。

> 与 ADR-002 的关系：ADR-002 把「HTTP 域名代理」排除在 MVP 之外。本设计是 **MVP 之后的
> 范围扩展**，且仍坚持「不终结 TLS、不解析 HTTP 语义、零编码透传」的边界——它按域名选路，
> 但转发路径与 `sni` / `tcp` 完全相同。

## 2. 判定语义

```mermaid
flowchart TD
  A[公网连接] --> B[peek 1 字节，3s 内必须到齐]
  B -->|0x16| C[解析 ClientHello 的 SNI]
  B -->|其它| D[解析 HTTP/1.x 请求头的 Host]
  C --> E[域名归一化]
  D --> E
  E --> F{端口路由表命中?}
  F -->|否| G[关闭 + frl_sni_unmatched_total]
  F -->|是| H{该域名允许此协议?}
  H -->|否| I[关闭 + 隧道 dropped reason=protocol]
  H -->|是| J[admit: ACL → 国家 → 健康 → accept 限速]
  J -->|拒| K[关闭（按既有原因计数 / 入表）]
  J -->|放行| L[原样转发，零编码透传]
```

- **首字节分流**：`0x16` 是 TLS handshake record 的唯一首字节，直接走 TLS；
  其余一律按 HTTP/1.x 尝试解析；解析不出完整请求头就关闭。
- **域名归一化**：ASCII 小写、去首尾空白、去 `:port`、**去结尾的 `.`**（FQDN 写法）；
  存库侧 `is_hostname` 已拒绝通配符、端口、路径与空标签，查询时两侧都归一化
  （防手工改库）。**精确匹配**，不做通配符。
- **路由粒度是连接级**：建连时定一次；HTTP keep-alive / pipelining 上后续请求即使
  `Host` 不同也不会重路由（字节已经进入同一条上游连接）。
- **未命中 vs 协议不符**（两者都无回应字节，但可观测性不同）：
  - 未命中（域名解析失败 / 路由表无此域名）：**没有隧道归属**，
    `connection_logs.tunnel_id` 非空，写不了拒绝日志；只加 `frl_sni_unmatched_total`
    + 一条 debug 日志（带解析出的域名，已限长）。
  - 协议不符（域名命中、`protocol` 不允许该协议）：有隧道归属，按该隧道计
    `frl_tunnel_dropped_total` / `frl_tunnel_dropped_reason_total{reason="protocol"}`，
    并受该隧道「拒绝入表」三态控制（规则文案见 §6）。
- **peek 不消费**：只读不取，后续 relay 读到的仍是完整字节流（与 `sni` 现有实现一致）。
- **解析纪律**：公网输入，必须不 panic、限长（TLS 4 KiB / HTTP 8 KiB）、
  限时（首字节与整段解析共 3 s）、允许分片续读；**先 peek 1 字节再分配大缓冲**，
  避免空闲连接直接占 8 KiB。

## 3. 已拍板决策（2026-12-15）

| # | 决策 | 落地含义 |
| --- | --- | --- |
| D1 | **80 / 443 不特殊处理** | 一条隧道一个公网端口；一个域名要同时服务 80 与 443 就**建两条隧道**，由用户决策 |
| D2 | **新建域名隧道默认「两者都接受」** | 新建时 `protocol = both`；存量 `sni` 隧道保持 `tls`，行为不变 |
| D3 | **未命中直接断开** | 不返回状态码、不写响应字节；只计数（未命中无法入表，见 §2） |
| D4 | **通配符本轮不做** | `*.example.com` 留到 Phase 2；本轮域名只支持精确匹配 |

### 3.1 已拍板（2026-12-15）

| # | 问题 | 选项 | 建议与理由 |
| --- | --- | --- | --- |
| D5 | **`protocol` 创建后能否修改** | A：只读，与 `kind` / `sni_host` 一致（编辑抽屉只展示）；B：允许 `PATCH`，新增一条独立 `UPDATE` + 校验，`reconcile_sni` 本来就要比较 `protocol` | **已拍板 B**：改协议只影响路由条目的过滤，**不重建监听**，在线连接不受影响；已落地编辑抽屉可改（2026-12-30 起统一走 `patch_tunnel` 单入口） |

## 4. 数据模型

**不新增 `kind`**，复用 `tunnels.kind = 'sni'`，新增一列 `protocol`：

| 列 | 值 | 说明 |
| --- | --- | --- |
| `kind` | `'sni'` | 内部沿用；UI 显示为「域名」 |
| `sni_host` | 域名 | 已有的分流键，继续复用；UI 显示为「域名」 |
| `protocol`（新） | `tls` / `http` / `both` | DB 默认 `tls`；仅 `sni` 有效 |

理由：`tunnels.kind` 有 `CHECK (kind IN ('tcp','udp','sni'))`，SQLite 改 CHECK 必须重建表，
而 `tunnel_schedules` 对 `tunnels(id)` 有外键；新增 `kind` 的迁移风险远大于收益。

- 迁移：`0005_tunnel_protocol.sql`（下一条序号），单条
  `ALTER TABLE tunnels ADD COLUMN protocol TEXT NOT NULL DEFAULT 'tls'`。
  与 `0003` 的 `log_denied` 一致**不加 CHECK**：SQLite 加列携带 CHECK 会牵动表重建的判断，
  值域由 store 统一校验（CLI 与快照导入都绕不过）。
- 存量 `sni` → `protocol = 'tls'`，行为与现在完全一致。
- 非 `sni` 隧道的 `protocol` 固定 `tls`；显式传非 `tls` 一律 422（不静默忽略）。
- **默认值双轨（易踩）**：DB 的 `DEFAULT 'tls'` 只服务迁移存量；新建语义由
  `Store::add_tunnel_full` 决定——`kind='sni'` 且未传 `protocol` 时填 `both`。
  只靠 DB 默认会让「漏传字段的调用方」静默建出仅 HTTPS 的隧道，与 D2 相反。
- **bundle 同步**：`ConfigBundle.version` 9 → 10；`TunnelExportRow`、导出 SELECT、
  导入 UPSERT、导出条目结构都加 `protocol`（`#[serde(default = "tls")]`）。
  旧快照回滚仍按 `tls` 还原，行为不变；漏改这一处会让 `config export` / 快照回滚
  把域名隧道的协议悄悄打回 `tls`。

## 5. 参数（用户可见）

| 参数 | 必填 | 默认 | 说明 |
| --- | --- | --- | --- |
| 域名 | 是 | — | RFC 1123 主机名（≤253，单标签 ≤63）；同端口内唯一；不支持通配符、端口与 IDN 原文（需 punycode） |
| 公网端口 | 是 / 自动分配 | — | 命中该端口的流量按域名匹配 |
| 协议 | 是 | 新建 `both` | `HTTPS（按 SNI）` / `HTTP（按 Host）` / `两者都接受` |
| 内网地址 + 端口 | 是 | — | 命中后转发到的后端 |
| 来源 IP / 国家、限速、并发上限、PROXY、拒绝入表 | 否 | 沿用现有默认 | 与普通隧道同一套策略与闸门 |

校验：

- 域名：非空、`is_hostname`、归一化小写；**同 `(public_port, sni_host)` 唯一**
  （沿用现有 `UNIQUE(kind, public_port, sni_host)` 与 `port_conflict`）。
- `protocol`：只允许 `tls/http/both`；只对 `sni` 有效；校验落在 store
  （仿 `check_log_denied`），REST 只做字段转发。
- 端口冲突沿用现有规则：`sni` 与 `tcp` 抢同一个 TCP 端口（互斥）；不同域名的 `sni`
  可共享端口。**同端口同域名只能有一条隧道**，所以 `protocol` 是该域名在该端口的
  唯一协议口径——想 HTTP 与 HTTPS 都收就选 `both`，不能建两条。
- 端口号与协议无关（D1）：`protocol=http` 也可以监听 8443，不做 80/443 特判。

## 6. 数据面实现要点

- **复用** `crates/server/src/tunnel/sni.rs` 的「一端口一路由表」：per-port listener +
  `HashMap<String, Route>`，其中 `Route { ctx: Arc<TunnelCtx>, protocol: Protocol }`；
  `SniRuntime` 增加 `protocol` 字段。
- **新增** `crates/proto/src/http.rs`：`parse_host(&[u8]) -> Option<String>`，另导出
  `header_end`（找 `\r\n\r\n`）与 `parse_host_at(buf, end)`（已知结束位置时直接解析，避免
  重复扫描），与 `frl_proto::sni::server_name` 同等的健壮性约束（不 panic、不越界、取不到
  就 `None`）。调用契约：
  1. 调用方先等 `\r\n\r\n` 出现（先用 4 KiB 缓冲，头超 4 KiB 扩到 8 KiB；超长或 3 s
     超时 → 关闭），判定与解析复用同一次 `header_end` 结果；
  2. 出现后再调 `parse_host_at`，`None` 一律关闭（区分「未读完」与「非法」的责任在调用方）。
- **首字节分流**放在 `handle()` 的 `sniff_host()`：先 `readable()` 等首字节（此时才分配
  4 KiB 缓冲，空闲连接不占内存），一次 `peek` 同时拿到首字节与域名——`0x16` → TLS 按 SNI
  （4 KiB 上限），其余 → HTTP 按 `Host`（4 KiB 起步，超长扩到 8 KiB）；统一 3 s deadline。
  只有新字节到达才重新解析/扫描；缓冲暂未增长时按 1→2→4→…→20 ms 退避等待（不做固定
  5 ms 轮询）。解析器输出已归一化（小写、去尾点），查表前不再二次归一化。
- **HTTP 解析边界**：
  - 只接受 `METHOD SP request-target SP HTTP/1.0|1.1 CRLF` + 头部到 `CRLFCRLF`；
  - `Host` 大小写不敏感，去 `:port`、去尾点、ASCII 小写；`Host` 出现多次 → 关闭
    （防请求走私式歧义）；无 `Host`（含 HTTP/1.0 与 CONNECT）→ 关闭；
  - absolute-form 请求行合法，但**以 `Host` 头为准**；
  - **HTTP/2 明文先验知识（`PRI * HTTP/2.0`）不解析**，按「非 HTTP」断开；
  - 8 KiB 内未见 `CRLFCRLF` 或 3 s 超时 → 按「非 HTTP」断开；
  - 域名不符合 `is_hostname`（含非 ASCII、IPv6 字面量）→ 关闭。
- **协议过滤**：TLS 要求 `protocol ∈ {tls, both}`；HTTP 要求 `protocol ∈ {http, both}`。
  不符时按该隧道计 `DropReason::Protocol`（`counters.rs` 的 `COUNT` / `ALL` / `as_str`
  同步增加），并走 `RejectLog`：新增 `RejectKey::Protocol`，文案
  「被协议限制拒绝（该域名只接受 HTTPS / HTTP）」——不能复用 `Other`，它的文案是
  「被来源规则拒绝」，会误导排障。
- 命中后进入现有 `tcp::admit` + `tcp::forward`，**字节零编码透传**；来源 ACL / 国家名单 /
  目标健康 / 并发上限 / accept 限速 / 拒绝入表 / PROXY protocol 全部原样复用。
- **闸门顺序不变**：peek 发生在 `admit` 之前（与现在的 SNI 路径一致），慢速连接因此
  不消耗 accept 配额，只受 3 s 超时与 8 KiB 上限约束；先等可读再分配缓冲，空闲连接的
  常驻成本与现状同量级。若要更严，另开任务把 accept 限速提到 peek 前，本轮不改（避免
  同时动闸门与新增解析两条风险线）。
- **热更新**：`reconcile_sni` 把 `protocol` 同步进运行态；**`protocol` 变化必须置
  `structural = true`**，否则只改内存、不递增 revision、不记快照、不广播
  （`tests.rs` 已有「SNI 隧道变更必须递增 revision」的同类回归）。路由表沿用 `RwLock`
  整表替换，在线连接不受影响；端口增删才动 listener，HTTP/TLS 共用同一个 `SniPort`。

## 7. 管理面与客户端

- **REST**（`crates/server/src/admin/tunnels.rs`）：创建请求增加可选 `protocol`
  （非 `sni` 传非 `tls` → 422）；隧道视图返回 `protocol`；若 D5 选 B，`PATCH` 增加
  独立 `UPDATE` 与校验，否则完全不接受该字段。
- **SDUI**（`crates/server/src/admin/ui/pages/tunnels.rs`）：
  - 列表「协议」列把 `sni` 的映射从 `SNI` 改为「域名」（`mapping` 与行内三元两处）；
  - 新建下拉 `SNI（按域名分流）` 改为「域名（HTTP / HTTPS）」；选中后出现「域名」+
    「协议（HTTPS / HTTP / 两者）」两个字段，协议默认 `both`；
  - `sni_host_field` 的标签 / 提示 / 校验文案改为「域名」「HTTPS 取 SNI、HTTP 取 Host」；
  - 编辑抽屉的域名只读（现状）；协议按 D5 决定只读或可改；
  - 客户端策略页 `allowed_kinds` 的 `sni` 选项是历史遗留（线格式只有 tcp / udp，
    客户端按 `stream_kind_of` 判定），**本轮不动**，但文档要写清：域名隧道要求
    该客户端允许 **TCP**，勾 `SNI` 并不放行域名隧道。
- **客户端零改动**：域名隧道的线格式流仍是 `StreamKind::Tcp`；`TunnelDef` 与
  `PROTO_VER = 3` 都不变，客户端只负责连内网目标并转发。

## 8. 已知限制（必须写进用户文档）

1. HTTPS **只能按 SNI 路由**；ECH（加密 ClientHello）与无 SNI 的客户端无法路由。
2. 不终结 TLS → 没有 L7 能力（不能改 Header、不能按路径、不能卸载证书）。
3. 明文仅支持 HTTP/1.x；h2c 丢弃，HTTP/1.0 无 `Host` 也丢弃。
4. 路由是**连接级**，不是请求级：keep-alive 上跨域名的后续请求仍去原后端。
5. 一个域名要同时服务 80 与 443，需要建两条隧道（D1）。
6. 未命中即断开，浏览器可能表现为「连接被重置 / 空响应」（D3）。
7. **未命中无法进拒绝日志**（没有隧道归属，`connection_logs.tunnel_id` 非空），
   只能看 `frl_sni_unmatched_total` 与服务端 debug 日志。
8. 域名只支持 ASCII 主机名（IDN 需 punycode）；IPv4 字面量能通过 `is_hostname` 并靠
   `Host` 命中，但 TLS 的 SNI 不会是 IP，等同只能走 HTTP。
9. 解析阶段每连接最多占 8 KiB 缓冲、最长 3 s（先 peek 1 字节才分配），与现有 SNI
   同量级；不额外承诺抗慢速攻击强度。

## 9. 验收口径

- **proto 单测**（`crates/proto/src/http.rs`）：正常 Host / 大小写 / 带端口 / 尾点 /
  无 Host / 重复 Host / 畸形请求行 / 非 ASCII / 超长 / 分片 / h2c 先验知识 / 随机字节不 panic。
- **路由单测**：把「查表 + 协议过滤」抽成纯函数（如
  `route_lookup(routes, host, proto) -> RouteVerdict`），单测四种组合
  （tls 命中 / http 命中 / 未命中 / 协议不符），不依赖 socket。
- **e2e**：扩展现有 `tests/e2e/sni-e2e.sh`（已在 `e2e.yml` 全量里，避免再复制 100 行
  脚手架），断言：
  - 80 端口明文 `curl -H 'Host: alpha.example.com'` → 该隧道计数 +1；后端用真实
    HTTP 服务（或在脚本里起一个最小应答）时再断言内容一致——后端是 `frl echo` 时
    curl 收到非 HTTP 响应会报错，属预期，不作为判据；
  - 未命中域名 → curl 失败 / `000`，两条隧道计数不变，`frl_sni_unmatched_total` +1；
  - `frl bench` 打 4 KiB 非 HTTP 字节 → 连接断开、计数不变；
  - 443 端口 `openssl s_client -servername ...` → 与现有 SNI 用例一致；
  - 同端口两条不同域名（一 tls 一 http）各自命中；
  - `protocol=http` 的端口收到 TLS → 断开且 `reason="protocol"` +1；`protocol=tls`
    的端口收到明文 HTTP → 同理；
  - 现有 8 条隧道与 `frl_tunnels_running` / `wait_client_tunnels` 的期望值随新增隧道同步调整。
- **UI（Playwright，`tests/ui/sdui.spec.ts`）**：新建时选「域名（HTTP / HTTPS）」→
  出现域名与协议、创建成功；列表显示「域名」；若 D5 选 B，编辑抽屉改协议后能在
  数据面生效（至少断言接口返回与表单回显）。

## 10. 实施清单（已实施）

| 层 | 文件 | 改动 |
| --- | --- | --- |
| proto | `crates/proto/src/http.rs`（新增）、`lib.rs` | `parse_host` + 单测；`pub mod http;` |
| 迁移 | `migrations/0005_tunnel_protocol.sql` | `ALTER TABLE tunnels ADD COLUMN protocol TEXT NOT NULL DEFAULT 'tls'` |
| store | `store.rs`、`store/tunnels.rs` | `TunnelRow` / `TunnelSpec` 增加 `protocol`（`TunnelPatch` 仅 D5-B 需要）；`tunnels()` / `tunnels_for_client()` / `tunnel_by_id()` 三处 SELECT 与 `INSERT` 同步；`check_protocol`；`add_tunnel_full` 对 sni 缺省填 `both`；D5 选 B 时加独立 setter |
| store | `store/bundle.rs` | bundle v9 → v10；导出行 / SELECT / UPSERT / 反序列化默认值 |
| 数据面 | `tunnel.rs`、`tunnel/sni.rs` | `Route{ctx, protocol}`；`sniff_host` 首字节分流（单次 peek + 退避轮询）；HTTP 按 Host；reconcile 比较 `protocol` 并置 `structural` |
| 数据面 | `tunnel/counters.rs`、`tunnel/reject.rs` | `DropReason::Protocol`（`COUNT` / `ALL` / `as_str`）；`RejectKey::Protocol` 与文案 |
| 管理面 | `admin/tunnels.rs`、`admin/ui/pages/tunnels.rs` | 入参 / 返回 `protocol`；协议列改名；表单域名 + 协议字段；编辑抽屉按 D5 |
| 指标 | `admin/health.rs`、`docs/implementation-plan/03-server-design.md` | `frl_sni_unmatched_total` HELP 扩为「域名端口无匹配路由」；丢弃原因列表补 `protocol` |
| 测试 | proto 单测、路由纯函数单测、`tests/e2e/sni-e2e.sh`、`tests/ui/sdui.spec.ts` | 见 §9 |
| 文档 | 本册、`01-architecture.md`（ADR-019）、`docs/implementation-plan.md` 索引、`docs/changes/` | 实现后回写「实现记录」 |

## 11. 后续（不在本轮）

- 通配符 `*.example.com`（最长后缀优先）与多域名一隧道；
- 一条隧道双入口（`http_port` + `https_port`），省掉「80 / 443 两条隧道」；
- 未命中返回 421 / 444 等状态码（仍不终结 TLS，仅明文可做）；
- 明文 HTTP/2（h2c）解析；
- 把 accept 限速提前到域名解析之前（慢速连接治理，与 SNI 一并处理）；
- TLS 终结 + 证书生命周期 + L7 路由（需另立 ADR，工作量完全不同）。

## 12. 实现记录（2026-12-15）

### 落地内容

- **proto**：新增 `crates/proto/src/http.rs`（`parse_host` + `is_hostname` + 单测），`lib.rs`
  导出 `pub mod http`。严格按 §6 解析边界实现（`CRLFCRLF` 结束、Host 唯一、去端口/尾点、
  ASCII 小写、h2c 先验知识不解析、任意字节不 panic）；store 的 `is_hostname` 改为复用同一份
  校验，避免两端规则漂移。
- **迁移**：`migrations/0005_tunnel_protocol.sql` 单条 `ALTER TABLE tunnels ADD COLUMN
  protocol TEXT NOT NULL DEFAULT 'tls'`（不加 CHECK，理由见 §4）。
- **store**：`TunnelRow` / `TunnelSpec` / `TunnelPatch` 增 `protocol`；`TunnelRow` 三处
  SELECT 与 `add_tunnel_full` INSERT 同步；`check_protocol` 落在 store（非 sni 传非 `tls` 一律
  422）；默认值双轨：`add_tunnel_full` 对 `kind='sni'` 缺省填 `both`（D2）；D5 选 B 落地
  `TunnelPatch.protocol`（D5 选 B；原独立 `set_tunnel_protocol` 2026-12-30 已并入 `patch_tunnel`）。`store/bundle.rs` v9 → v10，导出 SELECT /
  `TunnelExport` / 导入 UPSERT 带 `protocol`，旧 bundle 缺键 `serde(default)` 按 `tls` 还原。
- **数据面**：`tunnel/sni.rs` 路由条目改为 `Route { ctx, protocol }`（查表 + 协议过滤抽成纯
  函数 `route_lookup` 并有四种组合单测）；`SniRuntime` 增 `protocol`；`reconcile_sni` 比较
  `protocol` 并置 `structural`；`handle()` 经 `sniff_host()` 先等可读再分配 4 KiB 缓冲，
  一次 peek 同时定分流方向（`0x16` → TLS SNI，其余 → HTTP Host；HTTP 头超 4 KiB 扩到
  8 KiB），统一 3 s deadline；协议不符按隧道计 `DropReason::Protocol`（`reason="protocol"`）
  并按 `RejectKey::Protocol` 文案走拒绝入表；未命中只计 `frl_sni_unmatched_total`。
  循环每轮显式检查 deadline——缓冲已有字节时 `peek` 立即就绪、`timeout_at` 不会再触发，
  只靠它会让「发满数据但不含 `\r\n\r\n`」的连接把解析循环挂死（e2e 首次运行暴露）。
  `reject.rs` 的 `Protocol` 键保留独立文案，不因基数上限被并入 `Other`。
- **管理面 / SDUI**：创建 / PATCH / 视图返回 `protocol`；SDUI 协议列把 `sni` 显示为「域名」、
  类型下拉改「域名（HTTP / HTTPS）」、新增类型字段标签「类型」与协议字段（新建默认 `both`、
  编辑可改）；域名 / 协议字段仅域名隧道显示；`frl_sni_unmatched_total` HELP 扩为域名端口
  无匹配路由（TLS / HTTP 共用）。
- **指标 / 文档**：丢弃原因列表补 `protocol`；01 / 03 / 索引 / AGENTS / 本册同步。

### 性能优化（P0+P1，2026-12-15 晚）

- **只在有新字节时解析/扫描**：`sniff_host()` 用 `progressed = n > read` 守卫，缓冲未增长
  时不重复跑 `server_name` / `header_end`（旧实现每轮都全量扫）。
- **退避轮询**：缓冲未增长时的等待由固定 5 ms 改为 1→2→4→8→16→20 ms 封顶（慢连接 3 s
  内唤醒约 100 次而非 600 次；分片到达的首轮仍 1 ms 以控延迟），每轮显式检查 deadline。
- **合并 peek 与按需缓冲**：先 `readable()` 等首字节（此时才分配 4 KiB，空闲连接零占用），
  一次 `peek` 同时取首字节与域名（旧实现先 peek 1 字节再 peek 一次，每连接 2 syscall）；
  HTTP 头超过 4 KiB 才 `resize` 到 8 KiB。TLS 的 4 KiB 栈数组改为堆上 `Vec`，spawn 的
  连接 future 不再恒带 4 KiB。
- **去重复工作**：`frl_proto::http` 导出 `header_end` / `parse_host_at`，peek 循环判定与
  解析复用同一次 `\r\n\r\n` 定位；删掉 `handle()` 里对解析器已归一化结果的二次
  `normalize_host` 分配。
- 新增单测：`sniff_waits_for_split_http_header`（两段到达）、`sniff_incomplete_header_closes_at_deadline`
  （满 4 KiB 无 `\r\n\r\n` 时 150 ms deadline 收口）、`header_end_and_parse_host_at_match_parse_host`、
  `parser_output_is_normalized_for_lookup`。

### 验证

- `cargo test -p frl-proto`：59 passed（含 http 解析 7 组用例、`header_end_and_parse_host_at_match_parse_host`）；
  `cargo test -p frl`：289 passed（含 `domain_tunnel_protocol_defaults_validation_patch_and_bundle`、
  `sni_tunnel_change_bumps_config_revision` 的协议变更 structural 断言，以及
  `sniff_waits_for_split_http_header` / `sniff_incomplete_header_closes_at_deadline`）。
- 完整门禁 `cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test --all`：
  全绿（`frl` 289、`frl-proto` 59、`frl-transport` 13、`frl-service` 32、`frlc` 45 passed，6 ignored）。
- `bash -n tests/e2e/sni-e2e.sh`：通过。
- e2e：`bash tests/e2e/sni-e2e.sh` 通过（期望 11 条隧道；HTTP Host 命中、both 同端口 TLS+HTTP
  双协议命中、`reason="protocol"` 计数、未命中域名与 4 KiB 非 HTTP 字节只涨
  `frl_sni_unmatched_total` 不污染隧道计数；回归段全部通过；P0+P1 后复跑通过）。
- UI：`cd tests/ui && npx playwright test -g "隧道写操作"`：1 passed（19.9s），覆盖类型下拉 /
  字段标签回归、域名隧道创建、列表「域名」显示、编辑改协议回显与接口落库；P0+P1 后复跑通过。
  跑后无进程/临时目录残留。

### 慢连接治理（P2 部分：TLS 按需扩容 + sniff 并发上限，2026-12-15 晚）

- **TLS 按需扩容**：`sniff_host()` 在 TLS 分支发现记录头声明的总长超过当前缓冲（4 KiB）时，
  扩到 `min(total, MAX_PEEK_BUF=8 KiB)` 继续等整条记录；超过 8 KiB 仍按「无匹配」收口。
  避免后量子混合 ClientHello 一类长握手（已 ~1.7 KB，未来可能更长）在 4 KiB 处被截断误判。
- **每端口 sniff 并发上限**：`SniPort` 抽出 `PortShared { routes, unmatched, sniff, sniff_limited }`，
  每端口一个 `Semaphore(SNIFF_MAX_INFLIGHT=1024)`；`handle()` 在嗅探前 `try_acquire_owned`，
  占不到立即关闭连接（不分配缓冲）、计 `frl_sni_sniff_limited_total`，嗅探结束即释放名额。
  不改 `admit` 闸门顺序，也不引入全局配置（若需可配另立设置项逐项确认）。
- **指标**：新增 `frl_sni_sniff_limited_total`（HELP：域名隧道端口因嗅探阶段并发达到上限被
  立即断开的连接数）；`tunnel.rs` 新增 `Supervisor::sni_sniff_limited_total()`。
- **测试**：`sniff_tls_expands_for_long_record`（6 000 字节声明记录：4 KiB 处不收口、等整条读满）、
  `sniff_tls_stops_expanding_at_max_buf`（12 000 字节声明：在 8 KiB 上限处收口）、
  `sniff_limit_closes_extra_connections_and_counts`（名额占满后超额连接立即关闭并计数）。

#### 验证（本轮）

- 完整门禁 `cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test --all`：
  全绿（`frl` 292、`frl-proto` 59、`frl-transport` 13、`frl-service` 32、`frlc` 45 passed，6 ignored）。
- `bash -n tests/e2e/sni-e2e.sh`：通过（本轮未跑 e2e / UI，需起服务进程按约定先征得同意）。

### 嗅探闸门重排与全局快路径（2026-12-15 晚，链路加固第 1 批）

- **嗅探前全局国家快路径**：`PortShared` 增加 `security` / `geo`，`handle()` 在任何名额分配前
  用 `Security::global_geo()` 规则做判定（`is_open` 直接放行；不查隧道级规则，那是命中域名后
  的事）。全局拒绝的来源立即断开，不占首字节名额、不做嗅探，计
  `frl_geo_denied_total` 与 `frl_geo_global_denied_total`；此处在域名命中前、无法归属
  具体隧道，因此不写该隧道的拒绝连接日志（命中域名后的隧道级国家闸门仍兜底）。
- **首字节等待与解析拆两段**：新增 `FIRST_BYTE_MAX_INFLIGHT=2048` 名额与 `FIRST_BYTE_TIMEOUT=2s`
  独立超时；`wait_first_byte()` 用 1 字节栈上 `peek` 探针确认首字节真正到达（只等 `readable()`
  可能虚假就绪），此时才取解析名额（`SNIFF_MAX_INFLIGHT=1024`、`PARSE_TIMEOUT=3s`），
  `sniff_after_first_byte()` 沿用原 peek/退避解析逻辑。只连不发的空闲连接不再占解析名额，
  也不会再用 1024 条空连接把整端口合法访客挡成 `sniff_limited`。两处超限共用
  `frl_sni_sniff_limited_total`（HELP 同步改为「首字节等待 / 嗅探解析阶段」）。
- **测试**：新增 `sniff_permit_taken_only_after_first_byte`（慢头占解析名额后，下一条已发
  首字节的连接被挡下）、`global_deny_rejects_before_first_byte_gate`（首字节名额为 0 时仍被
  全局名单在快路径断开且不涨 `sniff_limited`）；`sniff_limit_closes_extra_connections_and_counts`
  改为验证首字节名额满立即断开、且空闲连接不占解析名额。
- **验证**：`cargo test --all` 全绿（`frl` 300、`frl-proto` 59、`frl-service` 13、
  `frl-transport` 32、`frlc` 46 passed，6 ignored）；e2e 未跑（需起服务进程，按约定先征得同意）。

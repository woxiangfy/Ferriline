# 方案与实施计划 · 安全设计与可配置策略

> 本文件是 [方案与实施计划](../implementation-plan.md)（v4）的分册；正文按章节拆出，并随实现修订回写，与代码不符时以代码为准。

## 8. 安全设计与可配置策略

### 8.1 分层

| 层 | 目标 | 手段 |
| --- | --- | --- |
| 传输安全 | 防窃听/篡改/中间人 | TLS 1.3（rustls）/ QUIC；自签证书 + SPKI pin（随接入码下发）；明文承载默认禁用携带 token |
| 身份 | 确认「是哪个客户端」 | 每客户端 token（32B 随机），库中只存 SHA-256；过期与轮换；可停用 |
| 授权 | 限制「能做什么」 | 允许的承载、允许的 kind、IP 白名单、目标白名单、并发配额 |
| 抗滥用 | 防爆破/扫描/耗尽 | fail2ban、伪装响应、限速、上限、探测限流 |
| 审计 | 事后可追溯 | 审计日志（配置变更）+ 连接日志（数据面元数据） |
| 管理面 | 防未授权运维 | 单管理员 + Argon2id + 随机会话 ID + CSRF 头校验 + 登录限流；默认只监听 loopback |

### 8.2 配置模型与优先级

字段级合并，后者覆盖前者：

1. **预设** `preset = strict | balanced | compat`（安全基线）
2. **DB `settings.security`**（UI 可改，热生效）
3. **`clients.policy_json`**（单客户端覆盖）

硬约束（代码强制）：

- `allow_insecure` 只能在 TOML 修改；UI/API 无法开启。开启后启动 WARN + UI 横幅。
- 明文承载（`tcp`/`ws`/未加密 `httpupgrade`）默认拒绝携带 token；需 `allow_plaintext_token=true`。是否加密以协商出的握手事实为准（TLS 是否真的完成），不按方式名判断——未加密的 HTTP Upgrade 与 `httpupgrade` 同名。
- `strict` 下单客户端策略只能收紧不能放宽（提交校验，违反返回 `422` 并指出字段）。
- 策略变更必须写审计（含前后 diff）。
- 热生效：新建会话立即生效；已有会话 30s 内 `ConfigSync` 覆盖；`enforce_now` 项（停用、IP 白名单变更）立即断会话。

### 8.3 配置项与默认值（balanced）

```toml
# 以下为默认值示意；实际存 DB，UI 可改
[security]
allow_plaintext_token = false
enroll_ttl_hours      = 0      # 接入码有效期（首次接入截止）：0=不限
token_ttl_days        = 0      # 凭据有效期：0=不限
token_grace_hours     = 24

[security.acl]
ip_allowlist_enabled = false      # true 时未配置白名单的客户端拒绝接入

[security.limits]
max_clients                = 500
max_tunnels_per_client     = 64
max_streams_per_session    = 8192
max_streams_per_client     = 4096
max_udp_sessions_per_tunnel = 8192
max_conns_per_ip           = 256
accept_rate_per_tunnel     = 200   # 次/秒，0=不限

[security.abuse]
fail_window_secs   = 60
fail_threshold     = 5
block_secs         = 600
decoy_response     = "nginx404"    # nginx404 | close | unauthorized
probe_rate_per_min = 60            # 0 = 关闭探测端点

[security.admin]
session_ttl_hours   = 12
max_login_attempts  = 5
```

单客户端策略覆盖：

```json
{
  "allowed_carriers": ["wss", "tls"],
  "allowed_kinds": ["tcp"],
  "ip_allowlist": ["203.0.113.0/24", "198.51.100.7/32"],
  "max_streams": 512,
  "target_allowlist": ["127.0.0.1:22", "10.0.0.0/8"],
  "token_ttl_days": 30,
  "accept_rate_per_tunnel": 50
}
```

### 8.4 预设

| 项 | `strict` | `balanced`（默认） | `compat` |
| --- | --- | --- | --- |
| `tls.min_version`（由预设固定，只读） | `1.3` | `1.3` | `1.2` |
| 允许承载 | 仅加密承载（`tls`/`wss`/`httpupgrade+`/`quic`） | 全部已启用 | 全部含明文 |
| `allow_plaintext_token` | 强制 false | false | true |
| `acl.ip_allowlist_enabled` | 强制 true | false | false |
| `target_allowlist` | 可选（不强制） | 可选（不强制） | 可选（不强制） |
| 每客户端并发流 | 1024 | 4096 | 8192 |
| `fail_threshold` | 3 | 5 | 10 |
| `token_ttl_days` | 30 | 0（不限） | 0（不限） |
| `decoy_response` | `nginx404` | `nginx404` | `unauthorized` |

> 预设只是默认值集合，切换不覆盖已显式配置的字段；UI 展示「当前生效值」。`tls.min_version` 由预设决定（不提供单独覆盖）：`GET /api/security` 的 `tls_min_version` 返回当前生效下限；预设切换时服务端重建数据面 TLS 接收器（`acceptor_from_pem_alpn_min_version`），只影响新连接。

### 8.5 执行点映射

| 阶段 | 校验 | 失败动作 |
| --- | --- | --- |
| `accept` | 全局 IP 黑名单、单 IP 连接上限、fail2ban 状态 | 关闭 / 伪装响应 |
| TLS/QUIC 握手 | 版本与套件、`Host`/`path`、wss 升级头合法性 | 握手失败，计数 |
| `Hello` | `proto_ver`、token 查表、启用、**首次接入截止**、**凭据有效期**、IP 白名单、`carrier` 是否允许、明文承载是否允许带 token | `Error{unauthorized, reason}` 后断开，计数并累加 fail2ban |
| `ConfigSync` / 建流 | 隧道归属、`kind` 允许、流配额 | 关闭流，`policy_denied` |
| 客户端侧 dial | `target_allowlist`（由 客户端强制执行） | 关闭流，`policy_denied` |
| 服务端本机 dial | 目标可达性（`frl_proto::target`）+ 服务端侧来源 ACL / 国家名单 / 限速；**没有** `target_allowlist` | 关闭流 / 快速拒绝 |
| 转发中 | 空闲超时、UDP 会话上限、每隧道速率 | 关闭流 / 丢包 |

> 策略只在连接与流这一层生效，服务端不解析业务载荷（无 DPI）。
>
> **本机归属隧道（`clients.kind='local'`，即「服务端自身」）不经过客户端**，因此
> `target_allowlist` 那一行对它为空：它能连的地址就是服务端进程能连的地址。这是
> 有意为之（否则「把本机服务映射出去」这个用途不成立），代价是安全边界从「客户端
> 所在内网」变成「服务端所在内网」。运维侧对策是把这类隧道与普通隧道一视同仁地套上
> 来源 ACL / 国家名单，并且只由可信管理员创建——创建页对此有明确提示。

### 8.6 token 生命周期

- 生成：32 字节 CSPRNG，base64url（43 字符），仅接入码展示一次；库中存 hex(SHA-256(token))。
- 轮换：`token_prev_hash` 保留 `token_grace_hours`；`POST /api/clients/{id}/token` 的 `grace_hours`（0~720）可按请求覆盖策略默认值，`kick` 与它独立。管理面目前固定传 `kick: true`、不带 `grace_hours`，要留宽限期得直接调接口。
- 两道有效期（相互独立，为空即不限）：
  - `enroll_expires_at`：**必须在此时间前完成首次接入**；超时后即使 token 正确也拒绝（`reason=enroll_expired`）。
  - `token_expires_at`：**凭据的可用期限**；到期后拒绝一切新连接（`reason=token_expired`），已建立的会话在 30s 内断开。
  - 首次接入成功写入 `enrolled_at`；此后只受凭据有效期约束。
- 凭据可追溯性（不泄露明文、**零 schema 变更**）：`token_fingerprint` 是 `token_hash` 前 8 位，只用于工单/审计里指认某一份凭据、以及判断手上的码是不是轮换前的旧码——不可逆，也不能拿来和运维手上的码做匹配（要补发只能重签）。签发时间不入库：没轮换过读 `created_at`，轮换过读 `token_prev_at`；宽限期为 0 的轮换会把 `token_prev_at` 一并清掉，那种情况「何时签发」不可考，故不提供该字段（宁缺勿假）。
- UI 在列表与详情展示「未接入 / 剩余 N 天 / 已过期」，到期前 7 天起在总览页告警。`token_fingerprint` 已在 `/api/clients` 返回，管理面暂未展示。
- 停用：`enabled=0` 立即断会话并在 30s 内拒绝重连。
- 接入码：可随时重新生成（含新 token 或仅换端点）；旧码按宽限期失效。
- 比对：token 不逐字节比较，而是 `SHA-256(token)` 后按 `token_hash` 索引查库，因此**不需要** `ConstantTimeEq`；`subtle` 仅保留在 `transport` 的 SPKI 指纹比对处。
- 管理面密码 Argon2id（`m=64MiB, t=3, p=2`）。

> **为什么不做「明文存库 + 管理端随时复制」**：库文件、每日备份、`config export`、容器卷、支持包与浏览器侧（XSS/扩展）都是泄露通道，而它们与「服务端是否绑公网」无关——所以不设运行期开关，只有「只存哈希」一条路径。运维的真实需求（丢码补发、多机部署）由「按宽限期重签」「每机一码」覆盖；批量装机靠重复调用创建接口，每份码仍只出现一次。

### 8.7 滥用防护

- fail2ban：按 IP 滑动窗口计数，超阈值 `block_secs` 内拒绝，计入 `frl_security_blocked_ips` / `frl_security_blocked_conns_total`。
- 伪装：未通过鉴权的探测不返回产品名与版本；`decoy_response` 可选假 nginx 404 或直接关闭。
- 新连接速率按 IP 限流（60 次/分钟固定窗口），超限直接拒绝并计入 `frl_security_probe_limited_total`。此处的「探测」指未鉴权的扫描式建连，**不是** HTTP 探测端点（`/__frl/probe` 未实现）。
- 资源防护：每 IP 连接上限、每隧道 accept 速率、会话流上限、UDP 会话上限、管理面请求体（`DefaultBodyLimit::max(1 MiB)`）、登录 5 次 / 5 分钟。
- 日志脱敏：token 只打印前 6 位；连接日志只记元数据。

### 8.8 审计

- 范围：登录成功/失败、客户端增删改、**接入码签发**（`client.enroll` / `client.token_rotate`）、踢下线、隧道增删改、策略与预设变更、承载启停、设置变更。
- 字段 `at / actor / action / target / detail(diff, 脱敏) / ip`；同步写；UI 可查；保留 180 天。
- 只读 API `/api/audit`，不支持删单条（仅按保留期清理）。

### 8.9 启动自检与风险提示

启动时检查并输出日志（UI 横幅尚未做）：

- 已实现：管理面绑定非 loopback、`allow_insecure = true`、首次生成自签证书、管理员口令未设置、`preset=strict` 但接入点仍勾选明文方式。
- 未实现：通用「任一接入点勾了明文方式」提示（只在 strict 下告警）、自签证书生成失败/权限异常的专门提示（当前直接启动失败并报错）。

> 实现口径：告警只是提示，真正的拦截点是 `preset` 与 `allow_plaintext_token`，不要靠日志判断安全边界。

### 8.10 `target_allowlist` 是什么（新增，回应疑问）

**定义**：给每个客户端一份「允许连接的内网目标」白名单，形如 `127.0.0.1:22`、`10.0.0.0/8`（可带端口）。客户端在每次建流时强制执行，不在白名单内直接拒绝并回 `policy_denied`。

**它解决什么问题**：服务端配置错一条映射（比如把 `3306` 指向 `10.0.0.1`），或服务端被攻破后下发任意目标，客户端就会变成进入内网的跳板。白名单把「客户端能碰到哪些内网地址」的最终决定权留在客户端一侧，服务端改映射也越不过它。

**默认策略**：**所有预设下都不强制**（当前决定）。为空即「不限制」，UI 需明确标注；需要收紧时由运维在单客户端策略里填。客户端侧仍实现强制执行，只是默认不下发、不校验必填。

**成本**：一旦启用，新建客户端必须先填白名单才能上线，与「零配置即上线」冲突，所以不设为默认。

### 8.11 安全方面明确不做

- **证书生命周期管理**（自带证书、续期、吊销、热重载）：MVP 用自签自动生成 + pin 覆盖（ADR-013），用户不需要也不应该管证书；完整证书体系放到 MVP 之后。
- **mTLS / 客户端证书**：它的价值是「TLS 层强身份 + 可吊销」，但需要一套 PKI（签发、分发、续期、吊销）。当前 token 已能标识客户端，且我们有停用与轮换；在引入「多客户端证书自动签发」之前不做。
- REALITY / uTLS 指纹 / ECH：抗审查手段，与运维工具有关性低。
- DPI / 内容审计 / WAF / 入侵检测 / 多租户强隔离。
- 管理面的完整证书体系（自动续期 / 吊销 / 多证书）：只提供可选自签 TLS 或外部 PEM（见 ADR-011 补充）。

---

### 8.12 策略执行顺序（规范）

> 本节定义「谁先判、谁后判、失败了算谁的」。实现可以调优，但顺序变化必须同步改这里并补用例。
> 当前实现与规范的偏差列在 §8.12.7，修之前不要把它当成既有语义。

#### 8.12.1 七条原则

1. **先拒绝后消耗**：deny 名单、来源 ACL、Geo 放在限速与配额之前；被拒来源不能消耗预算。
2. **先便宜后昂贵**：原子计数、内存判定放在查库、密码学、握手之前。
3. **接入面先身份后授权**：token 与生命周期先判，承载/来源等授权后判。
4. **数据面先来源后资源**：先决定「谁能连」，再决定「有没有资源」。
5. **失败关闭**：规则解析失败、策略 JSON 非法、库不可用一律拒绝，不回退到放行。
6. **单一入口**：同一个判断只能有一个函数（`bridge::admit` / `authorize` / `tunnel::admit`），
   新路径接上它，不复制一份。
7. **一次连接只记一个主原因**：丢弃原因按最先生效的闸门计，不重复计数。

#### 8.12.2 配置装载顺序

1. `preset.baseline()` 作为基线；
2. `settings.security` 的 patch 按字段覆盖；
3. 合并后的 `Settings` 做范围与组合校验；
4. 单客户端 `policy_json` 解析 → 字段校验 → `strict` 收紧校验；
5. 任一步失败按「拒绝接入」处理，不按「默认放行」处理。

关键约束：**`strict` 收紧校验必须针对「合并后的生效值」，不能只看本次提交的字段**。
否则「当前已是 strict + 只提交 `preset=strict`」会让历史上显式放宽的字段继续生效。

#### 8.12.3 接入面（每连接）

| 序 | 检查 | 失败动作 | 计数 |
| --- | --- | --- | --- |
| 1 | fail2ban 封禁 | 直接关闭 | `blocked_conns` |
| 2 | 探测限流（每 IP 每分钟） | 直接关闭 | `probe_limited` |
| 3 | 全局 / 单 IP 连接上限 | 直接关闭 | 日志 + 告警 |
| 4 | 承载协商 + TLS/QUIC 握手超时 | 关闭 | 仅日志 |
| 5 | 首流 + `Hello` 帧超时 | 关闭 | 仅日志 |
| 6 | 协议版本闸门 | `Error{protocol_mismatch}` 后断开 | `proto_reject` |
| 7 | token 查表 | `Error{unauthorized}` | **fail2ban** |
| 8 | 客户端启用状态 | `Error{disabled}` | 仅计数/日志 |
| 9 | 首次接入截止 | `Error{enroll_expired}` | 仅计数/日志 |
| 10 | 凭据有效期 | `Error{token_expired}` | 仅计数/日志 |
| 11 | 单客户端策略解析 | `Error{policy_denied}` | 仅日志 |
| 12 | 承载允许（客户端策略 + 预设） | `Error{carrier_denied}` | 仅日志 |
| 13 | 客户端 IP 白名单 | `Error{ip_denied}` | 仅日志 |
| 14 | 明文承载携带 token | `Error{plaintext_denied}` | 仅日志 |

> **只有第 7 步（token 无效）计入 fail2ban。** 第 8~14 步是「有身份但被策略拒绝」，
> 让它们计入封禁会把「凭据过期 / 配置写错 / 来源不在白名单」的合法客户端及其 NAT 邻居
> 一起拉黑，而且封禁发生在 accept 阶段，客户端连 `Error` 帧都收不到。

#### 8.12.4 数据面（每连接 / 每包）

| 序 | 检查 | 说明 |
| --- | --- | --- |
| 1 | 长度与格式（UDP） | 超长包直接丢弃 |
| 2 | 隧道 CIDR 黑白名单 | deny 优先；空 allow 不限 |
| 3 | 国家黑白名单（全局 ∧ 隧道，一次分类） | deny 优先；全局 deny ∪ 隧道 deny、全局 allow ∩ 隧道 allow；私网不受 allow 收窄 |
| 4 | 目标健康 | 已判死则快速拒绝，不进入配额 |
| 5 | 每隧道 accept 速率（TCP/SNI） | 只统计通过来源检查的连接 |
| 6 | 并发流配额 / UDP 会话上限 | 通过来源检查后再占资源 |
| 7 | 客户端在线与会话可用 | 取不到会话直接失败 |
| 8 | 开流、写流头、转发 | 进入 relay 后不再做来源判定 |

> 存量 TCP 连接不会因规则变化被重判；UDP 因逐包判定会立即生效。这是现有语义，不是缺陷。

#### 8.12.5 规则内部的优先级

- `deny` 永远优先于 `allow`；命中即拒绝，不再看其它名单。
- `allow` 为空表示不限制；非空时来源必须命中。
- CIDR 与国家的组合：`deny` 取并集，`allow` 取交集。
- 私网 / 回环 / 链路本地在 Geo 查表为空时放行；未知公网 IP 在 allow 模式拒绝、deny 模式放行。
- 任一规则解析失败 → 该维度按「拒绝一切」兜底，并打 `error`。
- **全局国家名单是下限**：隧道只能收窄、不能放宽（全局 deny 无法被隧道 allow 抵消，
  全局 allow 也无法被隧道放宽）。全局与隧道都非空且 allow 交集为空时，运行期全拒——
  这是「逐批收紧」的正常中间态，写入只告警不阻断。

#### 8.12.6 计数、审计与日志

- 一次连接只记一个主丢弃原因（`rate_limit` / `acl` / `geo` / `target_down` / `quota` / ...）。
- fail2ban 只认「凭据无效」；策略拒绝、协议不兼容、过期与停用都不计入。
- 配置变更写审计（含前后 diff）；数据面只写连接日志元数据，不记录业务载荷。
- 来源类拒绝（CIDR）用 `debug` 级别打日志（默认级别不输出，避免扫描流量放大日志）。
- **国家拒绝必须留痕**：首条 `warn`（含 `tunnel_id`、来源、国家/地区、`scope=global|tunnel`、
  拒绝原因），之后同一隧道每 60s 一条 `info` 汇总（带被合并的条数）。一条连接一行日志
  等于给扫描者一个放大器，所以按窗口节流而不是逐条打印。
  指标：`frl_geo_denied_total`（总量）+ `frl_geo_global_denied_total`（全局归因），
  两者之差即隧道名单拦下的。

#### 8.12.7 实现状态

**已按本节修复（2026-12-11）**

| 级别 | 原偏差 | 修复方式 |
| --- | --- | --- |
| P1 | `strict` 收紧校验只看本次提交的字段，历史放宽值在切换 strict 后继续生效 | `Patch::merge_from` 做类型化合并，`patch_security` 对**合并后的生效值**再跑 `check_strict_tightening`；同时把 `fail_threshold=0`、`token_ttl_days=0`、`enroll_ttl_hours=0` 视为放宽 |
| P2 | 第 8~14 步的拒绝也计入 fail2ban | `Rejected` 增加 `count_failure`，只有 token 无效为 `true`；`session.rs` 仅在该字段为真时累计封禁 |
| P2 | 数据面先限速后 ACL，被拒来源仍消耗 accept 配额 | `tunnel::tcp::gate()` 顺序改为 **CIDR → Geo → 健康 → 限速**，限速只统计真正会进入转发的连接 |

**已落地（2026-12-11）**：数据面 per-tunnel 国家黑白名单已按本节顺序接入
（第 3 步），设计见 [11-geo-ip-acl.md](11-geo-ip-acl.md)。

**已落地（2026-12-13）**：第 3 步升级为「全局 + 隧道两级、一次分类」。全局名单在
`settings.security.allow_countries / deny_countries`，隧道名单不变，合成规则为
`deny` 并集 + `allow` 交集；规则编译成比特集、按全局代际缓存，热路径
「2 次原子读 → 1 次查库 → 1~2 次位测试」。设计见
[13-global-geo-acl.md](13-global-geo-acl.md)。

**仍待修**

| 级别 | 偏差 | 位置 | 建议 |
| --- | --- | --- | --- |
| P3 | DB 中任一字段越界会整体回落到预设基线，可能把其它已收紧字段一起放宽 | `security::load_from_db` | 逐字段回落，或保留上一份有效快照并告警 |
| P3 | 提交 `null` 与「不提交」等价，无法清除历史覆盖 | `admin/policy_api.rs` 合并逻辑 | 明确「重置为基线」的写法（null = 删除覆盖），并在 UI 暴露 |
| P3 | `probe_rate_per_min` 统计所有建连，包含已通过鉴权的正常会话 | `bridge::admit` | 改名或在 Hello 成功后退还额度；至少文档写清 |


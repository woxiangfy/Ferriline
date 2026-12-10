# 方案与实施计划 · 安全设计与可配置策略

> 本文件是 [方案与实施计划](../implementation-plan.md)（v4）的分册，正文按章节原样拆出，内容未改写。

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
- 明文承载（`tcp`/`ws`/未加密 `httpupgrade`）默认拒绝携带 token；需 `allow_plaintext_token=true`。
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
| `tls.min_version` | `1.3` | `1.3` | `1.2` |
| 允许承载 | 仅加密承载（`tls`/`wss`/`httpupgrade+`/`quic`） | 全部已启用 | 全部含明文 |
| `allow_plaintext_token` | 强制 false | false | true |
| `acl.ip_allowlist_enabled` | 强制 true | false | false |
| `target_allowlist` | 可选（不强制） | 可选（不强制） | 可选（不强制） |
| 每客户端并发流 | 1024 | 4096 | 8192 |
| `fail_threshold` | 3 | 5 | 10 |
| `token_ttl_days` | 30 | 0（不限） | 0（不限） |
| `decoy_response` | `nginx404` | `nginx404` | `unauthorized` |

> 预设只是默认值集合，切换不覆盖已显式配置的字段；UI 展示「当前生效值」。

### 8.5 执行点映射

| 阶段 | 校验 | 失败动作 |
| --- | --- | --- |
| `accept` | 全局 IP 黑名单、单 IP 连接上限、fail2ban 状态 | 关闭 / 伪装响应 |
| TLS/QUIC 握手 | 版本与套件、`Host`/`path`、wss 升级头合法性 | 握手失败，计数 |
| `Hello` | `proto_ver`、token 查表、启用、**首次接入截止**、**凭据有效期**、IP 白名单、`carrier` 是否允许、明文承载是否允许带 token | `Error{unauthorized, reason}` 后断开，计数并累加 fail2ban |
| `ConfigSync` / 建流 | 隧道归属、`kind` 允许、流配额 | 关闭流，`policy_denied` |
| 客户端侧 dial | `target_allowlist`（由 客户端强制执行） | 关闭流，`policy_denied` |
| 转发中 | 空闲超时、UDP 会话上限、每隧道速率 | 关闭流 / 丢包 |

> 策略只在连接与流这一层生效，服务端不解析业务载荷（无 DPI）。

### 8.6 token 生命周期

- 生成：32 字节 CSPRNG，base64url（43 字符），仅接入码展示一次；库中存 hex(SHA-256(token))。
- 轮换：`token_prev_hash` 保留 `token_grace_hours`；可勾选「立即踢出」。
- 两道有效期（相互独立，为空即不限）：
  - `enroll_expires_at`：**必须在此时间前完成首次接入**；超时后即使 token 正确也拒绝（`reason=enroll_expired`）。
  - `token_expires_at`：**凭据的可用期限**；到期后拒绝一切新连接（`reason=token_expired`），已建立的会话在 30s 内断开。
  - 首次接入成功写入 `enrolled_at`；此后只受凭据有效期约束。
- UI 在列表与详情展示「未接入 / 剩余 N 天 / 已过期」，到期前 7 天起在总览页告警。
- 停用：`enabled=0` 立即断会话并在 30s 内拒绝重连。
- 接入码：可随时重新生成（含新 token 或仅换端点）；旧码按宽限期失效。
- 比对：token 不逐字节比较，而是 `SHA-256(token)` 后按 `token_hash` 索引查库，因此**不需要** `ConstantTimeEq`（`subtle` 依赖已移除）。
- 管理面密码 Argon2id（`m=64MiB, t=3, p=2`）。

### 8.7 滥用防护

- fail2ban：按 IP 滑动窗口计数，超阈值 `block_secs` 内拒绝，计入 `frl_security_blocked_ips` / `frl_security_blocked_conns_total`。
- 伪装：未通过鉴权的探测不返回产品名与版本；`decoy_response` 可选假 nginx 404 或直接关闭。
- 新连接速率按 IP 限流（60 次/分钟固定窗口），超限直接拒绝并计入 `frl_security_probe_limited_total`。此处的「探测」指未鉴权的扫描式建连，**不是** HTTP 探测端点（`/__frl/probe` 未实现）。
- 资源防护：每 IP 连接上限、每隧道 accept 速率、会话流上限、UDP 会话上限、管理面请求体（**当前是 axum 默认 2 MiB，未显式设置**，F5）、登录 5 次 / 5 分钟。
- 日志脱敏：token 只打印前 6 位；连接日志只记元数据。

### 8.8 审计

- 范围：登录成功/失败、客户端增删改、接入码查看与重置、token 轮换、踢下线、隧道增删改、策略与预设变更、承载启停、设置变更。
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

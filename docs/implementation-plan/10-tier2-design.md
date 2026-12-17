# 第二梯队能力设计（0.2 之后）

> 承接 2026-12-09 的能力建议与第一梯队的落地（`b9665e8`）。第一梯队解决的是
> **接入决策层**的四件事（SNI 分流 / 隧道 ACL / 健康检查 / 限速），第二梯队解决的是
> **可用性与运维面**的五件事。
>
> 本册是**可开工的设计**，不是意愿清单：每项都写清数据模型、协议影响、失败语义、
> 验收口径与「不做什么」。凡是需要产品决策的地方，都标了决策点。
>
> **状态（2026-12-10）**：C、D、E 已按本册落地，实现说明见 `docs/changes/2026-12-10.md` §3；
> A、B 仍是设计。与原设计的偏差只有一处：E 的入口页面需要在前缀下额外挂一次 `{prefix}/`
> ——axum 的 `nest` 把 `/abc` 映射到内部 `/`，但 `/abc/` 映射到空路径、不匹配 `/` 路由
> （表现是「手敲地址 404、探针却正常」）。

## 0. 为什么是这五件

判断标准只有三条（与 2026-12-09 的建议一致）：

1. 能不能复用现有 `relay` / 隧道 supervisor / 配置下发，而不是新造一条数据面？
2. 会不会引入新的生命周期管理（证书、账号、外部依赖）？
3. 会不会破坏「服务端集中定义端口映射」这个模型？

五条都过线，且都指向**同一类痛点**：现在的系统「能跑」，但一旦要长期跑，就会遇到
「主客户端一挂隧道就死」「弱网下承载越换越差」「配置改错退不回去」「管理面在内网裸奔」
「管理端口一被扫到就天天挨爆破」。

| 项 | 用户场景 | 落点 | 成本 | 风险 | 建议顺序 |
| --- | --- | --- | --- | --- | --- |
| C 配置快照与回滚 | 改错一条策略导致全站 502，想「退回去」 | `store/bundle` + 新表 + 两个 API | 1~1.5 天 | 低 | **1** |
| D 管理面可选自签 TLS | 单机部署没有反代，管理口令明文过内网 | `admin.rs` + 现成 `cert.rs` | 1 天 | 低 | **2** |
| E 管理面随机入口路径 | 管理端口暴露在公网/大内网，登录页被日夜扫描与爆破 | `admin.rs` 路由 + 一个配置项 + 本地 path 文件；探针/监控改走前缀 | 1 天 | 低（URL 可见变更） | **2（与 D 同批）** |
| B ~~客户端多承载择优~~ | 前提被 ADR-014 推翻 | —（见 §2） | — | — | 已作废 |
| A 同隧道多客户端主备 | 主客户端断网，对外服务整条隧道不可用 | `tunnel` supervisor + 迁移 0007 + 管理面 | 4~5 天 | 中高（端口归属与统计口径要重定义） | **4** |

顺序理由：C、D、E 不动协议、不动数据面，一天量级，先把「能退回去」和「管理面不裸奔 / 不挨扫」
补齐；三者里 D 与 E 是同一块代码（`admin.rs`），合并成一批做能少改一次路由。
B 已作废（ADR-014 改了接入面与客户端会话模型，原「多承载择优」的前提消失）。A 最贵，且它有一条
必须先被接受的产品语义（见 §1.6）；A 与 ADR-014 的选路共用 `registry` 改动，**先落 ADR-014 再做 A 更省**。

---

## 1. A. 同隧道多客户端主备（1:N）

### 1.1 目标与非目标

**目标**：同一条对外隧道由多个客户端共同承载。主客户端离线时，**新连接**自动落到备用客户端，
对外端口与域名不变。

**非目标**：

- 不做 TCP 连接迁移（技术上不可行，见 §1.6）。
- 不做跨客户端的数据同步（各成员连自己的内网目标，这才是主备的价值：不同机房的同一服务）。
- 不做自动扩缩容（成员仍是管理员显式添加的）。

### 1.2 现状约束（改之前必须知道的四件事）

| 约束 | 位置 |
| --- | --- |
| `tunnels.client_id` 是单值，一条隧道只属于一个客户端 | `migrations/0001_init.sql`、`store.rs::TunnelRow` |
| `forward` 用 `registry.session_of(ctx.client_id)` 取该客户端当前会话（ADR-014 后是「在它的多条会话里按策略挑一条」），取不到就 `bail!` | `tunnel/tcp.rs` |
| 端口冲突判定按 `(kind, public_port[, sni_host])` **全局唯一** | `store/tunnels.rs::add_tunnel_full` |
| 配置按客户端下发，每个客户端只看到自己的隧道（流头里的 `tunnel_id` 也是自己的） | `confighub.rs`、`bridge.rs` |

第四条尤其重要：它意味着**不需要改协议**也能做 1:N——只要服务端在选路时用「被选中成员」
的 `tunnel_id` 写流头。

### 1.3 数据模型（迁移 `0007_tunnel_groups.sql`）

```sql
-- 组：同一对外端口的多个成员；group_id 为 NULL 表示存量独立隧道，行为完全不变
ALTER TABLE tunnels ADD COLUMN group_id INTEGER;
ALTER TABLE tunnels ADD COLUMN role TEXT NOT NULL DEFAULT 'standby'; -- primary | standby
ALTER TABLE tunnels ADD COLUMN weight INTEGER NOT NULL DEFAULT 100;
CREATE INDEX idx_tunnels_group ON tunnels(group_id) WHERE group_id IS NOT NULL;
```

约束在 store 层校验（不只靠 DB，报错要能说清是谁占的）：

- 同组内：`kind`、`public_port`、`sni_host` 必须一致；`client_id` 必须互不相同；
  `name` 组内唯一；**恰好一条 `role='primary'`**。
- 不同组之间：仍按现有四层协议口径判定端口冲突（`tcp`/`sni` 抢同一 TCP 端口，`udp` 独立）。
- 组内成员允许各自不同的 `target_host:target_port`（这是主备的核心价值）。
- `group_id IS NULL` 的行不做任何新校验，存量行为逐字保持。

### 1.4 监听与选路

**监听归属**：仍以「组」为单位绑一个 listener（key = `group_id ?? tunnel_id`）。组成员不各自
bind，避免同一端口抢绑。`TunnelCtx` 由「单成员」改成「组成员列表 + 策略」：

```rust
struct Member {
    tunnel_id: i64,      // 写流头用这个，不是组的
    client_id: i64,
    client_name: String,
    health: Arc<AtomicU8>,
    role: Role,          // Primary | Standby
    weight: u32,
}

struct TunnelCtx {
    group: Option<i64>,
    members: Vec<Member>,
    // 其余（connlog / counters / policy / rate / security）不变
}
```

**选路**（`forward` 第一步，替代 `session_of(ctx.client_id)`）：

1. 过滤：`registry` 里无在线会话的成员、`health == down` 的成员直接排除（复用 §11 的 `admit()` 口径）。
2. 策略 `primary-first`（默认）：取 `role=primary` 的在线成员；不在线则按 `weight` 降序取第一个在线 standby。
3. 策略 `weighted`：平滑加权轮询（Nginx SWRR），跳过不可用成员。
4. 全不可用：**立即断开**，不进队列、不重试（对用户表现为「秒失败」，符合第一梯队健康检查的语义）。
5. 选中后：`session_of(member.client_id)` → 写 `StreamHead::new(member.tunnel_id, Tcp)` → `relay_limited`。
   统计记到**组成员**上，组级指标是成员的求和（UI 折叠展示）。

**回切（failback）**：默认**关闭**。开启后需要连续 `failback_secs`（默认 60s）primary 在线
才回切，避免主备抖动导致「新连接一半去主一半去备」。这条要写进 UI 提示。

### 1.5 状态与观测

- 隧道状态：新增 `partial`（部分成员在线）。`running` 只在全部成员在线时使用。
- `/metrics` 新增：`frl_tunnel_members_total{group}`、`frl_tunnel_members_online{group}`、
  `frl_tunnel_failover_total{group}`（选路时跳过 primary 的次数，这是「主备真的切过」的证据）。
- 管理面：组折叠为一行，展开显示成员（客户端、target、health、在途连接数、权重）。

### 1.6 必须写进 UI 与文档的语义边界

> **TCP 连接无法迁移。切换只对新建连接生效，已建立的连接会随主客户端下线而中断。**

不写清楚这条，产品预期一定错——用户会以为「主备 = 长连接不断」。UDP 会话同理：会话表按
`(成员, peer)` 绑定，成员切换后旧会话随 janitor 回收，新包落到新成员（源端口不变，
但对端看到的回包源仍是同一公网端口，所以对用户无感）。

### 1.7 协议影响

**无 wire 变更**：每个客户端仍只收到自己那条隧道（自己的 `tunnel_id`、自己的 target），
流头格式不变，不需要提升 `PROTO_VER`。

> 决策点：如果以后要做「组内任意客户端都能接同一条 `tunnel_id`」，就必须改协议（`TunnelDef`
> 增加组成员与角色）。本设计**刻意不做**——它会把「服务端集中定义」变成「端上协商」，
> 收益不抵复杂度。

### 1.8 风险

| 风险 | 对策 |
| --- | --- |
| 端口冲突判定放宽后出现「两条同端口不同组」 | 管理面按组展示；`used_ports` 按组去重；创建接口对新组做一次全局冲突检查 |
| primary 行被禁用/删除后监听悬空 | 监听跟组走，primary 只是策略角色；组内无成员时随组一起拆除 |
| 统计口径混乱（组级 vs 成员级） | 成员级为唯一真相，组级永远由成员求和生成，不单独计数 |
| 迁移不可逆 | 只增列；`group_id IS NULL` 保留旧路径；回滚只需忽略新列 |

### 1.9 验收

`tests/e2e/failover-e2e.sh`：

1. 两个客户端 + 一个 `tcp` 组（primary/standby），各连自己的 echo。
2. 200 条并发连接全部成功，计数落在 primary 成员上，组级 = 成员求和。
3. `kill` primary 客户端进程 → 新连接 100% 落到 standby（200 条零失败），
   `frl_tunnel_failover_total` 增加。
4. `frl_tunnel_members_online{group}` 从 2 变 1，状态为 `partial`。
5. primary 重启 → 默认不回切（`failback=false` 下计数仍落 standby）；开 `failback_secs=5` 后 5s 内回切。
6. `group_id IS NULL` 的普通隧道行为不变（复用现有 `tcp-e2e.sh`）。

### 1.10 工作量

迁移与 store 校验 0.5 天；`TunnelCtx` 改组成员 + 选路 1.5 天；管理面与指标 1 天；e2e 与文档 1 天 → **4~5 天**。

---

## 2. B. 客户端多承载择优（已作废，由 ADR-014 取代）

> 本节只保留结论，不再按原方案实施。

原设计把「承载」当成「端口」的属性（8024 tls / 8026 wss / 8028 httpupgrade / 8027 udp quic），
客户端按接入码里 `rank` 顺序试、失败 3 次才换下一个，于是想出「并发探路 + EWMA 打分」来挑更好的。
这个前提已被 **ADR-014（接入面按传输族建模，族内承载自协商，客户端多会话并行）** 推翻：

- 接入面按**传输族**建模，一个 TCP 接入点内部承载由协商决定 → 接入码里不再有多个候选承载可按序试；
- 客户端**同时**持有 TCP 与 UDP 多条会话 → 不存在「挑一个」，只有「多条会话之间怎么选路」；
- 选路由 ADR-014 第 4 条定义（进 DB，默认主备），实现落点从 `client/carrier` 移到 `registry` + `tunnel/`。

仍然有效的一条残值：**接入点建连探测用 3s 超时、失败即放弃**，避免 UDP 被屏蔽时在启动阶段白等
10s 建连超时；该口径并入 ADR-014 第 3 条，随 ADR-014 一起验收。

---

## 3. C. 配置快照与回滚（已实现）

### 3.1 现状

`config_revision` 只是 settings 里的一个自增计数器（`store/settings.rs`），`export_config`
能导出 bundle（`store/bundle.rs`），但**没有历史**——改错了只能靠人肉重建。

### 3.2 设计

```sql
CREATE TABLE config_snapshots (
    revision    INTEGER PRIMARY KEY,
    actor       TEXT NOT NULL,
    reason      TEXT NOT NULL DEFAULT '',
    bundle_json TEXT NOT NULL,
    created_at  INTEGER NOT NULL
);
```

- **写入点唯一**：所有改配置的管理端点都已汇聚到 `store::bundle`，在**同一事务**里先落快照、
  再 `bump_config_revision`。这一步不做「异步补写」，避免快照与真实状态错位。
- **API**：`GET /api/config/snapshots?limit=50`（列表，不含 bundle 正文）、
  `GET /api/config/snapshots/{revision}`（含 bundle，用于 diff）、
  `POST /api/config/rollback {revision}`。
- **回滚语义**：回滚本身也生成一条快照（`reason = "rollback to N"`），所以「回滚的回滚」可用。
  回滚后 `tunnels.notify()` 让 supervisor 收敛，不需要重启。
- **保留**：默认 50 份 / 90 天，清理并进现有 janitor 任务。
- **审计**：rollback 必须写审计（谁、从哪条到哪条），这是唯一能追溯「谁把配置改回去」的记录。

### 3.3 不做

- **不备份 schema**：迁移单向，回滚只覆盖可配置项（隧道、客户端、策略、设置）。
  文档里要写死这一句，否则用户会拿三天前的快照去救一次迁移失败。
- **不做自动回滚**：配置错导致隧道挂，需要人判断是「配置错」还是「目标挂了」。

### 3.4 验收

1. 连续改 3 次配置（改端口、加隧道、改策略）→ `GET /api/config/snapshots` 返回 3 条。
2. `POST /api/config/rollback {revision: 1}` → 隧道列表/策略与该快照一致，supervisor 在 1s 内收敛
   （`frl_tunnels_running` 对上）。
3. 再回滚到「回滚前」那条快照 → 回到第 3 次修改后的状态（证明快照写入无遗漏）。
4. 审计里能看到两条 rollback 记录。

### 3.5 工作量

表与清理 0.5 天；事务内落快照 + 3 个 API 0.5 天；UI 列表与 diff 0.5 天 → **1~1.5 天**。

---

## 4. D. 管理面可选自签 TLS（已实现）

### 4.1 现状

管理面只有 HTTP。非目标里写的是「走反代」，但单机/小规模部署往往没有反代，管理口令与
CSRF token 明文过内网。

现成材料：`cert.rs` 已有 `ensure_cert()` / `generate_self_signed()`（rcgen，ECDSA P-256），
数据面的自签证书就是它生成的。

### 4.2 设计

```toml
[admin]
tls = true                 # 默认 false，保持现网行为
# 可选：用外部证书（反代/企业 CA 场景）
tls_cert = "/etc/frl/admin.crt"
tls_key  = "/etc/frl/admin.key"
```

- 自签时复用 `cert.rs`，证书 SAN 覆盖 `localhost`、`127.0.0.1` 与配置的 `admin.public_url` 主机名。
- **首次启用打印证书 SHA-256 指纹**（`openssl x509 -fingerprint -sha256` 同口径），用户核对后
  再接受浏览器警告——这是自签唯一可用的信任锚。
- 只开 TLS 时**不再监听 HTTP**（不做 80→443 跳转，避免两套面、两套 Cookie 语义）。
- Cookie 加 `Secure`；HSTS **不开**（自签下 HSTS 会把用户锁死在警告页）。
- 保持与 `security.strict` 的联动：`strict` 下若 `tls=false`，启动自检告警（与明文承载同口径）。

### 4.3 验收

1. `tls=true` 启动后 `curl -k https://127.0.0.1:18080/healthz` → 200；同端口 `http://` 失败。
   （与 E 同批落地时这条改为 `{prefix}/healthz`，见 §5.8 第 3 条。）
2. 登录响应 `Set-Cookie` 带 `Secure`。
3. 打印的指纹与 `openssl x509 -fingerprint -sha256 -in <cert>` 一致。
4. `tls=false`（默认）下行为与现在逐字一致（现网升级不受影响）。

### 4.4 工作量

配置项 + 启动分支 + 指纹打印 0.5 天；e2e（`curl -k` / `--fail http`）与文档 0.5 天 → **1 天**。

---

## 5. E. 管理面随机入口路径（已实现）

### 5.1 目标与非目标

**目标**：管理页与全部管理 API 只在**一段随机生成的前缀**下可达；前缀之外的任何路径一律
**直接断开连接、不回任何字节**（不是 404：404 仍然等于承认「这个端口后面有服务」，
`application/json` 的 404 更进一步声明「后面是一个 JSON API」）。

**一条硬约束：没有例外。** `/healthz`、`/readyz`、`/metrics`、`/favicon.ico` 全部在前缀下，
根路径不留任何可达端点。这条不接受「探针不好配」为由的让步——探针的配法在 §5.3 给了。

**非目标**（三条都要写进文档和 UI 提示，否则会被当成安全边界）：

- **不是访问控制**。前缀只是把「自动扫描」这一层挡掉（它占实际攻击的绝大多数），
  挡不住有针对性的嗅探与已知前缀的爆破。口令强度、登录限流、CSRF、审计一条都不能省。
- **不做路径轮换**。定时换前缀 = 书签、脚本、监控全部失效，且换的瞬间旧前缀会进日志。
  需要换时走 CLI 显式重置（§5.5）。
- **不动认证与授权模型**。`/api/*` 的 401/403 语义、CSRF 校验、Cookie 属性全部保持现状，
  只是整体挪到前缀下。

### 5.2 配置与生成

```toml
[admin]
bind = "127.0.0.1:8080"
# "auto"（默认，首启生成后固定）| "/"（根路径）| 显式路径如 "/k7m2p9x4q1" 
path = "auto"
```

- **生成**：`auto` 且 `data_dir/admin.path` 不存在时，取 16 字节 CSPRNG → base64url 无填充
  取前 22 字符（与 `auth::random_secret()` 同一套原料，字符集 `A-Za-z0-9-_` 全路径安全），
  写文件（权限 `0600`）。之后**只读文件**，重启不变。
- **优先级**：显式 `path` > `admin.path` 文件 > 生成。显式配置与文件不一致时以配置为准，
  同时 `warn` 一句「文件里的旧前缀已过期」，避免「改了没生效」这类最难查的问题。
- **校验**（启动即失败，不静默回落）：
  - 长度 8..=64；只允许 `[A-Za-z0-9_-]`，首字符不能是 `-`；
  - 不能以 `api`、`healthz`、`readyz`、`metrics`、`favicon` 开头——不是安全问题，是排障时
    人会下意识把 `/apiXXX/healthz` 读成 `/api/...`，日志里也难区分；
  - 不允许 `.`、`%`、`/`、`\`、`//`（防 `..` 与编码歧义）。`auto` 生成的字符集天然满足。
- **文件不进配置 bundle**：`export_config` 只导库里的东西，前缀是数据目录里的本地文件。
  否则一次「导出配置发给同事」就把加固送出去了。

**与 `AGENTS.md`「唯一配置源」约定的关系**：那份约定写的是「TOML 只允许 `data_dir`、
`[admin] bind`、`[security]`、`[log]` 四项」。`path` 与 `bind` 属于**同一层**——它决定
「怎么到达管理面」，不可能由管理面自己下发（鸡生蛋），所以只能是 bootstrap 配置。
而 `data_dir/admin.path` 存的是**生成出来的状态**（与自签证书、DB 文件同类），不是第二个
配置源：显式 `path` 永远优先，文件只在 `auto` 下被读一次。落地时同步把 `AGENTS.md` 那条
从四项改成五项，并写明判断标准——**「决定如何到达系统」的键属于 bootstrap 层，其余一律进 DB**。

### 5.3 路由形态（没有例外）

```
{prefix}/                 管理页（shell）
{prefix}/api/...          全部管理 API（登录也在里面）
{prefix}/favicon.ico
{prefix}/healthz          存活探针
{prefix}/readyz           就绪探针
{prefix}/metrics          Prometheus 抓取
其他一切（含 /、/healthz、/readyz、/metrics）   直接断连（零字节）
```

前缀之外**不进路由**：请求在 hyper 的 service 层就被判掉（`admin.rs` 的 `GuardedService`），
service 返回错误后 hyper 不会写任何响应字节，连接原地关闭——`curl` 看到
`Empty reply from server`，浏览器看到连接重置。这一层比「统一 404」严格一档：
统一 404 只统一了状态码，`Content-Type: application/json` 与 `code`/`message` 的响应体
仍然把「这里有 JSON API」写在明面上。

代价与边界要写清楚：TCP 三次握手仍会完成（断言发生在 HTTP 请求之后），所以藏的是
「这个端口后面是什么」，不是「端口有没有监听」；管理面只跑 HTTP/1.1（与 TLS 分支一致），
h2c prior-knowledge 直连不再被支持。

前缀**内**打错路径仍是可读的 JSON 404（前端与排障依赖它）：走到那里的人已经知道前缀，
同一条前缀下 `{prefix}/` 本来就返回管理页，不构成额外泄露。

`[admin] path = "/"`（显式要根路径）的部署没有「前缀之外」，行为与引入本能力前完全一致。

为什么连探针和 `/metrics` 都不豁免：它们恰好是扫描器最先敲的几条路径。留一条，就等于给扫描器
一个「这个端口后面是 FRL」的确证——那比什么都不藏更糟，因为它只骗过了人，没骗过机器。
`/metrics` 还额外泄露隧道名、公网端口、客户端名，本来就不该在明面上。

**代价**：探针与监控也必须带前缀，而前缀是随机的，所以只能「先取前缀、再拼 URL」。
这是本设计唯一需要用户配合的地方，因此把四种环境的配法写死：

| 场景 | 配法 |
| --- | --- |
| docker healthcheck | `CMD-SHELL curl -fsS "http://127.0.0.1:8080/$(cat /data/admin.path)/healthz" \|\| exit 1` |
| k8s | 用 `exec` 探针（`httpGet.path` 是静态字段，塞不进随机值）：`sh -c 'curl -fsS "http://127.0.0.1:8080/$(cat /var/lib/frl/admin.path)/healthz"'` |
| Prometheus | `metrics_path: "/<prefix>/metrics"`（`frl admin path` 打印可直接粘的一行） |
| 反代 | 保留前缀转发；**别**配成 `proxy_pass http://127.0.0.1:8080/;`——尾斜杠会把前缀吃掉 |

`frl admin path --hint docker|k8s|prometheus` 直接把上表对应片段打出来（读文件 + 拼字符串，
十行代码），省得用户自己琢磨拼接。

> **2026-12-17 起**：上面的探针与 `/metrics` 已迁入 `<prefix>/v1/*` 并只认 Bearer API 令牌
> （`/v1/healthz`、`/v1/readyz` 需 `health:read`，`/v1/metrics` 需 `metrics:read`），旧的免鉴权
> `<prefix>/healthz`、`/readyz`、`/metrics` 已移除；`frl admin path --hint …` 已输出带 Bearer
> 的新片段。本节保留为 E 阶段的历史设计，当前口径以 [20-api-token.md](20-api-token.md) 为准。

三个不许做的动作：

1. **不 301/302**：跳转到正确前缀，等于把前缀写进 `Location` 响应头。
2. **不 401/403，也不回 404**：401/403 是在告诉扫描器「这里有东西，只是没登录」；
   404（尤其带 `Content-Type: application/json` 与 `code`/`message` 的统一 404）则是在
   告诉它「这里有一个 JSON API」。前缀之外一律**直接断连**，见 §5.3。
3. **不记 path**：扫描器会把 payload 塞进 URL，原样记下来就是往日志里灌脏数据；
   只记 method / 状态 / peer。

配套两条，成本几乎为零但很值：

- shell 增加 `<meta name="referrer" content="no-referrer">`，避免前缀经外链 Referer 泄露；
- 前缀之外的请求自增 `frl_admin_miss_total`——这是「有人在扫」的唯一信号，接 fail2ban 也靠它
  （断连之前先计数，指标不因为「没有响应」而丢）。

### 5.4 会话与 UI

| 项 | 现状 | 改法 |
| --- | --- | --- |
| 会话 Cookie | `Path=/; HttpOnly; SameSite=Strict` | `Path={prefix}/`。同域反代下其它服务拿不到 sid；`logout` 的过期 Cookie 必须用同一 `Path`，否则删不掉 |
| UI 里的 API 调用 | `api()` 内 `fetch(path)`，调用点写死 `/api/...` —— **28 处** | 只改 `api()` 一处：`fetch(BASE + path)`；`BASE` 由 shell 注入 |
| shell 注入 | 静态 `include_str!` | 启动时把 `__FRL_BASE__` 替换成实际前缀，预渲染成 `Arc<String>`（不要每请求 replace 上百 KB） |
| 页面 URL | `GET /` | `GET {prefix}/`。规范形式带尾斜杠；`{prefix}` 不带斜杠也要 200（不依赖 axum `nest` 的边界行为，用一条 e2e 断言钉住） |

前端不需要路由改造：全站是单页 + 绝对 API 路径，只有 `api()` 这一处需要知道前缀。

### 5.5 运维可用性（这类「隐藏入口」最容易把人锁在门外）

- **启动日志打印完整入口**：`tracing::info!(url = %format!("{scheme}://{bind}{prefix}/"), "管理面入口")`，
  `scheme` 取 `tls` 配置。这是唯一的发现手段，必须打。
- **`frl admin path`**：直接读 `data_dir/admin.path` 打印，**不走 HTTP**——所以即使前缀全忘、
  连浏览器书签都没了，服务器 owner 永远能拿回来。这是整个设计里最关键的一条。
- **`frl admin path --reset`**：重新生成并覆盖文件，要求交互确认（或 `--yes`）；旧前缀立即失效，
  提示「已打开的页面需要重新访问日志里的新入口」，并**列出需要同步改的地方**（探针、Prometheus、
  反代、书签）——重置是唯一会让外部集成 404 的操作，必须显式提醒。
- **`frl admin path --hint`**：打印 §5.3 的探针/抓取配置片段（见该节表格），省掉一轮「为什么容器
  一直重启」的排障。
- **排障第一句话**：探针「空回复」不等于服务挂了。容器反复重启时先跑 `frl admin path`，再确认探针 URL
  带了前缀——这是引入本能力后最常见、也最容易误判的故障。
- **升级路径**：默认已是 `path = "auto"`，新装直接带随机前缀；需要根路径的部署显式写
  `path = "/"`。**不做**「按库是否存在自动决定」——那种隐式行为在排障时最折磨人。

### 5.6 与 D（TLS）的关系

推荐 D 先落地，理由只有一句：**前缀在明文 HTTP 里是请求行的一部分，同网段嗅探就能看到**。
TLS 之后前缀才真正是「只有拿到链接的人知道」。两者叠起来才是「扫不到 + 窃听不到」，
单独做 E 只解决了前者。这也是 §0 把 D、E 排成同一批的原因。

### 5.7 失败语义

| 情况 | 行为 |
| --- | --- |
| `admin.path` 文件损坏 / 读失败 | **启动失败**，提示跑 `frl admin path --reset`。不静默回落 `/`（否则加固悄悄失效，最坏的一种） |
| 显式 `path` 非法 | 启动失败，报出具体不合法的原因 |
| 前缀之外被探测（含未带前缀的探针） | **直接断连、零字节响应** + `frl_admin_miss_total` 自增（这是「有人在扫」的唯一信号，接 fail2ban 也靠它）。若来源是容器/LB 探针，日志里会同时出现「空回复 + 固定 UA + 稳定间隔」，可据此识别是配置问题而不是攻击 |
| 前缀内未登录 | 401（与今天完全一致） |
| 前缀内未知路径 | 404 + JSON（前端与排障可读；知道前缀的人已经不缺这点信息） |
| 前缀被爆破 | 不额外限流（登录已有），靠 `miss/401` 计数与审计发现 |
| 反代场景 | 反代需保留前缀转发（不去前缀）；文档里写清，别让用户配成 `proxy_pass .../` 把前缀吃掉 |
| `--reset` 之后 | 所有外部集成（探针、Prometheus、反代、书签）立即失效（断连）。这是**预期行为**，不是回归；`--reset` 的提示里要列全需同步的位置 |

### 5.8 验收

1. `path="auto"` 首启：日志给出 `{prefix}/`；`GET /`、`GET /api/overview`、`GET /healthz`、
   `GET /readyz`、`GET /metrics`、`GET /favicon.ico` **全部断连、零字节响应**。
   这条是「没有例外」的唯一硬证据，必须逐条断言，不能只测一两个。
2. `GET {prefix}/` 与 `GET {prefix}` 均 200；页面能登录、能改隧道、能看统计（证明 BASE 注入对）。
3. `GET {prefix}/api/overview` 未登录 → **401**（前缀内语义不变，不是 404）；
   `GET {prefix}/healthz`、`GET {prefix}/readyz` → 200；`GET {prefix}/metrics` → 200 且含 `frl_up`。
4. 登录响应 `Set-Cookie` 的 `Path` 是 `{prefix}/`；登出后同一 Cookie 名不再出现。
5. 重启后前缀不变；删除 `admin.path` 再启动 → 生成新前缀，旧前缀（含其下的 `/healthz`）立刻失效（断连）。
6. 扫描 6 条常见路径（`/`、`/api`、`/admin`、`/.env`、`/metrics`、`/favicon.ico`）全部 404，
   且响应体一致；`frl_admin_miss_total` 增加 6。
7. 探针合同：按 §5.3 的 `$(cat admin.path)` 写法，docker healthcheck 与 k8s exec 探针在
   `path="auto"` 下都判健康；把探针改成不带前缀后必须变成不健康（证明探针配错会被发现，而不是被豁免掩盖）。
8. 显式 `path="/"` 时现有 `tcp-e2e.sh` / `sni-e2e.sh` 逐字通过（e2e 配置里已写死该行）——包括那条
   「未登录 `/api/overview` → 401」与「`/healthz` → 200」。

### 5.9 工作量

路由 `nest` + `fallback` + 生成/落盘/校验 + `frl admin path`（含 `--reset` / `--hint`）0.5 天；
UI `BASE` 注入 + Cookie `Path` + 启动日志 + e2e（6 条路径全 404 + 探针合同）0.5 天 → **1 天**。

「没有例外」不额外加成本，只多两条 e2e 断言；真正的成本已经转移到用户侧：探针与 Prometheus
必须带前缀，`--hint` 就是为了把这份成本压到「复制粘贴」。

---

## 6. 共同验收口径

五项都必须满足，缺一条不算完成：

1. **e2e 断言**：不能只有单测。第一梯队的两个真 bug（IPv4 掩码、探测回执写错）都是 e2e 才抓到的。
2. **失效不静默**：每个新能力都要有一个「它没生效时能看出来」的指标或状态字段
   （A 的 `failover_total`、C 的快照条数、D 的明文告警、E 的 `frl_admin_miss_total`；
   B 已作废，其 `handshake_no_hello_total` 随之取消）。
3. **旧行为逐字保持**：`group_id IS NULL` / 无快照 / `tls=false` / `path="/"` 四条路径必须与今天完全一致。
4. **迁移只增不改**：`0007` 起只加列加表，不重命名、不删除；回滚靠忽略新列即可。
5. **不引入第二条判断路径**：任何准入/鉴权只能有一个入口函数（`admit()`、`require_auth()`），
   新路径接上它，而不是复制一份。

## 7. 明确不做（避免边做边扩）

SOCKS5、P2P、插件/脚本、客户端自升级、计费；七层反代 + ACME（与第一梯队的 SNI 分流是
**递进**关系而不是并列，一旦做，证书生命周期、SNI 冲突、Header 改写全来了）；mTLS/内置 CA；
多用户 RBAC（会推翻「单管理员」假设，`auth`/审计/UI 全要动）；h2/grpc 承载
（`ws`/`httpupgrade` 已覆盖大部分 CDN 场景）。理由见 `00-overview.md` 的非目标一节。

## 8. 与第一梯队的关系

第一梯队解决「**谁能连、连得通吗**」；第二梯队解决「**连的人还在不在、配置改错了能不能退、
管理面能不能不裸奔、能不能不被扫到**」。

一个必须遵守的接口约束：A 落地时**必须复用** §11 的 `admit()`，不能给组成员再写一套闸门。
第一梯队复审的 R1/R2 就是这么来的——同一套策略在两个地方各判一次，绕过去的那条路径就静默失效。
E 同理：前缀只能收敛在 `admin::serve()` 的一处 `nest`，不要在单个 handler 里再判一次路径。

# 第二梯队能力设计（0.2 之后）

> 承接 2026-12-09 的能力建议与第一梯队的落地（`b9665e8`）。第一梯队解决的是
> **接入决策层**的四件事（SNI 分流 / 隧道 ACL / 健康检查 / 限速），第二梯队解决的是
> **可用性与运维面**的四件事。
>
> 本册是**可开工的设计**，不是意愿清单：每项都写清数据模型、协议影响、失败语义、
> 验收口径与「不做什么」。凡是需要产品决策的地方，都标了决策点。

## 0. 为什么是这四件

判断标准只有三条（与 2026-12-09 的建议一致）：

1. 能不能复用现有 `relay` / 隧道 supervisor / 配置下发，而不是新造一条数据面？
2. 会不会引入新的生命周期管理（证书、账号、外部依赖）？
3. 会不会破坏「服务端集中定义端口映射」这个模型？

四条都过线，且都指向**同一类痛点**：现在的系统「能跑」，但一旦要长期跑，就会遇到
「主客户端一挂隧道就死」「弱网下承载越换越差」「配置改错退不回去」「管理面在内网裸奔」。

| 项 | 用户场景 | 落点 | 成本 | 风险 | 建议顺序 |
| --- | --- | --- | --- | --- | --- |
| C 配置快照与回滚 | 改错一条策略导致全站 502，想「退回去」 | `store/bundle` + 新表 + 两个 API | 1~1.5 天 | 低 | **1** |
| D 管理面可选自签 TLS | 单机部署没有反代，管理口令明文过内网 | `admin.rs` + 现成 `cert.rs` | 1 天 | 低 | **2** |
| B 客户端多承载择优 | 弱网/CDN 下承载「能连但很慢」，现在是失败才切 | `client/carrier` 选择逻辑 | 2~3 天 | 中（会污染在线观测） | **3** |
| A 同隧道多客户端主备 | 主客户端断网，对外服务整条隧道不可用 | `tunnel` supervisor + 迁移 0007 + 管理面 | 4~5 天 | 中高（端口归属与统计口径要重定义） | **4** |

顺序理由：C 与 D 不动协议、不动数据面，一天量级，先把「能退回去」和「管理面不裸奔」补齐；
B 会引入「探测连接」语义，而这个语义恰好是 A 的选路前置（组成员要能可信地判在线与质量）；
A 最贵，且它有一条必须先被接受的产品语义（见 §2.6）。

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
| `forward` 用 `registry.session_of(ctx.client_id)` 取**唯一**会话，取不到就 `bail!` | `tunnel/tcp.rs` |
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

## 2. B. 客户端多承载择优

### 2.1 现状

客户端是**回退链**：按候选顺序 `connect_once`，失败才试下一个，成功后其余不再尝试；
`Outcome::Disconnected` 走固定退避。因此「能连但慢」的承载永远发现不了，也不会被换掉。

### 2.2 设计

1. **并发探路**：启动时与每次断线后，对所有可用承载并发建连（只做到「承载握手完成」，
   不发 Hello、不注册会话），超时 3s。
2. **打分**：每个承载维护 EWMA（窗口 5 次）：`score = 0.6 * 成功率 + 0.4 * (1 - 握手耗时/3s)`。
   成功率权重更高，因为「偶尔很快但经常失败」的承载比「稳定但慢 200ms」的承载更糟。
3. **选优**：取最高分承载正式建连并注册；其余探测连接立即关闭。
4. **降级**：正式连接断开后，若最高分承载在最近 3 次里失败过 2 次，直接排到队尾（不只是重试）。
5. **保持单会话**：任何时刻最多一条已注册会话——不并发注册，避免服务端 `max_clients` 与
   在线状态混乱。

### 2.3 必须先解决的副作用（这个坑不解决就别上线）

并发探路会让服务端在短时间内看到 N 条「握手成功、但没有 Hello」的连接。它们会：

- 抖动在线数（`/metrics`、管理面「客户端在线」）；
- 进连接日志/审计（噪声）；
- 触发 fail2ban 的「握手失败」计数（真正的风险：把自己的客户端封掉）。

处理方式（推荐先做 (a)）：

- **(a) 不改协议**：`bridge.rs` 已有握手超时路径，把「握手完成 X 秒内未收到 Hello」的连接
  单独归类为 `probe`，只进一个计数器（`frl_handshake_no_hello_total`），不进审计、不计 fail2ban。
  观察一轮无异常后再考虑 (b)。
- **(b) 改协议**：`Hello` 增加 `probe: bool`，服务端回 `Ok` 后立即关闭、不注册。需要
  `PROTO_VER` 提升与 N-1 兼容（`proto_gate` 已具备），成本主要在兼容矩阵测试。

### 2.4 验收

- 单测：给定 3 个候选（快/慢/失败），打分排序正确；EWMA 在连续失败后把承载排到队尾。
- e2e：4 个承载里关掉 2 个（`carrier disable`），客户端启动后 5s 内连上；再把当前承载的
  监听端口 hang 住，观察 60s 内是否切到次优（该场景需要 `iptables`/代理，Linux 环境执行）。
- 回归：`/metrics` 的客户端在线数不因探路抖动（探路前后采样一致）。

### 2.5 风险与工作量

风险：探路会增加握手 QPS（每客户端每断线一轮 × 承载数），在「上千客户端同时重连」时对服务端
是额外压力；需要给探路加抖动（±20%）。工作量 **2~3 天**（含 (a) 的观测改动）。

---

## 3. C. 配置快照与回滚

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

## 4. D. 管理面可选自签 TLS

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
2. 登录响应 `Set-Cookie` 带 `Secure`。
3. 打印的指纹与 `openssl x509 -fingerprint -sha256 -in <cert>` 一致。
4. `tls=false`（默认）下行为与现在逐字一致（现网升级不受影响）。

### 4.4 工作量

配置项 + 启动分支 + 指纹打印 0.5 天；e2e（`curl -k` / `--fail http`）与文档 0.5 天 → **1 天**。

---

## 5. 共同验收口径

四项都必须满足，缺一条不算完成：

1. **e2e 断言**：不能只有单测。第一梯队的两个真 bug（IPv4 掩码、探测回执写错）都是 e2e 才抓到的。
2. **失效不静默**：每个新能力都要有一个「它没生效时能看出来」的指标或状态字段
   （A 的 `failover_total`、B 的 `handshake_no_hello_total`、C 的快照条数、D 的明文告警）。
3. **旧行为逐字保持**：`group_id IS NULL` / 无快照 / `tls=false` 三条路径必须与今天完全一致。
4. **迁移只增不改**：`0007` 起只加列加表，不重命名、不删除；回滚靠忽略新列即可。

## 6. 明确不做（避免边做边扩）

SOCKS5、P2P、插件/脚本、客户端自升级、计费；七层反代 + ACME（与第一梯队的 SNI 分流是
**递进**关系而不是并列，一旦做，证书生命周期、SNI 冲突、Header 改写全来了）；mTLS/内置 CA；
多用户 RBAC（会推翻「单管理员」假设，`auth`/审计/UI 全要动）；h2/grpc 承载
（`ws`/`httpupgrade` 已覆盖大部分 CDN 场景）。理由见 `00-overview.md` 的非目标一节。

## 7. 与第一梯队的关系

第一梯队解决「**谁能连、连得通吗**」；第二梯队解决「**连的人还在不在、配置改错了能不能退、
管理面能不能不裸奔**」。

一个必须遵守的接口约束：A 落地时**必须复用** §11 的 `admit()`，不能给组成员再写一套闸门。
第一梯队复审的 R1/R2 就是这么来的——同一套策略在两个地方各判一次，绕过去的那条路径就静默失效。

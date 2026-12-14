# 方案与实施计划 · 实现修订（M5–M8 与全面审查）

> 本文件是 [方案与实施计划](../implementation-plan.md)（v4）的分册；正文按章节拆出，并随实现修订回写，与代码不符时以代码为准。
> 本册承接第 15 章后半段（15.1–15.6 见 [08-revisions-m0-m4.md](08-revisions-m0-m4.md)），从 15.7 开始。

### 15.7 M5 Web 管理界面（已实现）

> **后续修订（2026-12-14）**：本节记的是当时的落地口径（单文件内嵌 HTML）。ADR-006 已于 2026-12-14 改写为「Schema 驱动 SDUI」——
> 页面结构改由服务端每请求下发，见 [16-ui-sdui.md](16-ui-sdui.md)。本节「未采用 Budding SDUI」的理由（构建期拉不到内部站点）随之失效，
> 但**历史结论保留不删**：它记录的是当时的真实约束。

落地内容：

| 位置 | 内容 |
| --- | --- |
| `server/auth.rs`（新） | 单管理员会话：`Argon2id` 口令哈希（`hash_password`/`verify_password`，口令 ≥ 8 位）、内存会话表（TTL 默认 12h，来自设置项 `admin_session_ttl_hours`）、登录失败限流（同一用户名 5 次/5 分钟 → 429 带 `retry_after_secs`）、`SESSION_COOKIE="frl_sid"` 的 Cookie 拼装与解析 |
| `server/admin.rs` | `AdminState{store,registry,started_at,ready,tunnels,stats,pin,alloc,auth,admin_user}`；`/api/auth/login` 单独挂载（不要求会话），其余 REST 走 `require_auth` 中间件：Cookie 会话校验 + 非 GET 必须带 `X-CSRF-Token`；统一错误体 `{code,message}` 映射 400/401/403/404/409/422/429/500；`/healthz`、`/readyz`、`/metrics` 不鉴权 |
| `server/admin.rs`（设置项） | 设置项白名单（现为 `store::SETTING_KEYS`，12 项：`public_host`、`port_range_start`、`port_range_end`、`port_range_reserved`、`log_retention_days`、`log_max_rows`、`traffic_minute_days`、`traffic_hour_days`、`udp_session_idle_secs`、`max_udp_sessions_per_tunnel`、`admin_username`、`data_plane`）；数值项做区间校验，越界 422，未知键 400。白名单只有一处，`frl setting list|set` 与管理面共用（CLI 同样拒绝未知键） |
| `server/ui/index.html`（新，`include_str!` 内嵌） | 单文件管理页（约 20 KB，无外部请求、无构建步骤）：登录、总览、客户端（一次性接入码展示与复制）、隧道（含实时 stats）、承载、设置（含改口令）、连接日志；`api()` 统一注入 CSRF 头，遇 401 自动回登录 |
| `server/main.rs` | `frl admin set-password [--password]` / `frl admin clear-password`；启动时构造 `Auth` 并读取 `admin_session_ttl_hours`，口令未设置时打 WARN |
| `server/store.rs` | `update_client`/`delete_client`/`reset_client_token`、`tunnel_by_id`/`update_tunnel`/`delete_tunnel`/`used_ports`、`recent_connection_logs`/`prune_connection_logs`、`setting_i64`、`set_carrier_full`；冲突用 `TunnelConflict`/`ColumnConflict` 表达（REST 映射 409） |
| `server/allocator.rs`（新） | `PortRange::{load,check_explicit}`、`allocate`、`probe_bind`；`AdminState.alloc` 用进程内 `AsyncMutex` 串行化「分配 + 插入」，避免并发请求拿到同一端口 |

Windows 端到端验收（`%TEMP%\frl-m5-e2e.ps1`，全部通过）：

| 项 | 实测 |
| --- | --- |
| 未登录 `/api/overview` | 401 |
| 错误口令 | 401 |
| 正确口令 | 200 + `frl_sid` Cookie（`HttpOnly; SameSite=Strict`）+ `csrf` |
| 缺 `X-CSRF-Token` 的 POST | 403；带则 201 |
| REST 建客户端 + 建隧道 + 起 客户端 | `sessions_online=1`、`tunnels_running=1`，4 MB `bench` 校验一致（46.4 MiB/s） |
| `GET /api/carriers` | 6 项 |
| `PATCH /api/settings` | 生效；`udp_session_idle_secs=0` → 422 |
| `GET /api/logs/connections` | 1 条（批量落盘，脚本内 8s 轮询） |
| `GET /` | 200，20 679 字节，含 `renderTunnels` |
| 退出登录后 | 401 |

偏差与未做项：

- **未采用 Budding SDUI**：构建期需要从内部站点拉取 `budding.js/css`，当前环境无法访问。改为 `include_str!` 内嵌单页（原生 JS + 原生 CSS），保持「零构建、无外部依赖、单二进制」的原始诉求；REST 仍是唯一契约，后续若要换 UI 只影响 `ui/index.html` 一个文件。
- **`/api/ui/schema` 未实现**：Schema 驱动的 UI 随 Budding 方案一起后置。
- **`/api/audit` 未实现**：审计入库在 M7 与可观测性一起做（M6 先落策略相关的审计事件）。
- **`/api/clients/{id}/policy` 未实现**：策略接口在 M6。
- **Cookie 未加 `Secure` 属性**：管理面按 ADR-011 不启 TLS 且只监听 loopback，加 `Secure` 会让直连 HTTP 完全无法登录；远程运维走反代时由反代终结 TLS。
- **承载变更仍需重启服务端**：`PUT /api/carriers` 只写库，监听器在启动时建立，热切换承载监听留到 M7。

> 后续补齐：`/api/audit` 与 `/api/clients/{id}/policy` 已在 M6 落地，见 15.8。

### 15.8 M6 安全策略引擎（已实现）

落地内容：

| 位置 | 内容 |
| --- | --- |
| `proto/rule.rs`（新） | `IpNet`（CIDR/单 IP，v4/v6）、`TargetRule`（`host:port`、`host`、`*.suffix`、`CIDR`、`[v6]:port`）、`ip_allowed`/`target_allowed`。**规则非法返回 `Err`**，调用方必须当拒绝处理，不能静默放行；10 条单测覆盖 v4/v6、跨地址族、通配、端口、非法规则 |
| `server/security.rs`（新） | `Preset{strict,balanced,compat}` 三档基线；`Settings`（16 项：客户端/隧道/流/连接数上限、accept 速率、IP 白名单强制、两道有效期默认值、fail2ban 三参数、伪装响应、探测限流）；`Patch` 字段级覆盖；`validate` 区间与组合校验；`check_strict_tightening`（strict 下放宽 → 422）；`carrier_allowed_by_preset`（strict 只放行加密承载，quic 自带加密）；`Security`（`RwLock<Arc<Loaded>>` 热更新，reload 时清空 fail2ban 状态）；`AbuseGuard`（fail2ban 滑动窗口 + 探测限流窗口 + 定期 prune） |
| `server/client_policy.rs` | `ClientPolicy` 增 `allowed_kinds`；`effective_max_streams(global)`（客户端取 min(全局)）；`kind_allowed`；`validate`（承载/类型枚举、CIDR 与目标规则格式）；`check_tighten`（strict 下 `max_streams` 不得超全局、不得允许明文承载）；未知字段保持忽略（向前兼容），JSON 结构错误必须拒绝接入 |
| `server/bridge.rs` | `BridgeCtx.security`；`admit()`：封禁 → 探测限流 → 全局/单 IP 连接数（上限来自策略，热更新后下一次 accept 生效）；`authorize()` 增「预设承载限制」「IP 白名单（全局强制 + 客户端规则）」，失败计数进 fail2ban；`HelloAck.max_streams` 与 `ConfigSync.policy` 用合并后的值；`session_loop` 增 30s 重校验（停用 / 凭证到期 → 写 `GoAway` 后断开）；`Registry` 增 `try_acquire_stream`（每客户端在途流计数 + `StreamSlot` Drop 归还）、`set_max_streams`、会话结束时清空脏计数 |
| `server/tunnel.rs` | `TunnelCtx.security`；每隧道 accept 限速（1s 固定窗口，超限直接断开并计入 `dropped`）；`forward` 开流前申请流配额，超限直接关闭；`push_policy()`：策略变更只递增 revision 并只推该客户端（`broadcast` 只覆盖隧道变更，否则策略改动永远不推送——本次踩到的坑） |
| `server/udp.rs` | UDP 会话同样占用流配额（`Session._stream_slot`），会话移除自动归还 |
| `server/store.rs` | `set_client_expiry`（两道有效期可延可清）、`update_client_policy`、`insert_audit`/`recent_audit`/`prune_audit`、`count_clients`/`count_tunnels_of_client`、`reset_client_token(id, grace_ms)` + `token_prev_at`（迁移 `0002`）实现轮换宽限期 |
| `server/admin.rs` | `GET/PATCH /api/security`（TOML 两项显式 422、未知字段 400、strict 放宽 422、保存后 reload）；`GET/PUT /api/clients/{id}/policy`（校验 + `set_max_streams` + `push_policy` + IP 白名单变化即 kick）；`GET /api/audit`；`PATCH /api/clients/{id}` 支持调整两道有效期（`null`/0 清除）；`POST /api/clients` 未显式给有效期时用策略默认值；建客户端/建隧道受 `max_clients`/`max_tunnels_per_client` 限制；建隧道前校验 `allowed_kinds`；**所有写操作 + 登录成功/失败/限流都写审计**（`actor/action/target/detail/ip`，不含 token 明文） |
| `server/ui/index.html` | 新增「安全策略」页（预设、IP 白名单强制、伪装响应、13 个数值项）与「审计」页（200 条）；客户端行增「策略」按钮（读写 `policy_json`）。内嵌页从 20 679 增至 24 701 字节 |
| `transport/{lib,ws,httpupgrade}.rs` | `Decoy{Close,NotFound,Unauthorized}` → 假 nginx 404/401 响应；`ws` 改为**先自读 HTTP 头**再交给 tungstenite（库在缺 `Sec-WebSocket-Key` 时会自己回 400 并跳过路径回调），读到的字节用 `Prefixed` 回灌；`server_with` 新入口，旧 `server` 保留为 `Close` |

Windows 端到端验收（`%TEMP%\frl-m6-e2e.ps1`，全部通过）：

| 项 | 实测 |
| --- | --- |
| `PATCH /api/security` 改 TOML 项 / 未知字段 / strict 放宽 | 422 / 400 / 422 |
| strict 下明文 `tcp` 承载接入 | 拒绝，客户端日志 `reason=carrier_denied` |
| `target_allowlist=["10.9.9.9:22"]` | `bench` 失败，客户端日志出现 `target_allowlist`；恢复白名单后 1 MB 校验一致 |
| `allowed_kinds=["tcp"]` 时建 UDP 隧道 | 422 |
| `max_streams=1` 并发 4 条 32 MB | 未全部成功（超出配额的连接被立即关闭） |
| IP 白名单改动 | 接口返回 `kicked=true`，`sessions_online` 在 15s 内置 0；来源不符时 客户端日志 `reason=ip_denied` |
| 凭据到期 | 已建会话 **29.9s** 断开（< 30s）；重连被拒 `reason=token_expired` |
| 接入码超期 | `reason=enroll_expired` |
| fail2ban（阈值 3） | 封禁期内正确 token 也接不进来，`metrics.security.blocked_conns=3` |
| 伪装响应 | `ws` 端口 `GET /` → `HTTP/1.1 404 Not Found` + `Server: nginx` |
| 审计 | 20 条，覆盖 `client.create/tunnel.create/policy.update/security.update/auth.login/auth.login_failed` |

偏差与未做项：

- **`allow_insecure` 只有 TOML 一个开关**：当前尚无「MIDDLE」层（放行明文 token / 自签校验），为兼容保留启动 WARN；真正的执行点是 `allow_plaintext_token` 与 `preset`。
- **探测限流是每 IP 分钟窗口**：不是令牌桶；60 次/分钟对该场景足够，且误伤成本低（退避重连）。
- **审计保留期未跑定时清理**：`prune_audit` 已实现，定时触发放在 M7（与日志保留期一起）。
- **策略变更对在线 UDP 会话的流上限不追溯**：新会话立即用新上限，已在途会话沿用旧值（TCP 因接受新连接时会重新申请配额，影响也很小）。
- **`strict` 的「只能收紧」只校验显式提交的字段**，不会因为基线差异而误判；单客户端策略的收紧校验覆盖 `max_streams` 与明文承载两项，`ip_allowlist`/`target_allowlist` 本身就是收紧手段。

### 15.9 M7 可观测性与运维（已实现）

落地内容：

| 位置 | 内容 |
| --- | --- |
| `server/admin.rs` | `/metrics` 改为 **Prometheus 文本**（`text/plain; version=0.0.4`）：`frl_up`、`frl_uptime_seconds`、`frl_sessions_online`、`frl_active_streams`、`frl_tunnels_running`、`frl_bytes_in_total`/`frl_bytes_out_total`、`frl_config_revision`、`frl_security_blocked_ips`/`blocked_conns_total`/`probe_limited_total`、`frl_security_preset{preset=...}`（三档各一条，便于 panel 直接画），逐隧道 `frl_tunnel_active/total/dropped{tunnel,kind}`；JSON 版本挪到受保护的 `/api/metrics` |
| `server/main.rs` | 优雅退出：`ready=false` → `cancel.cancel()`（监听器停止 accept、会话循环写 `GoAway{retry_after_ms:3000}`）→ 轮询 `registry.len()` 直到 0 或 5s（`SHUTDOWN_GRACE`）→ 留 300ms 给连接日志刷盘；`wait_for_shutdown()` 在 Unix 同时监听 SIGTERM（systemd/docker stop），Windows 监听 Ctrl-C |
| `server/bridge.rs` | `BridgeCtx.cancel` + `session_loop` 退出分支（先写 GoAway 再断开） |
| `server/store.rs` | `ConfigBundle`/`ClientExport`/`TunnelExport`/`ImportReport`；`export_config()` 与 `import_config()`（settings upsert、carriers `ON CONFLICT(name)`、clients `ON CONFLICT(name)`、tunnels `ON CONFLICT(client_id,name)`，逐条 try 并收集 `skipped`，最后递增 `config_revision`） |
| `server/main.rs`（CLI） | `frl config export --out <file>`（默认 `frl-config.json`）、`frl config import --in <file> [--dry-run]`；导入完成后提示「承载变更需重启、在线客户端下次对齐生效」 |
| `connlog.rs` | 连接日志按 `log_retention_days` 清理的同时，按固定 **180 天** 清理 `audit_logs`（审计不受连接日志保留期影响） |
| `packaging/`（新） | `frl.service`（`StateDirectory`、`ProtectSystem=strict`、`KillSignal=SIGTERM`、`TimeoutStopSec=15`）、`frl-client.service`（`--token-file`、`RestrictAddressFamilies`、`NoNewPrivileges`）、`Dockerfile`（rust 多阶段 → debian-slim，非 root 运行）、`windows-service.ps1`（`sc.exe create` + `failure` 自动重启 + 卸载；**2026-12-10 已改为 NSSM 包装**——`sc.exe` 挂控制台程序会报 1053，见 `docs/changes/2026-12-10.md` §10） |

Windows 端到端验收（`%TEMP%\frl-m7-e2e.ps1`，全部通过）：

| 项 | 实测 |
| --- | --- |
| `/metrics` 格式 | `Content-Type: text/plain`，含 `frl_up 1`、`frl_sessions_online 1`、`frl_tunnel_active{tunnel="1",kind="tcp"}`、`frl_bytes_in_total 4194304`、`frl_security_preset{preset="balanced"} 1` |
| 鉴权边界 | `/metrics` 免鉴权，`/api/metrics` 未登录 401 |
| `config export` | `version=1`，设置 2 项（含 `admin_password_hash`、`config_revision`）、客户端 1、隧道 1，含 `token_hash` |
| `config import --dry-run` | 打印条目数，不写客户端 |
| `config import` | 新目录导入后 `client list`/`tunnel list` 均在，再导出比对 `admin_password_hash` 一致 |
| 重复导入 | 幂等（upsert），不报错 |

偏差与未做项：

- **优雅退出的 Windows 验证**：Windows 无可用的 SIGTERM，`sc.exe stop` 对控制台进程是强制结束，最后一批连接日志（≤500ms）可能丢失。脚本化验证放在 Linux（`systemctl stop` 后检查 客户端日志出现 `GoAway` 且 3s 内重连）；Windows 交互场景用 Ctrl-C 可触发同一条路径。
- **日志轮转交给外部**：服务端只写 stdout（systemd journald / docker json-file / NSSM 重定向），不在进程内做文件切割；`log_retention_days` 管的是 DB 里的连接日志，不是文件。（2026-12-12 起 Windows 内置服务模式改写 `<exe>/logs/<服务名>.log`，仍不做切割。）
- **`/metrics` 不含 histogram**：延迟分位需要逐连接采样，M8 压测里用外部计时（`frl bench` 的平均速率）代替。
- **没有内置告警**：Prometheus 侧用 `frl_sessions_online == 0`、`frl_security_blocked_ips > 0` 之类的规则即可。

### 15.10 M8 压测与发布（部分达标，含 1 个已知问题）

压测环境：Windows 11 build 26100、i7-11700（4 逻辑核）、8.4 GiB、`ferriline 0.1.0` release（单二进制 12.6 MiB）。
完整数据见 `docs/stress-test-m8.txt`。

落地内容：

| 位置 | 内容 |
| --- | --- |
| `server/tunnel.rs` | `TUNNEL_BACKLOG` 1024 → 16384：单机万级并发下 1024 的 accept 队列会被内核直接 reset |
| `server/main.rs`（echo） | 内置 echo 的 listen backlog 同步提到 16384（压测基准服务） |
| `server/main.rs`（bench） | 压测客户端关闭时 `SO_LINGER=0`（RST）：避免每次压测把临时端口留在 TIME_WAIT，把「端口不足」误判成隧道故障；`set_linger` 被 tokio 标记 deprecated，注释说明为何这里安全（0 超时不阻塞） |
| `transport/yamux_session.rs` | `max_num_streams` 8192 → 16384、连接级接收窗口 4 GiB：一条公网连接 = 一条 yamux 流，8192 在万级并发下会拒流 |
| `client/src/session.rs` | 数据流失败告警改用 `{err:#}`：只打最外层上下文会把「临时端口用尽（10048）」这类系统原因藏掉 |
| `transport/yamux_session.rs`（测试） | 新增两个 `#[ignore]` 压测用例：`stress_iso_echo_6000_streams`（6000 流写-半关闭-读回，0.28s）、`stress_iso_copy_bidirectional_6000`（同形态 + `copy_bidirectional` + 内存管道，0.12s），用于把「应用层用法」与「真实 socket」两种场景分开验证 |

实测（TCP 隧道 1 KiB 短连接 / 8×256 MiB 吞吐 / UDP 1000×1200 B / 3 分钟长稳）：

| 项 | 结果 |
| --- | --- |
| 3000 并发 × 1 轮 | 通过：1.07s、3,072,000 字节校验一致、`active_streams=0`、`dropped=0` |
| 300 并发 × 20 轮 | 全通过（累计 6000 条连接） |
| 聚合吞吐 | 2 GiB / 6.97s = **293.7 MiB/s ≈ 2.29 Gbit/s**，校验一致 |
| UDP 回环 | 1000 发 / 1000 收 / 0 丢失，0.23s |
| 3 分钟长稳 | 430 轮 ≈ 27.5 GiB，会话恒为 1、活动流每轮归零、`dropped=0`；服务端内存 13.9 → 16.5 MiB（+2.6 MiB） |

已知问题（未解决）：高并发重复压测后，个别公网连接会永久停在双向转发里（两端都收不到数据、活动流不归零），部分运行约 120s 后由心跳超时收场。已排除承载（tls/tcp/wss 均复现）、端口耗尽（扩到 55535 后仍复现）、双向拷贝写法（换成两个方向独立 `join!` 仍复现）、yamux 多路复用本身（6000 流单测 0.28s 通过）。直接证据是服务端 yamux driver 的轮询计数曾整整冻结 10s，但加 500ms 兜底重轮询后该现象消失、停滞仍在，说明漏唤醒不是唯一成因。该缺陷的完整证据链、已排除项与下一步观测方向都记在 `docs/stress-test-m8.txt` 的「已知问题」一节。

因此 M8 的判定：吞吐、UDP、长稳三项达标；「单机 1 万并发」一项**不判定为达标**，按已知问题跟踪，不阻塞其余里程碑的交付。

**2026-12-10 更新**：F6 已修复——driver 阻塞式入站交接（主因）、错误分支补半关闭、`relay` 半关闭静默兜底（60s）与连接看门狗，重复压测不再出现无法收场的停顿；完整证据与复查命令见 `docs/full-review.md` §9.1 / §9.1.1。
- **`config import` 不删多余条目**：只做 upsert，避免误删线上数据；「完全对齐」需要人工清理。

### 15.11 全面审查（M8 之后）

M8 收尾后按「架构一致性 / 错误路径 / 竞态 / 资源泄漏 / 文档偏差」五个维度做了一次完整审查。
完整清单（含每条问题的代码位置、证据与复查命令）见 **`docs/full-review.md`**；本节只记结论与改动。

门禁：`cargo fmt --all --check` 通过、`cargo clippy --all-targets` 0 告警、
`cargo test --all` 26 + 43 + 12 通过（2 ignored 为压测用例）。

已修复（1 项，高）：

| 编号 | 问题 | 处理 |
| --- | --- | --- |
| F1 | `strict` 预设可被绕过：收紧校验只看 `patch.preset`，因此「当前已是 strict + 只提交 `{"ip_allowlist_enabled":false}`」会跳过校验，把 strict 悄悄放宽（违反 §8.2） | `security::check_strict_tightening` 改为接收**合并后的生效预设**；`admin::patch_security` 先算 `patch.preset.unwrap_or(current.preset)` 再校验；新增单测 `strict_scope_applies_when_preset_omitted` |

记录未修（中 5 / 低 8，均不阻塞交付）：

| 编号 | 摘要 |
| --- | --- |
| F2 | `PATCH /api/settings` 逐项写库后才校验端口区间组合，非法组合会留在 DB |
| F3 | `update_tunnel` 多条 UPDATE 非原子：端口冲突报 409 时 `name` 已改掉 |
| F4 | UDP 会话表互斥锁跨 `await`（含 `open_stream`），单会话建流慢会阻塞整条隧道 |
| F5 | 管理面请求体上限未显式设置（实际 2 MiB，§8.7 写的是 1 MiB） |
| F6 | M8 高并发偶发停滞（同 §15.10，**已修**：driver 阻塞交接 + `relay` 半关闭兜底 + 连接看门狗） |
| F7~F14 | `MAX_CONFIG_PAYLOAD` 未引用、`decode_udp_len` 不校验上限、白名单命中即返回、ws 伪装响应体含诊断文本、启动自检缺明文承载告警、改端口未走分配互斥锁、`sessions` 表残留、ws/httpupgrade 读头超时逐字节计时 |

文档同步：§15.2 中「无 SIGTERM 处理」一条已过时（M7 已实现），本次改为如实描述。

> 注（2026-12-12）：上表 F2–F5 与 F8–F14 已在 2026-12-09 加固轮修复，F6 于 2026-12-10 修复；
> 当前状态与复查口径以 `docs/full-review.md` §7 / §10 为准。

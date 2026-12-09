# Ferriline 全面审查报告（M0–M8 完成后）

> 用途：M0–M8 全部落地后的一次性静态审查记录。每条结论都给出**代码位置 + 证据 + 复查方法**，
> 便于后期回归时逐条核对；设计取舍与偏差以 `docs/implementation-plan.md` 为准，
> 压测数据以 `docs/stress-test-m8.txt` 为准。
> 本文只记录「看完代码能确定的事实」，不重复设计方案。

---

## 0. 结论摘要

| 项 | 结论 |
| --- | --- |
| 架构一致性 | **通过**。四个 crate 的职责边界、控制面/数据面模型、承载矩阵与文档一致 |
| 安全策略 | **发现 1 处绕过并已修复**（F1：`strict` 预设可被「只提交单个字段」放宽） |
| 错误路径 | **通过**。拒绝接入、会话收尾、任务取消都有明确落点，无可被远端触发的 `unwrap`/越界 |
| 竞态 | **通过（含 1 项既有缺陷已记录）**。presence 竞态已修；UDP 会话表持锁跨 `await` 属已知设计风险（F4） |
| 资源泄漏 | **通过**。连接槽、流配额、统计、日志队列都有 Drop/有界通道兜底 |
| 文档偏差 | **9 处**，均在 §7 列出；其中 1 处（SIGTERM）已在本次修文档 |
| MVP 可用性 | **可用**：M0–M7 端到端全部通过，M8 吞吐/UDP/长稳达标 |
| 万级并发 | **不达标**（沿用 §15.10 结论）：偶发连接永久停在双向转发，作为已知问题跟踪（F6） |

门禁复跑（2026-12-09，Windows 11 / PowerShell 7）：

```
cargo fmt --all --check        → 通过
cargo clippy --all-targets     → 0 告警
cargo test --all               → 44 + 28 + 16 通过，3 ignored（压测用例）
```

> 2026-12-09 的一轮加固已修掉 F2–F5、F8–F14（详见 §7 状态列与 `docs/changes/2026-12-09.md`），
> 当前唯一未解决项是 F6：已能构造复现，修掉了我们自己的 driver 阻塞交接，
> 剩余现象定位到 yamux 0.14.1 的流关闭/读唤醒路径（见 §9.1）。

---

## 1. 审查范围与方法

| 维度 | 覆盖面 |
| --- | --- |
| 代码 | `crates/{proto,transport,server,client}` 共 31 个 `.rs`（约 1.1 万行）+ `migrations/000{1,2}_*.sql` |
| 文档 | `implementation-plan.md`（§3 架构、§5 协议、§6 服务端、§7 客户端、§8 安全、§9 指标、§15 落地记录）、`milestone-acceptance.md`、`stress-test-m8.txt` |
| 方法 | 逐模块通读 → 门禁复跑 → 与文档声称逐条对照 → e2e/压测遗留现象反查 |

审查分五个维度出结论：架构一致性（§3）、错误路径（§4）、竞态与并发（§5）、资源与泄漏（§6）、
文档与实现偏差（§7）。所有问题汇总在 §8，修复与复查方法在 §9/§10。

---

## 2. 架构一致性核对

| 约束（来源） | 实现位置 | 结论 |
| --- | --- | --- |
| 客户端零配置，只吃一条接入码（ADR-010） | `client/src/main.rs:76-135` 只解析 token/token_file/FRL_TOKEN，其余全部来自 `ConfigSync` | 符合 |
| 服务端 TOML 只留 `data_dir`/`[admin] bind`/`[security]`/`[log]`（ADR-004） | `server/src/config.rs:15-23` `deny_unknown_fields`，多写一个键直接报错 | 符合 |
| 服务端配置以 DB 为主 | 承载、端口区间、策略、限额全在 `settings`/`carriers`/`clients` 表 | 符合 |
| 承载矩阵 tcp/tls/ws/wss/httpupgrade + quic | `server/src/bridge.rs:661-695`（前五者统一走 yamux）、`quic_accept_loop`；`client/src/session.rs:194-241` | 符合 |
| 未实现的承载/隧道类型不能假装在服务 | `bridge.rs:419-426` 跳过并告警；`tunnel.rs:256-259` | 符合 |
| 策略三层合并 preset→settings→clients.policy_json（§8.2） | `security.rs:430-451`（读 DB）、`admin.rs:1498-1525`（合并校验）、`policy.rs` | 符合 |
| `target_allowlist` 实现但不强制，客户端侧强制执行（§8.10） | 服务端不下发即不限制：`tunnel.rs:433-441`；客户端每次建流校验：`client/src/session.rs:476-485` | 符合 |
| 接入码两道有效期（§8.6） | `bridge.rs:894-914`：`enroll_expires_at` 只在 `enrolled_at IS NULL` 时生效；`token_expires_at` 对一切新连接生效；在线会话 30s 内断开：`bridge.rs:1020-1045` | 符合 |
| 管理面不启 TLS、默认只监听 loopback（ADR-011） | `admin.rs:113-118` 只 `TcpListener::bind`；`config.rs:64` 默认 `127.0.0.1:8080`；非 loopback 时启动告警 `main.rs:242-247` | 符合 |
| MVP 只做 TCP/UDP 转发 | `bridge.rs:14` `IMPLEMENTED_CARRIERS`、`tunnel.rs:35` `IMPLEMENTED_KINDS`、`store.rs:680` 插入前拒绝其它 kind | 符合 |
| 统计口径 `bytes_in`=用户→目标、`bytes_out`=目标→用户 | 服务端 `tunnel.rs:578-582`（`copy_bidirectional` 返回 `(to_public, from_public)` 后交换赋值）；客户端 `session.rs:508-518` | 符合 |
| 审计保留 180 天，连接日志按 `log_retention_days` | `connlog.rs:118-145` 两条清理路径分开 | 符合 |
| 仓库不是 git 仓库 | 目录下无 `.git`，无需提交 | 符合 |

---

## 3. 错误路径审查

| 检查点 | 位置 | 结论 |
| --- | --- | --- |
| 鉴权失败要能让 客户端看到 `Error` 帧而不是 EOF | `bridge.rs:743-755`：写完 `Error` 后 `REJECT_FLUSH_DELAY`(150ms) 再返回 | 正确（M0 实测过：否则 客户端按网络抖动退避） |
| 会话收尾顺序：先摘注册表，再关会话，再清在线态 | `bridge.rs:824-838` | 正确；`session.close()` 有 2s 超时兜底 |
| 踢下线不调用 `session.close()`（会与 yamux 优雅关闭互等） | `bridge.rs:265-283` 只 `cancel`，注释写明原因 | 正确 |
| 拒绝路径不泄漏任务：`YamuxSession::drop` abort driver | `yamux_session.rs:185-191` | 正确 |
| 客户端数据面失败要打印根因链 | `client/src/session.rs:443-446` 用 `{err:#}`（`os error 10048` 这类系统原因才能看见） | 正确（M8 排查获益） |
| 控制流读失败/心跳超时归类为 `Disconnected` 而不是错误 | `client/src/session.rs:365-372`、`325-353` | 正确（否则退避越滚越大） |
| 无可被远端触发的 `unwrap`/`expect`/越界切片 | 全仓 `expect` 仅 `ws.rs:301`（构造空响应）、`invite.rs`（本地格式兜底）、测试代码 | 通过 |
| 帧长在分配前校验 | `transport/src/frameio.rs` 先比 `max` 再 `Vec::with_capacity` | 通过 |

---

## 4. 竞态与并发

| 检查点 | 位置 | 结论 |
| --- | --- | --- |
| presence 竞态（旧会话收尾把新会话写成离线） | `bridge.rs:336-353`：同一把锁内「移除 + 判断是否 latest」 | 已修（§15.1 P0-1），本轮复核仍成立 |
| `SessionGuard::drop` 异步兜底也不顶掉后来者 | `bridge.rs:356-384` 同样按 `latest` 判断 | 正确 |
| 流配额与上限热更新 | `bridge.rs:299-330`：`max_streams` 存 `Arc<AtomicUsize>`，随策略变更 `store` | 正确 |
| 隧道 supervisor 与 DB 对齐只有一个执行者 | `tunnel.rs:153-176` 单任务 `select!`（cancel/notify/ticker） | 正确，不存在并发 reconcile |
| 端口分配与插入串行 | `admin.rs:1093` 持有 `state.alloc` 互斥 | 正确（CLI 路径单进程天然串行） |
| **UDP 会话表持锁跨 `await`** | `udp.rs:137-186`：`sessions.lock()` 期间做 `registry.session_of`、`open_stream`、`write_all` | **风险**：单会话建流慢会阻塞该隧道收包与 janitor（F4） |
| **`Store::update_tunnel` 多条 UPDATE 非原子** | `store.rs:778-853`：先改 name，再检测端口冲突 | **风险**：返回 409 时 name 已落库（F3） |
| **`patch_settings` 先写库后校验组合** | `admin.rs:1381-1443`：逐项 `set_setting` 后才 `PortRange::load` 校验 | **风险**：非法区间留在库里（F2） |
| 高并发偶发停滞 | 见 `docs/stress-test-m8.txt` | 部分修复（F6）：driver 阻塞交接已修，剩余现象在 yamux 上游 |

---

## 5. 资源与泄漏

| 资源 | 兜底方式 | 结论 |
| --- | --- | --- |
| 承载连接槽 | `ConnectionGuard::Drop`（`bridge.rs:120-135`） | 每连接必归还 |
| 数据流配额 | `StreamSlot::Drop`（`bridge.rs:169-182`）；会话结束整表清理（`bridge.rs:344-348`） | 不会继承脏配额 |
| 隧道在途计数 | `ActiveGuard::Drop`（`tunnel.rs:470-474`），UDP 会话随条目移除归还 | 正确 |
| 客户端开流计数 | `StreamGuard::Drop`（`client/src/session.rs:181-185`） | 正确 |
| yamux driver 任务 | `YamuxSession::Drop` → `abort`（`yamux_session.rs:185-191`） | 无孤儿任务 |
| 连接日志 | 有界通道 8192 + 每 200 条/500ms 刷盘 + 退出前 drain（`connlog.rs:35-98`）；满了丢并告警 | 不反压数据面 |
| fail2ban 状态 | 每 10 分钟 `prune`（`bridge.rs:458-473`） | 不会无限增长 |
| 管理面会话 | `Auth::session` 每次访问 `retain` 过期项（`auth.rs:101-106`） | 正确 |
| 客户端统计 | 会话结束 `remove_client`（`bridge.rs:830`） | 不把离线数据当实时值 |
| 遗留：`sessions` 表 | `migrations/0001_init.sql:82-87` 建表但会话改为纯内存（`auth.rs`） | 无害残留（F13） |

---

## 6. 文档与实现偏差

| 编号 | 文档声称 | 实际 | 处理 |
| --- | --- | --- | --- |
| S1 | §15.2「无 SIGTERM 处理，属 P2」 | `main.rs:424-440` 已监听 SIGTERM（M7 落地） | 本次改文档 |
| S2 | §8.4 表格：`tls.min_version` 随预设 1.3/1.3/1.2 | `tls.rs:58` / `tls.rs:86` 用 rustls 默认版本，未按预设收紧 | 记录（P2） |
| S3 | §8.7「管理面 body 1 MiB」 | 已显式 `DefaultBodyLimit::max(1 MiB)` | 已修（F5） |
| S4 | §8.9 启动自检「任一承载启用了明文 → 告警」 | `main.rs:317-326` 只在 `strict` 下告警，`balanced` 启用 tcp/ws 不告警 | 记录（F11） |
| S5 | §15.2「`max_streams` 只下发不执行」 | 现状相同：客户端不按 `HelloAck.max_streams` 限流，服务端已强执行 | 保持（P2） |
| S6 | `frame.rs:13` 声明 `MAX_CONFIG_PAYLOAD = 4 MiB` | 控制帧一律按 `MAX_PAYLOAD`(1 MiB) 读（`client/src/session.rs`、`bridge.rs:1046`） | 记录（F7） |
| S7 | `rule.rs:84` 注释「任一条规则非法就返回 Err」 | `ip_allowed`/`target_allowed` 命中即 `return Ok(true)`，后续非法规则不解析 | 记录（F9） |
| S8 | `ws.rs:211` 注释「读头上限 8 KiB，超时 10s」 | 超时是**逐字节** 10s；整体由 `bridge.rs:663` 的 `CONNECT_TIMEOUT`(10s) 兜住 | 记录（F14，服务端不可利用） |
| S9 | §8.6「比较用 `subtle::ConstantTimeEq`」 | 已按 §15.2 改为「SHA-256 后查库」，无需常量时间比较 | 已在 §15.2 说明 |

---

## 7. 问题清单

严重度定义：**高**=可绕过安全约束或导致错误行为；**中**=异常场景下行为不符预期；**低**=健壮性/可维护性。

| 编号 | 严重度 | 问题 | 位置 | 状态 |
| --- | --- | --- | --- | --- |
| F1 | 高 | `strict` 预设可被「只提交单个字段」放宽：校验只看 `patch.preset`，省略即跳过 | `security.rs` `check_strict_tightening`、`admin.rs` `patch_security` | **已修**（§8） |
| F2 | 中 | `PATCH /api/settings` 逐项写库后才校验端口区间组合，非法组合会留在 DB | `admin/settings.rs` | **已修**：先合并校验、再单事务批量写 |
| F3 | 中 | `update_tunnel` 多条 UPDATE 非原子：name 已改、端口冲突报 409，出现半更新 | `store/tunnels.rs` | **已修**：全部校验后一条 `COALESCE` UPDATE |
| F4 | 中 | UDP 会话表互斥锁跨 `await`（含 `open_stream`/`write_all`），单会话建流慢会阻塞整条隧道 | `udp.rs` | **已修**：建流移到锁外，插入时合并并发会话 |
| F5 | 中 | 管理面请求体上限未显式设置（axum 默认 2 MiB ≠ §8.7 的 1 MiB） | `admin.rs` `serve` | **已修**：`DefaultBodyLimit::max(1 MiB)` |
| F6 | 中 | 高并发重复压测后个别连接永久停在双向转发（服务端 `active_streams` 不归零） | 证据见 `stress-test-m8.txt` | **部分修复**：driver 阻塞交接已改（§9.1），剩余现象在 yamux 0.14.1 上游 |
| F7 | 低 | `MAX_CONFIG_PAYLOAD`(4 MiB) 未被引用，超大配置下发会被 1 MiB 上限拒绝并断连 | `proto/src/frame.rs:13` | **已澄清**：`read_frame_auto` 已按消息类型取上限（`frameio.rs:29`），补了两条用例 |
| F8 | 低 | `decode_udp_len` 不校验 `UDP_MAX_PAYLOAD`（解码允许 65508..=65535，编码不允许） | `proto/src/stream.rs` | **已修**：解码与编码同口径 |
| F9 | 低 | `ip_allowed`/`target_allowed` 命中即返回，后续非法规则静默不生效 | `proto/src/rule.rs` | **已修**：先解析全部规则再匹配 |
| F10 | 低 | ws 服务端回调的伪装响应体带中文诊断文本 | `transport/src/ws.rs` | **已修**：诊断只进日志 |
| F11 | 低 | 启动自检缺「明文承载已启用」告警（仅 strict 下告警） | `server/src/main.rs` | **已修**：启用即告警，文案按预设区分 |
| F12 | 低 | `PATCH /api/tunnels/{id}` 改 `public_port` 未走分配锁 | `admin/tunnels.rs` | **已修**：`TunnelWriter::update` 共用同一把锁 |
| F13 | 低 | `sessions` 表建了但不再使用（会话为纯内存） | `migrations/0001_init.sql` | **已修**：新增迁移 `0005_drop_sessions.sql` |
| F14 | 低 | ws/httpupgrade 读头超时是「逐字节 10s」，注释写成整体超时 | `transport/src/http.rs` | **已修**：改为整体 10s 超时（slowloris 不可利用） |

### 已核查不成立（避免后期重复怀疑）

| 疑点 | 核查结论 |
| --- | --- |
| ws/httpupgrade 慢速握手可拖死连接（slowloris） | 服务端整体握手包在 `timeout(CONNECT_TIMEOUT=10s, ...)` 内（`bridge.rs:663`、`677`），不可利用；仅注释误导（F14） |
| ALPN 只通告不校验 | 三处配置都设置同一 ALPN（`tls.rs:61/90`、`quic.rs:34`）；rustls 在配置了 `alpn_protocols` 且无交集时握手失败 |
| TLS/QUIC 可能存在跳过 pin 校验的分支 | `tls.rs:101-117`、`quic.rs:43` 只有一个实现，校验失败即 `Err`；无系统 CA 回退 |
| `open_stream` 不写数据对端永远收不到流 | 已按 §15.2 归类为 yamux 惰性建流语义，且有回归单测 `open_without_write_does_not_notify_peer` |
| 配置热更新会清空 客户端累计字节 | `TunnelTable::replace` 按 id 复用计数句柄（`client/src/session.rs:123-149`） |
| 统计方向口径反了 | 见 §2 最后一行，两侧都已按「用户→目标=in」赋值 |
| 审计会随连接日志保留期被清掉 | `connlog.rs:139-145` 审计用固定 180 天，独立清理 |

---

## 8. 本轮修复（F1）

**问题**：`check_strict_tightening` 只在 `patch.preset == Some(Strict)` 时生效。
当策略已经是 `strict`，管理员（或拿到 CSRF 的会话）只提交 `{"ip_allowlist_enabled": false}`
就能通过校验，把 strict 悄悄降级为「不强制 IP 白名单」，与 §8.2「strict 只能收紧不能放宽」冲突。

**修复**：

- `security.rs`：`check_strict_tightening(patch, preset)` 改为接收**合并后的生效预设**
  （`patch.preset` 省略时取当前值），不再只看本次提交是否带 `preset`。
- `admin.rs::patch_security`：先算 `preset = patch.preset.unwrap_or(current.preset)`，
  再按该预设计做收紧校验。
- 新增单测 `strict_scope_applies_when_preset_omitted`（`security.rs`）：
  同一份 `{"ip_allowlist_enabled": false}` 在 `Strict` 下被拒、在 `Balanced` 下通过。

**行为变化**：在 `strict` 下省略 `preset` 的 PATCH 现在会按 strict 规则校验；
若确有放宽需求，必须显式提交 `{"preset": "balanced"}`——这是有意的显式动作，会写进审计。

**复查方法**：

```powershell
# 前置：PATCH /api/security {"preset":"strict"}，然后只提交一个放宽字段
Invoke-WebRequest http://127.0.0.1:18080/api/security -Method Patch -SkipHttpErrorCheck `
  -Headers @{ 'X-CSRF-Token' = $csrf } -ContentType 'application/json' `
  -Body '{"ip_allowlist_enabled":false}'
# 期望：422，消息指出「strict 下不能关闭 IP 白名单」
```

---

## 9. 遗留问题与后续建议

### 9.1 F6 高并发偶发停滞（唯一阻塞「万级并发」结论的问题）

**状态（2026-12-09 第二轮定位）**：已能构造稳定复现；修掉了我们自己的一个真实阻塞源，
剩余现象定位到 yamux 0.14.1 的「流关闭 / 读唤醒」路径，属上游缺陷，**尚未完全解决**。

**复现手段此前是缺失的**
仓库里的压测用例原本**编译不出来**：`crates/transport` 的 tokio 依赖没有 `rt-multi-thread`，
单独 `cargo test -p frl-transport` 直接失败，`cargo test --all` 靠 server/client 的特性合并
「碰巧」能过——所以「单测不复现」有一半原因是用例根本没跑起来。现已补 dev 特性，
并新增 `stress_soak_short_lived_real_sockets`（ignored）：目标端是**真实 TCP echo**、
公网侧也是真实 TCP、转发用生产同款 `copy_bidirectional`、多轮短连接。
1200 并发下约每 5~10 次运行命中 1 条永久停滞。

**已修：driver 的阻塞式交接（必要但不充分）**
`drive()` 里唯一的 await 是 `inbound.send(stream)`，而通道容量只有 64：
通道一满 driver 就停止 poll `conn`，整条连接的数据、窗口更新与 FIN 全部停摆。
改为无界非阻塞交接（同步 `send()`）后做同口径对照：

| driver 形态 | 1200 并发 × 12 轮 | 命中停滞 |
| --- | --- | --- |
| 有界 64 + `send().await` | 2 次尝试 | 1 次 |
| 无界 + 同步 `send()` | 8 次尝试（≈11.5 万条连接） | 0 次 |

之后仍命中过一次停滞，说明它只是**一类**成因而非全部，不能据此宣布 F6 关闭。

**已定位未修：yamux 的 FIN 与读唤醒**
用字节级嗅探（`Tap` 记录两个方向的原始帧）加临时给 yamux 打点（未提交）取得的现场：

1. 服务端两个方向都已跑完，**线上却始终没有该流的 FIN**，两端同时静止——发送侧的
   close 没有被写进 socket。
2. 另一类现场：FIN **已写入** socket，对端 driver **也确实把那些字节从 socket 读走了**，
   但对端的流仍停在 `SendClosed`（或读端永不返回 EOF）。yamux 内部打点显示处理 FIN 时
   `reader_waker=false`（读端 waker 已被消费），此后 `poll_read` 再没被唤醒。
3. 停滞时两侧 driver 轮询增量均为 0；**主动踢 driver（发命令把它叫醒）也无法恢复**。
   这与 M8 记录的「加 500ms 兜底 ticker 后冻结消失、停滞仍在」一致：问题不在漏唤醒 driver，
   而在流级别的唤醒/关闭被丢掉。
4. 与实现形态无关：`copy_bidirectional`（不拆分）与自研拆分单向泵都会复现。

结论：缺陷位于 yamux 的 `Stream::poll_close` → `CloseStream` → `on_window_update` FIN 分支
与读端唤醒之间。yamux 0.14.1 已是当前最新版本，没有可用的补丁版本，`crates/transport`
侧无法绕过。

**可选处置（需决策）**

| 方案 | 做法 | 代价 |
| --- | --- | --- |
| 自愈兜底 | 数据面改为自研单向泵（单任务、不拆分），按方向计进度，静默超时后重发 FIN 并最终 abort | 重写热路径，需重跑吞吐与 e2e |
| vendor yamux | 复制 0.14.1 进 `vendor/yamux` 做最小补丁 | 长期维护成本，且需先定位到具体行 |
| 带病发布 | release note 明确「3000 并发稳定、万级并发存在偶发停滞」，F6 转入 0.1.x | 零风险，但万级并发结论不成立 |

### 9.2 P2 项（不影响 MVP 交付）

| 项 | 说明 |
| --- | --- |
| S2 `tls.min_version` 按预设收紧 | 需要 `ServerConfig::builder_with_protocol_versions`，`compat` 才允许 1.2 |
| S5 客户端侧执行 `max_streams` | 目前只有服务端限流；客户端侧无上限（`data_plane` 无并发控制） |
| F6 根因 | 见 §9.1，唯一影响「万级并发」结论的问题 |
| 数据备份 | 已补：每日 `VACUUM INTO` + 启动 `integrity_check`（`store/backup.rs`） |

---

## 10. 复查清单（回归时按此表逐条勾）

| 编号 | 怎么验 | 期望 |
| --- | --- | --- |
| 通用门禁 | `cargo fmt --all --check` / `cargo clippy --all-targets` / `cargo test --all` | 全绿、0 告警、44 + 28 + 16（2 ignored）= 88 passed |
| F1 | §8 的 PowerShell 片段 | 422 |
| F2 | PATCH `{"port_range_start":20000,"port_range_end":10000}` 后 `GET /api/settings` | 422，且两项都保持原值（已修） |
| F3 | 同一隧道 PATCH `{"name":"x","public_port":<已占用>}` | 409，且 `name` 不变（已修） |
| F4 | 让客户端侧 `open_stream` 变慢（如目标不可达）后灌 UDP 包 | 其它会话与 janitor 不受影响（已修） |
| F5 | POST 1.5 MiB JSON 到 `/api/tunnels` | 413（已修） |
| F6 | `FRL_STRESS_CONNS=1200 FRL_STRESS_ROUNDS=8 cargo test -p frl-transport --release stress_soak_short_lived_real_sockets -- --ignored --nocapture` | 约每 5~10 次运行出现一条「停在双向转发」的连接（见 §9.1） |
| F8 | `decode_udp_len([0xff,0xff])` | `TooLarge`（已修） |
| F9 | 白名单「先命中、后非法」 | `Err`，不再静默跳过（已修） |
| F11 | `balanced` 下启用 `tcp` 承载并启动 | 启动日志出现明文承载告警（已修） |
| F13 | 新库启动后 `sqlite3 frl.db ".tables"` | 无 `sessions` 表（已修） |
| 备份 | 启动 60s 后看 `data/backups/` | 出现 `frl-<秒>.db`，且能通过 `integrity_check` |
| 安全策略整体 | `GET /api/security` 的 `effective` 与 `baseline` 对比 | strict 下 `ip_allowlist_enabled` 恒为 true |

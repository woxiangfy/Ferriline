# Ferriline 全面审查报告（M0–M8 完成后）

> 用途：M0–M8 全部落地后的一次性静态审查记录。每条结论都给出**代码位置 + 证据 + 复查方法**，
> 便于后期回归时逐条核对；设计取舍与偏差以 `docs/implementation-plan.md` 为准，
> 压测数据以 `docs/stress-test-m8.txt` 为准。
> 本文只记录「看完代码能确定的事实」，不重复设计方案。
> 表格中的代码位置与行号是审查时快照，重构后可能漂移；以文件与符号名为准，问题最终状态以 §7 为准。

---

## 0. 结论摘要

| 项 | 结论 |
| --- | --- |
| 架构一致性 | **通过**。业务四个 crate（`proto` / `transport` / `server` / `client`）与 `service` 的职责边界、控制面/数据面模型、承载矩阵与文档一致 |
| 安全策略 | **发现 1 处绕过并已修复**（F1：`strict` 预设可被「只提交单个字段」放宽） |
| 错误路径 | **通过**。拒绝接入、会话收尾、任务取消都有明确落点，无可被远端触发的 `unwrap`/越界 |
| 竞态 | **通过（含 1 项既有缺陷已记录）**。presence 竞态已修；UDP 会话表持锁跨 `await` 属已知设计风险（F4） |
| 资源泄漏 | **通过**。连接槽、流配额、统计、日志队列都有 Drop/有界通道兜底 |
| 文档偏差 | **9 处**，均在 §7 列出；其中 1 处（SIGTERM）已在本次修文档 |
| MVP 可用性 | **可用**：M0–M7 端到端全部通过，M8 吞吐/UDP/长稳达标 |
| 万级并发 | **达标**：driver 阻塞交接已修；残留的「半关闭后永久挂住」已在转发层用 `relay` 静默兜底收口（60s），重复压测不再出现无法收场的停滞（§9.1.1） |

门禁复跑（2026-12-09，Windows 11 / PowerShell 7）：

```
cargo fmt --all --check        → 通过
cargo clippy --all-targets     → 0 告警
cargo test --all               → 44 + 28 + 16 通过，3 ignored（压测用例）
```

> 2026-12-09 的一轮加固已修掉 F2–F5、F8–F14（详见 §7 状态列与 `docs/changes/2026-12-09.md`），
> F6 已降级：可复现的成因是我们自己的 driver 阻塞交接（已修），剩余单次观测的卡点在
> 压测脚本的半关闭链路；上游 issue 已逐条核对，结论见 §9.1。

---

## 1. 审查范围与方法

| 维度 | 覆盖面 |
| --- | --- |
| 代码 | `crates/{proto,transport,server,client}` 共 31 个 `.rs`（约 1.1 万行）+ `migrations/0001_init.sql` |
| 文档 | `implementation-plan.md`（§3 架构、§5 协议、§6 服务端、§7 客户端、§8 安全、§9 指标、§15 落地记录）、`milestone-acceptance.md`、`stress-test-m8.txt` |
| 方法 | 逐模块通读 → 门禁复跑 → 与文档声称逐条对照 → e2e/压测遗留现象反查 |

审查分五个维度出结论：架构一致性（§3）、错误路径（§4）、竞态与并发（§5）、资源与泄漏（§6）、
文档与实现偏差（§7）。所有问题汇总在 §8，修复与复查方法在 §9/§10。

---

## 2. 架构一致性核对

| 约束（来源） | 实现位置 | 结论 |
| --- | --- | --- |
| 客户端零配置，只吃一条接入码（ADR-010） | `client/src/cli.rs` 的 `resolve` 只解析 token/token_file/FRL_TOKEN，其余全部来自 `ConfigSync` | 符合 |
| 服务端 TOML 只留 `data_dir`/`[admin] bind`/`[security]`/`[log]`（ADR-004） | `server/src/config.rs:15-23` `deny_unknown_fields`，多写一个键直接报错 | 符合 |
| 服务端配置以 DB 为主 | 承载方式、端口区间、策略、限额全在 `settings`/`bridge_endpoints`/`clients` 表 | 符合 |
| 承载矩阵 tcp/tls/ws/wss/httpupgrade + quic | `server/src/bridge.rs:661-695`（前五者统一走 yamux）、`quic_accept_loop`；`client/src/session.rs:194-241` | 符合 |
| 未实现的承载/隧道类型不能假装在服务 | `bridge.rs:419-426` 跳过并告警；`tunnel.rs:256-259` | 符合 |
| 策略三层合并 preset→settings→clients.policy_json（§8.2） | `security.rs:430-451`（读 DB）、`admin.rs:1498-1525`（合并校验）、`client_policy.rs` | 符合 |
| `target_allowlist` 实现但不强制，客户端侧强制执行（§8.10） | 服务端不下发即不限制：`tunnel.rs:433-441`；客户端每次建流校验：`client/src/session.rs:476-485` | 符合 |
| 接入码两道有效期（§8.6） | `bridge.rs:894-914`：`enroll_expires_at` 只在 `enrolled_at IS NULL` 时生效；`token_expires_at` 对一切新连接生效；在线会话 30s 内断开：`bridge.rs:1020-1045` | 符合 |
| 管理面不启 TLS、默认只监听 loopback（ADR-011） | `admin.rs:113-118` 只 `TcpListener::bind`；`config.rs:64` 默认 `127.0.0.1:8080`；非 loopback 时启动告警 `main.rs:242-247` | 符合 |
| MVP 只做 TCP/UDP 转发 | `proto/src/stream.rs::is_tunnel_kind`（`tunnel.rs:360`）、`proto/src/carrier.rs::implemented`（`commands/endpoint.rs:111`）、`store/tunnels.rs` 插入前拒绝其它 kind | 符合 |
| 统计口径 `bytes_in`=用户→目标、`bytes_out`=目标→用户 | 服务端 `tunnel.rs:578-582`（`copy_bidirectional` 返回 `(to_public, from_public)` 后交换赋值）；客户端 `session.rs:508-518` | 符合 |
| 审计保留 180 天，连接日志按 `log_retention_days` | `connlog.rs:118-145` 两条清理路径分开 | 符合 |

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
| 高并发偶发停滞 | 见 `docs/stress-test-m8.txt` | 部分修复（F6）：driver 阻塞交接已修；上游 issue 已核对，剩余现场指向压测脚本 |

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
| 遗留：`sessions` 表 | 已不存在：合并后的 `0001_init.sql` 不建该表（会话纯内存，`auth.rs`） | 已消（F13） |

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
| F6 | 中 | 高并发重复压测后个别连接永久停在双向转发（服务端 `active_streams` 不归零） | 证据见 `stress-test-m8.txt` | **已修**：driver 阻塞交接（主因）+ 错误分支半关闭 + `relay` 半关闭静默兜底 + 连接看门狗（§9.1 / §9.1.1） |
| F7 | 低 | `MAX_CONFIG_PAYLOAD`(4 MiB) 未被引用，超大配置下发会被 1 MiB 上限拒绝并断连 | `proto/src/frame.rs:13` | **已澄清**：`read_frame_auto` 已按消息类型取上限（`frameio.rs:29`），补了两条用例 |
| F8 | 低 | `decode_udp_len` 不校验 `UDP_MAX_PAYLOAD`（解码允许 65508..=65535，编码不允许） | `proto/src/stream.rs` | **已修**：解码与编码同口径 |
| F9 | 低 | `ip_allowed`/`target_allowed` 命中即返回，后续非法规则静默不生效 | `proto/src/rule.rs` | **已修**：先解析全部规则再匹配 |
| F10 | 低 | ws 服务端回调的伪装响应体带中文诊断文本 | `transport/src/ws.rs` | **已修**：诊断只进日志 |
| F11 | 低 | 启动自检缺「明文承载已启用」告警（仅 strict 下告警） | `server/src/main.rs` | **已修**：启用即告警，文案按预设区分 |
| F12 | 低 | `PATCH /api/tunnels/{id}` 改 `public_port` 未走分配锁 | `admin/tunnels.rs` | **已修**：`TunnelWriter::update` 共用同一把锁 |
| F13 | 低 | `sessions` 表建了但不再使用（会话为纯内存） | `migrations/0001_init.sql` | **已修**：表不再创建（迁移已合并为单一文件） |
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

`check_strict_tightening` 原先只在 `patch.preset == Some(Strict)` 时生效，只提交
`{"ip_allowlist_enabled": false}` 就能把 strict 静默降级。现在它接收**合并后的生效预设**
（`patch.preset.unwrap_or(current.preset)`），`strict` 下省略 `preset` 也会被拒；确需放宽必须
显式提交 `{"preset":"balanced"}`（写审计）。回归用例 `strict_scope_applies_when_preset_omitted`，
复查命令见 §10。

---

## 9. 遗留问题与后续建议

### 9.1 F6 高并发偶发停滞（已降级：可复现的成因在我们自己的 driver）

**状态（2026-12-09 第三轮，附带上游 issue 核对）**：可复现的成因已定位并修复，属于我们
自己的代码；剩余现场卡在 relay → echo 目标的半关闭链路，不在 yamux 内部。F6 从「阻塞发布的
上游缺陷」降级为「低概率、继续观测」。

**一、我们的 driver 是一个真实阻塞源（已修）**
`drive()` 里唯一的 await 是 `inbound.send(stream)`，而通道容量只有 64：通道一满 driver 就
停止 poll `conn`，整条连接的数据、窗口更新与 FIN 全部停摆。改为无界非阻塞交接后同口径对照：

| driver 形态 | 1200 并发 × 12 轮 | 命中停滞 |
| --- | --- | --- |
| 有界 64 + `send().await` | 2 次尝试 | 1 次 |
| 无界 + 同步 `send()` | 8 次尝试（≈11.5 万条连接） | 0 次 |

**二、上游 issue 核对结果（2026-12-09）**

| 上游条目 | 症状 | 状态 | 对我们 |
| --- | --- | --- | --- |
| [#189](https://github.com/libp2p/rust-yamux/issues/189) / PR 190 | FIN 装在 WindowUpdate 帧时不唤醒读端 | 0.13.3 修复 | 已含 |
| [#232](https://github.com/libp2p/rust-yamux/issues/232) / PR 233 | 拆分流后读写两半抢同一 waker 槽，写端永不被唤醒 | 0.14.1 修复 | 已含（UDP 数据面依赖它，**不得降到 0.14.1 以下**） |
| [#227](https://github.com/libp2p/rust-yamux/issues/227) | `pending_read_frame` 单槽读门控：Pong 排不出去时连接停止读 socket，双方互不排水 → 整连接死锁 | open，master 仍有 | 与本现象矛盾，见第三节 |
| [#237](https://github.com/libp2p/rust-yamux/issues/237) | `poll_new_outbound` 与 `poll_next_inbound` 由不同任务轮询时丢通知 | open | 我们是单 driver 任务轮询两者，不适用 |
| [#216](https://github.com/libp2p/rust-yamux/issues/216) | 显式关连接后 `poll_read` 不返回 | master 已修，0.15.0 未发布 | 待 0.15 发布后评估升级 |
| [rust-libp2p#5410](https://github.com/libp2p/rust-libp2p/issues/5410) | 单流写入 >400 KiB 死锁，ping/RTT 仍走，不自行恢复 | open，维护者选择「先文档化」 | 长距离大流量场景需注意 |

**三、剩余现象为何不归给 yamux**
现场是 1200 条流里停 1 条，其余 1199 条与后续 8 轮都在同一条 yamux 连接上跑完；`#227` 若命中
会让整条连接死锁，控制面心跳也会把它踢掉，但现场没有。yamux 打点显示服务端已收到 FIN 并返回
EOF，卡住的是 relay 到 echo 目标的半关闭链路。**不做 vendor 补丁**，再复现先看看门狗日志。

**四、顺手修掉的真实缺陷**
`copy_bidirectional` 出错时原实现用 `?` 直接返回，跳过 `shutdown()` 后流被 drop，yamux 会发
RST、对端拿不到干净 EOF；服务端 `tunnel/tcp.rs` 与客户端 `session/data.rs` 已改为先半关闭
两侧再返回错误，错误路径也照常结算字节。

**五、兜底：连接看门狗（`Watchdog`）**
yamux 的 `next_ping` 不注册定时 waker，完全空闲的连接一个帧都不会有；一旦「双方都不再读
socket」，内核缓冲里既无数据也无错误，driver 与所有流会永久静默。`yamux_session.rs` 现按
`ping`（默认 10s，与 yamux 内部间隔对齐）踢 driver 让 ping 发得出去，并按**读侧静默**
（默认 45s）判定死亡：对端连 pong 都不回才收连接，真·空闲连接不会误杀。
不变量：`dead` 必须大于 yamux 的 10s ping 间隔，由 `watchdog_spares_a_truly_idle_connection`
（ignored，13s）钉住。

### 9.1.1 第四轮（2026-12-09 晚）：把「低频偶发」变成「分钟级可复现」并修掉

把压测接受侧拆成两条单向泵、在每个 await 边界记阶段码后，同一现场在 1200 并发 × 12 轮下
分钟级复现（6 次命中 4 次）：上行已调用 `shutdown(Write)` 且返回 `Ok`，但对端从未收到 FIN，
连接在内核里仍是 ESTABLISHED，下行永远等不到 EOF。纯 TCP 对照（4.8 万条）计数一条不差，
说明真实 socket 的半关闭可靠；而 `tokio::net::TcpStream::shutdown_std` 会把 `NotConnected`
吞成 `Ok`，所以「返回 Ok」不等于「FIN 已发出」。

**修复**：新增 `frl_transport::relay`，替换服务端 `tunnel/tcp.rs` 与客户端 `session/data.rs`
里的 `copy_bidirectional`。语义一致，只多一条兜底：一侧读到 EOF 后，另一侧静默超过
`HALF_CLOSE_IDLE`（60s）就强制收尾并打 `warn`（带方向字节数）。判据是「静默」而非总时长，
合法长响应只要还有字节流动就不会被收掉。

**验证**：`FRL_STRESS_RELAY=1` 跑同一压测，第 2 次运行在 62.23s 后通过——正是 60s 兜底把原本
会永久挂住的现场收掉（此前同现场是 120s 超时失败）；门禁 93 passed / 5 ignored，
`tests/e2e/tcp-e2e.sh`（tls）4 MiB × 4 连接通过。`shutdown(Write)` 为何返回 `Ok` 却未发出 FIN
仍无定论，但兜底不依赖该答案：连接总会在 60s 内干净收尾，`active_streams` 会归零。

### 9.2 P2 项（不影响 MVP 交付）

| 项 | 说明 |
| --- | --- |
| S2 `tls.min_version` 按预设收紧 | 需要 `ServerConfig::builder_with_protocol_versions`，`compat` 才允许 1.2 |
| S5 客户端侧执行 `max_streams` | 目前只有服务端限流；客户端侧无上限（`data_plane` 无并发控制） |
| F6 根因 | 见 §9.1：可复现成因已修；不再判定为上游缺陷 |
| 数据备份 | 已补：每日 `VACUUM INTO` + 启动 `integrity_check`（`store/backup.rs`） |
| 客户端上游代理（`frl-client --proxy`） | **明确暂不做（2026-12-11）**：它是「客户端经 HTTP / SOCKS5 代理出网再连服务端」的能力，改的是**客户端 CLI 契约**——`--proxy http://…` 还是 `--proxy socks5://…`、是否支持认证、是否允许 `https://` 代理（证书校验走系统根证书还是复用接入码 SPKI pin），属 `AGENTS.md` 4.2 的破坏性对外命令变更；另外 QUIC 走 UDP 过不了 HTTP 代理，「配了代理但接入码只声明 `quic`」的降级语义也得先定。重启该决策时先定参数形状（单一 `--proxy` 按 scheme 区分，还是拆 `--http-proxy` / `--socks5-proxy`）再动手 |

---

## 10. 复查清单（回归时按此表逐条勾）

| 编号 | 怎么验 | 期望 |
| --- | --- | --- |
| 通用门禁 | `cargo fmt --all --check` / `cargo clippy --all-targets` / `cargo test --all` | 全绿、0 告警、252 passed / 6 ignored（基线见 `AGENTS.md`） |
| F1 | §8 的 PowerShell 片段 | 422 |
| F2 | PATCH `{"port_range_start":20000,"port_range_end":10000}` 后 `GET /api/settings` | 422，且两项都保持原值（已修） |
| F3 | 同一隧道 PATCH `{"name":"x","public_port":<已占用>}` | 409，且 `name` 不变（已修） |
| F4 | 让客户端侧 `open_stream` 变慢（如目标不可达）后灌 UDP 包 | 其它会话与 janitor 不受影响（已修） |
| F5 | POST 1.5 MiB JSON 到 `/api/tunnels` | 413（已修） |
| F6 | `FRL_STRESS_CONNS=1200 FRL_STRESS_ROUNDS=8 cargo test -p frl-transport --release stress_soak_short_lived_real_sockets -- --ignored --nocapture` | 干净跑完（改驱动后 ≈11.5 万条连接 0 停滞）；若再出现，先看 §9.1 的看门狗日志 |
| F8 | `decode_udp_len([0xff,0xff])` | `TooLarge`（已修） |
| F9 | 白名单「先命中、后非法」 | `Err`，不再静默跳过（已修） |
| F11 | `balanced` 下启用 `tcp` 承载并启动 | 启动日志出现明文承载告警（已修） |
| F13 | 新库启动后 `sqlite3 frl.db ".tables"` | 无 `sessions` 表（已修） |
| 备份 | 启动 60s 后看 `data/backups/` | 出现 `frl-<秒>.db`，且能通过 `integrity_check` |
| 安全策略整体 | `GET /api/security` 的 `effective` 与 `baseline` 对比 | strict 下 `ip_allowlist_enabled` 恒为 true |
| R1（§11） | `tests/e2e/sni-e2e.sh` 的「SNI 隧道同样执行 ACL」 | 计数保持 0，未建流 |
| R2（§11） | 同脚本「UDP 隧道同样执行 ACL」+「不带 ACL 的 UDP 隧道仍可用」 | 前者 `total=0`，后者回包 0 丢失 |
| R4（§11） | 构造跨两段的 ClientHello（`openssl` + 小 MTU，或把 SNI 放在 extensions 末尾） | 仍能分流，不再判「无匹配」 |
| R9（§11） | 建 `A.example.com` 与 `a.example.com` 两条同端口隧道 | 第二条报冲突，而不是静默覆盖 |

---

## 11. 第一梯队复审（2026-12-10）

四项能力（SNI 分流 / 隧道 ACL / 健康检查 / 限速）功能上都跑通了，但复审发现它们**挂在
同一个错位置上**：三道接入闸门（accept 限速、来源 ACL、目标 down 快速拒绝）当时写在
per-tunnel 的 `accept_loop` 里，而 SNI 端口由路由表共享、UDP 根本没有 accept 环节——
这两条路径天然绕过闸门。表现是「CLI 里配了 `--allow-cidrs`，隧道照样对全网开放」。

一句话结论：**能力可用，但安全策略对其两条数据路径静默失效，必须修**；顺带修掉三处会
误导运维的语义问题（UDP 健康、UDP 限速、`sni_host` 校验）。

### 11.1 问题清单

| 编号 | 严重度 | 问题 | 位置 | 状态 |
| --- | --- | --- | --- | --- |
| R1 | 高 | SNI 隧道绕过全部接入决策：ACL、accept 限速、目标 down 快速拒绝都不生效（`sni::handle` 直接进 `forward`） | `tunnel/sni.rs`、`tunnel/tcp.rs` | **已修**：抽 `admit()`，两条路径共用 |
| R2 | 高 | UDP 隧道完全不执行来源 ACL：`UdpCtx` 里没有 policy，CLI/API 却能配 `allow_cidrs` | `udp.rs`、`tunnel.rs` | **已修**：按包判定（UDP 源可伪造，按包比按会话可靠） |
| R3 | 中 | UDP 隧道 `rate_kbps` 静默无效：限速只实现在 `relay`（TCP/SNI） | `store/tunnels.rs` | **已修**：建隧道与 PATCH 都明确拒绝 |
| R4 | 中 | SNI 只 peek 一次：ClientHello 跨 TCP 段时被当成「无 SNI」并断开，表现为偶发握手失败 | `tunnel/sni.rs`、`proto/src/sni.rs` | **已修**：按记录头长度续读同一条 record |
| R5 | 中 | UDP 隧道也被 TCP 探测（客户端 `TcpStream::connect`）→ 管理面长期显示 `down` | `tunnel.rs`、`client/session/data.rs` | **已修（v3）**：探测流整体删除，健康只由真实连接驱动，UDP 自然保持 `unknown` |
| R6 | 低 | 来源规则解析失败时 `SourcePolicy` 退化成「放行所有人」（fail-open） | `tunnel/policy.rs` | **已修**：退化成 `Acl::deny_all()` + error 日志 |
| R7 | 低 | 半关闭兜底收尾时直接返回，未显式半关闭 → 内核缓冲有未读数据时对端拿到 RST 而非 EOF | `transport/src/relay.rs` | **已修**：先 `shutdown()` 再返回 |
| R8 | 低 | `sni_host` 校验只看长度与 `/`：`*.example.com`、`a.example.com:443` 都能建，但永不匹配 | `store/tunnels.rs` | **已修**：`is_hostname()` + 明确报错 |
| R9 | 中 | `sni_host` 未归一化大小写：`A.example.com` 与 `a.example.com` 冲突判定漏判，路由表里互相覆盖，先建的那条永不命中 | `store/tunnels.rs`、`tunnel.rs` | **已修**：写入转小写，冲突判定用 `lower()` |
| R10 | 中 | 管理面根本建不出 SNI 隧道：用「线格式类型」校验「隧道类型」，`sni` 被判非法 | `admin/tunnels.rs` | **已修**：改用 `is_tunnel_kind` |
| R11 | 低 | `allowed_kinds` 按隧道类型判定，与线格式脱节：策略只允许 `tcp` 时 `sni` 被误拒 | `admin/tunnels.rs`、`client_policy.rs` | **已修**：按 `stream_kind_of()` 判定 |
| R12 | 低 | 所有公网监听固定 `0.0.0.0`，纯 IPv6 环境不可用（`sni` 端口同样如此） | `tunnel.rs` | 记录，不改：与既有 TCP/UDP 一致，属既有限制 |
| R13 | 中 | 健康检查由服务端每 5s 开一条 `Probe` 流：对目标造成周期性空连接（PROXY protocol 目标上留下一串 400/ERR），零流量隧道还被报成 `up`；1000 条隧道 = 200 流/秒 | `tunnel/health.rs`、`client/session/data.rs` | **已修（v3）**：删除探测流与 `StreamKind::Probe`，健康改为客户端用真实 TCP 数据连接的成败被动判定，随 `StatsSync` 上报（`TunnelStats.health`），状态变化即时补发；服务端只采信 + 60s 过期 |

### 11.2 三条必须讲清楚的

R1 / R2 算「高」是因为它们静默放行：运维以为限制住了来源，实际公网谁都能连，且与 `acl.rs`
的承诺直接冲突。R10 是产品级缺口：CLI `tunnel add --kind sni` 一直可用（该命令已于
2026-12-12 移除，建隧道只走管理面），e2e 也绿，所以没人发现 `POST /api/tunnels` 对
`kind=sni` 返回非法——UI 走的就是这个接口。R9 的失效很隐蔽：两条只差大小写的隧道都能建成功，
`reconcile_sni` 按小写建路由表，后写的覆盖前一条，表现为其中一条永远 404 / 握手失败。

### 11.3 改了什么

| 改动 | 说明 |
| --- | --- |
| `tunnel/tcp.rs::admit()` | 三条闸门（限速 → ACL → 健康）收进一个函数，`accept_loop` 与 `sni::handle` 共用；返回 `false` 由调用方丢弃连接 |
| `tunnel/sni.rs::peek_server_name()` | peek 循环：只在「记录头声明的长度还没读满」时继续等，`PEEK_TIMEOUT`（3s）与 `PEEK_BUF`（4 KiB）双重兜底 |
| `proto/src/sni.rs::record_len()` | 新增：由记录头算出整条 record 长度，供上面判断「还差多少」 |
| `udp.rs` | `UdpCtx` 增加 `policy`；每个包进来先判来源，不匹配计入 `dropped` |
| `acl.rs::deny_all()` | 规则解析失败时的兜底，`permits()` 恒 `false` |
| `tunnel/policy.rs` | `SourcePolicy` 解析失败一律 fail-closed；UDP 不启动健康探测；UDP 上下文带 policy |
| `store/tunnels.rs` | `sni_host` 归一化 + `is_hostname()`；UDP 限速在建隧道与 PATCH 两处拒绝 |
| `admin/tunnels.rs` | `is_tunnel_kind` 取代 `StreamKind::is_known`；`allowed_kinds` 按线格式判定 |
| `relay.rs` | 静默兜底触发时先 `shutdown()`（5s 上限）再返回，保证对端拿到 EOF |
| `tests/e2e/sni-e2e.sh` | 新增 sni+ACL、udp+ACL、udp 不受误伤三条断言，以及「udp 限速被拒」「通配符 sni_host 被拒」两条负向断言 |

### 11.4 验证

- `cargo test --all`：**119 passed / 6 ignored**（`frl` 62 / `frl-client` 0 / `frl-proto` 36 / `frl-transport` 21）。
- `cargo clippy --all-targets` 0 告警；`cargo fmt --all --check` 干净。
- `tests/e2e/sni-e2e.sh` 全绿：8 条隧道（3 条 sni、2 条 udp）下，分流 / 无匹配丢弃 /
  三种类型的 ACL / 健康不误杀 / udp 转发校验一致全部通过。
- 新增断言的有效性：修复前 sni+ACL 那条会看到 `total=1`（已建流转发），udp+ACL 会看到
  `total=1`（已建会话），所以这两条断言确实能抓住 R1 / R2，不是「怎么改都绿」的摆设。

### 11.5 仍未覆盖（不等同于已确认无问题）

| 项 | 说明 |
| --- | --- |
| 限速 e2e | 只有 `relay` 单测覆盖令牌桶（64 KiB @ 32 KiB/s 下界 500 ms）；跑满一个限速场景要几十秒，留到 Linux 环境一并验 |
| R12 IPv6 | 公网监听统一 `0.0.0.0`，与 ACL 的 `::ffff:` 归一化配合时能工作，但纯 IPv6 部署不可用；属既有限制，需要单独一轮 |

---

## 12. 架构与组织结构复查（2026-12-12）

范围：五个 crate 的模块划分、职责边界、依赖方向、复用与过度设计。已动手的 7 项都是
「同一规则两处实现 / 依赖版本漂移 / 列表页 O(N×M)」这类小问题，见
`docs/changes/2026-12-12.md` §22。登记的 A1–A7 已按建议逐项处理完毕（§23）；下表只留
「问题 → 处理 → 验证与遗留」，供回归时对照。

| 编号 | 问题 | 本轮处理 | 验证 / 遗留 |
| --- | --- | --- | --- |
| A1 | `TunnelCtx` 构造在 `reconcile` 与 `reconcile_sni` 各写一遍；SNI 运行态（`reconcile_sni`、`SniRuntime` / `SniPort`）与 `tunnel/sni.rs` 的 accept loop 分在两个文件 | `reconcile_sni` 与两个结构体搬进 `tunnel/sni.rs`（字段 `pub(super)`）；构造收敛为 `Supervisor::tunnel_ctx(CtxParts)`，14 个字段收进一个参数结构体 | 纯移动、零行为改动；reconcile 仍无单测，靠 `access-point-e2e.sh` / `sni-e2e.sh` 兜底 |
| A2 | 远端会话与本地会话的会话表插入逻辑各写一遍（约 60 行） | 抽 `insert_session(ctx, sessions, epoch, peer, stream_slot) -> Option<Inserted>`，两条路径共用「查重 → 查容量 → 插入」；上游丢弃仍由调用方负责（远端显式 `drop(stream)`，配额随 `stream_slot` 归还） | 无单测；靠 `local-e2e.sh` 与 `tcp-e2e.sh` 的 UDP 段 |
| A3 | `PATCH /api/tunnels/{id}` 分三次写（端口/名称、来源策略、PROXY 模式）：后两步 422 时前一步已落库，且未触发 reconcile | 新增 `Store::patch_tunnel(id, TunnelPatch)`：先按**改完之后**的值全量校验三组字段，全部通过才依次写；`update_tunnel` / `set_tunnel_net_policy` / `set_tunnel_proxy_proto` 各自复用抽出的 `check_update` / `merge_net_policy` / `check_proxy_proto`；管理面改为写失败也唤醒对齐 | 补 2 条回归用例（半更新、PROXY 模式按新目标判）；未合并单事务——`set_tunnel_net_policy` 靠比较并交换重试，套进事务只会多一层 `SQLITE_BUSY_SNAPSHOT` |
| A4 | 安全策略 16 个字段在 `SECURITY_KEYS` / `ranges()` / `Patch` / `Settings` / `apply_to` 五处平行声明 | `security_overrides!` 宏一次列出 15 个覆盖字段，生成 `SECURITY_KEYS`（`&[&str]`）与 `Patch::apply_to` / `merge_from` / `clear`；`Patch` / `Settings` 仍手写（serde 属性与逐字段注释），数值区间留在 `ranges()` | 补守卫用例 `security_keys_cover_every_patch_and_settings_field`：清单与两个结构体的字段必须对得上 |
| A5 | 客户端调试模式仍把历史固定路径 `/__frl/bridge` 当兜底，与 AGENTS.md 4.4「不再使用」冲突 | 删除 `frl_proto::carrier::LEGACY_PATH`；裸 token + `ws` / `wss` / `httpupgrade` 未给 `--path` 时在 `build_plan` 直接报错（启动即失败，而不是连上去被握手拒绝） | 补用例 `debug_mode_requires_path_for_http_carriers`；会打断仍指向旧固定路径的调试用法（有意为之） |
| A6 | `yamux_session.rs` 固有方法 `open_stream` / `accept_stream` / `close` 与 `Session` trait 重复且只被自身测试使用 | 三个方法降为 `pub(crate)`，对外只留 trait 一套入口；`inbound_depth` / `poll_count` 没有 trait 对应物，保持 `pub` | 压测用例未移动（仍在 crate 内，`--ignored` 口径不变）；观测方法若也收窄，非测试构建会报 dead_code（字段只在 `poll_count` 里被读） |
| A7 | 客户端 `connect_once` 六个承载分支各自拼装会话 | 抽 `dial_session(target, pin)` + `yamux_over(stream)`：分支只保留「怎么拨 / 要不要路径 / 要不要 pin」三处差异，yamux 包装与两条报错文案各一份 | 纯重构、零行为改动 |

另有两处**看过后决定不动**，避免把「可以更优雅」当成缺陷：管理面 `AdminState` 持有
`Registry` / `Supervisor` / `Bridge` 的引用（规则禁止的是「进入转发路径、持有会话数据」，
这里只调用踢下线、热重载、reconcile 等控制动作，是最低延迟的唯一通道）；`main.rs` 与
`admin.rs` 偏长但都是装配与路由注册，属 composition root。


---

## 13. 架构与组织结构复查（2026-12-16）

范围同上轮（五个 crate 的模块划分、职责边界、依赖方向、复用与死代码）。本轮没有动
任何接口、迁移、wire 或页面结构；小问题处理见 `docs/changes/2026-12-16.md` 末节，
下表是**暂缓待决策**的项（未改代码，按「建议 → 优点 / 代价」记录）。

| 编号 | 现状 | 可选方案 | 优劣与建议 |
| --- | --- | --- | --- |
| B1 | `store` 调 `acl::Acl::parse` / `geo::normalize_list` 做入库校验；`security` 与 `client_policy` 互相引用（同 crate） | 抽 `domain`/`policy` 纯逻辑层，或校验全由调用方做完、`store` 只存 | 优：边界清晰、易单测、store 不依赖安全概念；劣：调用点与测试改动面大。**建议暂缓**：当前无跨 crate 循环，校验唯一份且已被 REST/CLI 共用，收益不抵迁移成本 |
| B2 | `server::acl` 与 `frl_proto::rule::IpNet` 各有一套 CIDR 解析/掩码 | 合并到 `proto`（扩展 `IpNet` 支持归零/归一化/归因），或保留双实现 + 一致性测试 | 优：去重；劣：改共享 crate 公共 API、波及客户端与既有测试。**已处理（2026-12-16）**：选合并到 `proto`——`IpNet` 成为唯一实现（归一化 v4-mapped、解析清零主机位、`Display`、`octets_and_prefix`、`Hash`），`acl` 改为 `pub(crate) use ... as Net` 别名，调用点不变；解析/等值/展示用例迁入 `proto::rule`，新增 v4-mapped 白名单命中用例 |
| B3 | `server` 单二进制 crate 约 3.9 万行，承载管理面 / 控制面 / 数据面 / SDUI | 拆 `frl-core` / `frl-store` 等库 crate | 优：编译并行、可测性、边界可执行；劣：跨 crate 可见性放大、装配层改动大、单一二进制交付不变。**建议暂缓**，等新功能停下再评估 |
| B4 | `Supervisor::reconcile` 同时构造 `TunnelCtx` 与 `UdpCtx`，字段大量重复；`Running` 与 `TunnelCtx` 亦重叠 | 收敛为共享 `TunnelShared`（`Arc`） | 优：字段增减只改一处；劣：涉热路径与 8 处 `too_many_arguments`，需回归 e2e。**建议**：有下一次数据面改动时顺带做 |
| B5 | `schedule::Handle::heartbeat_at` 无生产消费方，`/metrics` 不输出；看门狗最坏检出延迟约 180s（阈值 120s + 检查 60s） | ① 加指标 `frl_schedule_heartbeat_timestamp_seconds`；② 删除读口保持 allow；③ 调整阈值/间隔 | ① 溢出指标契约且要同步 17 册与监控文档；② 零成本但留一个死读口；③ 属行为参数。**建议**：先维持 ②（现状），若要接指标按 ① 走并补 18/17 册记录 |
| B6 | SDUI 页面间同构 helper 重复：`create_button/create_dialog/create_form`、`enable_chain/disable_chain/delete_chain`、两处私有 `number_field` | 上收 `ui/parts.rs` 统一 | 优：页面少重复、改一处生效；劣：Schema 细节各页略有差异，单测断言要跟着改。**建议**：仅在新页或改页时顺手收，不为收而收 |
| B7 | 双轨期 `/legacy` 经典页（`ui/index.html` 3090 行）仍在；`placeholder` 页按 16 册有意保留 | 按 16 册 P3 时点删除经典页与 `[admin] ui` 的 `classic` 分支 | 优：少一份 3090 行 HTML 与两套回归；劣：回退通道消失。**建议**：按 16 册排期，不提前删 |
| B8 | `yamux_session.rs` 1583 行、`relay.rs` 776 行（含测试/压测），超出「承载适配 ≤300 行」的旧口径 | 拆 `driver` / `watchdog` 子模块，或修订口径为「承载协议适配 ≤300 行，基础设施不限」 | 优：口径与实际一致；劣：拆分对定位问题帮助有限（多为测试体量）。**建议**：改口径写进文档即可 |
| B9 | 剩余 19 个依赖仍内联版本（`quinn`/`yamux`/`sqlx`/`axum`/`windows-*` 等） | 全量迁到 `[workspace.dependencies]` | 这些依赖当前都只被一个 crate 使用，不存在版本漂移。**建议不动**，等出现第二个使用方再迁 |
| B10 | 设计文档 `01-architecture.md` / `16-ui-sdui.md` 保留当时的「约 40 行 shell」「锁 1.9.4」描述 | 保留历史原文，或加「现状见 AGENTS.md」注记 | 优：不篡改设计史；劣：新读者可能误读。**建议**：保持原文（AGENTS.md 已作为现状入口），必要时只在 16 册补注 |

# Ferriline 方案与实施计划（v4）

> Rust 实现的反向代理 / 端口映射系统，架构对标 [nps](https://github.com/yisier/nps)：客户端主动连接服务端，服务端集中定义端口映射，一个服务端管理多个客户端，对外统一提供服务。
> 原文单文件已按章节拆分为以下分册，本文件仅作导航索引；分册内容随实现修订回写，与代码不符时以代码为准。
>
> 基线：v4（2026-12-09）。实现进展与偏差以「实现修订」两册为准。

## 分册索引

| 分册 | 内容 | 何时读 |
| --- | --- | --- |
| [00-overview.md](implementation-plan/00-overview.md) | 定位、目标与非目标、与 nps / frp / sing-box 的对标结论 | 接手项目时先读 |
| [01-architecture.md](implementation-plan/01-architecture.md) | 三段式职责边界、拓扑与接入时序、ADR-001~019 全部理由 | 改动前确认约束来源 |
| [02-protocol.md](implementation-plan/02-protocol.md) | 分层、帧格式、消息集、错误码、承载一致性契约 | 改协议 / 加承载前必读 |
| [03-server-design.md](implementation-plan/03-server-design.md) | 模块划分、端口分配、隧道 supervisor、管理面与数据模型 | 改服务端前必读 |
| [04-client-design.md](implementation-plan/04-client-design.md) | 零配置接入码、端点回退、重连与本地目标校验 | 改客户端前必读 |
| [05-security.md](implementation-plan/05-security.md) | 三层策略合并、预设、有效期、fail2ban、审计 | 动安全相关代码前必读 |
| [06-nonfunctional-and-engineering.md](implementation-plan/06-nonfunctional-and-engineering.md) | 容量与性能目标、目录结构、工程约束与 CI 门禁 | 定性能目标时读 |
| [07-delivery-plan.md](implementation-plan/07-delivery-plan.md) | M0–M8 里程碑验收点、测试分层、风险对策 | 排期与验收时读 |
| [08-revisions-m0-m4.md](implementation-plan/08-revisions-m0-m4.md) | M0–M4 已实现内容、与正文的偏差 | 查「实际怎么做的」 |
| [09-revisions-m5-m8.md](implementation-plan/09-revisions-m5-m8.md) | M5–M8 实现补充与 M8 后全面审查结论 | 查现状与遗留问题 |
| [10-tier2-design.md](implementation-plan/10-tier2-design.md) | 第二梯队（0.2 之后）五项能力的设计：多客户端主备、承载择优、配置回滚、管理面自签 TLS、管理面随机入口路径 | 排 0.2 之后的工作时读（C/D/E 已实现，A 待做，B 已作废） |
| [11-geo-ip-acl.md](implementation-plan/11-geo-ip-acl.md) | 第三梯队：**数据面**来源 IP 国家黑白名单（per-tunnel）、本地库选型、失败语义与验收；接入面 Geo 暂不做 | 排 Geo / 来源治理工作时读（已实施） |
| [12-client-config-and-rename.md](implementation-plan/12-client-config-and-rename.md) | 客户端配置化（`frlc.toml`）+ 二进制改名（`frl-client` → `frlc`）：来源优先级、`service install` 零参数、改名影响面与实施顺序 | 动客户端启动参数 / 服务安装流程前读（已实施，ADR-017） |
| [13-global-geo-acl.md](implementation-plan/13-global-geo-acl.md) | 第四梯队：全局 + 隧道两级的来源国家黑白名单（AND 合成、比特集与代际缓存、拒绝日志节流、交集为空的告警口径） | 动国家名单 / 数据面准入顺序 / 被拒可观测性前读（已实施） |
| [14-command-channel.md](implementation-plan/14-command-channel.md) | 第五梯队：命令通道（服务端 → 客户端执行命令，`@restart` / `@reboot` 为内置快捷命令）——`caps` 能力协商、`Command`/`CommandAccepted`/`CommandResult` 与关联 `id`、`argv` 执行与头尾截断输出、**最多一次**语义、仅加密承载与客户端开关 | 做「服务端要求客户端做事」的任何能力前读（**已实施**，2027-01-02，迁移 0007，ADR-018） |
| [15-denied-conn-logs.md](implementation-plan/15-denied-conn-logs.md) | 可观测性：被闸门拒绝（ACL / 国家两类）的连接写入 `connection_logs`——`stage` 列、全局 + 隧道两级三态开关（默认关）、60s 汇总节流（行内次数为上一窗口合并数，国家拒绝复用既有 `DenyLog` 窗口）、查询下推移到阶段 1、bundle v9 | 排「为什么连不上」这类排查能力时读（**已实施**：阶段 1–3 与 UI 均已落地，2026-12-14，见该册 §12） |
| [16-ui-sdui.md](implementation-plan/16-ui-sdui.md) | 管理面改为 Schema 驱动（SDUI）：薄 shell + `/api/ui/{shell,routes,pages/*}` 每请求返回 JSON（登录页 `/api/ui/login`）、Budding 运行时（当前 1.9.18）编译期嵌入（零 Node 构建）、CSRF 双提交回退、P0–P3 分期 | 动管理面前端 / 加页面 / 加字段前必读（**P0–P2 已落地**：页面全部迁移（现十一页），写操作在浏览器完成；P3 的删旧页已完成——旧单文件页、`/legacy`、`/sdui`、`classic` 分支与占位页已删除；history 路由切换未做，仍为 hash） |
| [17-tunnel-schedule.md](implementation-plan/17-tunnel-schedule.md) | 第六梯队：隧道定时开关（cron 规则）——`tunnel_schedules` 表、`on`/`off`/`toggle` 三动作、`next_run_at` 门闩与「错过不补」、全局暂停（默认关）、REST / CLI / SDUI（规则不进 bundle） | 做定时开停、营业时间窗口前读（**第 1–3 步 + 管理面 UI 已落地**，2026-12-14；`frl schedule` CLI 与 `schedule-e2e.sh` 已落地，2026-12-19） |
| [18-ui-interaction-alignment.md](implementation-plan/18-ui-interaction-alignment.md) | 管理面交互对齐轮（二）：逐页截图对照经典页的退步清单与处理——深色主题、去页签条、页头主操作、行操作抽屉、`query-table` 本地筛选、表格列宽、表单初值（`visibleOn` + `dataExp`）、说明常显、快照差异与回滚，以及 1.9.4–1.9.18 的内核行为与升级记录 | 动管理面交互 / 写 Schema 字段前读（**已实施**） |
| [19-domain-tunnel.md](implementation-plan/19-domain-tunnel.md) | 第七梯队：**域名隧道**——一条隧道绑定一个域名，HTTPS 按 SNI、HTTP 按 Host，命中原样转发、未命中/非所选协议直接断开；复用 `kind='sni'` + 新增 `protocol`（tls/http/both），80/443 不特殊处理、新建默认 both、不做通配符 | 做「按域名匹配 / 隐藏入口 / 域名白名单」前读（**已实施**，2026-12-15，迁移 0005、bundle v10，ADR-019） |
| [20-api-token.md](implementation-plan/20-api-token.md) | **API 令牌（F4）**：Web 管理端（Cookie+CSRF，`/api/*`）与对外接口（仅 Bearer，`<prefix>/v1/*`）路径与鉴权完全隔离；`api_tokens` 表（只存 SHA-256）、scope、过期/吊销、审计；`/healthz`、`/readyz`、`/metrics` 三个免鉴权端点迁入 `/v1/*`；接受明文、不绑 IP | 动管理面鉴权 / 新增对外 API / 发布管理面公网访问前读（**已实施**：第一阶段 2026-12-17，迁移 0006；第二阶段运维接口 2026-12-19 落地，含隧道读/启停/来源名单、连接与审计日志、全局国家名单） |
| [21-background-maintenance.md](implementation-plan/21-background-maintenance.md) | 后台维护任务统一（方案 A）：把流量聚合 / 连接日志 / 滥用状态三个 600s 清理循环合并为单任务串行执行，一轮最多一次 WAL checkpoint，首轮延迟 180s；不改 wire / 迁移 / 设置 / UI / 客户端；明确不做「负载过高跳过」与「指定时刻清理」，并说明与隧道定时开关只在同一 Tokio Runtime、不共用调度器 | 动后台清理 / 保留期 / 新增周期任务 / 评估清理是否影响性能前读（**已实施**，2026-12-24） |
| [22-client-multi-session.md](implementation-plan/22-client-multi-session.md) | 客户端多会话（`[[server]].sessions`，默认 1、1..=16）：客户端同服务器同传输族并行开 N 条会话；服务端设置项 `max_sessions_per_client`（默认 CPU 核数、≤8；可配 1..=16，默认仍封顶 8）经 `HelloAck.max_sessions` 通告，按 `(传输族, slot)` 顶替、超限非致命 `LimitExceeded`、`data_plane=round_robin` 轮转新流；`Hello.slot` / `HelloAck.max_sessions` 可选字段（不升 `PROTO_VER`，缺省 0=旧端）与旧端兼容矩阵 | 评估单客户端吞吐上限 / 改多会话注册与选路前读（**已实施**，2026-12-26，含可配上限 1..=16；三轮审查补 `known_max` 降界、单探测槽位、槽位 0 门闩） |
| [23-connlog-loss-hardening.md](implementation-plan/23-connlog-loss-hardening.md) | 连接日志丢失加固（**已实施**，2026-12-27）：全路径丢弃计数 3×3（`class=ok/failed/denied` × `reason=queue_full/writer_closed/write_failed`）、三通道 4096/2048/8192 隔离并统一头丢、关停按 200 条分块（修整队单条 INSERT 超 SQLite 变量上限）、`Store::insert_audit` 单点计 `frl_audit_write_failed_total` 与调度器审计失败不再上抛、`#[ignore]` 写入速率基准 | 复核连接日志丢失口径 / 查指标时读 |

> 03 / 13 / 15 / 16 / 17 / 18 册因超过 30KB / 500 行红线已拆为同名目录，原 `.md` 为导航索引（含分册表与阅读顺序）；其余分册为单文件。

## 阅读顺序建议

1. 先读 `00` + `01`：知道做什么、为什么这么分层。
2. 再看与手头任务相关的设计分册（`02`~`05`）。
3. `08` / `09` 是「实现修订」的历史轨迹（哪一轮改了什么、为什么）；**设计分册已于 2026-12-09 按代码实测回写**（UI 方案、心跳方向、承载重启语义、指标与 API 清单等），两者若仍有出入，以代码为准并顺手修正 `08`/`09` 之外的正文。
4. `10` / `11` 是梯队设计：`10` 的 C/D/E 已实现、A 待做（B 已作废）；`11` 的数据面 Geo 能力已实现（本地库 + per-tunnel 国家黑白名单）。
5. `12` 是客户端配置化与改名的实现记录：`frl-client` → `frlc`、`frlc.toml` 默认配置、`service install` 零参数（ADR-017）。
6. `13` 是第四梯队（全局 + 隧道两级国家名单，已实施）；`14` 是第五梯队（命令通道）的实现记录（**已实施**，2027-01-02，迁移 0007）——做「服务端要求客户端做事」的能力前先读它，别重造协商与最多一次语义。
7. `15` 是「拒绝连接入表」的设计与实现记录（**已实施**，阶段 1–3 与 UI 均已落地，2026-12-14）：该册定 `stage` 列、两级三态开关与 60s 汇总节流（国家拒绝复用既有 `DenyLog` 窗口）；`TargetDown` / `TunnelLimit` 按拍板结论不入表（见该册 §7 / §12）。
8. `16` 是管理面 UI 的**路线改写**（2026-12-14）：ADR-006 从「单文件内嵌 HTML」改回「Schema 驱动 SDUI」——页面结构每请求由服务端返回，运行时编译期嵌入、仍不需要 Node。改 UI、加页面、加字段前先读它。**P0–P2 已落地**（vendor 入 git、页面全部迁移，现十一页）；**P3 的删旧页已完成**（2026-12-17 删除旧 `ui/index.html`、`/legacy`、`/sdui` 与 `classic` 分支，登录页改由 `/api/ui/login` 下发；设计稿里的 history 路由切换未做，仍用 hash）。拍板结果与实现记录见该册 §11、§13–18、§19。
9. `17` 是隧道定时开关的设计与实现记录：按 cron 自动开关隧道，`on` / `off` / `toggle` 三动作、`next_run_at` 门闩与停机「错过不补」（D3）、无时区列一律进程本地时区（D2）、全局暂停默认关（D6）、规则不进 bundle（D4）、UI 只做 SDUI（D5）；D1–D7 已全部拍板（§12），第 1–3 步 + 管理面 UI 已落地（2026-12-14），`frl schedule` CLI 与 `schedule-e2e.sh` 已落地（2026-12-19）。
10. `18` 是管理面**交互对齐轮（二）**及后续内核升级的实现记录：逐页截图对照经典页找退步并修（深色主题、页头主操作、行操作抽屉、列表筛选、表格列宽、表单初值与常显说明、快照差异与回滚），并记下各轮核实的 Budding 1.9.4–1.9.18 行为与升级记录（§20–§23）——写 Schema 字段前先读它，能省掉一轮「为什么没生效」。
11. `19` 是**域名隧道**的实现记录（**已实施**，2026-12-15，ADR-019，迁移 0005、bundle v10）：一条隧道绑定一个域名，HTTPS 按 SNI、HTTP 按 Host，命中原样转发、未命中直接断开；复用 `kind='sni'` + 新增 `protocol` 列。五项决策已全部拍板（80/443 不特殊处理、新建默认 both、未命中直接断开、通配符本轮不做、协议创建后可 PATCH 修改）；实现记录见该册 §12，后续方向见该册 §11。注意未命中没有隧道归属，不入拒绝日志、只计数——别按「可选入表」设计。
12. `21` 是**后台维护任务统一**的设计与实现记录（**已实施**，2026-12-24）：三个 600s 清理循环（原 `traffic::prune_loop` / `connlog::prune_loop` / `bridge` 内联 abuse 清理）合并为 `maintenance.rs` 单任务串行执行，统一一次 `wal_checkpoint`，首轮延迟 180s；同时定下「不做负载阈值跳过、不做指定时刻清理」的取舍与理由。
13. `22` 是**客户端多会话**的设计与实现记录（**已实施**，2026-12-26）：`[[server]].sessions`（默认 1、每传输族、1..=16）；服务端设置项 `max_sessions_per_client`（默认 `min(CPU 核数, 8)`、1..=16、默认仍封顶 8、握手直读 DB 热生效，`HelloAck.max_sessions` 缺省 0=旧服务端）、超限非致命 `LimitExceeded`（客户端 `SlotLimited`，族级 `known_max` 由被拒槽位降界、仅 `slot == known_max` 300s 慢探测、槽位 >0 拨号需槽位 0 在线，不用 `ProtocolMismatch`）、顶替键 `(实际承载族, slot)`、调小不踢存量、`open_tunnel_stream` 重试 `min(3, 可用会话数)`、`AddressPolicy` 事件按地址级计数、`Unauthorized`/`Incompatible` 取消同族全部槽位；多会话收益只在 `data_plane=round_robin` 下成立，默认 `primary_backup` 时其余会话只是热备。

14. `23` 是**连接日志丢失加固**（**已实施**，2026-12-27）：补齐三条丢失路径计数（队列满 / 写库失败 / 任务退出）并按类别与原因拆分指标；`denied / failed / ok` 三通道隔离、统一头丢、关停分块刷盘；审计写失败单点计数与调度器语义修正；写入速率基准独立，不阻塞实施也不替采样口径做决定。

相关文档：[里程碑验收手册](milestone-acceptance.md)、[审查与遗留清单](full-review.md)、[M8 压测结果](stress-test-m8.txt)。

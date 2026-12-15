# Ferriline 后续工作清单（0.1 发布 → 0.3）

> 2026-12-13 全仓盘点。基线：`cargo test --all` 305 passed / 6 ignored（P1 首批落地后为 314 / 6），`0.1.0` 未对外发布。
> 本文只写**还没做**与**做了但不够硬**的事；已完成能力见 `AGENTS.md` §一与 `docs/changes/`。
> 每条都给「现状证据 → 为什么 → 落点 → 成本 → 验收」，可直接拆成 issue。

## 0. 怎么看这份清单

五个视角：**能不能发**（发布工程）、**能不能长期跑**（稳定性）、**能不能被运维**（可观测与自愈）、**能不能被信任**（安全与审计）、**要不要长新能力**（功能）。

| 级别 | 含义 | 处理时机 |
| --- | --- | --- |
| **P0** | 不闭合就不能对外发 `0.1.0` | 发版前，一次性 |
| **P1** | 上线 30 天内一定会咬人（磁盘写满、噪声邻居、静默停摆） | `0.1.x` 补丁 |
| **P2** | 有明确需求、有设计或半成品，但可等 | `0.2.0` 及以后 |
| **P3** | 明确不做，或需先做产品决策 | 不进排期 |

**一句话结论**：功能面已经够用（六种承载 + TCP/UDP/SNI + ACL + 限速 + 健康 + 快照回滚 + Geo + RTT），真正的短板全在「长期跑」和「发布工程」。所以顺序是：**先闭合发布 → 再填稳定性 → 最后上主备与命令通道**；现在就加第七种承载或七层反代，收益远小于代价。

## 1. 现状基线（避免重复劳动）

| 已完成 | 证据 |
| --- | --- |
| M0–M9 全部验收；F1–F14 与 R1–R13 已收口 | `docs/milestone-acceptance.md`、`docs/full-review.md` §7 / §11 |
| 第一梯队：SNI 分流、隧道 ACL、被动健康、每方向限速 | `docs/changes/2026-12-10.md`、`full-review.md` §11 |
| 第二梯队 C/D/E：配置快照回滚、管理面自签 TLS、随机入口前缀 | `docs/implementation-plan/10-tier2-design.md` §3–5 |
| Geo 国家黑白名单（隧道级 + 全局两级合成） | `docs/implementation-plan/13-global-geo-acl.md` |
| 灾备闭环：每日 `VACUUM INTO` + `integrity_check` + `db backup/restore/check` | `crates/server/src/store/backup.rs`、`tests/e2e/recovery-e2e.sh` |
| 会话 RTT、`caps` 设计稿、客户端配置化（ADR-017） | `docs/changes/2026-12-13.md` §9 / §10 |
| CI：可复用门禁、双平台测试、MSRV、musl 静态包、9 个 e2e 脚本、UI 冒烟 | `.github/workflows/` |

**已知边界（不是 bug，但要知道）**：

| 边界 | 出处 |
| --- | --- |
| 公网监听固定 `0.0.0.0`，纯 IPv6 部署不可用 | `full-review.md` R12；`tunnel.rs:472/507` |
| 客户端不执行 `max_streams`（仅服务端限流） | `full-review.md` S5 |
| `tls.min_version` 未随预设收紧（`compat` 仍是 rustls 默认） | `full-review.md` S2 |
| UDP 隧道不支持 `rate_kbps`（建隧道与 PATCH 两处显式拒绝） | `store/tunnels.rs:112/278` |
| 自签证书不可轮换：换证书/换机器 = 所有接入码失效 | `crates/server/src/cert.rs` 模块注释 |
| 单管理员账号，无 RBAC、无 2FA | `crates/server/src/auth.rs` |
| 统计日层不自动清理，靠 `frl stats purge` | `traffic.rs:179`、`store/traffic.rs:196` |
| 发版后迁移只增不改（当前仍是单一 `0001_init.sql`） | `AGENTS.md` 4.2 |

## 2. P0：发布前必须闭合

| 编号 | 事项 | 现状证据 | 为什么必须先做 | 落点 | 成本 |
| --- | --- | --- | --- | --- | --- |
| **P0-1** | 发布清单与一次真实发版演练 | 有 `release.yml`，但从未打过 tag；`SHA256SUMS` 与 4 份包只在 CI 里验证过 | 「能构建」≠「能发」：资产齐全、musl 包真能跑、systemd unit 路径、Windows 服务安装都没在同一版本上串过一次 | 新增 `docs/release-checklist.md`（逐条可勾），首次 `0.1.0-rc1` 私发演练 | 1–2 天 |
| **P0-2** | 版本级升级/回滚演练 | `recovery-e2e.sh` 验的是「同版本备份恢复」，没有「旧版→新版」 | 升级路径出问题只能在用户机器上发现；且发版后迁移不可改，升级脚本必须一次对 | e2e 增加 `upgrade-e2e.sh`：旧二进制起库 → 换新二进制启动 → 数据/接入码/隧道全在（用 tag 产物或临时构建模拟） | 1 天 |
| **P0-3** | Linux 真机验收记录 | 文档写「用 WSL2 与容器补验」，但仓库里没有这轮记录；`splice` 全仓未使用（`grep splice` 为空） | 发布目标是 Linux，而开发/验收一直在 Windows；fd 上限、systemd 权限、musl DNS 差异都会在首发集中爆 | 一台干净 Linux（Debian 12 + Ubuntu 24.04 + 容器）跑 `tcp/local/guard/access-point` 四脚本，结果写进 `docs/release-checklist.md` | 1–2 天 |
| **P0-4** | 迁移冻结的 runbook | 规则只有 `AGENTS.md` 4.2 一段话 | 「改 schema 直接改 0001」只在未发版成立；切换瞬间最容易犯的错就是改了已应用的迁移 | 补 `docs/deployment.md`「升级与迁移」节：冻结时点、checksum 校验、旧库拒绝启动的处理 | 0.5 天 |
| **P0-5** | 用户侧 CHANGELOG 与版本元数据 | 仓库无 `CHANGELOG.md`；`--version` 只输出包版本 | 首发用户要能回答「我这版有什么、修了什么」；排障时要能定位 commit | 新增 `CHANGELOG.md`（Keep a Changelog 格式），`--version` 追加短 commit | 0.5 天 |

> P0 全部是「文档 + 一次演练」，不改协议、不改 schema，风险接近零。**建议在打第一个 tag 前一次性做完。**

## 3. P1：稳定性与可运维性（上线 30 天内会咬人）

> **2026-12-13 处置**：代码级可自证的 6 项已落地（S1 / S3 / S4 / S5 / S6 / S12，细节见
> `docs/changes/2026-12-13.md` §12），每项都有单测或 e2e 断言。剩下的 6 项（S2 / S7 / S8 /
> S9 / S10 / S11）共同点是「需要外部基础设施或长时间运行才能验证」——告警出口要接真实
> webhook 与重试策略、fuzz/soak/性能基线要夜里跑几小时、Windows e2e 与容量基线要独立机器；
> 一次性写完但拿不出一条绿的证据，等于把不确定性留到上线。建议按 §6 的 0.1.x 节奏分批做。

| 编号 | 事项 | 现状证据 | 风险场景 | 落点 | 成本 | 状态 |
| --- | --- | --- | --- | --- | --- | --- |
| **S1** | Windows 服务日志无轮转 | `crates/service/src/lib.rs::open_log_file` 纯 `append`，无大小/日期切分 | 长期跑写满系统盘，服务与整机一起挂；这是 Windows 部署的默认路径，不是边角 | 自带 size-based 轮转（单文件 32 MB × 5 份）或换 `tracing-appender`；`frlc` 同享 | 0.5–1 天 | **已落地**：`service/src/logfile.rs`（32 MiB × 5，`MakeWriter` 接入，4 条单测） |
| **S2** | 告警出口缺失 | 只有 `/metrics` 与 UI，没有任何主动通知 | 隧道 down、客户端离线、GeoIP 库过期、磁盘将满，全靠人盯面板；生产上等于没有监控 | 内置 webhook（通用 JSON）+ 少量内置规则（隧道 down > N 秒、客户端离线、GeoIP 超 30 天、备份失败），失败重试与节流 | 1.5 天 | 待做（下一批；需真实 webhook 才能验收） |
| **S3** | 缺隧道级连接上限 | 只有 `max_conns_global` / `max_conns_per_ip` / `accept_rate_per_tunnel`（`security.rs:217-223`） | 单条热门隧道能吃掉全站 `max_streams_per_client`，噪声邻居直接影响其它隧道 | 隧道表加 `max_conns`（0 = 不限），在 `admit()` 里判，超限计数 + 拒绝日志 | 1 天 | **已落地**：迁移 0002、`admit()` 第五道闸门、`tunnel_limit` 计数、UI/导入导出、单测 + `guard-e2e.sh` 新步骤 |
| **S4** | UDP 会话数无显式上限 | `udp.rs` 只有空闲 janitor，容量靠 stream 配额间接约束 | 伪造源地址灌包 → 会话表膨胀（每会话一块 64 KiB 缓冲）→ 内存与建流压力 | 隧道级 `max_sessions`（默认按 `max_streams_per_client` 推导），超限丢包并计数 `frl_udp_sessions_dropped_total` | 1 天 | **已具备**：`max_udp_sessions_per_tunnel`（默认 8192）+ `dropped_by_reason.table_full` 早已落地，本次核对并补齐文档口径（`tunnel_limit` 在 UDP 上显式拒绝） |
| **S5** | 统计日层不自动清理 | `traffic.rs:179` 明确「由 `frl stats purge` 显式执行」 | 一年后日层无限增长，备份文件随之变大，恢复变慢 | 并入现有 janitor：保留 `stats_retention_days`（默认 400），保留期进 DB 设置 | 0.5 天 | **已落地**：`traffic_day_days`（默认 400）并入 `prune_once`，`stats purge` 降级为「立刻清一次」 |
| **S6** | accept 任务 panic 后无人重建 | 每条隧道 `tokio::spawn(accept_loop(...))`，`JoinHandle` 未持有；panic 只杀该任务 | 隧道状态仍显示 `running`，但端口实际已死；`supervisor` 只在配置变更时重建 | 持有 `JoinHandle` 并监控退出（非 cancel 引起即重启 + `warn`），新增 `frl_tunnel_restarts_total` | 1 天 | **已落地**：`tcp::spawn_accept` 外层监管 + 指数退避重绑，`frl_tunnel_restarts_total`，2 条单测 |
| **S7** | 协议层无 fuzz | `proto` 有 52 条单测覆盖非法帧/半包/超版本，但都是手写用例 | 这是唯一直接解析外部字节的层，边界靠人想总会漏；panic 会造成断连甚至进程退出 | `cargo-fuzz` 三个 target（`frame` / `stream_head` / `udp_len`）+ 语料库，夜间跑 10 分钟 | 1 天 | 待做（需要 nightly + 语料库积累；建议独立 PR） |
| **S8** | 无 24h 长稳 | 压测是 1200 并发 × 8 轮（分钟级） | 泄漏类问题（fd、任务、SQLite WAL、连接日志队列）只在小时级暴露 | 夜间 job：8h/24h soak，采 `RSS / fd / 任务数 / active_streams / WAL 大小` 曲线，结束断言 `active_streams=0` | 1.5 天 | 待做（要夜里真跑一轮才有结论） |
| **S9** | 无性能回归基线 | `frl bench` 只手工跑，无阈值 | 一次「顺手重构」可能把吞吐砍 20%，没人发现 | 固定环境（ubuntu runner）跑 `frl bench` + `udp-bench`，记录吞吐/CPU/内存到趋势文件，偏差 >15% 发警告（不阻塞合并） | 1 天 | 待做（依赖 S8 的采样设施一起搭） |
| **S10** | e2e 只在 Linux 跑 | `e2e.yml` 全部 `ubuntu-latest`；Windows 只跑单测 | Windows 是首选开发平台，服务注册、防火墙、路径陷阱都只在 Windows 出现 | 增加 `windows-latest` 的 `tcp-e2e.sh` + `access-point-e2e.sh` 最小集（不必全量） | 1 天 | 待做（脚本本地在 Windows 已全绿，缺的是 CI job） |
| **S11** | 缺端到端容量基线 | 压测在 transport 层，不在「隧道 × 客户端 × 连接」维度 | 用户问「能带多少条隧道」时只能拍脑袋；SQLite 写放大也无实测 | 一次容量测试：100 客户端 × 5 隧道 × 20 并发的 fd/内存/CPU/DB 写入，结论写进 `docs/stress-test-*.txt` | 1.5 天 | 待做（要独立机器，避免和开发机互相干扰） |
| **S12** | 管理面请求日志缺失 | 有审计与访问控制，但无 method/path/status/耗时记录 | 「页面卡」「某个 API 偶发 500」只能靠猜 | 管理面加访问日志（脱敏、只记路径前缀与状态）+ 慢请求 `warn`（>1s） | 0.5 天 | **已落地**：`admin::access_log` 中间件（`/api/tunnels/12` → `/api/tunnels`，慢请求/5xx 记 warn）+ 1 条单测 |

## 4. P2：功能路线

| 编号 | 事项 | 现状 | 为什么值得做 | 成本 |
| --- | --- | --- | --- | --- |
| **F1** | **同隧道多客户端主备（1:N）** | 设计已完成，未实现（`10-tier2-design.md` §1，迁移 0007 方案） | 目前**单客户端挂 = 整条隧道不可用**，这是与 nps/frp 对比时最明显的功能缺口；主备还能表达「不同机房同一服务」 | 4–5 天 |
| **F2** | **命令通道（ADR-018）** | 协议定稿，未实现（`14-command-channel.md`）；`caps` 可独立先行 | 没有它就无法做「远程诊断 / 远程重启 / 拉客户端日志」，运维只能让对方登机器；`caps` 先行还能为后续能力协商打底 | `caps` 0.5 天；`Command` 3–4 天 |
| **F3** | IPv6 双栈监听 | 硬编码 `0.0.0.0`（`tunnel.rs:472/507`、`allocator.rs:205/208`） | 越来越多 VPS 只给 v6 或 v6 优先；纯 v6 环境当前完全不可用 | 2 天（含 ACL 归一化复核与 e2e） |
| **F4** | 自动化 API Token | 管理面只有 Cookie + CSRF，脚本必须「登录一次拿会话」（`tests/e2e/lib/admin.sh`） | 开通/巡检/CI 集成都需要稳定凭据；现在每次都要模拟登录，且会话会过期 | 1.5 天（Bearer + scope + 审计区分 actor，不引入 RBAC） |
| **F5** | 流量配额与自动禁用 | 限额只有「连接数/流数」维度，没有流量维度 | 共享给他人用时，最需要的是「这个客户端每月 100 GB，超了自动停」，而不是连接数 | 2 天（日/月两档，复用 `traffic` 聚合表） |
| **F6** | UDP 限速 | 明确拒绝（R3），理由是限速只实现在 `relay` | 视频/游戏类 UDP 隧道是真实场景；按会话令牌桶（不是按包丢）可以做到不误伤 | 2 天（需先定「超限丢包 vs 背压」语义） |
| **F7** | 本地诊断命令 | 服务端 CLI 无 `status` / `doctor`；客户端只有 `--check-config` | 现场排障第一步永远是「它现在什么状态」；现在只能翻日志或看远程面板 | `frl doctor` 1 天（配置/端口/证书/DB/GeoIP/fd 上限）；`frlc status` 1.5 天（需本机状态文件或 IPC） |
| **F8** | 分发工程 | 只有 tar.gz；无 deb/rpm、镜像不进 registry | `apt install` 与 `docker pull` 是 Linux 用户的最低期待；tar.gz + systemd 手工装会劝退一部分人 | deb/rpm 2 天（cargo-deb / cargo-generate-rpm）；GHCR 推送 0.5 天 |
| **F9** | 监控资产 | 指标齐全（`admin/health.rs`，30+ 序列），但没有 dashboard 与告警规则 | 指标没人配等于没有；一份现成 dashboard + 8 条告警规则能把接入成本降到分钟级 | 1 天 |
| **F10** | UI 运维细节 | 有搜索；无批量操作、无连接日志检索导出、快照无 diff 视图 | 上百条隧道时逐条点会崩；「谁在什么时候连的」是审计高频需求 | 2–3 天 |

## 5. P3：明确不做 / 需先决策

| 事项 | 结论 | 理由 / 若启动的前提 |
| --- | --- | --- |
| 七层 HTTP 反代 + ACME | 不做 | 与 SNI 分流是递进关系，一旦做就要处理证书生命周期、SNI 冲突、Header 改写；定位仍是端口映射 |
| SOCKS5 / P2P / 文件服务 / gRPC 承载 / KCP | 不做 | 见 `00-overview.md` §1.2 与 §2.3，均已论证 |
| 多用户 RBAC | 待决策 | 会推翻「单管理员」假设，`auth` / 审计 / UI 全要动；先看是否有真实多租户需求 |
| 客户端自升级 | 待决策 | 供应链风险最高的一项（服务端能推二进制 = 后门面）；若做，必须先有签名与回滚 |
| 客户端上游代理（`--proxy`） | 暂缓 | 2026-12-11 已明确：改的是客户端 CLI 契约，且 QUIC 过不了 HTTP 代理，降级语义未定（`full-review.md` §9.2） |
| 证书轮换 / 自定义证书 | 待决策 | 自签 + SPKI pin 下换证书 = 全量重发接入码；要做必须先设计「双 pin 过渡期」 |
| mTLS / 内置 CA / REALITY / ECH | 不做 | 与「运维工具」定位不符，复杂度与合规风险都高 |

## 6. 建议节奏

| 迭代 | 内容 | 出口条件 |
| --- | --- | --- |
| **0.1.0**（约 1 周） | P0-1~P0-5 + S3（已完成）+ S12（已完成）+ S1 / S4 / S5 / S6（已完成） | tag 后三份包齐全（macOS 暂时关闭）、Linux 真机四脚本绿、升级演练通过、CHANGELOG 就绪 |
| **0.1.x**（约 2 周） | S2 / S7 / S8 / S9 / S10 / S11 | 告警能真的发出来；24h soak 无增长；fuzz 连续跑 1 小时无 crash；性能基线落库 |
| **0.2.0**（约 3 周） | F1 主备 → F3 IPv6 → F4 API Token → F2 `caps` | 主备 e2e（`failover-e2e.sh`）全绿；v6-only 环境可跑；脚本开通不再模拟登录 |
| **0.3.0**（视需求） | F5 / F6 / F7 / F8 / F9 / F10、F2 完整命令通道 | 按实际用户反馈排序，不预先承诺 |

## 7. 统一验收口径（每条都必须过）

1. **失效不静默**：新能力必须带一个「它没生效时看得见」的指标或状态字段（第二梯队 §6.2 的既有约定）。
2. **e2e 断言**：涉及转发/接入的必须有脚本级证据，不能只有单测（第一梯队两个真 bug 都是 e2e 抓到的）。
3. **旧行为逐字保持**：不改默认值、不改既有 REST 字段语义；新增字段一律可缺省。
4. **不引入第二条判断路径**：准入/鉴权只允许一个入口（`admit()` / `require_auth()`），新路径接上去而不是复制。
5. **同步四件套**：代码 + 测试 + 文档 + `docs/changes/YYYY-MM-DD.md`，缺一不算完成。

## 8. 与现有文档的关系

- 遗留问题与 P2 小项：`docs/full-review.md` §9.2（本文 S2/S5/F3/F6 与之对齐）。
- 主备设计：`docs/implementation-plan/10-tier2-design.md` §1（本文 F1 直接引用，不重写）。
- 命令通道：`docs/implementation-plan/14-command-channel.md`（本文 F2 只排期，不重复设计）。
- Geo 后续：`docs/implementation-plan/13-global-geo-acl.md`（已收口，本文不再列）。
- 本文只做**排序与验收口径**；具体设计在各自分册，避免两处描述漂移。

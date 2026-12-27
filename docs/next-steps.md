# Ferriline 后续工作清单（`0.1.25` 之后）

> 本文只列**还没做或做得不够硬**的排期项；已完成能力见 `AGENTS.md` 与 `docs/changes/`，
> 具体设计在 `docs/implementation-plan/` 各分册。性能与稳定性专项（原 S7/S8/S9/S11：
> fuzz、24h 长稳、性能回归基线、容量基线）见 `docs/performance-and-stability.md`。
>
> 当前状态（2026-12-27，`0.1.25`）：`0.1.25` 已发布（管理面菜单分组顺序与隧道页列展示调整；Budding 1.9.18 同步）、`0.1.24` 发布（连接日志丢失加固：`denied / failed / ok`
> 三通道有界队列、全路径 3×3 丢弃计数与 `frl_audit_write_failed_total`、调度器审计失败不再上抛；
> 移除 `[admin] ui` 配置项、模板精简、proto 解码器覆盖测试），`0.1.23` 引入客户端多会话 `sessions` +
> `max_sessions_per_client`、本机归属隧道 DNS 缓存、UDP 回包缓冲按需增长；`0.1.22` 引入后台维护任务统一为 `maintenance.rs`
> 单任务、全站取消自动刷新并精简顶栏、管理面安全加固（内部错误脱敏 / CSP 与安全响应头 /
> 改口令注销其他会话）、Budding 1.9.16 同步且 `assets/ui-vendor/` 平铺、新增「流量」页与
> 纵轴自适应 IEC 单位），标签 `v0.1.0`–`v0.1.25` 共 26 个。性能专项收尾、发布配套
> （`CHANGELOG.md`、`docs/release-checklist.md`、`docs/linux-acceptance.md`、`--version`
> 带短 commit、`upgrade-e2e.sh`）、`frl schedule` CLI 与 `schedule-e2e.sh`、UDP / 域名端口
> 崩溃自愈、`tls.min_version` 按预设收紧、IPv6 双栈监听（F3）均已完成；2026-12-26 客户端多会话
> （`22-client-multi-session.md`）已实施（`[[server]].sessions` + 设置项 `max_sessions_per_client`、
> `HelloAck.max_sessions`），测试基线更新为 Windows 589 passed / 7 ignored（0.1.25；0.1.24 为 586 / 7）、Linux 591 passed / 7 ignored（0.1.25；0.1.24 为 588 / 7）。CI 门禁与每日全量
> e2e（Linux，4 种承载 + 12 个专项脚本）+ Windows 最小集全绿；0.1.22 发布时基线 543 passed / 6 ignored
> （Windows：frl 369、frl-proto 64、frl-service 14、frl-transport 46、frlc 50），Linux CI
> 545 passed / 6 ignored（frl 370、frl-proto 64、frl-service 15、frl-transport 46、frlc 50）。

## 0. 级别与结论

| 级别 | 含义 | 时机 |
| --- | --- | --- |
| **P0** | `0.1.x` 对外交付仍缺的配套 | 下次发版前 |
| **P1** | 上线 30 天内会咬人 | `0.1.x` 补丁 |
| **P2** | 有明确需求或设计，可等 | `0.2.0` 及以后 |
| **P3** | 不做或需先决策 | 不排期 |

**结论**：发布配套与 0.1.x 代码收尾已闭合；剩余短板是**上线后的告警（S2 暂停，待定方案）**，
之后进入 0.2.0 功能路线（主备 → 命令通道；IPv6 双栈已于 2026-12-19 提前完成）。

## 1. 现状边界（不是 bug，但要知道）

| 边界 | 出处 |
| --- | --- |
| 客户端不执行 `max_streams`（仅服务端限流） | `full-review.md` §2「客户端不执行 `max_streams`」 |
| UDP 隧道不支持 `rate_kbps`（建隧道与 PATCH 均显式拒绝） | `store/tunnels.rs:112/278` |
| 自签证书不可轮换：换证书/换机器 = 所有接入码失效 | `crates/server/src/cert.rs` |
| 单管理员账号，无 RBAC、无 2FA | `crates/server/src/auth.rs` |
| 迁移 `0001` 已冻结，后续只增不改 | `AGENTS.md` 4.2 |

## 2. P0：发布收尾（已完成）

| 编号 | 事项 | 落点 |
| --- | --- | --- |
| **P0-1** | 发布清单 | `docs/release-checklist.md`（发版前检查 → 版本/标签 → 工作流预期 → 发布后验证 → 回滚补发） |
| **P0-2** | 版本级升级 / 回滚演练 | `tests/e2e/upgrade-e2e.sh`（旧 schema 库自动迁移、数据 / 接入码 / 隧道保留、未来版本库被拒）；回滚步骤见 `docs/deployment.md`「回滚」 |
| **P0-3** | Linux 验收记录 | `docs/linux-acceptance.md`（E2E 线上运行早于 `upgrade-e2e` / `schedule-e2e` 与 11 专项口径，后续发版记录按新矩阵追加） |
| **P0-4** | 迁移冻结与升级 runbook | `docs/deployment.md` 与 `docs/deployment-windows.md`「升级 / 回滚」节（2026-12-17） |
| **P0-5** | CHANGELOG 与版本元数据 | `CHANGELOG.md`；`--version` 输出 `frl X.Y.Z (<短 commit>)`，`release.yml` 双端校验前缀 |

## 3. P1：稳定性与可运维性（上线 30 天内会咬人）

**已落地**（2026-12-13，细节见 `docs/changes/2026-12-13.md` §12）：
S1 Windows 日志轮转、S3 隧道连接上限、S4 UDP 会话上限、S5 日层自动清理、
S6 accept 自愈（2026-12-19 扩到 UDP 收包循环与域名端口）、S12 管理面访问日志。

> **S10 已完成**（2026-12-17）：`e2e.yml` 新增 `windows-latest` 最小集 job（固定 `tcp-e2e.sh` + `access-point-e2e.sh`，Git Bash），细节见 `docs/changes/2026-12-17.md`。

**待做**：

| 编号 | 事项 | 现状 / 落点 | 状态 |
| --- | --- | --- | --- |
| **S2** | 告警出口 | **已暂停**（2026-12-17 用户暂定，方案未定）；现状只有 `/v1/metrics` 与 UI，原计划补内置 webhook + 规则（隧道 down、客户端离线、GeoIP 过期、备份失败）与失败重试/节流 | 暂停（待用户定方案） |

> 原 S7/S8/S9/S11 已移入 `docs/performance-and-stability.md`（性能与稳定性专项）。

## 4. P2：功能路线

| 编号 | 事项 | 现状 / 价值 | 成本 |
| --- | --- | --- | --- |
| **F1** | **同隧道多客户端主备（1:N）** | 设计完成未实现（`10-tier2-design.md` §1）；当前单客户端挂 = 整条隧道不可用 | 4–5 天 |
| **F2** | **命令通道（ADR-018）** | 协议定稿未实现（`14-command-channel.md`）；缺它无法远程诊断/重启/拉日志；`caps` 可先行为后续协商打底 | caps 0.5 天；Command 3–4 天 |
| **F3** | IPv6 双栈监听 | 已完成（2026-12-19）：隧道公网端口（TCP/UDP/SNI/分配探测）默认 `[::]` 双栈、系统无 IPv6 时回退 `0.0.0.0`；接入点/管理面填 `[::]:port` 即双栈；IPv4 对端入口归一成 v4（日志/PROXY/每 IP 口径不变）；客户端支持 IPv6 服务器（QUIC）与 IPv6 目标（TCP/UDP）；`ipv6-e2e.sh` | 已完成（2026-12-19） |
| **F4** | 自动化 API Token | 已落地（2026-12-17 第一阶段；2026-12-19 第二阶段）：独立 `<prefix>/v1/*` 命名空间 + Bearer；按实体 8 个 scope（`health:read`、`metrics:read`、`tunnels:read|write`、`logs:read`、`audit:read`、`security:read|write`），接口仅 GET/POST；覆盖探针/指标、隧道读/启停/来源名单、连接与审计日志、全局国家名单；管理面「API 令牌」页 + `frl api-token` CLI；其余资源（overview/clients 等）暂不开，需要时按实体加 scope 与路由（设计见 `20-api-token.md` §2.2） | 已完成（2026-12-19） |
| **F5** | 流量配额与自动禁用 | 只有连接数/流数限额，缺「每月 N GB 超额自动停」；复用流量聚合表 | 2 天 |
| **F6** | UDP 限速 | 目前显式拒绝（限速只在 `relay`）；需按会话令牌桶并先定「丢包 vs 背压」语义 | 2 天 |
| **F7** | 本地诊断命令 | 无 `frl status/doctor` 与 `frlc status`；现场排障只能翻日志或看面板 | `doctor` 1 天；`frlc status` 1.5 天 |
| **F8** | 分发工程 | 只有 tar.gz；补 deb/rpm 与 GHCR 推送 | deb/rpm 2 天；GHCR 0.5 天 |
| **F9** | 监控资产 | 指标齐全（30+ 序列）但无 dashboard/告警规则；补一份 dashboard + 8 条规则 | 1 天 |
| **F10** | UI 运维细节 | 缺批量操作、连接日志检索导出、快照 diff | 2–3 天 |

## 5. P3：明确不做 / 需先决策

| 事项 | 结论 | 理由 / 前提 |
| --- | --- | --- |
| 七层 HTTP 反代 + ACME | 不做 | 定位仍是端口映射，避免证书生命周期/SNI 冲突/Header 改写复杂度 |
| SOCKS5 / P2P / 文件服务 / gRPC 承载 / KCP | 不做 | 见 `00-overview.md` §1.2 / §2.3 |
| 多用户 RBAC | 待决策 | 推翻单管理员假设；先看真实多租户需求 |
| 客户端自升级 | 待决策 | 供应链风险最高；要做必须先有签名与回滚 |
| 客户端上游代理（`--proxy`） | 暂缓 | 改客户端 CLI 契约，QUIC 降级语义未定（见 `docs/changes/2026-12-11.md`） |
| 证书轮换 / 自定义证书 | 待决策 | 自签 + SPKI pin 下换证 = 全量重发接入码；需先设计双 pin 过渡期 |
| mTLS / 内置 CA / REALITY / ECH | 不做 | 与「运维工具」定位不符，复杂度与合规风险高 |

## 6. 建议节奏

| 迭代 | 内容 | 出口条件 |
| --- | --- | --- |
| **0.1.x 收尾**（已完成主要项） | P0-1 / P0-2 / P0-3 / P0-5、S10、`frl schedule` CLI + `schedule-e2e.sh`、UDP/域名端口自愈、`tls.min_version` 收紧（2026-12-19）；**仍挂起**：S2 告警出口（待方案）、F9 监控资产 | 升级演练通过；Windows e2e job 绿；CHANGELOG 与发布清单就绪 |
| **0.2.0**（约 3 周） | F1 主备 → F2 `caps`（F3 IPv6 与 F4 第二阶段已于 2026-12-19 提前完成） | 主备 e2e 绿；脚本用 API 令牌读写已不再模拟登录 |
| **0.3.0**（视需求） | F5–F10（F9 可提前）、F2 完整命令通道 | 按用户反馈排序，不预先承诺 |

## 7. 统一验收口径（每条都必须过）

1. **失效不静默**：新能力必须有「未生效时看得见」的指标或状态字段。
2. **e2e 断言**：转发/接入相关必须有脚本级证据，不能只有单测。
3. **旧行为逐字保持**：不改默认值与既有 REST 字段语义；新增字段可缺省。
4. **不引入第二条判断路径**：准入/鉴权只允许一个入口（`admit()` / `require_auth()`）。
5. **同步四件套**：代码 + 测试 + 文档 + `docs/changes/YYYY-MM-DD.md`。

## 8. 与现有文档的关系

- 性能与稳定性（基线/容量/长稳/fuzz/优化清单）：`docs/performance-and-stability.md`
- 遗留问题与 P2 小项：`docs/full-review.md` §1 / §2
- 主备设计：`docs/implementation-plan/10-tier2-design.md` §1；命令通道：`14-command-channel.md`
- 定时规则余项：`docs/implementation-plan/17-tunnel-schedule.md` §7 / §10
- Geo 后续：`docs/implementation-plan/13-global-geo-acl.md`（已收口）
- 本文只做**排序与验收口径**，设计细节在各自分册，避免两处漂移。

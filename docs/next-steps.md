# Ferriline 后续工作清单

> 本文只列**还没做或做得不够硬**的排期项。已完成能力的细节见 `docs/changes/` 与 `CHANGELOG.md`，
> 设计分册见 `docs/implementation-plan/`，性能与稳定性专项（原 S7/S8/S9/S11：fuzz、24h 长稳、
> 性能回归基线、容量基线）见 `docs/performance-and-stability.md`。

## 0. 状态快照（2027-01-01）

- **版本**：`0.1.26`（2027-01-01 发布）。本版内容（隧道写入收敛 `patch_tunnel`、
  时间 / hex / 日志配置原语收敛、`Metrics` 单例、`frl-transport` 公开面收窄、UI 页面 helper 上收
  与侧栏品牌区、UI 用例 Esc 竞态修复）见 `docs/changes/2026-12-28.md`–`docs/changes/2027-01-01.md`。
- **门禁基线**：`cargo test --all` **608 passed / 7 ignored**（frl 406 / 1 ignored、frl-proto 71、
  frl-service 17、frl-transport 49 / 6 ignored、frlc 65）；Linux 上次验收为 `0.1.26` 的
  610 passed / 7 ignored（frl 407、frl-proto 71、frl-service 18、frl-transport 49、frlc 65）。
- **CI**：主分支门禁与每日全量 e2e（Linux，4 种承载 + 12 个专项脚本）+ Windows 最小集全绿。
- **结论**：`0.1.x` 对外交付配套与代码收尾已闭合；剩余短板是上线后的告警出口（S2，暂停待方案）。
  之后进入 `0.2.0` 功能路线：F1 主备 → F2 命令通道。

## 1. 级别

| 级别 | 含义 | 时机 |
| --- | --- | --- |
| **P0** | `0.1.x` 对外交付仍缺的配套 | 当前无 |
| **P1** | 上线 30 天内会咬人 | `0.1.x` 补丁 |
| **P2** | 有明确需求或设计，可等 | `0.2.0` 及以后 |
| **P3** | 不做或需先决策 | 不排期 |

## 2. 现状边界（不是 bug，但要知道）

| 边界 | 出处 |
| --- | --- |
| 客户端不执行 `max_streams`（仅服务端限流） | `full-review.md` §2「客户端不执行 `max_streams`」 |
| UDP 隧道不支持 `rate_kbps`（建隧道与 `patch_tunnel` 均显式拒绝） | `store/tunnels.rs` |
| 自签证书不可轮换：换证书/换机器 = 所有接入码失效 | `crates/server/src/cert.rs` |
| 单管理员账号，无 RBAC、无 2FA | `crates/server/src/auth.rs` |
| 迁移 `0001` 已冻结，后续只增不改 | `AGENTS.md` 4.2 |

## 3. P1：稳定性与可运维性

| 编号 | 事项 | 现状 / 落点 | 状态 |
| --- | --- | --- | --- |
| **S2** | 告警出口 | **已暂停**（2026-12-17 暂定，方案未定）；现状只有 `/v1/metrics` 与 UI，原计划补内置 webhook + 规则（隧道 down、客户端离线、GeoIP 过期、备份失败）与失败重试/节流 | 暂停（待定方案） |

> S1/S3/S4/S5/S6/S10/S12 已完成，过程见 `docs/changes/`。

## 4. P2：功能路线

| 编号 | 事项 | 现状 / 价值 | 成本 |
| --- | --- | --- | --- |
| **F1** | **同隧道多客户端主备（1:N）** | 设计完成未实现（`10-tier2-design.md` §1）；当前单客户端挂 = 整条隧道不可用 | 4–5 天 |
| **F2** | **命令通道（ADR-018）** | **已完成**（2027-01-02，迁移 0007）：`caps` 协商、`Command`/`Accepted`/`Result`、argv 直启与头尾截断、内置 `@restart`/`@reboot`、REST/审计/UI 与 `command-e2e.sh`；见 `14-command-channel.md` | 已落地 |
| **F5** | 流量配额与自动禁用 | 只有连接数/流数限额，缺「每月 N GB 超额自动停」；复用流量聚合表 | 2 天 |
| **F6** | UDP 限速 | 目前显式拒绝（限速只在 `relay`）；需按会话令牌桶并先定「丢包 vs 背压」语义 | 2 天 |
| **F7** | 本地诊断命令 | 无 `frl status/doctor` 与 `frlc status`；现场排障只能翻日志或看面板 | `doctor` 1 天；`frlc status` 1.5 天 |
| **F8** | 分发工程 | 只有 tar.gz；补 deb/rpm 与 GHCR 推送 | deb/rpm 2 天；GHCR 0.5 天 |
| **F9** | 监控资产 | 指标齐全（30+ 序列）但无 dashboard/告警规则；补一份 dashboard + 8 条规则 | 1 天 |
| **F10** | UI 运维细节 | 缺批量操作、连接日志检索导出、快照 diff | 2–3 天 |

> 编号保留不复用：F3（IPv6 双栈监听）、F4（API 令牌）已完成，过程见 `docs/changes/`。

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
| **0.1.x 补丁** | S2 告警出口（方案拍板后） | 按拍板方案落地，测试与文档同步 |
| **0.2.0**（约 3 周） | F1 主备（F2 命令通道已提前完成） | 主备 e2e 绿；脚本用 API 令牌读写已不再模拟登录 |
| **0.3.0**（视需求） | F5–F10（F9 可提前） | 按用户反馈排序，不预先承诺 |

## 7. 统一验收口径（每条都必须过）

1. **失效不静默**：新能力必须有「未生效时看得见」的指标或状态字段。
2. **e2e 断言**：转发/接入相关必须有脚本级证据，不能只有单测。
3. **旧行为逐字保持**：不改默认值与既有 REST 字段语义；新增字段可缺省。
4. **不引入第二条判断路径**：准入/鉴权只允许一个入口（`admit()` / `require_auth()`）。
5. **同步四件套**：代码 + 测试 + 文档 + `docs/changes/YYYY-MM-DD.md`。

## 8. 与现有文档的关系

- 性能与稳定性（运行模型、回归基线、容量 / 长稳 / fuzz 暂缓项、优化清单）：`docs/performance-and-stability.md`
- 审查遗留（待决策项、已知限制、回归要点、技术约束）：`docs/full-review.md`
- 主备设计：`docs/implementation-plan/10-tier2-design.md` §1；命令通道：`docs/implementation-plan/14-command-channel.md`
- 定时规则余项：`docs/implementation-plan/17-tunnel-schedule.md` §7 / §10
- 本文只做**排序与验收口径**，设计细节在各自分册，避免两处漂移。

# Ferriline 后续工作清单（0.1 发布及以后）

> 本文只列**还没做或做得不够硬**的排期项；已完成能力见 `AGENTS.md` 与 `docs/changes/`，
> 具体设计在 `docs/implementation-plan/` 各分册。性能与稳定性专项（原 S7/S8/S9/S11：
> fuzz、24h 长稳、性能回归基线、容量基线）见 `docs/performance-and-stability.md`。

## 0. 级别与结论

| 级别 | 含义 | 时机 |
| --- | --- | --- |
| **P0** | 不闭合不能对外发 `0.1.0` | 发版前一次性 |
| **P1** | 上线 30 天内会咬人 | `0.1.x` 补丁 |
| **P2** | 有明确需求或设计，可等 | `0.2.0` 及以后 |
| **P3** | 不做或需先决策 | 不排期 |

**结论**：功能面已够用；短板在发布工程与上线后的告警/平台覆盖。顺序：
**先闭合发布 → 再补 P1 收尾 → 最后主备与命令通道**。

## 1. 现状边界（不是 bug，但要知道）

| 边界 | 出处 |
| --- | --- |
| 公网监听固定 `0.0.0.0`，纯 IPv6 部署不可用 | `full-review.md` R12；`tunnel.rs:472/507` |
| 客户端不执行 `max_streams`（仅服务端限流） | `full-review.md` S5 |
| `tls.min_version` 未随预设收紧（`compat` 仍是 rustls 默认） | `full-review.md` S2 |
| UDP 隧道不支持 `rate_kbps`（建隧道与 PATCH 均显式拒绝） | `store/tunnels.rs:112/278` |
| 自签证书不可轮换：换证书/换机器 = 所有接入码失效 | `crates/server/src/cert.rs` |
| 单管理员账号，无 RBAC、无 2FA | `crates/server/src/auth.rs` |
| 迁移 `0001` 已冻结，后续只增不改 | `AGENTS.md` 4.2 |

## 2. P0：发布前必须闭合（纯文档 + 演练，风险接近零）

| 编号 | 事项 | 现状 / 落点 | 成本 |
| --- | --- | --- | --- |
| **P0-1** | 发布清单与发版演练 | 有 `release.yml` 但未打过 tag；新增 `docs/release-checklist.md`，首次 `0.1.0-rc1` 私发演练 | 1–2 天 |
| **P0-2** | 版本级升级/回滚演练 | `recovery-e2e.sh` 只验同版本恢复；新增 `upgrade-e2e.sh`（旧二进制起库 → 新二进制启动 → 数据/接入码/隧道全在） | 1 天 |
| **P0-3** | Linux 真机验收记录 | 发布目标是 Linux、日常验收在 Windows；干净 Linux（Debian 12 / Ubuntu 24.04 / 容器）跑 `tcp/local/guard/access-point` 四脚本，结果写入发布清单 | 1–2 天 |
| **P0-4** | 迁移冻结 runbook | 补 `docs/deployment.md`「升级与迁移」：冻结时点、checksum 校验、旧库拒绝启动的处理 | 0.5 天 |
| **P0-5** | 用户侧 CHANGELOG 与版本元数据 | 新增 `CHANGELOG.md`；`--version` 追加短 commit | 0.5 天 |

## 3. P1：稳定性与可运维性（上线 30 天内会咬人）

**已落地**（2026-12-13，细节见 `docs/changes/2026-12-13.md` §12）：
S1 Windows 日志轮转、S3 隧道连接上限、S4 UDP 会话上限、S5 日层自动清理、
S6 accept 自愈、S12 管理面访问日志。

**待做**：

| 编号 | 事项 | 现状 / 落点 | 状态 |
| --- | --- | --- | --- |
| **S2** | 告警出口 | 只有 `/metrics` 与 UI；补内置 webhook + 规则（隧道 down、客户端离线、GeoIP 过期、备份失败）与失败重试/节流 | 待做（需真实 webhook 验收） |
| **S10** | e2e 只在 Linux 跑 | `e2e.yml` 全为 ubuntu；补 `windows-latest` 的 `tcp-e2e.sh` + `access-point-e2e.sh` 最小集 | 待做（本地 Windows 已全绿，缺 CI job） |

> 原 S7/S8/S9/S11 已移入 `docs/performance-and-stability.md`（性能与稳定性专项）。

## 4. P2：功能路线

| 编号 | 事项 | 现状 / 价值 | 成本 |
| --- | --- | --- | --- |
| **F1** | **同隧道多客户端主备（1:N）** | 设计完成未实现（`10-tier2-design.md` §1）；当前单客户端挂 = 整条隧道不可用 | 4–5 天 |
| **F2** | **命令通道（ADR-018）** | 协议定稿未实现（`14-command-channel.md`）；缺它无法远程诊断/重启/拉日志；`caps` 可先行为后续协商打底 | caps 0.5 天；Command 3–4 天 |
| **F3** | IPv6 双栈监听 | `0.0.0.0` 硬编码，纯 v6 环境不可用 | 2 天 |
| **F4** | 自动化 API Token | 管理面仅 Cookie + CSRF，脚本需模拟登录且会话会过期；加 Bearer + scope + 审计区分 actor | 1.5 天 |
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
| **0.1.0**（约 1 周） | P0-1~P0-5（P1 代码级项已完成） | 三份包齐全、Linux 四脚本绿、升级演练通过、CHANGELOG 就绪 |
| **0.1.x**（约 2 周） | S2 / S10 + 性能与稳定性专项（CI 基线已落地，其余按专项推进） | 告警可真实发出；Windows e2e job 绿；基线持续记录 |
| **0.2.0**（约 3 周） | F1 主备 → F3 IPv6 → F4 API Token → F2 `caps` | 主备 e2e 绿；v6-only 可跑；脚本开通不再模拟登录 |
| **0.3.0**（视需求） | F5–F10、F2 完整命令通道 | 按用户反馈排序，不预先承诺 |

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
- Geo 后续：`docs/implementation-plan/13-global-geo-acl.md`（已收口）
- 本文只做**排序与验收口径**，设计细节在各自分册，避免两处漂移。

# 方案与实施计划 · 实施计划、测试策略与风险

> 本文件是 [方案与实施计划](../implementation-plan.md)（v4）的分册；正文按章节拆出，并随实现修订回写，与代码不符时以代码为准。
> **阅读提示**：本章是「原始计划」，不是现状。实际落地口径以 `08*` / `09*`（实现修订）与 [里程碑验收手册](../milestone-acceptance.md) 为准；三处已知偏差：① M5 的 Web UI 先由 Budding SDUI 降级为单文件内嵌 HTML（ADR-006 旧版）、2026-12-14 起恢复为 Schema 驱动（SDUI，见 [16-ui-sdui.md](16-ui-sdui.md)），本章 M5 的「Schema 动态生成 / Budding 升级冒烟」因此**重新成立**；② M4 的吞吐/回退验收数字以 `09*` 的实测表为准（Nginx 前置未做实例联调）；③ M5 的 UI 端点由单个 `/api/ui/schema` 拆成 `/api/ui/{shell,routes,pages/*}`（另有免鉴权登录页 `/api/ui/login`；计划中的 `fragments/*` 未实现）。

## 11. 实施计划

### M0 骨架 + 零配置接入
- workspace、`proto` 帧编解码、`transport` trait、`tcp`/`tls` 承载、yamux 会话。
- 接入码解析、`Hello`（token）鉴权、`HelloAck`、心跳、重连退避。
- 最小 TOML、启动自检、`--check-config`；首次启动自动生成自签证书到 `data_dir/tls`（ADR-013）。
- **验收（在 Windows 上完成）**：只用一个接入码启动 客户端并进入 Ready；错误 token 返回 `unauthorized` 且按长退避重试；`tls` 与 `tcp` 两种承载均可；10 分钟心跳稳定；杀服务端后自动重连。

### M1 单隧道 TCP 端到端
- 隧道注册表（内存）、端口绑定、supervisor 雏形、数据流与半关闭、连接日志（内存）、字节统计。
- **验收（Windows）**：用内置 `frl echo` / `frl bench` 子命令替代 `nc`，经 `10000` 双向传 100 MB 校验一致；100 并发稳定；全部断开后活动流归零；Windows 上用句柄计数确认无泄漏。

### M2 多客户端 + DB + 热更新
- SQLite 迁移、clients/tunnels/endpoints 仓储、端口分配器、配置 diff。
- `ConfigSync`/`ConfigAck`、`StatsSync`、REST（客户端/隧道/overview、接入码生成）。
- **验收**：2 个客户端、3 条隧道并行；增删改目标 500ms 内生效且不断其它连接；端口冲突 409；服务端与客户端各自重启后自愈；接入码在客户端可直接使用。

### M3 UDP 端口映射
- UDP 监听、会话表、`[u16 len]` 分帧、空闲回收、容量上限。
- **验收**：UDP echo 往返 1000 包无丢失无乱序；50 并发会话不串流；空闲 60s 表归零；超限丢包有指标。

### M4 承载扩展与回退链
- `ws`/`wss`/`httpupgrade`、`quic`（原生多流）；更新已鉴权后的 `HelloAck.carriers`。
- 接入码内端点顺序、连续失败降级、探测端点、`allow_plaintext_token` 拦截。
- 一致性契约（5.10）逐项断言。
- **验收**：同一 e2e 在 `tcp/tls/ws/wss/httpupgrade/quic` 六种承载下通过；断开 wss 端点 5s 内切到 tls；Nginx 反代 wss 与 httpupgrade 均可用；吞吐 ≥ 裸 TCP 85%（QUIC 在 5% 丢包下 ≥ TCP 120%）；明文承载未开开关时带 token 被拒。

### M5 Web 管理界面
- 内嵌静态资源与拉取脚本、`shell.html`、Schema 路由、登录/会话/CSRF/限流。
- 页面：登录、总览、客户端（接入码展示）、隧道、承载、连接日志、策略、审计、设置。
- **验收**：仅用浏览器完成「建客户端 → 复制接入码 → 建隧道（自动分配端口）→ 停用 → 删除」；未登录 API 401 且跳登录；Schema 按账号与策略动态生成；Budding 升级后冒烟用例仍通过。
- **实际落地（见 15.7 / §6.7）**：UI 曾改为单文件内嵌 HTML，无拉取脚本与 Schema；验收改为「浏览器完成同一串操作 + 未登录 401 + 缺 CSRF 403」。
- **2026-12-14 恢复原口径**：ADR-006 改写为 Schema 驱动 SDUI，本节上面两条验收（Schema 按账号与策略动态生成、Budding 升级冒烟）重新成立，
  但端点由单个 `/api/ui/schema` 拆成 `/api/ui/{shell,routes,pages/*}`（登录页另有 `/api/ui/login`），且 Schema 里不嵌数据（见 [16-ui-sdui.md](16-ui-sdui.md)）。

### M6 安全策略引擎
- 三层合并、三档预设、硬约束校验、策略热生效。
- token 过期/轮换、IP 白名单、`target_allowlist`、fail2ban、伪装响应、探测限流、审计全覆盖。
- **验收**：每个策略项 ≥1 条自动化用例；strict 下 `tcp` 承载被拒；配置了 `target_allowlist` 时越权目标被 客户端拒绝；接入码超期与凭据到期分别返回对应 `reason`，且到期后已建会话在 30s 内断开；错误/停用 token 全部拒绝并计数；审计覆盖所有写操作与接入码查看。

### M7 可观测性与运维交付
- Prometheus 指标、`/healthz` `/readyz`、连接日志批量落盘与保留期清理。
- 优雅退出 drain、systemd unit、Dockerfile、Nginx 反代示例、Windows 服务封装、交叉编译。
- **验收**：SIGTERM 后不再接受新连接、在途按配置 drain、5s 内退出；指标与 UI 一致；三平台二进制可启动并通过 M1 冒烟。

### M8 压测与发布
- 压测（连接数、吞吐、长连接、断链恢复、承载对比），校准 5.2 开销表；性能调优。
- **验收**：10k 并发流稳定 30 分钟、RSS < 1 GiB；单流吞吐 ≥ 裸链路 60%；1000 次断链重连全恢复；输出压测报告与调参建议。

### 后续可选（不进 MVP）
1. HTTP/HTTPS 域名代理（Host/SNI + 证书管理）。
2. `h2` 承载（`http` transport）与 `grpc` 承载（若有 CDN 需求）。
3. mTLS / 客户端证书自动签发（内置 CA）。
4. 连接/隧道级限速与月度配额；多用户 + RBAC + 审计报表。

**并行建议**：M2 的 REST/store 与 M3 的 UDP 可并行；M4 各承载互相独立，可按 `ws`、`httpupgrade`、`quic` 分头推进；M6 的安全项在 M1 后即可逐步叠加。

---

## 12. 测试策略

| 层次 | 内容 | 工具 |
| --- | --- | --- |
| 单元 | 帧编解码、流头、端口分配并发、UDP 会话淘汰、token 哈希/过期、策略合并与硬约束、接入码编解码 | `cargo test` |
| 协议一致性 | 非法帧长、未知 type、超版本、半包/粘包、超大 `ConfigSync` | `proto` 集成测试 |
| 承载矩阵 | 6 种承载 × {TCP, UDP} × {小包, 32 KiB 块} × 半关闭/异常断开 | e2e 脚本 |
| 零配置 | 仅给接入码启动；端点全不可达时的退避与日志；换承载不改命令行 | e2e |
| 有效期 | 首次接入超期拒绝（`enroll_expired`）、凭据到期拒绝（`token_expired`）、到期前正常、到期后已建会话断开 | e2e |
| 端到端 | server + 2 个客户端 + echo/SSH 容器；建映射→转发→删除 | `docker compose` |
| 混沌 | `tc netem` 丢包 5%、断网、`kill -9`、磁盘满、DB 锁竞争 | 脚本断言重连与自愈 |
| 性能 | 流数爬坡、iperf3 过隧道、10k 空连接内存、承载对比 | `iperf3`、`wrk` |
| 安全 | 未授权/过期 token/超配额/明文承载带 token/白名单越权/爆破/伪装响应 | 用例集 + `cargo audit` |
| UI | Schema 渲染与动作链（`testId` 定位）；Budding 升级后冒烟 | 浏览器用例 |

回归门禁：M1 后每里程碑合并前「e2e 冒烟 + clippy + fmt + 单元」；M4 后加承载矩阵；M6 后加安全用例集。

---

## 13. 风险与对策

| 风险 | 影响 | 对策 |
| --- | --- | --- |
| 接入码泄露（等同 token） | 他人可冒用客户端 | 库中只存哈希 + 可轮换 + 两道有效期 + 审计查看动作 + fail2ban；文档明确保管要求 |
| 自签证书 + pin | 换证书或换机器后旧接入码全部失效 | UI 一键重签并明确提示「需重新分发接入码」；重签动作进审计 |
| 开发以 Windows 为主 | Linux 专属行为（splice、ulimit、fd）漏测 | WSL2 + 容器定期跑同一套 e2e；CI 增加 Linux 任务与压测基线 |
| 管理面无 TLS | 本机被抓包/误绑公网 | 默认只监听 loopback；非 loopback 启动 WARN + UI 横幅；文档给 SSH 隧道/反代配置 |
| 承载种类多导致维护成本 | 迭代变慢 | 薄适配（≤300 行）+ feature 裁剪 + 一致性契约 + 矩阵测试 |
| `ws`/`wss` 经网关空闲超时 | 隧道被中间设备断开 | 15s 应用层心跳；文档给 Nginx `proxy_read_timeout` 示例 |
| QUIC 被屏蔽 UDP | 连不上 | 端点回退链降级到 `tls`；探测端点辅助排序 |
| Windows 无 splice | 吞吐低于 Linux | 用户态拷贝 + 更大的读缓冲；单独压测基线并写入指标目标 |
| DB 为唯一真相但 DB 损坏 | 配置全丢 | 自动备份（每日 + 变更前），`frl config export/import`，WAL 与完整性检查 |
| Budding 跟随升级契约变化 | UI 返工 | 构建期记录 hash；`admin/ui` 单点适配；升级后跑 Schema 冒烟 |
| 策略热生效不彻底 | 变更后仍有旧会话 | `enforce_now` 直接断会话；其余 30s 内 `ConfigSync` 覆盖 |
| yamux 断链导致全部连接中断 | 长连接体验 | 15s 心跳快速发现 + 快速重连；文档写明语义；后续可用 QUIC 承载缓解 |
| 万级连接内存超预期 | OOM | 单流初始窗口 256 KiB（yamux 自动调节）、会话流上限 8192、M8 压测门禁、指标暴露 RSS |
| 端口被系统其它进程占用 | 映射不可用 | bind 试探 + `state=error` 可见 + 保留端口配置 |

---

## 14. 待确认

1. 两道有效期的默认值（当前均不限）是否符合预期？凭据到期后是否只允许「重置 token/重新签发接入码」这一条恢复路径？
2. 自签 + pin 的过渡方案能否接受（换证书/换机器意味着重新分发接入码）？
3. Windows 服务端是否要在 CI 里真实运行 e2e（而不只是构建检查）？
4. 是否需要 MVP 阶段就提供 `frl config export/import`（DB 是唯一真相，备份与迁移策略需确认）？

---

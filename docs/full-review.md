# Ferriline 审查与遗留清单

> 用途：只保留**尚未关闭**的审查结论——待决策项、已知限制、回归要点与改动相关模块前的技术约束。
> 已修复 / 已核查项在关闭当次移出，过程、证据与复查命令见 `changes/` 与 `implementation-plan/` 各分册。
> 代码位置与行号是登记时快照，以文件与符号名为准。2026-12-17 精简前的旧章节编号（§7–§14）已废弃：
> F/R 项见 `changes/2026-12-09.md`、`changes/2026-12-10.md`，A 项见 `changes/2026-12-12.md`，B/C 项见 `changes/2026-12-16.md`（C1、C2 已关闭，处理见 `changes/2026-12-17.md`）。

## 1. 待决策与暂缓项（架构 / 组织）

| 编号 | 现状 | 方案与建议 |
| --- | --- | --- |
| 🚩️ | `transport` 承载协议适配实测：`endpoint.rs` 315、`ws.rs` 303、`quic.rs` 271、`tls.rs` 221、`httpupgrade.rs` 129 行；`yamux_session` 449、`relay` 594 行属会话 / 转发基础设施，超出 AGENTS 4.1「承载适配 ≤300 行」旧口径 | 修订口径为「承载协议适配 ≤300 行（不含 `yamux_session` / `relay` 等基础设施），注释与测试不计」，同步 AGENTS 4.1。**待拍板（仅改文档表述）** |
| B1 | `store` 调 `acl::Acl::parse` / `geo::normalize_list` 做入库校验；`security` 与 `client_policy` 同 crate 互引 | 抽 `domain` / `policy` 纯逻辑层。**暂缓**：无跨 crate 循环，校验只有一份且被 REST / CLI 共用，收益不抵迁移成本 |
| B3 | `server` 单二进制 crate 约 3.9 万行，承载管理面 / 控制面 / 数据面 / SDUI | 拆 `frl-core` / `frl-store` 等库 crate。**暂缓**：跨 crate 可见性放大、装配层改动大，等新功能停下再评估 |
| B5 | `schedule::Handle::heartbeat_at` 无生产消费方，`/metrics` 不输出；看门狗最坏检出延迟约 180s（阈值 120s + 检查 60s） | ① 加指标 `frl_schedule_heartbeat_timestamp_seconds`（改指标契约，需同步 17 / 18 册）；② 删读口；③ 调阈值 / 间隔。**维持现状**，要接指标按 ① 走 |
| B6 | SDUI 页面间同构 helper 重复：`create_button/create_dialog/create_form`、`enable_chain/disable_chain/delete_chain`、两处私有 `number_field` | 上收 `ui/parts.rs`。**仅在新页或改页时顺手收**，各页 Schema 细节略有差异，单测断言需跟着改 |
| B7 | 双轨期 `/legacy` 经典页（`ui/index.html` 约 3090 行）仍在；`placeholder` 页按 16 册有意保留 | 按 16 册 P3 时点删除经典页与 `[admin] ui` 的 `classic` 分支。**按排期，不提前删**（保留回退通道） |
| B9 | 剩余 19 个依赖仍内联版本（`quinn` / `yamux` / `sqlx` / `axum` / `windows-*` 等） | 迁到 `[workspace.dependencies]`。**不动**：均只有一个使用方，无版本漂移，出现第二使用方再迁 |
| B10 | 设计文档 `01-architecture.md` / `16-ui-sdui.md` 保留当时的「约 40 行 shell」「锁 1.9.4」描述 | **保持原文**（不篡改设计史；AGENTS.md 已作为现状入口），必要时只在 16 册补注 |
| C3 | `admin/*.rs`（10 个）与 `client/session/*.rs` 子模块统一 `use super::*;`，隐式依赖父模块全部导入 | **旧文件不动**；新文件写显式导入，避免父模块 import 变动产生隐形耦合 |

## 2. P2 遗留与已知限制

| 编号 | 事项 | 说明 |
| --- | --- | --- |
| S2 | `tls.min_version` 未按预设收紧 | `compat` 仍为 rustls 默认版本；收紧需 `ServerConfig::builder_with_protocol_versions` |
| S5 | 客户端不执行 `max_streams` | 仅服务端限流；客户端数据面无并发控制 |
| R12 | 公网监听固定 `0.0.0.0` | 纯 IPv6 部署不可用（`tunnel.rs` 监听绑定处）；与 ACL 的 `::ffff:` 归一化配合可工作，属既有限制 |
| — | 限速 e2e 未覆盖 | 只有 `relay` 单测（64 KiB @ 32 KiB/s，下界 500 ms）；跑满场景需数十秒，留 Linux 环境一并验 |

## 3. 回归要点

| 项 | 怎么验 | 期望 |
| --- | --- | --- |
| 通用门禁 | `cargo fmt --all -- --check` / `cargo clippy --all-targets -- -D warnings` / `cargo test --all` | 全绿、0 告警，通过数不低于 AGENTS.md 基线（2026-12-16：454 passed / 6 ignored） |
| F6 高并发停滞（低频观测） | `FRL_STRESS_CONNS=1200 FRL_STRESS_ROUNDS=8 cargo test -p frl-transport --release stress_soak_short_lived_real_sockets -- --ignored --nocapture` | 干净跑完；再出现先看看门狗日志与 `relay` 的 60s 兜底 `warn`（§4） |
| 安全策略整体 | `GET /api/security` 的 `effective` 与 `baseline` 对比；单测 `strict_scope_applies_when_preset_omitted` | strict 下 `ip_allowlist_enabled` 恒为 true；省略 `preset` 只提交放宽字段返回 422 |
| SNI / UDP ACL | `tests/e2e/sni-e2e.sh` | 命中 ACL 的计数保持 0、未建流；不带 ACL 的 UDP 隧道回包 0 丢失 |

## 4. 技术约束（改动相关模块前先看）

- **yamux 版本**：不得低于 0.14.1（#232 拆分流后读写抢同一 waker 槽，UDP 数据面依赖）；#216（显式关连接后 `poll_read` 不返回）待 0.15.0 发布后评估；#227 open（单槽读门控可致整连接死锁，与「单流卡住、其余 1199 条照跑」的现场矛盾）；rust-libp2p#5410 单流写入 >400 KiB 可能死锁，长距离大流量需注意。**不做 vendor 补丁**。
- **半关闭兜底**：`frl_transport::relay` 在一侧 EOF 后，另一侧静默超过 `HALF_CLOSE_IDLE`（60s）即强制收尾并 `warn`（带方向字节数）；判据是静默而非总时长，合法长响应只要仍有字节流动就不受影响。
- **连接看门狗**：`Watchdog` 按 ping（10s，与 yamux 内部间隔对齐）踢 driver，按读侧静默（45s）判定死亡；不变量 `dead > ping 间隔`，由 ignored 用例 `watchdog_spares_a_truly_idle_connection` 钉住。
- **握手超时**：`ws` / `httpupgrade` 读头整体 10s，且整个连接握手包在 `CONNECT_TIMEOUT`（10s）内，slowloris 不可利用。

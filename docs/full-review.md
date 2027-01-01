# Ferriline 审查与遗留清单

> 用途：只保留**尚未关闭**的审查结论——待决策项、已知限制、回归要点与改动相关模块前的技术约束。
> 已修复 / 已核查项在关闭当次移出，过程、证据与复查命令见 `changes/` 与 `implementation-plan/` 各分册。
> 代码位置与行号是登记时快照，以文件与符号名为准。2026-12-17 精简前的旧章节编号（§7–§14）已废弃：
> F/R 项见 `changes/2026-12-09.md`、`changes/2026-12-10.md`，A 项见 `changes/2026-12-12.md`，B/C 项见 `changes/2026-12-16.md`（C1、C2 已关闭，处理见 `changes/2026-12-17.md`）。

## 1. 待决策与暂缓项（架构 / 组织）

| 编号 | 现状 | 方案与建议 |
| --- | --- | --- |
| B1 | `store` 调 `acl::Acl::parse` / `geo::normalize_list` 做入库校验（`client_policy → security` 为单向依赖，无代码互引） | 抽 `domain` / `policy` 纯逻辑层。**暂缓**：无跨 crate 循环，校验只有一份且被 REST / CLI 共用，收益不抵迁移成本 |
| B3 | `server` 单二进制 crate 约 3.9 万行，承载管理面 / 控制面 / 数据面 / SDUI | 拆 `frl-core` / `frl-store` 等库 crate。**暂缓**：跨 crate 可见性放大、装配层改动大，等新功能停下再评估 |
| B5 | `schedule::Handle::heartbeat_at` 无生产消费方，`/metrics` 不输出；看门狗最坏检出延迟约 180s（阈值 120s + 检查 60s） | ① 加指标 `frl_schedule_heartbeat_timestamp_seconds`（改指标契约，需同步 17 / 18 册）；② 删读口；③ 调阈值 / 间隔。**维持现状**，要接指标按 ① 走 |
| B6 | SDUI 页面间剩余同构 helper：`enable_chain`（tunnels / clients 两处，结构同只差接口路径）、测试工具 `table_node` / `row_buttons` / `chain` / `create_button(schema)`（约 15 处，`#[cfg(test)]`）；`row_actions_cell` 仅同名、各页业务动作不同。`create_button`（4 页）与 `number_field`（2 页）已上收 `ui/parts.rs` | 剩余仍按**仅在新页或改页时顺手收**：`enable_chain` 暂留本地（endpoints 的启停在行内用 `refreshPage`，勿硬套）；测试工具建议后续建 `pages/test_support.rs` 统一收（tunnel_schedules 的抽屉根路径与页面不同，需参数化或保留本地）；`row_actions_cell` 保持各页本地，不上收 |
| B9 | 剩余 19 个依赖仍内联版本（`quinn` / `yamux` / `sqlx` / `axum` / `windows-*` 等） | 迁到 `[workspace.dependencies]`。**不动**：均只有一个使用方，无版本漂移，出现第二使用方再迁 |
| B10 | 设计文档 `01-architecture.md` 保留当时的「约 40 行 shell」「锁 1.9.4」描述 | **保持原文**（不篡改设计史；AGENTS.md 与 16 册已作为现状入口） |
| C3 | `admin/*.rs`（10 个）与 `client/session/*.rs` 子模块统一 `use super::*;`，隐式依赖父模块全部导入 | **旧文件不动**；新文件写显式导入，避免父模块 import 变动产生隐形耦合 |

## 2. P2 遗留与已知限制

> 编号说明：本节 S5 是**审查项编号**，与 `docs/next-steps.md` §3 的排期编号（S2 等）不是同一套（同名不同物，引用时写清归属）。

| 编号 | 事项 | 说明 |
| --- | --- | --- |
| S5 | 客户端不执行 `max_streams` | 仅服务端限流；客户端数据面无并发控制 |
| — | 限速 e2e 未覆盖 | 只有 `relay` 单测（64 KiB @ 32 KiB/s，下界 500 ms）；跑满场景需数十秒，留 Linux 环境一并验 |

## 3. 回归要点

| 项 | 怎么验 | 期望 |
| --- | --- | --- |
| 通用门禁 | `cargo fmt --all -- --check` / `cargo clippy --all-targets -- -D warnings` / `cargo test --all` | 全绿、0 告警，通过数不低于上一次发布基线（`0.1.25`：589 passed / 7 ignored，Windows；当前 608 / 7） |
| F6 高并发停滞（低频观测） | `FRL_STRESS_CONNS=1200 FRL_STRESS_ROUNDS=8 cargo test -p frl-transport --release stress_soak_short_lived_real_sockets -- --ignored --nocapture` | 干净跑完；再出现先看看门狗日志与 `relay` 的 60s 兜底 `warn`（§4） |
| 安全策略整体 | `GET /api/security` 的 `effective` 与 `baseline` 对比；单测 `strict_scope_applies_when_preset_omitted` | strict 下 `ip_allowlist_enabled` 恒为 true；省略 `preset` 只提交放宽字段返回 422 |
| IPv6 双栈监听 | `bash tests/e2e/ipv6-e2e.sh`；单测 `bind::tests` 与 `quic::tests::quic_dial_over_ipv6_loopback` | `[::]` 双栈端口同时接受 `127.0.0.1` 与 `[::1]`，IPv4 对端归一成 v4；客户端 IPv6 接入与 IPv6 目标转发均通 |
| SNI / UDP ACL | `tests/e2e/sni-e2e.sh` | 命中 ACL 的计数保持 0、未建流；不带 ACL 的 UDP 隧道回包 0 丢失 |
| 升级演练 | `bash tests/e2e/upgrade-e2e.sh` | 0005 旧 schema 库自动迁移到最新、数据 / 接入码 / 隧道保留；未来版本库被拒绝并提示可达版本 |

## 4. 技术约束（改动相关模块前先看）

- **yamux 版本**：不得低于 0.14.1（#232 拆分流后读写抢同一 waker 槽，UDP 数据面依赖）；#216（显式关连接后 `poll_read` 不返回）待 0.15.0 发布后评估；#227 open（单槽读门控可致整连接死锁，与「单流卡住、其余 1199 条照跑」的现场矛盾）；rust-libp2p#5410 单流写入 >400 KiB 可能死锁，长距离大流量需注意。**不做 vendor 补丁**。
- **半关闭兜底**：`frl_transport::relay_halves_limited_with_cancel` 在一侧 EOF 后，另一侧静默超过 `HALF_CLOSE_IDLE`（60s）即强制收尾并 `warn`（带方向字节数）；判据是静默而非总时长，合法长响应只要仍有字节流动就不受影响。
- **连接看门狗**：`Watchdog` 按 ping（10s，与 yamux 内部间隔对齐）踢 driver，按读侧静默（45s）判定死亡；不变量 `dead > ping 间隔`，由 ignored 用例 `watchdog_spares_a_truly_idle_connection` 钉住。
- **握手超时**：`ws` / `httpupgrade` 读头整体 10s，且整个连接握手包在 `CONNECT_TIMEOUT`（10s）内，slowloris 不可利用。

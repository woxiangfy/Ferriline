# Linux 验收记录

> 用途：记录 Linux 环境下对外交付版本的自动化验收证据与已知缺口，作为「Linux 可发布」的判据。
> 发版时在 `docs/release-checklist.md` 中引用本文并在末尾追加新版本记录。

## 0.1.17（2026-12-19）

### 环境

- CI：GitHub Actions `ubuntu-latest`（Linux x86_64，4 vCPU）；性能基线在
  `Linux 7.0.0-1020-azure x86_64` 同规格 runner 上采集（历史基线见
  `docs/performance-and-stability.md` §2.1）。
- 构建目标：`x86_64-unknown-linux-gnu`、`x86_64-unknown-linux-musl`（`musl-gcc`，产物校验为静态链接）、
  `x86_64-pc-windows-msvc`。
- 验收版本：`v0.1.17`（`Cargo.toml` workspace version 0.1.17，测试基线 486 passed / 6 ignored）。

### 证据（运行号）

| 项 | 运行 | 结果 |
| --- | --- | --- |
| CI 门禁（fmt / clippy / 双平台测试 / MSRV / e2e 脚本语法 / 构建 / 容器探针） | `50419805149` | 通过 |
| Release 工作流（gate → geoip → 三平台构建 → publish） | `50419813403` | 通过；三份 tar.gz + `SHA256SUMS` 已发布 |
| E2E 手动全量（`carrier=tls`）：基础转发 + 9 个专项脚本 + 管理面 UI 冒烟 + Windows 最小集 | `50405347400` | 全部通过 |
| 每日全量 E2E（UTC 18:00 / 北京时间次日 02:00）：4 种常用承载（`tls` / `wss` / `httpupgrade` / `quic`）+ 9 个专项脚本 + UI 冒烟 + Windows 最小集 | 每日调度；修复见 `docs/changes/2026-12-19.md`「修复 UI 用例…」 | 见对应运行记录 |
| 性能回归基线（每周一 02:30） | 历史运行见 `docs/performance-and-stability.md` §2 | 仅观趋势，不设阈值门禁 |

### 覆盖范围

- **基础转发**：`tcp-e2e.sh` 在 `tls` / `wss` / `httpupgrade` / `quic` 四种承载上校验字节一致；
  含 `/v1/healthz`、`/v1/readyz`、`/v1/metrics` Bearer 鉴权与旧免鉴权端点 404。
- **专项场景（9 个）**：`sni-e2e.sh`、`config-e2e.sh`、`admin-tls-e2e.sh`、`admin-path-e2e.sh`、
  `geo-e2e.sh`、`access-point-e2e.sh`、`local-e2e.sh`、`guard-e2e.sh`、`recovery-e2e.sh`。
- **管理面 UI**：`tests/ui` Playwright 冒烟（登录、列表、写操作、隧道停用收敛等）。
- **Windows 最小集**：`tcp-e2e.sh` + `access-point-e2e.sh`（Git Bash）。

### 已知缺口（不阻塞发布，属既有边界）

- 限速 e2e 未覆盖（`rate_kbps` 只有 `relay` 单测）；需较长耗时的满载场景留手工或 Linux 专项验证。
- Windows 只跑最小集，完整矩阵在 `ubuntu-latest`。
- macOS 构建 / 测试暂时关闭（托管 runner 长期排队；恢复时把 `macos-latest` 加回 workflow）。
- 24h 长稳 soak、协议层 fuzz、独立压测机上的端到端容量基线（100 客户端 × 5 隧道 × 20 并发）
  仍暂缓，见 `docs/performance-and-stability.md` 第 3 节。
- 多客户端扩展性在共享 CI runner 上无法得出稳定结论（服务端 CPU 与压测进程占满 4 vCPU），
  自动多会话属待决策产品问题。

### 结论

`0.1.17` 在 Linux 下三平台产物可构建、可校验，基础转发与全部专项 e2e 在本轮 CI 中全绿，
满足对外发布条件；上述缺口作为下一阶段验证项保留，不作为已知缺陷。

## 0.1.18（2026-12-19）

### 环境与版本

- 环境同上（`ubuntu-latest`，目标 `x86_64-unknown-linux-gnu` / `musl` / `x86_64-pc-windows-msvc`）。
- 验收版本：`v0.1.18`（`Cargo.toml` workspace version 0.1.18，测试基线 503 passed / 6 ignored）。

### 证据（运行号）

| 项 | 运行 | 结果 |
| --- | --- | --- |
| CI 门禁（主分支推送 `fa84d06`：fmt / clippy / 双平台测试 / MSRV / e2e 脚本语法 / 构建 / 容器探针） | `50496178102` | 通过 |
| Release 工作流（gate → geoip → 三平台构建 → publish） | `50496178237` | 通过；三份 tar.gz + `SHA256SUMS` 已发布 |
| E2E 手动全量（`carrier=tls`，提交 `0796032`）：基础转发 + 12 个专项脚本 + 管理面 UI 冒烟 + Windows 最小集 | `50495436278` | 全部通过（首次运行 `50494626370` 暴露出 4 个脚本的 `SO_REUSEADDR` 缺省问题，已在 `0796032` 修复；最终运行中 UI 冒烟一次波动，重跑通过） |

### 覆盖范围增量

- 专项脚本 9 → 12：新增 `schedule-e2e.sh`（定时开关 CLI / cron / 全局暂停）、`upgrade-e2e.sh`（旧 schema
  自动迁移与未来版本拒绝）、`ipv6-e2e.sh`（双栈接入点 / 双栈隧道端口 / IPv6 目标）。
- `tls.min_version` 预设收紧、UDP / 域名端口共用崩溃自愈由单测与对应专项覆盖。

### 产物

- `frl-0.1.18-x86_64-unknown-linux-gnu.tar.gz`（15,334,521 B）
- `frl-0.1.18-x86_64-unknown-linux-musl.tar.gz`（15,538,217 B）
- `frl-0.1.18-x86_64-pc-windows-msvc.tar.gz`（15,406,377 B）
- `SHA256SUMS`（326 B）；Release 页面说明已补「主要变更 / 升级提示 / 产物」。

### 结论

`0.1.18` 三平台产物齐备、门禁与全量 e2e 全绿，满足对外发布条件；已知缺口与 `0.1.17` 相同
（限速 e2e、Windows 仅最小集、macOS 暂停、长稳 / fuzz / 容量基线暂缓）。

## 0.1.19（2026-12-20）

### 环境与版本

- 环境同上（`ubuntu-latest`，目标 `x86_64-unknown-linux-gnu` / `musl` / `x86_64-pc-windows-msvc`）。
- 验收版本：`v0.1.19`（`Cargo.toml` workspace version 0.1.19，测试基线 516 passed / 6 ignored）。

### 证据（运行号）

| 项 | 运行 | 结果 |
| --- | --- | --- |
| CI 门禁（主分支推送 `78801d0`：fmt / clippy / 双平台测试 / MSRV / e2e 脚本语法 / 构建 / 容器探针） | `50634639884` | 通过 |
| Release 工作流（gate → geoip → 三平台构建 → publish） | `50634639664` | 通过；三份 tar.gz + `SHA256SUMS` 已发布 |
| Linux 侧转发与承载复核（固定 VM：fmt / clippy / test 518 passed，`tcp-e2e.sh` 的 `tls` / `wss` / `httpupgrade` 各 4 MiB × 4 连接校验一致） | 见 `docs/changes/2026-12-20.md` | 通过 |

### 覆盖范围增量

- 本版无功能新增，仅热路径运行时消耗优化、承载层写合并、短连接固定开销与基准脚本口径调整；
  无新增迁移、无协议 / 配置 / REST / CLI 契约变更，因此未单独触发手动全量 E2E（由每日全量
  与固定 VM 三承载 `tcp-e2e.sh` 覆盖）。写合并与短连接改造的收益同机 A/B 数据见
  `docs/performance-and-stability.md` §4.1。

### 产物

- `frl-0.1.19-x86_64-unknown-linux-gnu.tar.gz`（15,413,462 B）
- `frl-0.1.19-x86_64-unknown-linux-musl.tar.gz`（15,612,568 B）
- `frl-0.1.19-x86_64-pc-windows-msvc.tar.gz`（15,446,418 B）
- `SHA256SUMS`（326 B，三条哈希与 GitHub Release asset digest 一致）；Release 页面说明已补
  「主要变更 / 升级提示 / 产物」。

### 结论

`0.1.19` 三平台产物齐备、门禁全绿，满足对外发布条件；已知缺口与 `0.1.18` 相同
（限速 e2e、Windows 仅最小集、macOS 暂停、长稳 / fuzz / 容量基线暂缓）。

## 0.1.20（2026-12-22）

### 环境与版本

- 环境同上（`ubuntu-latest`，目标 `x86_64-unknown-linux-gnu` / `musl` / `x86_64-pc-windows-msvc`）。
- 验收版本：`v0.1.20`（`Cargo.toml` workspace version 0.1.20，测试基线 519 passed / 6 ignored
  （Windows）；Linux 门禁 521 passed / 6 ignored：frl 349、frl-proto 64、frl-service 15、
  frl-transport 46（另有 6 ignored）、frlc 47）。

### 证据（运行号）

| 项 | 运行 | 结果 |
| --- | --- | --- |
| CI 门禁（主分支推送 `edf9f86`：fmt / clippy / 双平台测试 / MSRV / e2e 脚本语法 / 构建 / 容器探针） | `50983622531` | 通过 |
| Release 工作流（gate → geoip → 三平台构建 → publish） | `50983622471` | 通过；三份 tar.gz + `SHA256SUMS` 已发布 |

### 覆盖范围增量

- 本版改动集中在管理面（Budding 1.9.6 → 1.9.7 与 `props.items` 迁移、连接日志实体标签、
  外壳瘦身、接入点工具栏整理）与两处修复（首页流量曲线读 `points`、Schema ETag 改为响应体摘要）；
  无新增迁移、无协议 / 配置 / CLI 契约变更、无数据面转发改动，因此未单独触发手动全量 E2E
  （由每日全量与 CI 的 UI 冒烟覆盖）。

### 产物

- `frl-0.1.20-x86_64-unknown-linux-gnu.tar.gz`（15,407,393 B）
- `frl-0.1.20-x86_64-unknown-linux-musl.tar.gz`（15,605,663 B）
- `frl-0.1.20-x86_64-pc-windows-msvc.tar.gz`（15,465,290 B）
- `SHA256SUMS`（326 B，三条哈希与 GitHub Release asset digest 一致）；Release 页面说明已补
  「主要变更 / 升级提示 / 产物」。

### 结论

`0.1.20` 三平台产物齐备、门禁全绿，满足对外发布条件；已知缺口与 `0.1.19` 相同
（限速 e2e、Windows 仅最小集、macOS 暂停、长稳 / fuzz / 容量基线暂缓）。

## 0.1.21（2026-12-23）

### 环境与版本

- 环境同上（`ubuntu-latest`，目标 `x86_64-unknown-linux-gnu` / `musl` / `x86_64-pc-windows-msvc`）。
- 验收版本：`v0.1.21`（`Cargo.toml` workspace version 0.1.21，测试基线 526 passed / 6 ignored
  （Windows）；Linux 门禁 528 passed / 6 ignored：frl 353、frl-proto 64、frl-service 15、
  frl-transport 46（另有 6 ignored）、frlc 50）。

### 证据（运行号）

| 项 | 运行 | 结果 |
| --- | --- | --- |
| CI 门禁（主分支推送 `36d262e`：fmt / clippy / 双平台测试 / MSRV / e2e 脚本语法 / 构建 / 容器探针） | `51220495024` | 通过 |
| Release 工作流（gate → geoip → 三平台构建 → publish） | `51220494883` | 通过；三份 tar.gz + `SHA256SUMS` 已发布 |

### 覆盖范围增量

- 本版改动集中在管理面（Budding 1.9.8–1.9.11 与外壳 276 → 116 行、页面改用内置过滤器与表达式、
  流量接口稠密序列与 `totals`）与客户端 / 服务端控制面修复（`HelloAck.carriers` 回传端点勾选的
  全部方式，客户端停用未启用的传输族）；无新增迁移、无 CLI / 配置变更，
  `HelloAck.carriers` 语义变更需双端同版本，因此未单独触发手动全量 E2E
  （由每日全量与 CI 的 UI 冒烟覆盖）。

### 产物

- `frl-0.1.21-x86_64-unknown-linux-gnu.tar.gz`（15,392,005 B）
- `frl-0.1.21-x86_64-unknown-linux-musl.tar.gz`（15,591,214 B）
- `frl-0.1.21-x86_64-pc-windows-msvc.tar.gz`（15,476,389 B）
- `SHA256SUMS`（326 B，三条哈希与 GitHub Release asset digest 一致）；Release 页面说明已补
  「主要变更 / 升级提示 / 产物」。

### 结论

`0.1.21` 三平台产物齐备、门禁全绿，满足对外发布条件；已知缺口与 `0.1.20` 相同
（限速 e2e、Windows 仅最小集、macOS 暂停、长稳 / fuzz / 容量基线暂缓）。

## 0.1.22（2026-12-25）

### 环境与版本

- 环境同上（`ubuntu-latest`，目标 `x86_64-unknown-linux-gnu` / `musl` / `x86_64-pc-windows-msvc`）。
- 验收版本：`v0.1.22`（`Cargo.toml` workspace version 0.1.22，测试基线 543 passed / 6 ignored
  （Windows）；Linux 门禁 545 passed / 6 ignored：frl 370、frl-proto 64、frl-service 15、
  frl-transport 46（另有 6 ignored）、frlc 50）。

### 证据（运行号）

| 项 | 运行 | 结果 |
| --- | --- | --- |
| CI 门禁（主分支推送 `3a3e90e`：fmt / clippy / 双平台测试 / MSRV / e2e 脚本语法 / 构建 / 容器探针） | `51783423574` | 通过 |
| Release 工作流（gate → geoip → 三平台构建 → publish） | `51783423710` | 通过；三份 tar.gz + `SHA256SUMS` 已发布 |

### 覆盖范围增量

- 本版改动集中在服务端后台任务（流量聚合 / 连接日志 / 滥用状态清理合并为 `maintenance.rs`
  单任务串行 + 整轮一次 `wal_checkpoint(TRUNCATE)`）、管理面（新增「流量」页与自适应 IEC 纵轴、
  全站取消 `autoRefresh`、内部错误脱敏 / CSP 与安全响应头 / 改口令注销其他会话、Budding 1.9.16
  平铺内嵌）与文档注释口径同步；无新增迁移、无协议 / wire / CLI / 配置变更，
  `GET /api/stats/traffic` 仅追加 `axis` 与点上 `*_scaled` 字段，因此未单独触发手动全量 E2E
  （由每日全量与 CI 的 UI 冒烟覆盖）。

### 产物

- `frl-0.1.22-x86_64-unknown-linux-gnu.tar.gz`（15,272,420 B）
- `frl-0.1.22-x86_64-unknown-linux-musl.tar.gz`（15,472,527 B）
- `frl-0.1.22-x86_64-pc-windows-msvc.tar.gz`（15,484,188 B）
- `SHA256SUMS`（326 B，三条哈希与 GitHub Release asset digest 一致）；Release 页面说明已补
  「主要变更 / 升级提示 / 产物」。

### 结论

`0.1.22` 三平台产物齐备、门禁全绿，满足对外发布条件；已知缺口与 `0.1.21` 相同
（限速 e2e、Windows 仅最小集、macOS 暂停、长稳 / fuzz / 容量基线暂缓）。

## 0.1.23（2026-12-27）

### 环境与版本

- 环境同上（`ubuntu-latest`，目标 `x86_64-unknown-linux-gnu` / `musl` / `x86_64-pc-windows-msvc`）。
- 验收版本：`v0.1.23`（`Cargo.toml` workspace version 0.1.23，测试基线 Windows 574 passed /
  6 ignored；Linux 576 passed / 6 ignored：frl 382、frl-proto 67、frl-service 15、frl-transport 49
  （另有 6 ignored）、frlc 63）。

### 证据（运行号）

| 项 | 运行 | 结果 |
| --- | --- | --- |
| CI 门禁（主分支推送 `1bc47fb`：fmt / clippy / 双平台测试 / MSRV / e2e 脚本语法 / 构建 / 容器探针） | `52044898505` | 通过 |
| Release 工作流（gate → geoip → 三平台构建 → publish） | `52044898350` | 通过；三份 tar.gz + `SHA256SUMS` 已发布 |

### 覆盖范围增量

- 本版新增客户端多会话（`[[server]].sessions` 1..=16、`Hello.slot` / `HelloAck.max_sessions`
  可选字段不升 `PROTO_VER`、服务端设置项 `max_sessions_per_client` 默认 `min(CPU 核数, 8)` 可配
  1..=16、注册表按 `(实际承载族, slot)` 顶替、超限非致命 `LimitExceeded`、`round_robin` 轮转），
  以及本机归属隧道 DNS 缓存、UDP 回包缓冲按需增长、管理面错误分类 / 端口冲突收口与流量页图标修复。
  无新增迁移；wire 为双向兼容增量字段，旧客户端 / 旧服务端均按原单会话行为工作。
- 除 CI 外，已在固定 Linux VM（Debian 13，4 vCPU）与 Windows 本机跑完整门禁与 e2e：
  Windows `tcp-e2e.sh` / `access-point-e2e.sh`（含同族多会话 slots 段）通过；Linux
  `access-point-e2e.sh` 与其余 12 个专项 e2e 全部通过（tcp / sni / geo / config / admin-tls /
  admin-path / local / guard / recovery / schedule / upgrade / ipv6）。

### 产物

- `frl-0.1.23-x86_64-unknown-linux-gnu.tar.gz`（15,411,365 B）
- `frl-0.1.23-x86_64-unknown-linux-musl.tar.gz`（15,613,455 B）
- `frl-0.1.23-x86_64-pc-windows-msvc.tar.gz`（15,570,797 B）
- `SHA256SUMS`（326 B，三条哈希与 GitHub Release asset digest 一致）；Release 页面说明已补
  「主要变更 / 升级提示 / 产物」。

### 结论

`0.1.23` 三平台产物齐备、门禁全绿，满足对外发布条件；已知缺口与 `0.1.22` 相同
（限速 e2e、Windows 仅最小集、macOS 暂停、长稳 / fuzz / 容量基线暂缓）。

## 0.1.24（2026-12-27）

### 环境与版本

- 环境同上（`ubuntu-latest`，目标 `x86_64-unknown-linux-gnu` / `musl` / `x86_64-pc-windows-msvc`）。
- 验收版本：`v0.1.24`（`Cargo.toml` workspace version 0.1.24，测试基线 Windows 586 passed /
  7 ignored；Linux 588 passed / 7 ignored：frl 391、frl-proto 70、frl-service 15、frl-transport 49
  （另有 7 ignored：frl 1 个 `#[ignore]` 基准 + frl-transport 6）、frlc 63）。

### 证据（运行号）

| 项 | 运行 | 结果 |
| --- | --- | --- |
| CI 门禁（主分支推送 `a629ddc`：fmt / clippy / 双平台测试 / MSRV / 仓库卫生 / 构建 / 容器探针） | `52078644275` | 通过 |
| CI 门禁（连接日志加固提交 `fb9b186`） | `52077219254` | 通过 |
| Release 工作流（gate → geoip → 三平台构建 → publish） | `52078644296` | 通过；三份 tar.gz + `SHA256SUMS` 已发布 |

### 覆盖范围增量

- 本版为连接日志丢失加固（`docs/implementation-plan/23-connlog-loss-hardening.md`）：`denied / failed / ok`
  三通道有界队列（4096 / 2048 / 8192）、全路径 3×3 丢弃计数、`frl_audit_write_failed_total`、调度器审计失败
  不再上抛、关停按 200 条分块刷盘；同时移除 `[admin] ui` 配置项、精简两份 TOML 模板、新增 proto 解码器覆盖测试。
  无新增迁移、无 wire 变更、无 REST/UI 变更。
- 除 CI 外：Linux 固定 VM（Debian 13，4 vCPU）跑完整门禁 **588 passed / 7 ignored** 与写入基准
  （debug 测试构建，纯写 252,953 rows/s、混 10ms 审计 250,651 rows/s）；Windows 本机跑完整门禁
  **586 passed / 7 ignored** 与 `tcp-e2e.sh` / `schedule-e2e.sh`（均通过）。本版未改 e2e 脚本。

### 产物

- `frl-0.1.24-x86_64-unknown-linux-gnu.tar.gz`（15,426,674 B）
- `frl-0.1.24-x86_64-unknown-linux-musl.tar.gz`（15,624,739 B）
- `frl-0.1.24-x86_64-pc-windows-msvc.tar.gz`（15,493,730 B）
- `SHA256SUMS`（326 B，三条哈希与 GitHub Release asset digest 一致）；Release 页面说明已补
  「主要变更 / 升级提示 / 产物」。

### 结论

`0.1.24` 三平台产物齐备、门禁全绿，满足对外发布条件；已知缺口与 `0.1.23` 相同
（限速 e2e、Windows 仅最小集、macOS 暂停、长稳 / fuzz / 容量基线暂缓）。

## 0.1.25（2026-12-27）

### 环境与版本

- 环境同上（`ubuntu-latest`，目标 `x86_64-unknown-linux-gnu` / `musl` / `x86_64-pc-windows-msvc`）。
- 验收版本：`v0.1.25`（`Cargo.toml` workspace version 0.1.25，测试基线 Windows 589 passed /
  7 ignored；Linux 591 passed / 7 ignored：frl 394、frl-proto 70、frl-service 15、frl-transport 49
  （另有 7 ignored：frl 1 个 `#[ignore]` 基准 + frl-transport 6）、frlc 63）。

### 证据（运行号）

| 项 | 运行 | 结果 |
| --- | --- | --- |
| CI 门禁（主分支推送 `0b5209b`：fmt / clippy / 双平台测试 / MSRV / 仓库卫生 / 构建 / 容器探针） | `52112750108` | 通过 |
| Release 工作流（gate → geoip → 三平台构建 → publish） | `52112750125` | 通过；三份 tar.gz + `SHA256SUMS` 已发布 |

### 覆盖范围增量

- 本版为管理面调整：菜单按运维链路分组（总览 → 流量 → 客户端 → 隧道 → 接入点 → 安全策略 →
  API 令牌 → 连接日志 → 审计 → 配置快照 → 设置）；隧道页域名隧道公网地址改用 `绑定域名:公网端口`、
  隧道列副行只显示归属、连接列改为「活动 / 总连接」；同步 Budding 1.9.16 → 1.9.18
  （`VENDOR_CACHE_KEY = "1.9.18"`、`@budding/kernel 1.5.3`、图标 86 字形）。无新增迁移、无 wire 变更、
  无新依赖。
- 除 CI 外：Windows 本机跑完整门禁 `cargo test --all --locked` **589 passed / 7 ignored**、
  `sha256sum -c assets/ui-vendor/SHA256SUMS` 8 项全 OK；本版不改 e2e 脚本与 UI 用例逻辑（仅同步
  `sdui.spec.ts` 断言），按约定未在本地起服务 / 跑 Playwright。

### 产物

- `frl-0.1.25-x86_64-unknown-linux-gnu.tar.gz`（15,369,841 B）
- `frl-0.1.25-x86_64-unknown-linux-musl.tar.gz`（15,569,980 B）
- `frl-0.1.25-x86_64-pc-windows-msvc.tar.gz`（15,515,836 B）
- `SHA256SUMS`（326 B，三条哈希与 GitHub Release asset digest 一致）；Release 页面说明已补
  「主要变更 / 升级提示 / 产物」。

### 结论

`0.1.25` 三平台产物齐备、门禁全绿，满足对外发布条件；已知缺口与 `0.1.24` 相同
（限速 e2e、Windows 仅最小集、macOS 暂停、长稳 / fuzz / 容量基线暂缓）。

## 0.1.26（2027-01-01）

### 环境与版本

- 环境同上（`ubuntu-latest`，目标 `x86_64-unknown-linux-gnu` / `musl` / `x86_64-pc-windows-msvc`）。
- 验收版本：`v0.1.26`（`Cargo.toml` workspace version 0.1.26，测试基线 Windows 608 passed /
  7 ignored；Linux 610 passed / 7 ignored：frl 407、frl-proto 71、frl-service 18、frl-transport 49
  （另有 7 ignored：frl 1 个 `#[ignore]` 基准 + frl-transport 6）、frlc 65）。

### 证据（运行号）

| 项 | 运行 | 结果 |
| --- | --- | --- |
| CI 门禁（主分支推送 `d8870b4`：fmt / clippy / 双平台测试 / MSRV / 仓库卫生 / 构建 / 容器探针） | `53135836610` | 通过 |
| Release 工作流（gate → geoip → 三平台构建 → publish） | `53135836702` | 通过；三份 tar.gz + `SHA256SUMS` 已发布 |

### 覆盖范围增量

- 本版为内部重构与加固：隧道写入收敛 `patch_tunnel` 单事务单入口；时间 / hex / 日志配置原语收敛；
  `frl-transport` 公开面收窄；`metrics.rs` 计数合并为 `Metrics` 单例；管理面侧栏补 logo 与版本号、
  流量页去外边框、UI 页面 helper 上收、隧道页表达式抽函数；UI 用例 Esc 竞态修复；文档与注释准确性整理。
  无新增迁移、无 wire 变更、无新依赖、无配置 schema 变化。
- 除 CI 外：Windows 本机跑完整门禁 `cargo test --all --locked` **608 passed / 7 ignored**
  （较 0.1.25 的 589 +19：frl 406、frl-proto 71、frl-service 17、frl-transport 49、frlc 65）；
  本版不改 e2e 脚本与 UI 用例逻辑（仅修复测试侧竞态），按约定未在本地起服务 / 跑 Playwright。

### 产物

- `frl-0.1.26-x86_64-unknown-linux-gnu.tar.gz`（15,113,370 B）
- `frl-0.1.26-x86_64-unknown-linux-musl.tar.gz`（15,310,484 B）
- `frl-0.1.26-x86_64-pc-windows-msvc.tar.gz`（15,339,928 B）
- `SHA256SUMS`（326 B，三条哈希与 GitHub Release asset digest 一致）；Release 页面说明已补
  「主要变更 / 升级提示 / 产物」。

### 结论

`0.1.26` 三平台产物齐备、门禁全绿，满足对外发布条件；已知缺口与 `0.1.25` 相同
（限速 e2e、Windows 仅最小集、macOS 暂停、长稳 / fuzz / 容量基线暂缓）。

# Ferriline（frl）仓库总览与开发约定

> L1 根文档：全局规则、工作流约束与文档导航。执行任务前先读并遵循。
> 现状与实现细节以代码和 `docs/implementation-plan/` 为准；发现本文与实现不符时顺手修正。

## 一、项目概述

- **项目名称**：Ferriline（中文「渡线」，内部缩写 `frl`）。仓库目录仍是 `D:/npt`（历史路径，改名会破坏脚本与 cwd，勿动）。
- **核心定位**：Rust 反向代理 / 端口映射系统，架构对标 nps。客户端主动出网连服务端，一条长连接多流复用；服务端集中定义「公网端口 → 客户端 → 内网目标」映射。MVP 起步于 TCP / UDP 端口映射，已扩展 SNI / 域名隧道等（见 `docs/implementation-plan/`）；不做 SOCKS5、P2P、文件服务。
- **技术栈**：Rust 2024（`rust-version = 1.94`，各 crate 继承 workspace，CI 有 MSRV 校验）；tokio + rustls + quinn + yamux；axum 管理面；sqlx（`sqlite-bundled`，无 CGO）；clap；tracing；rcgen；argon2；Windows 服务用 `windows-service`（仅挂在 `crates/service` 的 Windows 目标）。
- **管理面 UI**：Schema 驱动 SDUI，薄 shell + `/api/ui/*` 每请求下发页面 JSON（登录页走免鉴权的 `/api/ui/login`），渲染交 Budding 运行时（`assets/ui-vendor/` 编译期嵌入，零 Node 构建）。经典单文件页与 `classic` 分支已移除（2026-12-17），`[admin] ui` 仅接受 `sdui`。动 UI 前读 `docs/implementation-plan/16-ui-sdui.md`、`18-ui-interaction-alignment.md`。
- **交付形态**：两个二进制 `frl`（服务端，`frl.toml`）与 `frlc`（客户端，`frlc.toml`）；配置按「`--config` → 可执行文件所在目录默认文件」定位（客户端另认 `FRLC_CONFIG`，服务端配置项可由 `FRL_*` 环境变量覆盖）；两者均可 `service install` 注册为系统服务（Windows SCM / Linux systemd）。`packaging/` 提供 Dockerfile、systemd unit 与 NSSM 兜底脚本。
- **平台**：日常开发与验收在 Windows；发布目标 Linux（systemd / Docker），Linux 专属行为用 WSL2 / 容器补验。发布产物 3 份（Linux gnu / musl + Windows）。
- **版本与现状**：M0–M9 完成，已进入 0.1.x 迭代（版本见 `Cargo.toml` / git tag）；待办见 `docs/next-steps.md`，能力设计与实现记录见 `docs/implementation-plan/` 各分册（其中 14 命令通道仅有设计稿、未实现），逐日改动见 `docs/changes/`。**本文不维护状态快照**。

## 二、仓库结构

| 路径 | 类型 | 说明 |
| --- | --- | --- |
| `crates/proto/` | 库 crate | 帧编解码、消息与错误码、流头、接入码（`frl1://`）编解码。**不依赖 tokio/IO**，纯数据层 |
| `crates/transport/` | 库 crate | 承载适配（`tcp`/`tls`/`ws`/`httpupgrade`/`quic`）+ yamux / QUIC 多流会话；`Carrier` / `Session` trait 唯一实现处 |
| `crates/service/` | 库 crate | Windows SCM / Linux systemd 服务注册与管理、服务模式日志初始化；两个二进制共用，不含业务逻辑 |
| `crates/server/` | 二进制 `frl` | 服务端：`bridge`（控制面）、`registry` + `allocator` + `tunnel/` + `udp`（数据面）、安全（`client_policy`/`security`/`auth`）、`admin/`（REST + UI 与 `admin/ui/` Schema 生成）、`store/`（sqlx 仓储） |
| `crates/client/` | 二进制 `frlc` | 客户端：`config.rs`（配置读取与自检）、`cli.rs`（连接计划与来源选择）、`supervisor.rs`（地址故障切换 / 重连退避）、`session/` |
| `migrations/` | sqlx 迁移 | 编译期内嵌（`sqlx::migrate!`）；`0001` 已冻结，其后一律只增不改，见 4.2 |
| `packaging/` | 交付封装 | Dockerfile、systemd unit、Windows 服务脚本 |
| `assets/brand/` | 品牌资产 | 图标 / 字标（SVG、PNG、ICO），UI 与打包共用 |
| `assets/ui-vendor/` | 前端运行时产物 | Budding 零构建发行版，**入 git**、编译期嵌入；升级 = 换版本目录 + 改 `VENDOR_VERSION`，不跟随 latest（16 册 §5.1） |
| `docs/` | 全局文档 | 分层文档与变更记录，见第五、六节 |
| `tests/` | 测试目录 | `tests/e2e/` 端到端脚本与产物、`tests/ui/` 管理面 Playwright 冒烟 |
| `.github/` | CI / 发布流程 | `gate.yml`（可复用门禁）、`ci.yml`、`release.yml`、`e2e.yml`、`geoip.yml` |
| `data/` | 运行时数据 | `frl.db`、`data/tls`、`data/backups` 等；已 gitignore，**禁止提交** |
| `target/` | 构建产物 | 已 gitignore |

> **维护规则**：新增、删除或重命名顶层目录时，**必须**同步更新上表。

## 三、常用命令

- **全量门禁**（提交前必过，基线不得降低）：`cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test --all`
- **构建**：`cargo build --all`；发布 `cargo build --release --all`
- **运行**：`cargo run -p frl -- --config frl.toml`（省略子命令即 `server`）；`cargo run -p frlc -- --config frlc.toml`（零参数读配置即可）。配置模板：`cp frl.toml.example frl.toml`、`cp frlc.toml.example frlc.toml`
- **配置自检**：两二进制均支持 `--check-config`（打印实际读取路径；客户端另展开接入码为「地址 → 承载」并掩码 token）
- **端到端冒烟**：`tests/e2e/*.sh`（需先 `cargo build --all`；`CARRIER=` 换承载，`KEEP=1` 留现场），清单与说明见 `tests/e2e/README.md`
- **长稳压测**：见 `docs/stress-test-m8.txt` 的命令段（`stress_soak_short_lived_real_sockets`，`#[ignore]`）
- **管理面 UI 冒烟**：`cd tests/ui && npm ci && npx playwright install --with-deps chromium && npx playwright test`（需先构建；用例自行拉起 `target/debug/frl`）
- **容器构建**：`docker build -f packaging/Dockerfile -t frl:dev .`
- **运维子命令**：`frl client list`、`frl tunnel list|enable|disable`（建客户端与建隧道只走管理面）、`frl endpoint …`、`frl setting list|set`、`frl schedule list|add|set|rm|run|pause|resume`、`frl admin …`、`frl api-token create|list|revoke`、`frl config export|import`、`frl db backup|restore|check`、`frl stats purge`、`frl geoip status|reload`、`frl service install|uninstall|start|stop|restart|status`（`frlc` 同名，安装只写 `--config`）；内置自测 `frl echo` / `bench` / `udp-bench`。细节见 `README.md` 与 `--help`

> 迁移通过 `sqlx::migrate!` 编译期内嵌，改 `migrations/*.sql` 后必须重新编译才生效。

## 四、开发与交付约定

### 4.1 架构优先与变更原则

- **三段式边界不可破**（ADR 见 `docs/implementation-plan/01-architecture.md`）：
  1. **管理面**（REST / UI）只读写数据模型，**严禁**进入转发路径或持有会话数据；
  2. **控制面**（Bridge 会话）只传心跳、配置同步、统计与错误码，**严禁**夹带业务字节；
  3. **数据面**每条公网连接在会话上开独立流，流上**零编码透传**，与控制通道彻底解耦。
- **承载与协议解耦**：新增承载只实现 `Carrier` / `Session`（拨号/监听 + 双向字节通道），帧、鉴权、配置同步、流语义不得感知承载；适配层保持薄（承载协议适配 ≤ 300 行，不含 `yamux_session` / `relay` 等会话与转发基础设施，注释与测试不计），优先用现成 crate。
- **DB 是唯一真相**：TOML 只允许 `data_dir`、`[admin]`（`bind`/`tls`/`tls_cert`/`tls_key`/`path`，另兼容 `ui` 且仅接受 `sdui`）、`[security] allow_insecure`/`allow_plaintext_token`、`[log] level`/`format`（环境变量覆盖见 `config.rs`）。判断标准：**「决定如何到达系统」的键属 bootstrap 层，只能在 TOML；其余一律进 DB**（UI/CLI 改、热生效）。**禁止**新增第二配置来源或「客户端本地定义映射」。
- **客户端最小输入**：只接受「接入码 + 有序服务器地址（`[[server]]` / 命令行 `--server`）」（+ 日志级别）；地址按序做故障切换，同一时刻只用一个；地址不进接入码（公网 IP / NAT 映射只有运维知道），多台独立服务器各持一条码。
- **本机归属隧道**：`clients` 的 `kind='local'` 内置行（名称 `server-self`，开库幂等补齐，部分唯一索引保证唯一）；挂其名下的隧道目标在服务端本机/本网段，数据面直连（`tunnel/local.rs`），不经客户端、无接入码，不受客户端侧 `target_allowlist` / `allowed_kinds` 约束；内置行拒绝改名/启停/删除/重置接入码/踢下线，`client_count` 与 `config export` 排除它。
- **协议兼容**：wire 变更（消息字段、错误码、`frl1://`、ALPN、`/__frl/*` 路径、指标前缀等冻结标识见 4.4）必须**两端同次修改**并在变更记录显式标注；未发布也不豁免（两端版本不一致时排障成本极高）。
- **安全默认值只收紧不放宽**：弱化安全的开关只能经 TOML（`allow_insecure`）；`strict` 预设下单客户端策略只能收紧不能放宽。
- **硬性红线**：业务四个 crate 均 `#![forbid(unsafe_code)]`；`crates/service` 为 `#![deny(unsafe_code)]`，**只允许** Windows 服务入口（`define_windows_service!` 宏展开）一处 `#[allow(unsafe_code)]`；不自研加密 / 混淆协议（加密只用 TLS / QUIC 的 AEAD）；SQLite 只用 `sqlite-bundled`，禁止 CGO 或系统库依赖。
- **重构与修复并重**：发现技术债导致 Bug 频发，优先内聚性修复；超出范围的登记到 `docs/full-review.md` 遗留问题清单，不要隐式绕过。

### 4.2 工作流与决策机制

- **同步更新（强约束）**：代码或核心逻辑变更必须在同一次任务中同步更新对应的**测试**、**文档**与**变更记录**；改 CLI 参数 / REST 字段 / 设置项时，UI 文案与文档示例同步改。
- **迁移策略：冻结后只增不改**：`0001_init.sql` 一个字节都不能动（含注释，sqlx 校验 checksum）；从 `0002` 起改 schema 一律新增 `000N_*.sql`。`store::reject_legacy_schema` 用「库里执行过的版本号是否有本二进制不认识的」判定合并前旧库，命中拒绝启动并提示，正常升级必须放行。
- **延迟汇总决策**：常规 / 低风险问题（命名、局部实现、常规边界）按既有风格直接处理并在汇报中简述；高风险 / 阻塞性决策（协议 wire 变更、迁移策略、模块边界调整、破坏对外命令或 REST 契约、需求歧义）**暂缓该分支**，先完成无阻塞部分，结束时集中列「待决策问题」——给方案、优劣对比与建议。

### 4.3 测试规范

- **单元测试内联**：Rust 单元测试放 crate 内 `#[cfg(test)] mod tests`；集成 / e2e / 压测脚本与产物才放根目录 `tests/`。测试用临时目录建库、结束删除，不得污染源码目录。
- **零污染原则**：严禁在业务源码目录生成日志、`*.db`、截图或临时文件；手工 e2e 用仓库外临时目录（如 `%TEMP%/frl-e2e-*`），结束时清理进程与目录。
- **端口约定**：管理面测试 `18xxx`，接入点 `18xxx`（如 18024），隧道公网端口 `100xx` 或自动分配，内网 echo / 目标 `19xxx`；避开生产默认值（管理面 8080、接入点 8024）。
- **回归必补**：修 Bug 必须补能复现的用例；新增功能必须有用例；`cargo test --all` 通过数**不得降低**。
- **协议改动必补 proto 层用例**：非法帧长、未知 type、超版本、半包 / 粘包、超大 `ConfigSync`。
- **管理面 UI 冒烟**：放 `tests/ui/`（Playwright，独立 `package.json`），用例自己拉起 `target/debug/frl` 并用临时目录建库；改按钮 id / 表单字段名 / REST 字段时同步改用例。
- **e2e 口径**：以 `frl echo` + `frl bench` 校验一致性（例：4 MB × 4 连接，字节一致才算通过），并把端口、吞吐等实测数字写进变更记录；步骤参考 `docs/milestone-acceptance.md`。
- **客户端就绪判定（踩过的坑）**：数据面动作（`bench` / `udp-bench` / 分流计数）之前必须同时满足「`frl_clients_online` 达到预期」与「客户端日志出现 `本地隧道表已更新`」（`lib/admin.sh` 的 `wait_client_tunnels`）。在线数一律用 `frl_clients_online`（按客户端去重），不要用 `frl_sessions_online`（同一客户端并行持有 tcp 族与 udp 族两条会话）。

### 4.4 其他约定

- **短名规范**：服务端 `frl`、客户端 `frlc`（历史文档中的 `frl-client` 是当时的记录，不回改）；库 `frl.db`、配置 `frl.toml` / `frlc.toml`、systemd 账户 `frl` / `frlc`。新增命名一律 `frl` 前缀；品牌名 `Ferriline` / `ferriline` 只出现在用户可见文案与图标。
- **已冻结的协议标识**（改动即断兼容，需双端同步 + 变更记录）：接入码 scheme `frl1://`、ALPN `frl/1`（及 `http/1.1`）、探测路径 `/__frl/probe`（尚未实现）、cookie `frl_sid`、指标前缀 `frl_`。握手路径为服务器级设置 `bridge_path`（`/ws/<hex>`，随接入码下发），固定路径 `/__frl/bridge` 已废弃；裸 token 调试模式下 `ws`/`wss`/`httpupgrade` 必须显式给 `--path`。
- **敏感信息**：token 库里只存哈希（`token_hash`，SHA-256）；接入码等同凭据，日志、文档、截图一律脱敏（示例用 `frl1://…` 省略形式，域名用 `ferriline.example.com`）；`frl config export` 产物按密钥保管，不入库。
- **依赖引入**：新增 workspace 依赖先确认无 CGO、无 OpenSSL 系统库、`default-features` 收敛；Windows 与 Linux 双平台编译通过才算引入成功。
- **文档与注释**：正文中文，命令与标识符英文小写；示例不要把命令写进反引号再加说明式大写。

## 五、三级文档体系与管理规范

### 5.1 层级定义

| 层级 | 路径 | 职责范围 |
| --- | --- | --- |
| **L1 根文档** | `AGENTS.md` | 仓库全局规则、工作流约束与通用规范（本文，保持精简，不写状态快照） |
| **L2 专项文档** | `docs/<topic>.md` | 跨模块设计、架构说明、全局规范与变更记录；超限时降级为索引 + `docs/<topic>/` 子文档 |
| **L3 子项目文档** | `crates/<crate>/AGENTS.md` | crate 局部约定（当前未创建，模块级约定写在源码 `//!` 头注释） |

### 5.2 编写与拆分硬性限制

- **命名规范**：文档文件与目录统一**小写英文 + 中划线**（如 `docs/milestone-acceptance.md`），中文标题写在正文 H1。
- **精简原则**：内容高密度、易读；发现过期或冗余信息主动清理，不留「历史版本说明」式僵尸段落。
- **体积红线（触发即拆分）**：单份 Markdown **≤ 30KB 且 ≤ 500 行**（`docs/changes/` 例外）。
- **拆分方式**：触及红线时建同名目录存子文档，原文件降级为导航索引（含分册表格与阅读顺序）。`docs/implementation-plan.md` + `docs/implementation-plan/`（21 册）与 `docs/milestone-acceptance.md` + `docs/milestone-acceptance/` 均按此拆分；新增内容追加到对应分册，不塞回索引。

## 六、文档索引

| 文档名称 | 相对路径 | 说明 |
| --- | --- | --- |
| 项目说明（对外） | `README.md` | 定位、快速开始、配置边界、部署与构建入口 |
| 方案与实施计划（索引） | `docs/implementation-plan.md` | 总体设计、ADR、协议、服务端/客户端设计、安全策略、实施与测试策略 |
| 里程碑验收手册（索引） | `docs/milestone-acceptance.md` | M0–M9 每步的可执行验收命令与期望结果 |
| 审查与遗留清单 | `docs/full-review.md` | 未关闭的遗留问题、待决策项、回归要点与技术约束 |
| M8 压测结果 | `docs/stress-test-m8.txt` | 压测口径、环境与实测数字 |
| 部署手册（Linux） | `docs/deployment.md` | 单机自托管部署：端口清单、systemd / 容器、管理面接入、备份升级回滚、排障 |
| 部署手册（Windows） | `docs/deployment-windows.md` | Windows 服务端 / 客户端：绝对路径陷阱、服务注册、NSSM 兜底、防火墙、排障 |
| 接入方式对比与选型 | `docs/transport-methods.md` | 六种接入方式的特性、对比、场景选型与客户端切换行为 |
| 后续工作清单 | `docs/next-steps.md` | 按 P0–P3 排序的待办、证据、成本与验收口径 |
| 性能与稳定性 | `docs/performance-and-stability.md` | 运行模型与已知开销、性能基线 CI、容量/长稳暂缓项与优化清单 |
| 变更记录目录 | `docs/changes/` | 每日详细变更记录 |
| 更新日志 | `CHANGELOG.md` | 对外可见的版本变更（按版本汇总新增 / 变更 / 修复 / 兼容性） |
| 发布清单 | `docs/release-checklist.md` | 发版前检查、版本与标签、工作流预期产物、发布后验证与回滚 |
| Linux 验收记录 | `docs/linux-acceptance.md` | Linux 下对外交付版本的 CI 证据、覆盖范围与已知缺口 |

> **维护规则**：新增全局专项文档时，**必须**同步登记至上表。

## 七、变更记录规范

- 完成实质性代码修改、重构或配置 / 文档结构变更后，**必须**将详细变更写入 `docs/changes/YYYY-MM-DD.md`（当天已有则追加，勿覆盖历史）。
- 每条至少包含：**改了什么 / 为什么 / 影响面（协议、迁移、兼容性）/ 验证方式与结果**（门禁命令 + e2e 端口与数字）。只写「已优化」没有信息量。
- 变更记录不受体积红线约束。

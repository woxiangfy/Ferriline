# Ferriline（frl）仓库总览与开发约定

> L1 根文档：全局规则、工作流与文档导航，保持精简；实现细节以代码与 `docs/implementation-plan/` 为准。

## 一、项目概述

- **定位**：Rust 反向代理 / 端口映射（对标 nps）：客户端主动出网，一条长连接多流复用；服务端集中定义「公网端口 → 客户端 → 内网目标」。支持 TCP / UDP / SNI 域名隧道；不做 SOCKS5 / P2P / 文件服务。项目 Ferriline（渡线）/ `frl`，仓库目录固定 `D:/npt`。
- **技术栈**：Rust 2024（MSRV 见 `Cargo.toml`）+ tokio / rustls / quinn / yamux / axum / sqlx（`sqlite-bundled`，无 CGO）/ clap / tracing / rcgen / argon2；Windows 服务用 `windows-service`（仅 `crates/service` 的 Windows 目标）。
- **交付与平台**：`frl`（服务端 `frl.toml`）与 `frlc`（客户端 `frlc.toml`）均可 `service install`（SCM / systemd）；配置定位 `--config` → 可执行文件目录默认文件（`frlc` 另认 `FRLC_CONFIG`，`frl` 支持 `FRL_*` 覆盖）；`packaging/` 含 Dockerfile、systemd unit、NSSM。开发验收在 Windows，发布 Linux（gnu / musl）+ Windows；Linux 专属行为用 WSL2 / 容器补验。
- **管理面**：Schema 驱动 SDUI：薄 shell + `/api/ui/*`（登录页 `/api/ui/login`）+ Budding 运行时（`assets/ui-vendor/` 编译期嵌入，零 Node 构建）；旧单文件页与 `classic` 已移除，`[admin] ui` 仅 `sdui`。动 UI 前读 `docs/implementation-plan/16-ui-sdui.md`、`18-ui-interaction-alignment.md`。
- **现状**：M0–M9 完成，0.1.x 迭代中；待办 `docs/next-steps.md`，设计分册 `docs/implementation-plan/`（14 命令通道仅有设计稿），逐日改动 `docs/changes/`。**本文不维护状态快照**。

## 二、仓库结构

| 路径 | 说明 |
| --- | --- |
| `crates/proto/` | 帧、消息、错误码、流头、`frl1://` 编解码；纯数据层，不依赖 tokio/IO |
| `crates/transport/` | `tcp`/`tls`/`ws`/`httpupgrade`/`quic` 适配 + yamux / QUIC 多流；`Carrier` / `Session` 唯一实现 |
| `crates/service/` | SCM / systemd 服务管理与日志初始化；两二进制共用 |
| `crates/server/` | 二进制 `frl`：`bridge`（控制面）、`registry` + `allocator` + `tunnel/` + `udp`（数据面）、安全、`admin/`（REST + UI Schema）、`store/` |
| `crates/client/` | 二进制 `frlc`：`config`、`cli`、`supervisor`（故障切换 / 退避）、`session/` |
| `migrations/` | sqlx 迁移（编译期内嵌；`0001` 冻结，其后只增不改） |
| `packaging/`、`assets/` | Dockerfile / systemd / NSSM；品牌资产与 `ui-vendor/`（入 git、编译期嵌入） |
| `docs/`、`tests/`、`.github/` | 分层文档与变更记录；`e2e/` 脚本与 `ui/` Playwright 回归；CI / 发布工作流 |
| `data/`、`target/` | 运行时数据与构建产物，gitignore，**禁止提交** |

> 新增、删除或重命名顶层目录时**必须**同步本表。

## 三、常用命令

- **全量门禁**（提交前必过，基线不得降低）：`cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test --all`
- **构建与运行**：`cargo build --all` / `cargo build --release --all`；`cargo run -p frl -- --config frl.toml`（省略子命令即 `server`）、`cargo run -p frlc -- --config frlc.toml`；模板 `cp frl.toml.example frl.toml`、`cp frlc.toml.example frlc.toml`
- **配置自检**：两二进制均支持 `--check-config`（打印实际读取路径；客户端展开接入码为「地址 → 承载」并掩码 token）
- **e2e / 压测**：`tests/e2e/*.sh`（先 `cargo build --all`；`CARRIER=` 换承载，`KEEP=1` 留现场；见 `tests/e2e/README.md`）；长稳压测见 `docs/stress-test-m8.txt`（`#[ignore]`）
- **管理面 UI 冒烟（browserctl，环境 `Ferriline`）**：
  - `browserctl help` 查用法（本机 `C:\pf\browserctl\browserctl.cmd`，未入 PATH 用全路径）；接管 `browserctl run Ferriline --url http://127.0.0.1:18xxx/`，批处理 `browserctl run Ferriline --headless --script <绝对路径.mjs> --params '<json>'`（脚本入参 `{page, context, browser, params, log}`），收尾 `browserctl stop Ferriline`。
  - 临时服务：`%TEMP%` 下建 `frl.toml`（管理面 `18xxx`）→ `frl admin set-password` → `target/release/frl.exe --config … server`；跑完停进程并删目录。登录态持久保存在环境 profile，收尾调 `/api/auth/logout` 或清 cookie。
  - 自动化回归仍在 `tests/ui/`（Playwright，CI 执行）；改按钮 id / 表单字段名 / REST 字段时同步改用例。
- **容器构建**：`docker build -f packaging/Dockerfile -t frl:dev .`
- **运维子命令**：`frl` 的 `client` / `tunnel` / `endpoint` / `setting` / `schedule` / `admin` / `api-token` / `config` / `db` / `stats` / `geoip` / `service` 各组（建客户端与建隧道只走管理面；`frlc` 仅同名服务项，安装只写 `--config`；自测 `frl echo` / `bench` / `udp-bench`）。细节见 `README.md` 与 `--help`

> 迁移通过 `sqlx::migrate!` 编译期内嵌，改 `migrations/*.sql` 后必须重新编译才生效。

## 四、开发与交付约定

### 4.1 架构优先与变更原则

- **三段式边界不可破**（ADR 见 `docs/implementation-plan/01-architecture.md`）：管理面（REST / UI）只读写数据模型，不碰转发路径、不持有会话数据；控制面（Bridge）只传心跳、配置同步、统计与错误码，不夹带业务字节；数据面每条公网连接独立流、零编码透传，与控制通道解耦。
- **承载与协议解耦**：新增承载只实现 `Carrier` / `Session`；承载适配 ≤ 300 行（不含会话与转发基建、注释与测试），优先现成 crate；帧、鉴权、配置同步、流语义不得感知承载。
- **DB 是唯一真相**：TOML 仅 `data_dir`、`[admin]`（`bind`/`tls`/`tls_cert`/`tls_key`/`path`，`ui` 仅 `sdui`）、`[security] allow_insecure`/`allow_plaintext_token`、`[log] level`/`format`（环境变量见 `config.rs`）；「决定如何到达系统」的键留 TOML，其余一律进 DB（UI/CLI 改、热生效）。禁止第二配置源或「客户端本地定义映射」。
- **客户端最小输入**：仅接入码 + 有序 `[[server]]` / `--server` 地址（+ 日志级别）；地址不进接入码，按序故障切换、同时只用一个，多台服务器各持一条码。
- **本机归属隧道**：`clients` 内置 `kind='local'` 行（`server-self`，开库幂等补齐、部分唯一索引）；其下隧道直连（`tunnel/local.rs`），不经客户端、无接入码、不受 `target_allowlist` / `allowed_kinds` 约束；该行拒绝改名 / 启停 / 删除 / 重置码 / 踢下线，`client_count` 与 `config export` 排除。
- **协议兼容**：wire 变更（消息字段、错误码、`frl1://`、ALPN、`/__frl/*`、`frl_` 指标前缀等冻结标识见 4.4）必须**双端同次修改**并在变更记录标注，未发布也不豁免。
- **安全只收紧**：弱化开关只走 TOML（`allow_insecure`）；`strict` 下客户端策略只能收紧不能放宽。
- **硬性红线**：业务四个 crate `#![forbid(unsafe_code)]`；`crates/service` `#![deny(unsafe_code)]`，仅 Windows 服务入口（`define_windows_service!`）一处 `allow`；不自研加密 / 混淆（只用 TLS / QUIC AEAD）；SQLite 仅 `sqlite-bundled`，禁 CGO 与系统库。
- **重构与修复并重**：技术债致 Bug 频发优先内聚修复；超范围登记 `docs/full-review.md`，不隐式绕过。

### 4.2 工作流与决策

- **同步更新**：代码或核心逻辑变更必须同次更新**测试**、**文档**与**变更记录**；改 CLI 参数 / REST 字段 / 设置项时 UI 文案与文档示例同步改。
- **迁移冻结**：`0001_init.sql` 一字节不动（含注释，sqlx 校验 checksum）；改 schema 新增 `000N_*.sql`。`store::reject_legacy_schema` 以「已执行版本号是否有本二进制不认识的」判旧库并拒绝启动，正常升级必须放行。
- **风险分级**：常规 / 低风险（命名、局部实现、常规边界）直接按既有风格处理并汇报；高风险 / 阻塞（wire 变更、迁移策略、模块边界、破坏对外命令或 REST 契约、需求歧义）暂缓该分支，收尾列「待决策问题」并给方案、优劣与建议。

### 4.3 测试规范

- **单测内联**：Rust 单测放 crate 内 `#[cfg(test)] mod tests`；集成 / e2e / 压测脚本与产物放根目录 `tests/`；临时目录建库、结束删除。
- **零污染**：严禁在业务源码目录生成日志、`*.db`、截图或临时文件；手工 e2e 用仓库外临时目录（如 `%TEMP%/frl-e2e-*`），结束清理进程与目录。
- **端口约定**：管理面测试 `18xxx`，接入点 `18xxx`（如 18024），隧道公网端口 `100xx` 或自动分配，内网 echo / 目标 `19xxx`；避开默认值（8080 / 8024）。
- **回归与协议用例**：修 Bug 必补复现用例，新功能必有用例，`cargo test --all` 通过数不得降低；协议改动必补 proto 层用例（非法帧长、未知 type、超版本、半包 / 粘包、超大 `ConfigSync`）。
- **管理面 UI 冒烟**：本地用 browserctl（环境 `Ferriline`，见三）；回归套件 `tests/ui/`（独立 `package.json`，用例自拉 `target/debug/frl` 与临时目录建库）；改按钮 id / 表单字段名 / REST 字段同步改用例。
- **e2e 口径**：以 `frl echo` + `frl bench` 校验一致性（如 4 MB × 4 连接字节一致），实测端口 / 吞吐写进变更记录；步骤见 `docs/milestone-acceptance.md`。
- **客户端就绪判定**：数据面动作（`bench` / `udp-bench` / 分流计数）前须同时满足 `frl_clients_online` 达预期与客户端日志出现 `本地隧道表已更新`（`lib/admin.sh` 的 `wait_client_tunnels`）；在线数用 `frl_clients_online`（按客户端去重），不用 `frl_sessions_online`（同客户端可并行 tcp / udp 两族）。

### 4.4 其他约定

- **短名规范**：服务端 `frl`、客户端 `frlc`（历史 `frl-client` 不回改）；库 `frl.db`，配置 `frl.toml` / `frlc.toml`，systemd 账户 `frl` / `frlc`；新增命名用 `frl` 前缀；品牌名 `Ferriline` 仅用户可见文案与图标。
- **冻结标识**（改动即断兼容，双端同步 + 变更记录）：`frl1://`、ALPN `frl/1`（及 `http/1.1`）、`/__frl/probe`（尚未实现）、cookie `frl_sid`、指标前缀 `frl_`。握手路径为服务器级 `bridge_path`（`/ws/<hex>`，随接入码下发），固定 `/__frl/bridge` 已废弃；裸 token 调试模式下 `ws` / `wss` / `httpupgrade` 必须显式 `--path`。
- **敏感信息**：token 只存哈希（`token_hash`，SHA-256）；接入码等同凭据，日志 / 文档 / 截图脱敏（`frl1://…`、`ferriline.example.com`）；`frl config export` 产物按密钥保管。
- **依赖**：确认无 CGO、无 OpenSSL 系统库、`default-features` 收敛；Windows + Linux 编译通过才算引入成功。
- **文档与注释**：正文中文，命令与标识符英文小写；示例不要把命令写进反引号再加说明式大写。

## 五、文档体系

- **层级**：L1 `AGENTS.md`（本文，全局规则，保持精简）；L2 `docs/<topic>.md`（专项，超限拆 `docs/<topic>/` 分册并降级为索引）；L3 `crates/<crate>/AGENTS.md`（当前未创建，局部约定写源码 `//!`）。
- **编写**：文件名小写英文 + 中划线，中文标题写正文 H1；高密度、主动清理过期内容；单份 Markdown **≤ 30KB 且 ≤ 500 行**（`docs/changes/` 例外），触及即拆，新增内容进分册不进索引。

## 六、文档索引

- 对外与版本：`README.md`、`CHANGELOG.md`、`docs/release-checklist.md`
- 设计与计划：`docs/implementation-plan.md`（索引 + 分册）、`docs/next-steps.md`、`docs/full-review.md`、`docs/performance-and-stability.md`
- 验收与部署：`docs/milestone-acceptance.md`、`docs/deployment.md`、`docs/deployment-windows.md`、`docs/linux-acceptance.md`、`docs/stress-test-m8.txt`
- 专项与记录：`docs/transport-methods.md`、`docs/changes/`

> 新增全局专项文档时**必须**同步登记本节。

## 七、变更记录

- 实质性代码修改、重构或配置 / 文档结构变更后，写入 `docs/changes/YYYY-MM-DD.md`（当天已有则追加，勿覆盖历史）。
- 每条至少含：**改了什么 / 为什么 / 影响面（协议、迁移、兼容性）/ 验证方式与结果**（门禁命令 + e2e 端口与数字），不写空泛的「已优化」；不受体积红线约束。

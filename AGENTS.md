# Ferriline（frl）仓库总览与开发约定

> 本文档为仓库全局通用规范（L1 根文档）。执行任务前**必须**优先读取并严格遵循以下约定。
> 与实现不符时，以「代码 + `docs/implementation-plan/08*`、`09*`（实现修订）」为准，并顺手修正本文档。

## 一、项目概述

- **项目名称**：Ferriline（中文「渡线」，内部缩写 `frl`）。仓库目录仍为 `D:/npt`（历史路径，改名会破坏脚本与 cwd，暂不调整）。
- **核心定位**：Rust 实现的反向代理 / 端口映射系统，架构对标 nps。客户端主动出网连服务端，一条长连接多流复用；服务端集中定义「公网端口 → 客户端 → 内网目标」映射，对外统一提供服务。MVP 只做 **TCP / UDP 端口映射**，不做 HTTP 域名代理、SOCKS5、P2P、文件服务。
- **技术栈**：Rust 2024 edition（`rust-version = 1.94`，下限由 `sqlx 0.9` 的声明决定，各 crate 用 `rust-version.workspace = true` 继承，CI 有 MSRV job 校验）；`tokio` + `rustls`/`tokio-rustls` + `quinn` + `yamux`；`axum` 0.8 管理面；`sqlx` 0.9（`sqlite-bundled`，无 CGO）；`clap` 4；`tracing`；`rcgen` 自签证书；`argon2` 管理面口令；Windows 服务注册用 `windows-service`（只挂在 `crates/service` 的 Windows 目标上）。管理面前端是**Schema 驱动（SDUI）**：`GET /` 只下发薄 shell，页面结构由 `/api/ui/{shell,routes,pages/*,fragments/*}` 每请求返回的 JSON 决定，渲染交给 Budding 1.9.5（运行时产物编译期嵌入、零 Node 构建）。**现状是双轨**：SDUI 已落地 P0/P1/P2（十页全部迁移：总览、六个只读页，以及写操作页客户端 / 隧道 / 接入点 / 设置 / 安全策略——新建、编辑、启停、删除、预设切换与全局策略覆盖都在浏览器完成；内核实测行为清单见 16 册 §15.2/§16.2），旧单文件页 `crates/server/src/ui/index.html` 仍在、挂在 `/legacy` 做回退，P3 才删；`[admin] ui` 决定 `/` 默认给哪个（**默认 `sdui`**，2026-12-14 切换：P2 完成后按 16 册拍板把默认值交给新界面，`classic` 保留可配），见 `docs/implementation-plan/16-ui-sdui.md`。
- **交付形态**：两个二进制 —— `frl`（服务端，读 `frl.toml`）与 `frlc`（客户端，读 `frlc.toml`）；两者都按「`--config` 覆盖 → 缺省读**可执行文件所在目录**的默认文件」定位配置（客户端多一层 `FRLC_CONFIG`；服务端的配置项另有 `FRL_*` 环境变量可覆盖），都能把**自己**注册成系统服务（Windows SCM / Linux systemd，`frl service install` / `frlc service install`），`packaging/` 另提供 Dockerfile、systemd unit 模板（`frl.service`、`frlc.service`）、NSSM 兜底脚本（`windows-service.ps1`）。客户端的连接信息（接入码 + 有序地址）写在 `frlc.toml` 里，`service install` 与前台运行共用同一份，服务参数不再携带凭据。
- **平台**：日常开发与首轮验收在 Windows 10/11；发布目标是 Linux（systemd / Docker）。Linux 专属行为（splice、ulimit、fd 上限）用 WSL2 与容器补验。
- **当前状态**：M0–M9 已完成并验收，`0.1.0` 未对外发布。M8 的 F6（高并发偶发停滞）**已修复**：driver 阻塞交接 + `relay` 半关闭静默兜底 + 连接看门狗（见 `docs/full-review.md` §9.1）。第一梯队能力（SNI 分流、隧道 ACL、目标健康检查（客户端被动上报，随 `StatsSync`）、每方向限速）与第二梯队 C/D/E（配置快照回滚、管理面自签 TLS、随机入口路径）均已落地；数据面 per-tunnel 国家黑白名单（第三梯队 Geo，迁移 0013）也已落地——库文件放 `data_dir/geoip/country-v4.csv(.gz)` / `country-v6.csv(.gz)`（DB-IP Lite CSV，本地加载、不联网；`.gz` 用纯 Rust flate2 解压，优先未压缩 `.csv`），`frl geoip status|reload` 查看与校验，未配置时能力关闭、热路径不查表；**全局国家名单**（`settings.security.allow_countries` / `deny_countries`，安全策略页编辑）与隧道名单两级合成——全局是下限、隧道只能收窄（`deny` 并集 + `allow` 交集），规则编译成 676 位比特集并按全局代际缓存，热路径「2 次原子读 → 1 次查库 → 1~2 次位测试」，拒绝事件首条 `warn` + 每 60s `info` 汇总（`frl_geo_denied_total` / `frl_geo_global_denied_total`，见 `docs/implementation-plan/13-global-geo-acl.md`）。ADR-014（接入面按传输族建模）、**ADR-015（接入点 = 一个 `ip:port` + 方式勾选列表）** 与 **ADR-016（握手路径服务器级 + 地址有序故障转移）** 全部落地——`carriers` 表删除（迁移 0010）、方式挂端点（同端口 TCP+UDP 双 socket 是勾选 `quic` + TCP 方式的自然结果）、**握手路径升为服务器级设置 `bridge_path`**（迁移 0011 删除 `bridge_endpoints.path`；所有接入点共用 `/ws/<hex>`，不暴露为普通配置项，`frl endpoint rotate-path` 应急轮换）、**接入码 v3 扁平且不含地址**：`{v,t,p,m,pin,name}`，`p` 为服务器级路径、`m` 为启用接入点方式并集（只声明 `wss`/`httpupgrade`/`quic`，裸 `tls` 与明文方式仅调试）；客户端在 `frlc.toml` 的 `addresses`（或命令行 `--server host:port1,port2`）里给**有序故障切换地址**，同一时刻只用一个地址，故障/不稳定才切下一个且不主动切回（8s 无会话 / 全部承载被拒 / 连续 3 次失败 / 60s 内断开 3 次触发切换；鉴权失败长退避不切换）；多台独立服务器写成多个 `[[server]]`（命令行则重复 `--token`/`--server` 按序配对）。接入点与方式集合**热生效**：`bridge::Bridge::reload()` 按 DB 差量启停监听（管理面写接口与 `POST /api/endpoints/reload` 触发，不重启进程）；QUIC 显式设 `max_idle_timeout = 20s` + keep-alive，被强杀的客户端 20s 内回收。未发布意味着协议仍可改，但改 wire 必须两端同步（见 4.1）。**ADR-017（客户端配置化 + `frl-client` → `frlc`）** 已落地：`frlc.toml` 默认在 exe 目录、`[[server]]` 数组表承载多台服务器、连接来源整块选择（命令行 / `FRL_TOKEN` 覆盖文件）、`service install` 只写 `--config`、`--check-config` 打印展开后的承载并掩码 token（详见 `docs/implementation-plan/12-client-config-and-rename.md`）。两个二进制也能把**自己**注册成系统服务（Windows SCM / Linux systemd，`frl service install`）：Windows 侧内置 service dispatcher，`Start-Service` 不再报 1053，`packaging/windows-service.ps1`（NSSM）降级为兜底方案。**ADR-018（命令通道）目前只有设计稿、未实现**：`Hello`/`HelloAck` 的 `caps` 协商 + `Command`/`CommandResult`（type 10/11）+ **最多一次**语义 + 仅加密承载 + 客户端本地开关，不升 `PROTO_VER`；做任何「服务端要求客户端做事」的能力前先读 `docs/implementation-plan/14-command-channel.md`，落地顺序见其 §4（`caps` 可独立先行）。**ADR-019（域名隧道）已落地**（2026-12-15，迁移 `0005_tunnel_protocol.sql`，bundle v10）：一条隧道绑定一个域名，HTTPS 按 SNI、HTTP 按 Host，命中原样转发、未命中/非所选协议直接断开；复用 `kind='sni'` + 新增 `protocol`（`tls`/`http`/`both`，存量默认 `tls`、新建默认 `both`、创建后可用 PATCH 修改），80/443 不特殊处理、不做通配符；未命中只计 `frl_sni_unmatched_total`，协议不符按隧道计 `reason="protocol"` 并可入拒绝日志；做「按域名匹配 / 隐藏入口 / 域名白名单」前先读 `docs/implementation-plan/19-domain-tunnel.md`（实现记录 §12）。**会话 RTT 已落地**（比 ADR-018 早、且不依赖它）：服务端回完 `Pong` 后顺手发一个自己的 `Ping`，用本地单调时钟求差，客户端零改动；`/api/clients` 多 `rtt_ms`（同客户端多会话取最小）、`/api/sessions` 逐会话给值，UI 客户端列表与详情各有「延迟」一项，45s 无新采样即显示 `-`。这是**唯一**做周期化的链路指标；TTL / 跳数只做按需诊断，理由见 14 册 §2.5。**P1 稳定性首批已落地**（2026-12-13）：服务日志按大小轮转（32 MiB × 5）、隧道级并发上限（迁移 0002 `tunnels.max_conns`，闸门在 `admit()`）、日层流量自动清理（`traffic_day_days`，默认 400）、accept 任务崩溃自愈（`frl_tunnel_restarts_total`）、管理面访问日志（慢请求 `warn`）；S4（UDP 会话上限）核对为既有能力。剩余 S2/S7/S8/S9/S10/S11 需外部基础设施或长跑验证，排期见 `docs/next-steps.md` §3/§6。**管理面 UI 路线已于 2026-12-14 改写**（ADR-006）：从「单文件内嵌 HTML」改回 **Schema 驱动 SDUI**——薄 shell + `/api/ui/*` 每请求下发页面 JSON，Budding 1.9.4 运行时编译期嵌入（零 Node 构建）；P0/P1 已落地（vendor 入 git、总览页、六个只读页、未迁移页占位、`[admin] ui` 双轨开关与 `/sdui`、`/legacy` 双入口），P2 也已完成（客户端 / 隧道 / 接入点 / 设置 / 安全策略写操作，见 16 册 §15–16；`placeholder` 已无引用、保留给以后新增页面），**交互对齐轮（二）也已落地**（2026-12-14 晚，逐页截图对照经典页找退步：深色主题对齐、去页签条、页头主操作、行内最多两个按钮其余进「管理」抽屉、`query-table` 本地筛选、表格列宽与截断、表单初值 `visibleOn` + `dataExp`、说明文字常显、快照「差异预览 + 回滚」与只读端点 `GET /api/config/snapshots/{revision}/diff`），P3 删旧页，动 UI 前先读 `docs/implementation-plan/16-ui-sdui.md`（拍板结果 §11、实现记录 §13–18）与 `docs/implementation-plan/18-ui-interaction-alignment.md`（逐页清单 + 新核实的 Budding 行为，写 Schema 字段前先读其 §3）。**拒绝连接入表（15 册）已全部落地**（2026-12-14，迁移 `0003`）：`connection_logs.stage`（`conn` / `denied`）、全局 `settings.log_denied_connections`（默认 `0` 关）+ 隧道 `tunnels.log_denied` 三态（`-1` 跟随 / `0` 强制关 / `1` 强制记）、每（隧道, 规则）60s 汇总一行（行内次数为上一窗口合并数，国家拒绝复用既有 `DenyLog` 窗口）、`/api/logs/connections` 的 `stage` / `tunnel_id` / `errors` 过滤已下推到 SQL、bundle v9（现为 v10，19 册加 `protocol`）；阶段 3 UDP ACL 走 `RejectLog::note_udp` 无锁计数槽（窗口首条立即落库，语义与 TCP 一致），UI 四处（日志页四态筛选、隧道「连接」抽屉、隧道表单三态下拉、设置页开关）也已落地；`guard-e2e.sh` 全程跑通，见 `docs/implementation-plan/15-denied-conn-logs.md` §12.7。

## 二、仓库结构

| 路径 | 类型 | 说明 |
| --- | --- | --- |
| `crates/proto/` | 库 crate | 帧编解码、消息与错误码、流头、接入码（`frl1://`）编解码。**不依赖 tokio/IO**，纯数据层 |
| `crates/transport/` | 库 crate | 承载适配（`tcp`/`tls`/`ws`/`httpupgrade`/`quic`）+ `yamux` / QUIC 原生多流会话；`Carrier` / `Session` trait 的唯一实现处 |
| `crates/service/` | 库 crate | 服务注册与管理：Windows SCM（注册/启停/状态 + 进程内 service dispatcher）与 Linux systemd（unit 生成 + systemctl）；服务模式日志初始化（`init_tracing`，落 `<exe 目录>/logs/<服务名>.log`）。两个二进制共用，业务逻辑不在这里 |
| `crates/server/` | 二进制 `frl` | 服务端：`bridge`（控制面）、`registry` + `allocator` + `tunnel/` + `udp`（数据面）、`client_policy`/`security`/`auth`（安全）、`admin/`（REST + UI；SDUI 落地后新增 `admin/ui/` 生成每页 Schema）、`store/`（sqlx 仓储） |
| `crates/client/` | 二进制 `frlc` | 客户端：`config.rs`（`frlc.toml` 读取与自检）、`cli.rs`（连接计划与来源选择）、`supervisor.rs`（端点回退 / 重连退避）、`session/`（控制流 / 数据流 / 本地表） |
| `migrations/` | sqlx 迁移 | **编译期内嵌**（`sqlx::migrate!`）；`0001_init.sql` 自 2026-12-13 起**冻结**，之后一律新增（当前到 `0005_tunnel_protocol.sql`），见 4.2 |
| `packaging/` | 交付封装 | Dockerfile、systemd unit、Windows 服务脚本 |
| `assets/brand/` | 品牌资产 | 图标 / 字标（SVG、PNG、ICO），UI 与打包共用 |
| `assets/ui-vendor/` | 前端运行时产物 | Budding 1.9.5 零构建发行版（`budding.js`/`css`、图标子集、`packs/echarts.mjs`、`SHA256SUMS`）。**入 git**，`include_bytes!` 编进 `frl`；升级 = 换版本目录 + 改 `admin::ui::VENDOR_VERSION`，不跟随 latest（见 16 册 §5.1） |
| `docs/` | 全局文档 | 分层文档与变更记录，见第五、六节 |
| `tests/` | 测试目录 | 集成 / e2e / 压测脚本与产物的落点；`tests/ui/` 是管理面 Playwright 冒烟，见 4.3 |
| `.github/` | CI / 发布流程 | `gate.yml`（可复用门禁：fmt / clippy / 双平台测试 / MSRV / 脚本语法）、`ci.yml`（PR 与 push 调门禁 + 卫生检查 + 双平台构建（ubuntu + windows；macOS 暂时关闭）+ **musl 静态构建** + 容器镜像冒烟）、`release.yml`（`v*` 标签，先过同一门禁再出包——Linux 出 **gnu + musl 两份**，Windows 一份（macOS 暂时关闭）——并生成 `SHA256SUMS`）、`e2e.yml`（PR 最小子集 + 每日全量 + 手动指定承载 + Playwright UI 冒烟）、`geoip.yml`（每周校验 DB-IP Lite 抓取） |
| `data/` | 运行时数据 | `frl.db`（含 WAL）、`data/tls` 自签证书与 `data/backups` 每日快照；已 gitignore，**禁止提交** |
| `target/` | 构建产物 | 已 gitignore |

> **维护规则**：新增、删除或重命名顶层目录时，**必须**同步更新上表。

## 三、常用命令

> 提交前的最小门禁是「全量门禁」一条命令；改动触及协议或转发路径时再加 e2e。

- **安装依赖**：无额外步骤（`cargo` 自带；toolchain 由 `rust-toolchain.toml` 锁定 stable + rustfmt + clippy）。
- **构建（debug）**：`cargo build --all`
- **构建（发布）**：`cargo build --release --all`（`profile.release` 已开 `lto = "thin"` + `strip`）
- **运行测试**：`cargo test --all`（基线：418 passed / 6 ignored；按 crate 为 server 277、client 45、proto 52、service 13、transport 31，另 transport 有 6 个 `#[ignore]` 压测用例）
- **格式检查**：`cargo fmt --all -- --check`
- **静态检查**：`cargo clippy --all-targets -- -D warnings`（必须 0 告警）
- **全量门禁**：`cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test --all`
- **端到端冒烟**：`tests/e2e/tcp-e2e.sh`（需先 `cargo build --all`；`CARRIER=wss` 换接入方式，`KEEP=1` 保留现场）；`tests/e2e/access-point-e2e.sh` 验「一个端口上协商多种方式 + 同端口 UDP quic + 多会话 + 接入点热重建」（ADR-014/015，约 1 分钟）；`tests/e2e/geo-e2e.sh` 验数据面国家黑白名单（隧道级判定语义、全局与隧道两级合成（全局 deny/allow、交集为空告警、热生效）、拒绝日志与全局归因指标、库缺失/损坏的失败语义）；`tests/e2e/local-e2e.sh` 验本机归属隧道（「服务端自身」：不开客户端即可转发 TCP/UDP、内置行拒删、不可达按客户端同阈值判 `down`）；`tests/e2e/guard-e2e.sh` 验每方向限速（耗时下界 + `frl_bytes_*` 增量）、fail2ban（错 token 封禁后正确客户端也连不上、到期恢复）与单客户端 `allowed_kinds`（建隧道 422、已有隧道数据流被拒）；`tests/e2e/recovery-e2e.sh` 验灾备闭环（运行中备份 → 校验 → 删库 → 恢复 → 原接入码转发，`config export/import` 与无 `--force` 拒绝覆盖）
- **长稳压测**：`FRL_STRESS_CONNS=1200 FRL_STRESS_ROUNDS=8 cargo test -p frl-transport --release stress_soak_short_lived_real_sockets -- --ignored --nocapture`（真实 socket + 短连接多轮；`FRL_STRESS_TRACE=1` 打开 yamux 轨迹；`FRL_STRESS_RELAY=1` 用生产同款 `relay` 压，用来验证半关闭兜底；`FRL_STRESS_TIMEOUT_SECS` 调停滞判定时长）
- **配置模板**：`cp frl.toml.example frl.toml`（服务端）、`cp frlc.toml.example frlc.toml`（客户端）——两份模板都列出对应配置文件的**全部**可用键与默认值
- **配置路径**：`--config` 省略时读**可执行文件所在目录**的默认文件（服务端 `frl.toml`、客户端 `frlc.toml`；客户端另认 `FRLC_CONFIG`）。Windows 服务 / systemd 的工作目录都不是安装目录，只有 exe 目录确定。开发时 exe 在 `target/debug`，所以下面的命令仍显式写 `--config`
- **启动服务端**：`cargo run -p frl -- --config frl.toml server`（省略子命令即 `server`）
- **配置自检**：`cargo run -p frl -- --config frl.toml --check-config`（第一行会打印实际读取的配置文件路径）；客户端同名开关还会把接入码展开成 `地址 → tcp[…] udp[…]` 并掩码 token
- **启动客户端**：`cargo run -p frlc -- --config frlc.toml`（读配置文件，零参数即可；临时调试仍可 `cargo run -p frlc -- --token "frl1://…" --server 1.2.3.4:8024`，命令行来源会**整块**覆盖配置文件里的 `[[server]]`）
- **运维子命令**：`frl client list`、`frl tunnel list|enable|disable`（建客户端与建隧道**只在管理面**，CLI 不提供 `client add` / `tunnel add`：策略闸门与审计只有一条路径）、`frl endpoint list|add|remove|enable|disable|listen|methods|rotate-path`（`rotate-path` 轮换服务器级握手路径）、`frl setting list|set`、`frl admin set-password|clear-password|path`、`frl config export|import`、`frl db backup|restore|check`、`frl stats purge --keep-days N`（日层流量聚合不自动清理，靠它维护）、`frl geoip status|reload`（数据面国家库；库放 `data_dir/geoip/`，服务端按文件变化自动热重载；`frl carrier *` 已随 ADR-015 删除）
- **注册为系统服务**：`frl service install [--start-type auto|manual|disabled]`（Windows 写 SCM、Linux 写 `/etc/systemd/system/frl.service`；已存在时原地更新启动参数，`--start-type` 不写则保持当前启动类型）、`frl service uninstall|start|stop|restart|status`；客户端同名命令，**安装不需要任何连接参数**——`frlc service install [--config <绝对路径>]` 只把 `--config` 写进服务参数，接入码留在配置文件（或它指向的 token 文件）里，安装前会先解析一遍配置，不合法就拒绝安装。Windows 服务日志落 `<exe 目录>/logs/<服务名>.log`
- **内置自测工具**（替代 `nc`，e2e 必用）：`frl echo --listen 127.0.0.1:19000 [--udp]`、`frl bench --addr … --bytes … --conns …`、`frl udp-bench --addr … --count … --sessions …`
- **容器构建**：`docker build -f packaging/Dockerfile -t frl:dev .`（构建阶段固定 `rust:1.94-slim-bookworm` 并带 `--locked`；CI 的 `docker` job 会真构建并起容器校验 `/healthz`，本机无 Docker）
- **管理面 UI 冒烟**：`cd tests/ui && npm ci && npx playwright install --with-deps chromium && npx playwright test`（需先 `cargo build --all`；用例自己拉起 `target/debug/frl`，端口 `FRL_UI_PORT` 可覆盖，默认 18087）
- **CI / 发布**：`.github/workflows/gate.yml` 是可复用门禁（fmt / clippy / ubuntu+windows 双平台 `cargo test` / `rust-version` 的 MSRV `cargo check` / `bash -n` 校验 e2e 脚本），`ci.yml` 在 push / PR 上调用它并加双平台 release 构建（ubuntu + windows；macOS 暂时关闭）、`x86_64-unknown-linux-musl` 静态构建（断言 `statically linked`）与容器镜像冒烟，`release.yml` 打 `v*` 标签时**先过同一门禁**再出 **3 份**压缩包（Linux 两份：`x86_64-unknown-linux-gnu` 动态链接 glibc、`x86_64-unknown-linux-musl` 全静态；外加 `x86_64-pc-windows-msvc`；macOS 暂时关闭）并附 `SHA256SUMS`；musl 目标因 bundled SQLite 与 ring 要编 C 代码，必须装 `musl-tools` 并设 `CC_x86_64_unknown_linux_musl=musl-gcc`（选包与 DNS 差异见 `docs/deployment.md` 第 0 节）；`e2e.yml` 在 PR 上跑最小子集（`tls` 基础转发 + SNI/ACL/健康检查 + UI 冒烟），每日 UTC 18:00 跑全量（4 种常用承载 + 9 个专项场景），也可手动指定承载与并发数；`geoip.yml` 每周抓取并校验 DB-IP Lite（体积、署名文件），提前发现上游变更

> 注意：迁移通过 `sqlx::migrate!` 在**编译期**内嵌，改 `migrations/*.sql` 后必须重新编译才会生效。

## 四、开发与交付约定

### 4.1 架构优先与变更原则

- **三段式边界不可破**（ADR 见 `docs/implementation-plan/01-architecture.md`）：
  1. **管理面**（REST / UI）只读写数据模型，**严禁**进入转发路径，严禁持有会话数据；
  2. **控制面**（Bridge 会话）只传心跳、配置同步、统计与错误码，**严禁**夹带业务字节；
  3. **数据面**每条公网连接在会话上开独立流，流上**零编码透传**，与控制通道彻底解耦。
- **承载与协议解耦**：新增承载只实现「拨号 / 监听 + 双向字节通道」（`Carrier` / `Session`），帧、鉴权、配置同步、流语义不得感知承载。适配层保持薄（目标 ≤ 300 行），优先用现成 crate，不手写协议栈。
- **DB 是唯一真相**：TOML 只允许 `data_dir`、`[admin]`（`bind` / `tls` / `tls_cert` / `tls_key` / `path`）、`[security] allow_insecure` / `allow_plaintext_token`、`[log] level` / `format`；其中 `data_dir`、`admin.bind`、`log.*`、`allow_plaintext_token` 可由 `FRL_*` 环境变量覆盖（见 `config.rs`）。判断标准：**「决定如何到达系统」的键属于 bootstrap 层（`bind`、`tls`、`path`），只能在 TOML；其余一律进 DB**。`data_dir/admin.path` 是 `path = "auto"`（默认值，随机入口前缀）生成的状态文件（像证书、DB 文件），不是第二个配置源。接入点与方式勾选、端口区间、保留端口、策略、限额、日志保留期一律进 DB（UI / CLI 改、热生效）。**禁止**新增第二配置来源或「客户端本地定义映射」。
- **客户端最小输入**：任何需要改客户端配置文件才能生效的设计都视为回归；客户端只接受「一条接入码 + 一组**有序** `--server` 地址」（+ `--log-level`）。地址按优先级作为故障切换候选，平时只用第一个；地址不进接入码（公网 IP / NAT 端口映射只有运维知道），多台独立服务器各持一条码。
- **本机归属隧道**：`clients` 里有一条 `kind='local'` 的内置行（名称 `server-self`，开库时幂等补齐，部分唯一索引保证只有一行）。隧道挂到它名下即表示目标在**服务端本机/本网段**：数据面直连目标（`crates/server/src/tunnel/local.rs`），不经过任何客户端、也没有接入码。这类隧道**不受**客户端侧 `target_allowlist` / `allowed_kinds` 约束（没有客户端配置可依），只受服务端侧策略；内置行拒绝改名/启停/删除/重置接入码/踢下线，`client_count` 与 `config export` 也把它排除在外。
- **协议兼容**：wire 变更（消息字段、错误码、`frl1://` scheme、ALPN `frl/1` 与 `http/1.1`、`/__frl/*` 路径、指标前缀）必须**两端同次修改**，并在变更记录里显式标注。协议未发布也无法豁免此约束——两端版本不一致时排障成本极高。
- **安全默认值只收紧不放宽**：弱化安全的开关只能经 TOML（`allow_insecure`）；`strict` 预设下单客户端策略只能收紧不能放宽（这是 F1 修复过的回归点，勿再破坏）。
- **硬性红线**：业务四个 crate 均 `#![forbid(unsafe_code)]`；`crates/service` 为 `#![deny(unsafe_code)]`，**只允许** Windows 服务入口（`define_windows_service!` 宏展开）一处 `#[allow(unsafe_code)]`，SCM 注册与管理一律走 `windows-service` 的安全封装；不自研加密 / 混淆协议（ADR-009，加密只用 TLS / QUIC 的 AEAD）；SQLite 只用 `sqlite-bundled`，禁止引入 CGO 或系统库依赖。
- **重构与修复并重**：发现技术债导致 Bug 频发，优先内聚性修复；超出范围则登记到 `docs/full-review.md` 的遗留问题清单，不要隐式绕过。

### 4.2 工作流与决策机制

- **同步更新（强约束）**：任何代码或核心逻辑变更，**必须**在同一次任务中同步更新对应的**测试**、**文档**与**变更记录**。改 CLI 参数 / REST 字段 / 设置项时，UI 文案与文档示例同步改。
- **迁移策略：冻结后只增不改**：历史 0001~0014 已合并进 `0001_init.sql`；**从 2026-12-13（S3 引入 `0002_tunnel_max_conns.sql`）起冻结，`0002` 及其后一律只增不改**，`0001` 一个字节都不能动（sqlx 校验 checksum），改 schema 一律新增 `000N_*.sql`。连迁移文件里的注释也不要改。`store::reject_legacy_schema` 用「库里执行过的版本号是否有本二进制不认识的」判定合并前的旧库（那批库里留着 3~14），命中就拒绝启动并给处理方式；正常升级（1 → 2 → …）必须放行。
- **延迟汇总决策**：
  - **常规/低风险问题**（命名、局部实现、常规边界处理）：按项目既有风格或行业最佳实践**直接处理**，在最终汇报里简述。
  - **高风险/阻塞性决策**（协议 wire 变更、迁移策略、模块边界调整、破坏对外命令 / REST 契约、需求歧义）：**暂缓该分支**，先完成无阻塞部分，结束时集中列出「待决策问题」。
- **待决策问题**：给方案、优劣对比与建议，不要只抛问题。

### 4.3 测试规范

- **单元测试随模块内联**：Rust 单元测试需要访问私有项，因此一律放在 crate 内 `#[cfg(test)] mod tests`（服务端集中在 `crates/server/src/store/tests.rs` 等）。这是对「所有测试放 `tests/`」的本地化落地：**集成 / e2e / 压测脚本与产物**才必须放根目录 `tests/`，单元测试留在 crate 内但**不得污染源码目录**——用临时目录建库、结束时删除。
- **零污染原则**：严禁在业务源码目录生成日志、`*.db`、截图或临时文件。手工 e2e 用仓库外临时目录（如 `%TEMP%/frl-e2e-*`）或 `tests/` 下一次性子目录；结束时 `Stop-Process frl, frlc` 并删除目录。
- **端口约定**：管理面测试用 `18xxx`，接入点（ADR-015 后端口属于接入点，方式勾选挂在端点上）用 `18024` 一类的 `18xxx`，隧道公网端口 `100xx` 或自动分配，内网 echo/目标用 `19xxx`。避开生产默认值（管理面 8080、接入点 8024），避免与已运行实例冲突。
- **回归必补**：修 Bug 必须补一条能复现该 Bug 的用例；新增功能必须有用例。当前基线 `cargo test --all` 为 418 passed / 6 ignored，**不得降低**。
- **协议改动必补 proto 层用例**：非法帧长、未知 type、超版本、半包 / 粘包、超大 `ConfigSync`。
- **管理面 UI 冒烟**：放 `tests/ui/`（Playwright，独立 `package.json`），用例自己拉起 `target/debug/frl`、用临时目录建库；改管理面按钮 id / 表单字段名 / REST 字段时同步改用例。CI 的 `ui` job 会跑，本地命令见第三节。
- **e2e 口径**：以 `frl echo` + `frl bench` 校验一致性（例如 4 MB × 4 连接，字节校验一致才算通过），并在变更记录中写下端口、吞吐等实际数字。现成脚本：`tests/e2e/tcp-e2e.sh`（`CARRIER=wss` 可换接入方式，`KEEP=1` 留现场）、`tests/e2e/access-point-e2e.sh`（单端口多方式 + 同端口 UDP quic + 多会话 + 热重建）、`tests/e2e/geo-e2e.sh`（国家黑白名单）、`tests/e2e/local-e2e.sh`（本机归属隧道）、`tests/e2e/guard-e2e.sh`（限速 / fail2ban / 客户端策略）、`tests/e2e/recovery-e2e.sh`（备份恢复 + 配置导入导出），步骤参考 `docs/milestone-acceptance.md`。
- **客户端就绪判定（踩过的坑）**：服务端指标只说明「会话已注册」，配置同步是随后的异步步骤。任何跟数据面动作（`bench` / `udp-bench` / 分流计数）之前，必须同时满足「`frl_clients_online` 达到预期」与「客户端日志出现 `本地隧道表已更新`（`lib/admin.sh` 的 `wait_client_tunnels`）」，否则偶发撞上客户端侧「未知隧道（配置可能尚未同步）」而成 `Broken pipe`。在线数一律用 `frl_clients_online`（按客户端去重），不要用 `frl_sessions_online`——同一客户端会并行持有 tcp 族与 udp 族两条会话。

### 4.4 其他约定

- **短名规范**：服务端二进制 `frl`、客户端 `frlc`（2026-12-13 从 `frl-client` 改名：与 `frl` 成组，且 4 字符远离 Linux `comm` 15 字符截断）；库 `frl.db`、服务端配置 `frl.toml`、客户端配置 `frlc.toml`、systemd 账户 `frl` / `frlc`。新增命名一律用 `frl` 前缀，不要回退到 `ferriline-*`。品牌名 `Ferriline` / `ferriline` 只出现在用户可见文案与图标里。历史文档（`docs/changes/` 旧日期、`docs/milestone-acceptance/`、`docs/full-review.md` 的测试统计）里的 `frl-client` 是当时的记录，不回改。
- **已冻结的协议标识**（改动即断兼容，需双端同步 + 变更记录）：接入码 scheme `frl1://`、ALPN `frl/1`（QUIC 与调试用裸 `tls`）与 `http/1.1`（TCP 接入面的 `wss`/`httpupgrade`）、HTTP 桥探测路径 `/__frl/probe`、会话 cookie `frl_sid`、Prometheus 指标前缀 `frl_`。注：ADR-016 后握手路径是服务器级设置 `bridge_path`（`/ws/<hex>`，随接入码下发），固定路径 `/__frl/bridge` 不再使用（客户端已无兜底：裸 token 调试模式下 `ws` / `wss` / `httpupgrade` 必须显式给 `--path`）；探测路径 `/__frl/probe` 仍未实现。
- **敏感信息**：token 库里只存 SHA-256；接入码等同凭据，日志、文档、截图一律脱敏（示例统一用 `frl1://…` 省略形式，域名用 `ferriline.example.com`）。`frl config export` 产物含 token 哈希，按密钥保管，不入库。
- **依赖引入**：新增 workspace 依赖先确认无 CGO、无 OpenSSL 系统库、`default-features` 收敛；Windows 与 Linux 双平台编译通过才算引入成功。
- **文档与注释**：正文中文，命令与标识符英文小写；命令示例不要写在反引号里再加大写（历史踩坑）。

## 五、三级文档体系与管理规范

### 5.1 层级定义

| 层级 | 路径 | 职责范围 |
| --- | --- | --- |
| **L1 根文档** | `AGENTS.md` | 仓库全局规则、工作流约束与通用规范。 |
| **L2 专项文档** | `docs/<topic>.md` | 跨模块设计、架构说明、全局规范与变更记录；超限时降级为索引 + `docs/<topic>/` 子文档。 |
| **L3 子项目文档** | `crates/<crate>/AGENTS.md` | 特定 crate 的局部约定（如存在，优先遵循局部覆盖规则）。当前未创建，模块级约定暂写在源码 `//!` 头注释里。 |

### 5.2 编写与拆分硬性限制

- **命名规范**：文档文件与目录统一**小写字母 + 中划线**、**用英文名**（如 `docs/milestone-acceptance.md`）。中文标题写在正文 H1 里，文件名不带中文。
- **精简原则**：内容高密度、易读；发现过期或冗余信息主动清理，不保留「历史版本说明」式的僵尸段落。
- **体积红线（触发即拆分）**：单份 Markdown **不得超过 30KB** 且**总行数不得超过 500 行**（`docs/changes/` 例外）。
- **拆分方式**：触及红线时建同名目录存子文档，原文件降级为导航索引（含分册表格与阅读顺序）。
  - *现状*：`docs/implementation-plan.md` + `docs/implementation-plan/`（12 册）、`docs/milestone-acceptance.md` + `docs/milestone-acceptance/`（6 册）均按此方式拆分；新增内容优先追加到对应分册，不要再把大段内容塞回索引文件。

## 六、文档索引

| 文档名称 | 相对路径 | 说明 |
| --- | --- | --- |
| 项目说明（对外） | `README.md` | 定位、快速开始、配置边界、部署与构建入口 |
| 方案与实施计划（索引） | `docs/implementation-plan.md` | 总体设计、ADR、协议、服务端/客户端设计、安全策略、实施与测试策略 |
| 里程碑验收手册（索引） | `docs/milestone-acceptance.md` | M0–M9 每步的可执行验收命令与期望结果 |
| 全面审查报告 | `docs/full-review.md` | 架构一致性、错误路径、竞态、泄漏审查与遗留问题清单（F1–F14） |
| M8 压测结果 | `docs/stress-test-m8.txt` | 压测口径、环境与实测数字 |
| 部署手册（简化版） | `docs/deployment.md` | 单机自托管部署（Linux）：端口清单、systemd / 容器、管理面接入、备份升级回滚、排障对照表 |
| 部署手册（Windows） | `docs/deployment-windows.md` | Windows 服务端 / 客户端：绝对路径陷阱、内置服务注册（`frl service install`，sc.exe 报 1053 的原因）、NSSM 兜底、防火墙、Windows 专属排障 |
| 接入方式对比与选型 | `docs/transport-methods.md` | 六种接入方式（wss / tls / httpupgrade / quic / ws / tcp）的特性、横向对比、场景选型与客户端切换行为 |
| 后续工作清单 | `docs/next-steps.md` | 按 P0–P3 排过序的待办（发布闭环、稳定性、功能路线、明确不做），含证据、成本与验收口径 |
| 变更记录目录 | `docs/changes/` | 每日详细变更记录存放目录 |

> **维护规则**：新增全局专项文档时，**必须**同步登记至上表。

## 七、变更记录规范

- 完成实质性代码修改、重构或配置 / 文档结构变更后，**必须**将详细变更写入 `docs/changes/YYYY-MM-DD.md`（若当天文件已存在，则按时间倒序或分条追加，勿覆盖历史内容）。
- 每条记录至少包含：**改了什么 / 为什么 / 影响面（协议、迁移、兼容性）/ 验证方式与结果**（门禁命令 + e2e 端口与数字）。只写「已优化」没有信息量。
- 变更记录不受体积红线约束。

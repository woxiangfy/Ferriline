# 方案与实施计划 · 非功能指标与工程结构

> 本文件是 [方案与实施计划](../implementation-plan.md)（v4）的分册；正文按章节拆出，并随实现修订回写，与代码不符时以代码为准。

## 9. 非功能指标

| 指标 | 目标 |
| --- | --- |
| 单机在线客户端 | ≥ 500 |
| 单机隧道数 | ≥ 2000 |
| 单机并发转发流 | ≥ 10 000（每方向 8 KiB 转发缓冲时 RSS < 1 GiB） |
| 吞吐（Linux） | 单核 ≥ 500 Mbps；整机 ≥ 2 Gbps（splice） |
| 吞吐（Windows） | 单核 ≥ 300 Mbps（用户态拷贝，无 splice） |
| 建连额外延迟 | 同地域 p99 < 10 ms |
| 接入耗时 | 贴入接入码到映射可用 p95 < 3 s |
| 承载切换 | 端点失败到新端点 Ready p95 < 5 s（ADR-014 后改为：主会话断开到新连接落备用 p95 < 5 s） |
| 映射生效时延 | 写库到监听就绪 < 500 ms（ADR-014 热重建：`PUT /api/endpoints` 返回前已完成 bind） |
| 死会话回收 | 客户端被强杀到会话从注册表消失 ≤ 30 s（QUIC `max_idle_timeout = 20s` + keep-alive 8s；TCP 靠 FIN/RST 立即） |
| 断链恢复 | 客户端重连成功 p95 < 3 s |
| 内存 | 空闲 < 50 MiB；10k 流 < 1 GiB |
| 二进制体积 | 最小构建（仅 `tls`）≤ 15 MiB；全承载 ≤ 32 MiB |

容量要点：内存主项按量级排列——① 转发缓冲（`relay` 每方向 4 KiB 起、大流自适应到 32 KiB，一条数据流两条泵，服务端与客户端各一份）；② 多路复用窗口（yamux 每流 256 KiB 起、按 BDP 自动上调，会话级上限 4 GiB；QUIC 显式 256 KiB/流 + 8 MiB/连接 + 2 MiB 发送窗口，不再沿用 quinn 默认的 1.19 MiB/流与不设限的连接级窗口）；③ 连接日志必须批量落盘。CPU 上不要给空闲连接挂周期性定时器：`relay` 的读侧自唤醒只在 Windows 编译，且静默 2s 才启动、退避到 30s。

---

## 10. 工程结构

```
<仓库根>
├─ Cargo.toml                  # workspace（resolver 3，edition 2024）
├─ rust-toolchain.toml         # stable + rustfmt + clippy
├─ crates/
│  ├─ proto/                   # 帧、消息、错误码、流头、接入码（不依赖 tokio）
│  ├─ transport/               # 承载适配 + 会话
│  │  ├─ src/lib.rs            # 承载错误类型与 `Session` / `AsyncStream` 统一导出（协商在 endpoint.rs）
│  │  ├─ src/tls.rs            # 裸 TCP 与 TLS（含 SPKI pin 校验器）
│  │  ├─ src/ws.rs             # ws / wss
│  │  ├─ src/http.rs           # HTTP/1.1 读头与伪装响应
│  │  ├─ src/httpupgrade.rs
│  │  ├─ src/quic.rs           # quinn 原生多流
│  │  ├─ src/session.rs        # AsyncStream / BoxStream
│  │  ├─ src/yamux_session.rs  # yamux 驱动（惰性建流）
│  │  └─ src/frameio.rs        # 控制帧读写
│  ├─ service/                 # 服务注册与管理（Windows SCM / Linux systemd，两个二进制共用）
│  ├─ server/                  # 二进制 frl（含 src/ui/shell.html 外壳与 admin/ui/ Schema，见 16 册）
│  └─ client/                  # 二进制 frlc（session/{control,data,table}.rs）
├─ migrations/                 # sqlx 迁移（只增不改，编译期内嵌；0001 已冻结）
├─ packaging/                  # Dockerfile、systemd unit、windows-service.ps1
├─ assets/                     # brand/ 图标与字标；ui-vendor/ Budding 产物（编译期嵌入）
├─ tests/                      # 集成 / e2e / 压测脚本与 out/ 产物；tests/ui Playwright 冒烟
└─ docs/                       # L2 文档与 changes/
```

主要依赖（以各 `Cargo.toml` 为准）：`tokio`、`tokio-util`、`yamux`、`tokio-rustls` + `rustls` + `rustls-pemfile`、`tokio-tungstenite`、`quinn`、`x509-parser`、`axum` 0.8、`sqlx`（`runtime-tokio` + `sqlite-bundled` + `derive` + `macros` + `migrate`）、`serde`/`serde_json`、`tracing`/`tracing-subscriber`、`clap` 4、`argon2`、`sha2`、`rand`、`base64`、`rcgen`、`toml`、`thiserror`/`anyhow`、`async-trait`、`futures-io`/`futures-util`、`subtle`（仅 transport 内部用于 pin 比对）。

**承载不按 feature 裁剪**：`transport` 没有 feature 开关，6 种承载全部编译进二进制（release 单二进制约 16 MiB，`lto = "thin"` + `strip`）。原计划的 `carrier-*` feature 未落地——多套 feature 组合会放大构建与测试矩阵，收益不足。

工程约束：
- `#![forbid(unsafe_code)]`（业务四个 crate 全开）；`crates/service` 为 `#![deny(unsafe_code)]`，仅 Windows 服务入口（`define_windows_service!` 宏展开）一处 `#[allow(unsafe_code)]`。
- 服务注册：两个二进制都用 `frl service install` 注册自己（Windows 内置 SCM dispatcher，不再依赖 NSSM；Linux 生成 systemd unit 并调 systemctl）。
- 开发环境：Windows 10/11 为日常开发与首轮验收；Linux 专属行为（splice、ulimit、systemd、fd 上限）通过 WSL2 与容器补验。
- CI：`.github/workflows/gate.yml` 是可复用门禁（fmt / clippy / **ubuntu + windows** 双平台 `cargo test --all --locked` / MSRV `cargo check` / `bash -n` 校验 e2e 脚本），`ci.yml` 在 push / PR 上调用它，另跑双平台 release 构建（ubuntu + windows；macOS 暂时关闭）、`x86_64-unknown-linux-musl` 静态构建（断言 `file` 报 `statically linked`）与容器镜像冒烟（`docker build` + 起容器用 CLI 建 API 令牌后带 Bearer 打 `/v1/healthz`），`release.yml` 在 `v*` 标签时先过同一门禁再出 3 份包——Linux 出 gnu（动态 glibc）与 musl（全静态）两份，Windows 一份（macOS 暂时关闭）——并生成 `SHA256SUMS`；musl 需 `musl-tools` + `CC_x86_64_unknown_linux_musl=musl-gcc`（bundled SQLite 与 ring 要编 C 代码）。选包口径见 `docs/deployment.md` 第 0 节。`geoip.yml` 每周校验 DB-IP Lite 抓取（体积与署名文件）。
- MSRV：`[workspace.package] rust-version = 1.94`（下限来自 `sqlx 0.9.1`），各 crate 用 `rust-version.workspace = true` 继承；CI 用 1.94 toolchain 跑 `cargo check --all --locked`，避免「声明与实际语法脱节」。
- 合并门禁：PR 上跑 `tcp-e2e.sh`（`tls`）、`sni-e2e.sh`、Windows 最小集（`tcp-e2e.sh` + `access-point-e2e.sh`）与管理面 Playwright 冒烟（`tests/ui`）；`e2e.yml` 每日 UTC 18:00 跑全量（tls/wss/httpupgrade/quic 四种承载 + 13 个专项场景各自独立 job，含限速 / fail2ban / 客户端策略、灾备闭环、定时开关、升级演练、IPv6 双栈与命令通道），手动触发可指定承载与并发数。
- 端口约定：管理面 8080；接入点 8024（ADR-015：单端点默认勾 TCP 族 `wss`/`httpupgrade` 与 `quic`，同端口号 TCP+UDP 双 socket；裸 `tls` 与明文方式需显式勾选）；e2e 统一用 18xxx 段。
  ADR-014 把端口归到接入点，ADR-015 进一步把方式勾选挂到端点上（`carriers` 表删除，8025/8026/8027/8028/8029 成为历史值）。
  接入点可增删改且**热生效**（`Bridge::reload`）；改端口会断开该接入点上的会话，故运维顺序是「先加新接入点 → 客户端重连上来 → 再停旧的」。

---

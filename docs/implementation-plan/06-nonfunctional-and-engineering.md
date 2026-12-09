# 方案与实施计划 · 非功能指标与工程结构

> 本文件是 [方案与实施计划](../implementation-plan.md)（v4）的分册，正文按章节原样拆出，内容未改写。

## 9. 非功能指标

| 指标 | 目标 |
| --- | --- |
| 单机在线客户端 | ≥ 500 |
| 单机隧道数 | ≥ 2000 |
| 单机并发转发流 | ≥ 10 000（窗口 64 KiB 时 RSS < 1 GiB） |
| 吞吐（Linux） | 单核 ≥ 500 Mbps；整机 ≥ 2 Gbps（splice） |
| 吞吐（Windows） | 单核 ≥ 300 Mbps（用户态拷贝，无 splice） |
| 建连额外延迟 | 同地域 p99 < 10 ms |
| 接入耗时 | 贴入接入码到映射可用 p95 < 3 s |
| 承载切换 | 端点失败到新端点 Ready p95 < 5 s |
| 映射生效时延 | 写库到监听就绪 < 500 ms |
| 断链恢复 | 客户端重连成功 p95 < 3 s |
| 内存 | 空闲 < 50 MiB；10k 流 < 1 GiB |
| 二进制体积 | 最小构建（仅 `tls`）≤ 15 MiB；全承载 ≤ 32 MiB |

容量要点：流控窗口是内存主项（窗口 × 2 方向 × 流数），默认 64 KiB 并按场景可调；连接日志必须批量落盘。

---

## 10. 工程结构

```
<仓库根>
├─ Cargo.toml                  # workspace（resolver 3，edition 2024）
├─ rust-toolchain.toml         # stable + rustfmt + clippy
├─ crates/
│  ├─ proto/                   # 帧、消息、错误码、流头、接入码（不依赖 tokio）
│  ├─ transport/               # 承载适配 + 会话
│  │  ├─ src/lib.rs            # Carrier / Session trait
│  │  ├─ src/tls.rs            # 裸 TCP 与 TLS（含 SPKI pin 校验器）
│  │  ├─ src/ws.rs             # ws / wss
│  │  ├─ src/http.rs           # HTTP/1.1 读头与伪装响应
│  │  ├─ src/httpupgrade.rs
│  │  ├─ src/quic.rs           # quinn 原生多流
│  │  ├─ src/session.rs        # AsyncStream / BoxStream
│  │  ├─ src/yamux_session.rs  # yamux 驱动（惰性建流）
│  │  └─ src/frameio.rs        # 控制帧读写
│  ├─ server/                  # 二进制 frl（含 src/ui/index.html 内嵌管理页）
│  └─ client/                  # 二进制 frl-client（session/{control,data,table}.rs）
├─ migrations/                 # sqlx 迁移（0001~0004，编译期内嵌）
├─ packaging/                  # Dockerfile、systemd unit、windows-service.ps1
├─ assets/brand/               # 图标 / 字标（UI 与打包共用）
├─ tests/                      # 集成 / e2e / 压测脚本与 out/ 产物
└─ docs/                       # L2 文档与 changes/
```

主要依赖（以各 `Cargo.toml` 为准）：`tokio`、`tokio-util`、`yamux`、`tokio-rustls` + `rustls` + `rustls-pemfile`、`tokio-tungstenite`、`quinn`、`x509-parser`、`axum` 0.8、`sqlx`（`runtime-tokio` + `sqlite-bundled` + `derive` + `macros` + `migrate`）、`serde`/`serde_json`、`tracing`/`tracing-subscriber`、`clap` 4、`argon2`、`sha2`、`rand`、`base64`、`rcgen`、`toml`、`thiserror`/`anyhow`、`async-trait`、`futures-io`/`futures-util`、`subtle`（仅 transport 内部用于 pin 比对）。

**承载不按 feature 裁剪**：`transport` 没有 feature 开关，6 种承载全部编译进二进制（release 单二进制 12.6 MiB，`lto = "thin"` + `strip`）。原计划的 `carrier-*` feature 未落地——多套 feature 组合会放大构建与测试矩阵，收益不足。

工程约束：
- `#![forbid(unsafe_code)]`（四个 crate 全开）。
- 开发环境：Windows 10/11 为日常开发与首轮验收；Linux 专属行为（splice、ulimit、systemd、fd 上限）通过 WSL2 与容器补验。
- CI：目标为 `fmt --check`、`clippy -D warnings`、`test`、三平台构建 + Windows 真实 e2e 冒烟；当前只有本地手工门禁，仓库内暂无 CI 配置。
- 合并门禁：`tests/e2e/` 冒烟（`tls` 全链路 + 任一其他承载）。
- 端口约定：管理面 8080；承载 8024（tls）/ 8025（tcp）/ 8026（wss）/ 8027（quic）/ 8028（httpupgrade）/ 8029（ws）；e2e 统一用 18xxx 段。

---

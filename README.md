# Ferriline（渡线）

Rust 实现的反向代理 / 端口映射系统。客户端主动出网连服务端，一条长连接多路复用，
服务端集中定义「公网端口 → 客户端 → 内网目标」的映射。

- **零配置客户端**：客户端只吃一条接入码（`frl1://…`），其余配置全部由服务端下发。
- **一条连接多流**：yamux 多路复用，万级并发只需一条长连接（KCP 语义之外的纯 TCP/UDP 映射）。
- **六种承载**：`tls` / `wss` / `httpupgrade` / `quic` 默认启用，`tcp` / `ws` 明文承载默认关闭、需显式开启。
- **只做端口映射**：TCP / UDP，不做 HTTP 域名代理、SOCKS5、P2P、文件服务。
- **单二进制**：服务端 `frl` 内含管理面 UI、自签证书、echo/bench 自测工具；客户端 `frl-client`。

## 快速开始

### 1. 准备服务端

```bash
# 最小配置：只允许这四项，其余全在 DB 里
cat > frl.toml <<'EOF'
data_dir = "./data"

[admin]
bind = "127.0.0.1:8080"

[security]
allow_insecure = false
allow_plaintext_token = false

[log]
level = "info"
EOF

# 设置管理面口令（首次必须执行，否则无法登录 UI）
./frl --config frl.toml admin set-password

# 启动服务端；首次启动会在 data/tls 下生成自签证书
./frl --config frl.toml server
```

管理面：<http://127.0.0.1:8080>（默认只监听 loopback，不启用 TLS）。
默认两个**接入点**（ADR-014：端口归接入点，不归承载）：

- `0.0.0.0:8024/tcp` — tcp 族，`tls` / `wss` / `httpupgrade` 默认启用（`ws` / `tcp` 需显式开启），同一端口按握手内容协商
- `0.0.0.0:8027/udp` — udp 族，只有 `quic`

### 2. 建客户端，拿接入码

```bash
./frl --config frl.toml client add --name laptop
# 输出一条 frl1://… 接入码，只展示一次，请立刻保存
```

也可以在 UI 里「客户端 → 新建 → 复制接入码」。

### 3. 建端口映射

```bash
# 把内网 127.0.0.1:22 暴露到服务端 10000 端口（--port 省略则自动分配）
./frl --config frl.toml tunnel add --client laptop --name ssh --kind tcp --target 127.0.0.1:22
```

### 4. 在目标机器上跑客户端

```bash
./frl-client --token "frl1://…"
# 或从文件/环境变量读取，避免进 shell history
./frl-client --token-file ./token.txt
export FRL_TOKEN="frl1://…" && ./frl-client
```

隧道状态从 `stopped` 变为 `running` 后，访问 `服务端IP:10000` 即等于访问客户端的 `127.0.0.1:22`。

## 配置边界

| 位置 | 能放什么 |
| --- | --- |
| `frl.toml` | 仅 `data_dir`、`[admin] bind`、`[security] allow_insecure` / `allow_plaintext_token`、`[log] level` / `format` |
| SQLite（`data/frl.db`） | 承载、端口区间、保留端口、策略、限额、日志保留期等一切可热改的配置 |

配置文件多写一个键会直接启动失败（`deny_unknown_fields`）——DB 是唯一真相，避免第二配置来源。

数据库每日自动 `VACUUM INTO` 备份到 `data/backups/`，保留最近 7 份；启动时做
`PRAGMA integrity_check`，损坏则拒绝启动。手工迁移用 `frl config export|import`。

## 部署

生产部署（端口清单、systemd、反代、容器、升级回滚、排障）见
**[部署手册（简化版）](docs/deployment.md)**；Windows 上的服务端与客户端见
**[Windows 部署](docs/deployment-windows.md)**（服务注册需 NSSM，`sc.exe` 会报 1053）。`packaging/` 下提供：

- `frl.service` / `frl-client.service`：systemd unit（账户 `frl` / `frl-client`）。
- `Dockerfile`：多阶段构建，运行镜像只含二进制与配置。
- `windows-service.ps1`：以 NSSM 包装注册为 Windows 服务（stdout 重定向 + 轮转，停止走 Ctrl-C）。

```bash
# Linux
sudo install -m755 frl /usr/local/bin/frl
sudo cp packaging/frl.service /etc/systemd/system/
sudo systemctl enable --now frl

# 容器
docker build -f packaging/Dockerfile -t frl:0.1.0 .
```

## 从源码构建

要求 Rust 1.85+（`rust-toolchain.toml` 已锁定 stable + rustfmt + clippy）。

```bash
cargo build --release --all      # target/release/frl、target/release/frl-client
cargo test --all                 # 单测
tests/e2e/tcp-e2e.sh             # 端到端（需先构建；CARRIER=wss 换承载）
```

CI 见 `.github/workflows/ci.yml`（fmt / clippy / test + 三平台构建），
打 `v*` 标签触发 `.github/workflows/release.yml` 产出 Linux / Windows / macOS 压缩包。

## 仓库结构

| 路径 | 说明 |
| --- | --- |
| `crates/proto` | 帧编解码、消息与错误码、流头、接入码（不依赖 tokio） |
| `crates/transport` | 六种承载 + yamux / QUIC 多流会话 |
| `crates/server` | 服务端 `frl`：控制面、数据面、管理面、存储 |
| `crates/client` | 客户端 `frl-client` |
| `migrations/` | sqlx 迁移，编译期内嵌，只增不改 |
| `packaging/` | systemd / Dockerfile / Windows 服务脚本 |
| `docs/` | 设计、验收、审查与变更记录 |
| `tests/` | 集成 / e2e / 压测脚本 |

## 文档

- [方案与实施计划](docs/implementation-plan.md)：架构、协议、服务端/客户端设计、安全策略
- [里程碑验收手册](docs/milestone-acceptance.md)：M0–M9 可执行验收命令
- [全面审查报告](docs/full-review.md)：架构一致性、错误路径、遗留问题清单
- [变更记录](docs/changes/)：每轮改动的「改了什么 / 为什么 / 影响面」

## 状态

`0.1.0`，M0–M9 已完成。已知问题：高并发重复压测后个别连接可能停在转发阶段
（见 [M8 压测结果](docs/stress-test-m8.txt)），3000 并发单轮稳定通过。

## 许可证

[MIT](LICENSE)

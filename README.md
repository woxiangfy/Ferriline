# Ferriline（渡线）

Rust 实现的反向代理 / 端口映射系统。客户端主动出网连服务端，一条长连接多路复用，
服务端集中定义「公网端口 → 客户端 → 内网目标」的映射。

- **零配置客户端**：客户端只吃一条接入码（`frl1://…`），其余配置全部由服务端下发。
- **一条连接多流**：yamux 多路复用，万级并发只需一条长连接。
- **六种接入方式**：`tls` / `wss` / `httpupgrade` / `quic` 默认勾选，`tcp` / `ws` 明文默认关闭、需显式勾选；同一端口按握手内容协商。
- **TCP / UDP / SNI**：普通端口映射之外，`sni` 隧道可在同一个 443 上按域名分流；只读 ClientHello，不终结 TLS（证书与密钥仍在客户端）。不做 HTTP 域名代理、SOCKS5、P2P、文件服务。
- **能上生产的细节**：隧道级来源 ACL、每方向限速、目标健康检查、配置快照与回滚；管理面可选自签 TLS 与随机入口路径。
- **单二进制**：服务端 `frl` 内含管理面 UI、自签证书、echo/bench 自测工具；客户端 `frl-client`。

## 快速开始

### 1. 准备服务端

```bash
# 完整的配置模板：列出 frl.toml 的全部可用键与默认值（其余配置全在 DB 里）
# 默认读「可执行文件所在目录」的 frl.toml，下面的显式 --config 只是把路径写死
cp frl.toml.example frl.toml

# 设置管理面口令（首次必须执行，否则无法登录 UI）
./frl --config frl.toml admin set-password

# 启动服务端；首次启动会在 data/tls 下生成自签证书
./frl --config frl.toml server
```

管理面默认只监听 loopback、不启用 TLS。入口默认 `[admin] path = "auto"`：首启生成 22 字符
随机前缀，**全部路由**（含 `/healthz`、`/metrics`）都在前缀下。具体 URL 看启动日志的 `entry=`，
或随时 `frl admin path` 取回；确实要根路径就显式写 `path = "/"`。要 HTTPS 用 `[admin] tls = true`。
默认一个**接入点** `default`（ADR-015：端口归接入点，方式勾选挂在端点上）：

- `0.0.0.0:8024` — 同一端口号同时监听 TCP 与 UDP；TCP 面默认勾选 `tls` / `wss` / `httpupgrade`（`ws` / `tcp` 需显式勾选），UDP 面只有 `quic`

### 2. 建客户端，拿接入码

打开管理面（`frl admin path` 可取入口路径），在「客户端 → 新建」里创建；接入码只显示一次，请立刻保存。

登记与发码只在管理面完成——安全策略闸门与审计都在那里，CLI 不再提供 `client add`。
脚本化开通走管理面 REST（`POST /api/clients`，需登录会话 + CSRF 头），
最小可参考实现见 [tests/e2e/lib/admin.sh](tests/e2e/lib/admin.sh)。

### 3. 建端口映射

在管理面「隧道 → 新建」里选客户端、填内网目标即可；公网端口留空会自动分配。
建隧道同样只走管理面（CLI 只保留 `tunnel list|enable|disable`），策略不允许的类型会直接 422，不会落库。

### 4. 在目标机器上跑客户端

```bash
./frl-client --token "frl1://…" --server 1.2.3.4:8024
# 或从文件/环境变量读取，避免进 shell history
./frl-client --token-file ./token.txt --server 1.2.3.4:8024
export FRL_TOKEN="frl1://…" && ./frl-client --server 1.2.3.4:8024
```

`--server` 必须给：接入码只含 token/pin/路径/方式，不含地址（公网 IP 与 NAT 端口映射由部署者决定）。同一服务器的多个入口可用逗号分隔，如 `--server 1.2.3.4:8024,8025`，客户端按顺序作为故障切换候选：平时只用第一个，故障或不稳定才切下一个。

隧道状态从 `stopped` 变为 `running` 后，访问 `服务端IP:10000` 即等于访问客户端的 `127.0.0.1:22`。

## 配置边界

| 位置 | 能放什么 |
| --- | --- |
| `frl.toml` | 仅 `data_dir`、`[admin] bind/tls/tls_cert/tls_key/path`、`[security] allow_insecure` / `allow_plaintext_token`、`[log] level` / `format` |
| SQLite（`data/frl.db`） | 接入点与方式勾选、端口区间、保留端口、策略、限额、日志保留期、数据面选路等一切可热改的配置 |

配置文件多写一个键会直接启动失败（`deny_unknown_fields`）——DB 是唯一真相，避免第二配置来源。
全部可用键与默认值见仓库根 [frl.toml.example](frl.toml.example)，`cp` 成 `frl.toml` 后按需改。
容器场景可用 `FRL_DATA_DIR`、`FRL_ADMIN_BIND`、`FRL_LOG_LEVEL`、`FRL_LOG_FORMAT`、
`FRL_ALLOW_PLAINTEXT_TOKEN` 覆盖对应项。

数据库每日自动 `VACUUM INTO` 备份到 `data/backups/`，保留最近 7 份；启动时做
`PRAGMA integrity_check`，损坏则拒绝启动。手工备份 / 恢复 / 校验用 `frl db backup|restore|check`，
跨机迁移用 `frl config export|import`。

## 部署

生产部署（端口清单、systemd、反代、容器、升级回滚、排障）见
**[部署手册（简化版）](docs/deployment.md)**；Windows 上的服务端与客户端见
**[Windows 部署](docs/deployment-windows.md)**。两个二进制都能把自己注册成系统服务
（Windows SCM / Linux systemd，`frl service install`），Windows 不再必须依赖 NSSM。`packaging/` 下提供：

- `frl.service` / `frl-client.service`：systemd unit 模板（账户 `frl` / `frl-client`）。
- `Dockerfile`：多阶段构建，运行镜像只含二进制与配置。
- `windows-service.ps1`：NSSM 兜底方案（内置注册不适用时用，stdout 重定向 + 轮转，停止走 Ctrl-C）。

```bash
# Linux
sudo install -m755 frl /usr/local/bin/frl
sudo frl --config /etc/frl/frl.toml service install   # 写 unit + daemon-reload + enable
sudo systemctl start frl

# 容器
docker build -f packaging/Dockerfile -t frl:0.1.0 .
```

## 从源码构建

要求 Rust 1.94+（`rust-toolchain.toml` 已锁定 stable + rustfmt + clippy；1.94 是 `sqlx 0.9` 声明的最低版本）。

```bash
cargo build --release --all      # target/release/frl、target/release/frl-client
cargo test --all                 # 单测
tests/e2e/tcp-e2e.sh             # 端到端（需先构建；CARRIER=wss 换接入方式）
(cd tests/ui && npm ci && npx playwright install --with-deps chromium && npx playwright test)  # 管理面 UI 冒烟
```

CI 见 `.github/workflows/gate.yml`（可复用门禁：fmt / clippy / ubuntu+windows 测试 / MSRV / e2e 脚本语法），
`ci.yml` 在 push / PR 上调用它，另加三平台构建与容器镜像 `/healthz` 冒烟；`e2e.yml` 在 PR 上跑最小子集
（`tls` 转发 + SNI/ACL + UI 冒烟），每日 UTC 18:00 跑全量（4 种承载 + 9 个专项脚本），也可手动指定承载。
`geoip.yml` 每周抓取并校验 DB-IP Lite，提前发现上游变更。
打 `v*` 标签触发 `.github/workflows/release.yml`（先过同一门禁）产出 Linux / Windows / macOS 压缩包与 `SHA256SUMS`。

## 仓库结构

| 路径 | 说明 |
| --- | --- |
| `crates/proto` | 帧编解码、消息与错误码、流头、接入码（不依赖 tokio） |
| `crates/transport` | 六种承载 + yamux / QUIC 多流会话 |
| `crates/service` | 服务注册与管理（Windows SCM / Linux systemd），两个二进制共用 |
| `crates/server` | 服务端 `frl`：控制面、数据面、管理面、存储 |
| `crates/client` | 客户端 `frl-client` |
| `migrations/` | sqlx 迁移，编译期内嵌；未发版前只有单一 `0001_init.sql` |
| `packaging/` | systemd unit 模板 / Dockerfile / NSSM 兜底脚本 |
| `docs/` | 设计、验收、审查与变更记录 |
| `tests/` | 集成 / e2e / 压测脚本；`tests/ui` 是管理面 Playwright 冒烟 |

## 文档

- [方案与实施计划](docs/implementation-plan.md)：架构、协议、服务端/客户端设计、安全策略
- [里程碑验收手册](docs/milestone-acceptance.md)：M0–M9 可执行验收命令
- [全面审查报告](docs/full-review.md)：架构一致性、错误路径、遗留问题清单
- [变更记录](docs/changes/)：每轮改动的「改了什么 / 为什么 / 影响面」

## 状态

`0.1.0`（未对外发布），M0–M9 已完成并通过验收。F6（高并发偶发停滞）已修复：
driver 阻塞交接 + `relay` 半关闭兜底 + 连接看门狗，重复压测不再出现无法收场的停顿
（见 [全面审查报告](docs/full-review.md) §9.1）。下一步是 0.2：第二梯队 A/B 待做，C/D/E 已落地。

## 许可证

[MIT](LICENSE)

# Ferriline（渡线）

Rust 实现的反向代理 / 端口映射系统。客户端主动出网连服务端，一条长连接多路复用，
服务端集中定义「公网端口 → 客户端 → 内网目标」的映射。

- **零配置客户端**：客户端只吃一条接入码（`frl1://…`），其余配置全部由服务端下发。
- **一条连接多流**：yamux 多路复用，万级并发只需一条长连接。
- **六种接入方式**：`wss` / `httpupgrade` / `quic` 默认勾选；裸 `tls`（调试用，不进接入码）与明文 `ws` / `tcp` 需显式勾选；同一端口按握手内容协商。
- **TCP / UDP / SNI**：普通端口映射之外，`sni` 隧道可在同一个 443 上按域名分流；只读 ClientHello，不终结 TLS（证书与密钥仍在客户端）。不做 HTTP 域名代理、SOCKS5、P2P、文件服务。
- **能上生产的细节**：隧道级来源 ACL、每方向限速、目标健康检查、配置快照与回滚；管理面可选自签 TLS 与随机入口路径；命令通道（默认关，仅加密会话 + 能力协商，`@restart` / `@reboot` 快捷命令）。
- **单二进制**：服务端 `frl` 内含管理面 UI、自签证书、echo/bench 自测工具；客户端 `frlc`。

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
随机前缀，**全部路由**都在前缀下：Web 管理端（`/`、`/ui/*`、`/api/*`）与对外接口 `<前缀>/v1/*`。
旧的免鉴权 `/healthz`、`/readyz`、`/metrics` 已移除，改为 `<前缀>/v1/healthz|readyz|metrics` 且只认 Bearer API 令牌（见下文「对外接口」）。具体 URL 看启动日志的 `entry=`，
或随时 `frl admin path` 取回；确实要根路径就显式写 `path = "/"`。要 HTTPS 用 `[admin] tls = true`。
默认一个**接入点** `default`（ADR-015：端口归接入点，方式勾选挂在端点上）：

- `0.0.0.0:8024` — 同一端口号同时监听 TCP 与 UDP；TCP 面默认勾选 `wss` / `httpupgrade`（裸 `tls` 与明文 `ws` / `tcp` 需显式勾选），UDP 面只有 `quic`。接入点监听改成 `[::]:8024` 即可同时接受 IPv4 / IPv6（双栈）；隧道公网端口默认 `[::]` 双栈（系统无 IPv6 自动回退 `0.0.0.0`）

### 2. 建客户端，拿接入码

打开管理面（`frl admin path` 可取入口路径），在「客户端 → 新建」里创建；接入码只显示一次，请立刻保存。

登记与发码只在管理面完成——安全策略闸门与审计都在那里，CLI 不再提供 `client add`。
脚本化开通走管理面 REST（`POST /api/clients`，需登录会话 + CSRF 头），
最小可参考实现见 [tests/e2e/lib/admin.sh](tests/e2e/lib/admin.sh)。

### 3. 建端口映射

在管理面「隧道 → 新建」里选客户端、填内网目标即可；公网端口留空会自动分配。
建隧道同样只走管理面（CLI 只保留 `tunnel list|enable|disable`），策略不允许的类型会直接 422，不会落库。

### 4. 在目标机器上跑客户端

客户端读 `frlc.toml`（默认与 `frlc` 可执行文件同目录，模板见 [frlc.toml.example](frlc.toml.example)）：
把接入码与地址写进配置后，`./frlc` 一条命令即可启动，`./frlc service install` 也不需要任何参数。

```toml
# frlc.toml —— 一台服务器一个 [[server]]，多台就写多个块
[[server]]
name = "home-nas"
token_file = "/etc/frlc/home-nas.token"     # 推荐：凭据单独 0600 文件
addresses = ["203.0.113.5:8024", "198.51.100.7:8443"]   # 有序故障切换候选
#sessions = 1                              # 每传输族并行会话数（1..=16，默认 1；实际取服务端上限）

[commands]                                  # 命令通道（默认关；服务端需同时开启 settings.commands_enabled）
enabled = false
max_timeout_ms = 300000
allow = []                                  # argv[0] 白名单（空 = 不限制；内置 @restart/@reboot 不受限）
```

```bash
./frlc --check-config        # 自检：打印读取的配置文件与展开后的承载，不建连
./frlc                       # 零参数启动
./frlc service install       # 注册为系统服务（服务参数只留 --config）
```

临时排查仍可用命令行（**整块**覆盖配置文件里的服务器）：

```bash
./frlc --token "frl1://…" --server 1.2.3.4:8024
./frlc --token-file ./token.txt --server 1.2.3.4:8024
export FRL_TOKEN="frl1://…" && ./frlc --server 1.2.3.4:8024
```

地址必须给：接入码只含 token/pin/路径/方式，不含地址（公网 IP 与 NAT 端口映射由部署者决定）。同一服务器的多个入口按顺序作为故障切换候选：平时只用第一个，故障或不稳定才切下一个。命令行写法是 `--server 1.2.3.4:8024,8025`（只写端口复用前一个 host），配置文件里则拆成 `addresses` 的多个元素。

隧道状态从 `stopped` 变为 `running` 后，访问 `服务端IP:10000` 即等于访问客户端的 `127.0.0.1:22`。

## 对外接口（API 令牌）

脚本与监控不要模拟浏览器登录：在管理面「API 令牌」页（或本机 CLI `frl api-token create|list|revoke`）
创建令牌，用于 `<入口前缀>/v1/*` 对外接口，只认 `Authorization: Bearer frl_api_...`，与管理端 Cookie 会话
**完全独立**（互不接受对方凭据，路径也不混用）。全部接口只用 `GET`（读）与 `POST`（修改/动作），scope 按实体分类、严格独立不隐含：
`health:read`（`GET /v1/healthz`、`GET /v1/readyz`）、`metrics:read`（`GET /v1/metrics`）、
`tunnels:read`（`GET /v1/tunnels`、`GET /v1/tunnels/{id}`、`GET /v1/tunnels/{id}/acl`）、
`tunnels:write`（`POST /v1/tunnels/{id}/enable|disable|acl`）、`logs:read`（`GET /v1/logs/connections`）、
`audit:read`（`GET /v1/audit`）、`security:read`（`GET /v1/security/countries`）、
`security:write`（`POST /v1/security/countries`）；默认有效期 90 天，可显式选长期有效。令牌只存
SHA-256 哈希、明文只在创建时显示一次；吊销立即生效。Bearer 按明文传输（不强制 HTTPS），公网部署
请自行评估链路风险。设计见 [docs/implementation-plan/20-api-token.md](docs/implementation-plan/20-api-token.md)。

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
跨机迁移用 `frl config export|import`；隧道定时开关规则用 `frl schedule list|add|set|rm|run|pause|resume`（与管理面共用同一份 store 校验）。

## 部署

生产部署（端口清单、systemd、反代、容器、升级回滚、排障）见
**[部署手册（简化版）](docs/deployment.md)**；Windows 上的服务端与客户端见
**[Windows 部署](docs/deployment-windows.md)**。两个二进制都能把自己注册成系统服务
（Windows SCM / Linux systemd，`frl service install`），Windows 不再必须依赖 NSSM。`packaging/` 下提供：

- `frl.service` / `frlc.service`：systemd unit 模板（账户 `frl` / `frlc`）。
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
cargo build --release --all      # target/release/frl、target/release/frlc
cargo test --all                 # 单测
tests/e2e/tcp-e2e.sh             # 端到端（需先构建；CARRIER=wss 换接入方式）
(cd tests/ui && npm ci && npx playwright install --with-deps chromium && npx playwright test)  # 管理面 UI 冒烟
```

CI 见 `.github/workflows/gate.yml`（可复用门禁：fmt / clippy / ubuntu+windows 测试 / MSRV / e2e 脚本语法），
`ci.yml` 在 push / PR 上调用它，另加双平台构建（ubuntu + windows；macOS 暂时关闭）与容器镜像 `<前缀>/v1/healthz`（Bearer）冒烟；`e2e.yml` 在 PR 上跑最小子集
（`tls` 转发 + SNI/ACL + Windows 最小集 + UI 冒烟），每日 UTC 18:00 跑全量（4 种承载 + 12 个专项脚本），也可手动指定承载。
`geoip.yml` 每周抓取并校验 DB-IP Lite，提前发现上游变更。
打 `v*` 标签触发 `.github/workflows/release.yml`（先过同一门禁）产出 3 份压缩包与 `SHA256SUMS`：
Linux 两份——`x86_64-unknown-linux-gnu`（动态链接 glibc，性能最好，要求目标机 glibc 不低于构建机）
与 `x86_64-unknown-linux-musl`（全静态，CentOS 7 / Ubuntu 20.04 这类老发行版直接能跑）；
另有 `x86_64-pc-windows-msvc`（macOS 构建暂时关闭，恢复时把 `macos-latest` 加回 workflow 即可）。选哪个见
[`docs/deployment.md`](docs/deployment.md)。

## 仓库结构

| 路径 | 说明 |
| --- | --- |
| `crates/proto` | 帧编解码、消息与错误码、流头、接入码（不依赖 tokio） |
| `crates/transport` | 六种承载 + yamux / QUIC 多流会话 |
| `crates/service` | 服务注册与管理（Windows SCM / Linux systemd），两个二进制共用 |
| `crates/server` | 服务端 `frl`：控制面、数据面、管理面、存储 |
| `crates/client` | 客户端 `frlc` |
| `migrations/` | sqlx 迁移，编译期内嵌；`0001_init.sql` 已冻结，后续只增不改 |
| `packaging/` | systemd unit 模板 / Dockerfile / NSSM 兜底脚本 |
| `docs/` | 设计、验收、审查与变更记录 |
| `tests/` | 集成 / e2e / 压测脚本；`tests/ui` 是管理面 Playwright 冒烟 |

## 文档

- [方案与实施计划](docs/implementation-plan.md)：架构、协议、服务端/客户端设计、安全策略
- [里程碑验收手册](docs/milestone-acceptance.md)：M0–M9 可执行验收命令
- [审查与遗留清单](docs/full-review.md)：未关闭的遗留问题、待决策项与回归要点
- [变更记录](docs/changes/)：每轮改动的「改了什么 / 为什么 / 影响面」
- [更新日志](CHANGELOG.md)：按版本汇总的对外变更与升级提示
- [发布清单](docs/release-checklist.md) 与 [Linux 验收记录](docs/linux-acceptance.md)：发版检查、产物校验与 CI 证据

## 状态

当前版本 `0.1.26`（2027-01-01）：M0–M9 已完成并通过验收，`0.1.x` 已发布三平台发行包
（Linux gnu / musl + Windows）。管理面为 Schema 驱动 SDUI（经典单文件页已移除，现十一页，
含流量统计与自适应单位）；已支持 TCP / UDP / SNI / 域名隧道、IPv6 双栈监听、定时开关、
来源 IP 与国家黑白名单、拒绝连接日志（三通道有界队列与全路径丢弃指标）、配置快照与回滚、
客户端策略与多方式接入点，客户端多会话（`[[server]].sessions`，配合服务端
`data_plane = round_robin` 叠加吞吐）、Bearer API 令牌保护的 `/v1/*` 对外运维接口，以及命令通道
（默认关，需两端开启，仅加密会话 + `command.v1` 协商，详见 [14-command-channel.md](docs/implementation-plan/14-command-channel.md)）。

后续排期见 [后续工作清单](docs/next-steps.md)，逐日改动见 [docs/changes/](docs/changes/)。

## 许可证

[MIT](LICENSE)

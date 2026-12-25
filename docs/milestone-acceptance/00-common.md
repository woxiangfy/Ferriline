# 里程碑验收手册 · 通用门禁与端到端环境

> 本文件是 [里程碑验收手册](../milestone-acceptance.md) 的分册；正文按章节拆出，并随 CLI / REST 变更同步更新。

# Ferriline 里程碑验收手册

> 用途：每个里程碑完成后按本手册复跑一遍，便于后期复查与回归。
> 所有命令在 Windows PowerShell 7 下执行；Linux 补充项单独标注。
> 记录「怎么验、期望看到什么」，设计取舍与偏差以 `docs/implementation-plan.md` 为准。

---

## 0. 通用门禁

每次改动后必须全绿，缺一不可：

```powershell
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings   # 必须零告警
cargo test --all                            # 单元 + 集成
cargo build --all                           # 产物：target/debug/frl.exe、frlc.exe
```

当前测试基线（Windows，2026-12-25）：frl 369 + frlc 50 + frl-proto 64 + frl-service 14 +
frl-transport 46（另有 6 个 `#[ignore]` 压测 / 排查用例），合计 543 通过 / 6 ignored；
Linux 侧另有 Unix 专属用例，计数以 CI 为准。另加各里程碑的 e2e 脚本。
测试数变化时同步更新这一行。

### 0.1 端到端环境模板

所有 e2e 都用同一套临时目录，避免污染工作区：

```powershell
$Root = Join-Path $env:TEMP 'frl-e2e'
New-Item -ItemType Directory -Path "$Root\data" -Force | Out-Null
@"
data_dir = "$(($Root -replace '\\','/'))/data"
[admin]
bind = "127.0.0.1:18080"
# 验收固定根路径：下面所有 Invoke-RestMethod 都按根拼，不带随机前缀
path = "/"
[security]
allow_plaintext_token = false
[log]
level = "info"
"@ | Set-Content "$Root\frl.toml" -Encoding utf8
```

约定（e2e 固定端口，避免与真实服务冲突）：

| 用途 | 端口 |
| --- | --- |
| 管理面 | 127.0.0.1:18080 |
| 接入点（默认 `default`） | 127.0.0.1:18024（同端口号 TCP/UDP 可共存） |
| 内置 echo | 19001 / 19002 / 19003 |
| 隧道公网端口 | 10001 起 |

> 接入点是 DB 配置，用 `frl endpoint methods|listen` 改库即可；服务端未启动时首启直接读取，
> 已在运行则调一次 `POST /api/endpoints/reload`（或管理面「重载监听」）热生效，**不需要重启**。

### 0.2 常用命令速查

```powershell
$frl = (Resolve-Path '.\target\debug\frl.exe').Path
$client = (Resolve-Path '.\target\debug\frlc.exe').Path

& $frl --config $Root\frl.toml endpoint methods 1 tls           # 默认接入点只留 tls
& $frl --config $Root\frl.toml endpoint listen 1 127.0.0.1:18024
# 建客户端与建隧道只在管理面（CLI 已不提供 client add / tunnel add）：
#   POST /api/clients  → 返回 invite（只显示一次）
#   POST /api/tunnels  → client_name/name/kind/target_host/target_port，public_port 省略即自动分配
# 脚本化参考 tests/e2e/lib/admin.sh；服务端已在运行时也直接可用。

Start-Process $frl -ArgumentList @('--config', "$Root\frl.toml", 'echo', '--listen', '127.0.0.1:19001')
Start-Process $frl -ArgumentList @('--config', "$Root\frl.toml", 'server')
# $invite 由管理面 POST /api/clients 的响应取得，再交给客户端
Start-Process $client -ArgumentList @('--token', $invite, '--server', '127.0.0.1:18024')

& $frl --config $Root\frl.toml bench --addr 127.0.0.1:10001 --bytes 1048576 --conns 4
```

管理面（仅 loopback；除登录与对外 `/v1/*` 外均需会话，写操作另带 `X-CSRF-Token`，登录方式见 `tests/e2e/lib/admin.sh`）：

```powershell
# 假定 $session 为 POST /api/auth/login 后的 WebSession
Invoke-RestMethod http://127.0.0.1:18080/api/overview -WebSession $session
Invoke-RestMethod http://127.0.0.1:18080/api/clients -WebSession $session
Invoke-RestMethod http://127.0.0.1:18080/api/tunnels -WebSession $session
Invoke-RestMethod http://127.0.0.1:18080/api/tunnels/1/stats -WebSession $session
Invoke-RestMethod 'http://127.0.0.1:18080/api/logs/connections?limit=20' -WebSession $session
Invoke-RestMethod http://127.0.0.1:18080/api/metrics -WebSession $session   # JSON；Prometheus 文本走 /v1/metrics（Bearer，scope metrics:read）
```

验收后必须清理：`Get-Process frl, frlc | Stop-Process -Force` 并删除 `$Root`。

### 0.3 日志与排障要点

- 日志默认输出到 stdout；重定向到文件时**不写 ANSI 颜色码**（便于 grep）。
- 服务端把 `[log] level` 设为 `debug`（或 `FRL_LOG_LEVEL=debug`），客户端用 `--log-level debug`，
  才能看到「公网连接结束」「数据流结束」这类逐连接日志。
- 服务端日志里的 `revision=N` 与 客户端日志里的「配置快照已应用 revision=N」可对齐，
  用来判断配置是否真的下发到 客户端 （这是「热更新是否生效」最直接的证据）。
- 端口被占的表现：`tunnels.state=error`、`last_error` 带 `绑定 … 失败`（含端口号与系统错误）。

---

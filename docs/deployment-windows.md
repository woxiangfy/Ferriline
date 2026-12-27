# Windows 部署（服务端 + 客户端）

面向 Windows 10/11 与 Windows Server 2019+ 的单机自托管。Linux 版见 `docs/deployment.md`——**命令完全不同，别混用**；协议、配置、数据库两边一致。

全流程约 15 分钟。只想要命令看第 1 节。

先讲清一个前提：**`frl` 与 `frlc` 内置了 Windows 服务入口**——`frl service install` 会把可执行文件注册进 SCM，由 SCM 拉起后进程自己向 SCM 报到，`Start-Service` 不会再报 1053。旧版本没有这个入口，只能用 NSSM 包一层；NSSM 现在只是兜底方案（§3.3）。

---

## 1. 一分钟版（服务端）

发版产物是 `frl-<版本>-x86_64-pc-windows-msvc.tar.gz`；Windows 10 1803+ 自带 `tar.exe`，不必装 7-Zip。**用管理员 PowerShell**。

```powershell
$V = '0.1.0'
tar -xzf "frl-$V-x86_64-pc-windows-msvc.tar.gz"
New-Item -ItemType Directory -Force C:\frl\data, C:\frl\logs | Out-Null
Copy-Item "frl-$V-x86_64-pc-windows-msvc\frl.exe" C:\frl\

# 配置：路径一律绝对，反斜杠放单引号字面量里（双引号里 \f 会被当转义）
@'
data_dir = 'C:\frl\data'

[admin]
bind = "127.0.0.1:8080"
# 入口前缀：默认 auto（首启生成随机前缀，URL 看启动日志或 frl admin path）
path = "auto"

[security]
allow_insecure = false
allow_plaintext_token = false

[log]
level = "info"
'@ | Set-Content -Encoding utf8 C:\frl\frl.toml
# 需要全部可写键（含 TLS / 随机入口路径）时，用包内的完整模板：Copy-Item C:\frl\frl.toml.example C:\frl\frl.toml

cd C:\frl
.\frl.exe --config C:\frl\frl.toml --check-config        # 看最后两行 db/tls 路径对不对
.\frl.exe --config C:\frl\frl.toml admin set-password     # 必须先设，否则管理面无法登录

# 防火墙：服务以 SYSTEM 运行，不会有「是否允许访问网络」弹窗，必须显式放行
New-NetFirewallRule -DisplayName 'frl 接入点 tcp' -Direction Inbound -Protocol TCP -LocalPort 8024 -Action Allow
New-NetFirewallRule -DisplayName 'frl 接入点 udp' -Direction Inbound -Protocol UDP -LocalPort 8024 -Action Allow
New-NetFirewallRule -DisplayName 'frl 隧道端口'   -Direction Inbound -Protocol TCP -LocalPort 10000-20000 -Action Allow

# 取管理面入口路径；客户端与映射都在管理面建（frlc 只认接入码）
.\frl.exe --config C:\frl\frl.toml admin path

# 注册为服务并启动（服务名 frl；已存在时原地更新启动参数，不删除服务）
.\frl.exe --config C:\frl\frl.toml service install
Start-Service frl
.\frl.exe service status
```

客户端机器（同样管理员 PowerShell，先把同一个压缩包解开）：

```powershell
$V = '0.1.0'
tar -xzf "frl-$V-x86_64-pc-windows-msvc.tar.gz"
New-Item -ItemType Directory -Force C:\frlc | Out-Null
Copy-Item "frl-$V-x86_64-pc-windows-msvc\frlc.exe" C:\frlc\

# 接入码写文件：不要用 Set-Content -Encoding utf8（PowerShell 5.1 会写 UTF-8 BOM，
# 客户端只 trim 不剥 BOM，会把接入码误判成裸 token，转而报「必须提供 --pin」）
[IO.File]::WriteAllText('C:\frlc\client.token', 'frl1://…')
# 只留 SYSTEM 读 + Administrators 读写；接入码等同凭据
icacls C:\frlc\client.token /inheritance:r /grant:r "SYSTEM:(R)" "Administrators:(F)"

cd C:\frlc
# 连接信息全部在 frlc.toml（模板见压缩包里的 frlc.toml.example）
[IO.File]::WriteAllText('C:\frlc\frlc.toml', @'
[[server]]
name = "prod"
token_file = 'C:\frlc\client.token'
addresses = ["1.2.3.4:8024", "1.2.3.4:8443"]
'@)
# 先自检：读的是哪个文件、接入码展开成哪些承载（token 已掩码）
.\frlc.exe --config C:\frlc\frlc.toml --check-config
# 服务名 frlc；参数里只有 --config，接入码与地址都不进服务参数（sc qc 看不到凭据）
.\frlc.exe service install --config C:\frlc\frlc.toml
Start-Service frlc
```

> `addresses` 里每个元素必须是完整的 `host:port`（配置文件没有「只写端口」的简写）。
> 改地址只要编辑 `frlc.toml` 再 `Restart-Service frlc`，不用重新 `service install`——
> 这正是从「安装时用 `--token-file … --server …`」改成配置文件的目的。

隧道从 `stopped` 变 `running` 后，访问 `服务器IP:10000` 就等于访问客户端的 `127.0.0.1:22`。

---

## 2. 三个 Windows 特有的坑

### 2.1 配置与相对路径

`--config` 可以省略：默认读**可执行文件所在目录**的 `frl.toml`（不是当前工作目录）。把 `frl.exe` 与 `frl.toml` 放在同一目录，`.\frl.exe`、`Start-Service frl` 都能直接找到配置。

Windows 服务的当前目录默认是 `C:\Windows\System32`。内置服务入口做了两件事把坑堵住：

1. `service install` 会把生效的配置文件路径解析成**绝对路径**写进服务命令行（显式相对路径按执行安装时的当前目录解析，安装输出里会打印最终路径）；
2. 服务启动时进程会把工作目录切到 **exe 所在目录**，所以 TOML 里的相对 `data_dir`（默认 `./data`）落在 exe 旁边，不会藏进 System32。

即便如此，仍建议显式写 `--config` 与 `data_dir` 的绝对路径：迁移、备份、排查时不必反推工作目录。`--check-config` 第一行打印实际读取的配置文件路径，最后几行打印解析出的 `db` 与 `tls_dir`，**部署时先看这几行**：

```
配置文件: C:\frl\frl.toml
db = C:\frl\data\frl.db
tls_dir = C:\frl\data\tls
```

顺带一个 TOML 语法陷阱：`data_dir = "C:\frl\data"` 里的 `\f` 是**换页符转义**，路径会变成 `C:<FF>rl\data` 且不报错。写 Windows 路径用单引号字面量 `data_dir = 'C:\frl\data'`（已验证可用），或者用正斜杠 `"C:/frl/data"`。

### 2.2 日志：服务模式下写文件

以服务身份运行时 stdout 没有控制台可写：进程照样跑，但日志全丢，出问题零线索。所以**服务模式下 tracing 直接写文件**：`<exe 目录>\logs\frl.log`（客户端是 `frlc.log`），与前台运行同样的格式、自动追加；启动早期就失败的情况也会往同一文件追加一行 `[service] …`。

进程自己按大小轮转：单文件 32 MiB、保留 5 份历史（`frl.log.1` … `frl.log.5`，`.1` 最新），最坏约 192 MiB，不需要外部切割。进程内线程/任务 panic 也会写进同一文件：一行 `线程 panic: …` 的 ERROR 日志，带线程名与源码位置（`RUST_BACKTRACE=1` 时附堆栈），排查「功能静默失效」先搜它。NSSM 兜底方案走 stdout 重定向，日志切割仍由 NSSM 按 10 MB 轮转。

### 2.3 防火墙不会弹窗

桌面上双击运行会弹「是否允许访问网络」，以 SYSTEM 身份跑的服务**不会弹**——端口静默被拦，客户端表现为「换下一个候选」、查日志看不出是防火墙。三条入站规则必须手工建（§1 已给）。

默认端口来自接入点播种：单端点 `default`（`0.0.0.0:8024`，TCP 面 TLS/WSS/httpupgrade 同端口按握手区分，UDP 面 `quic` 同端口号——TCP 和 UDP 都要放行）。隧道端口段默认 `10000–20000`，在管理面「设置」里可改；**改了记得同步改防火墙规则**。

---

## 3. 装成服务

### 3.1 内置服务入口

两个二进制都能自己注册成 SCM 服务（`service install` 写服务项，SCM 拉起时进程内跑 service dispatcher）。握手之后的状态流转与 Linux 一致：

- 启动阶段先报 `StartPending`（checkpoint 1→2），配置、数据库、证书、监听全部就绪后才报 `Running`；
- 停止时收到 SCM 的 STOP/SHUTDOWN，期间每 2 秒报一次 `StopPending`（checkpoint 递增）给会话收尾续期，收完再报 `Stopped`；
- 注册时写入服务描述、失败恢复动作（连续失败按 5s / 10s / 30s 重启）与延迟自动启动。

**别手工 `sc.exe create` 一个普通命令行**（会报 1053）：服务命令行里必须带 `--run-as-service`，这是唯一的服务入口开关，`service install` 会自动加上。

### 3.2 内置注册（推荐）

```powershell
cd C:\frl
.\frl.exe --config C:\frl\frl.toml service install     # 默认 auto（开机自启）
.\frl.exe service start
.\frl.exe service status                                # 状态 + 启动类型
.\frl.exe service restart
.\frl.exe service stop                                  # 优雅退出：GoAway + 会话收尾
.\frl.exe service uninstall                             # 先停止再删除
```

`--start-type auto|manual|disabled` 可控制启动类型：首次安装不写默认 `auto`，**服务已存在时不写则保持当前启动类型**。`--config` 同样可以省略（默认就是 exe 目录的 `frl.toml`，`service install` 会把生效路径写成绝对路径）。服务已存在时 `install` 走**原地更新**（停 → 改命令行/启动类型 → 恢复启动），不会丢失描述、依赖与失败恢复配置。

`service status` **不需要管理员**：它只读状态与配置（`QUERY_STATUS` 与 `QUERY_CONFIG` 对已认证用户开放），普通 PowerShell 里也能看到名称、状态与启动类型。其余子命令（`install` / `uninstall` / `start` / `stop` / `restart`）改的是服务本身，必须提权。

客户端把 `frl` 换成 `frlc`，安装时**不需要额外参数**——连接信息在 `frlc.toml` 里（§3.1）：

```powershell
cd C:\frlc
.\frlc.exe service install --config C:\frlc\frlc.toml
```

### 3.3 NSSM 兜底（旧方案）

需要外部包装器时（例如要求 stdout 落文件并自动按大小轮转、或旧版本二进制没有 `--run-as-service`），仍可用 `packaging/windows-service.ps1`。它的行为与内置注册等价：NSSM 负责向 SCM 报到、重定向 stdout、把停止请求转成 Ctrl-C。

从 <https://nssm.cc/download> 取 `nssm.exe`（64 位在 `win64/` 下），放到 `C:\frl\` 或任意 PATH 目录。

```powershell
# 建服务：只给 exe，参数单独设，避免引号被拆错
nssm install frl 'C:\frl\frl.exe'
nssm set frl AppParameters '--config C:\frl\frl.toml server'
nssm set frl AppDirectory C:\frl
nssm set frl DisplayName 'ferriline 服务端'
nssm set frl Description '反向代理 / 端口映射服务端'
nssm set frl Start SERVICE_AUTO_START
nssm set frl ObjectName LocalSystem

# 日志：stdout/stderr 合并进同一文件，10 MB 轮转一次
nssm set frl AppStdout C:\frl\logs\frl.log
nssm set frl AppStderr C:\frl\logs\frl.log
nssm set frl AppRotateFiles 1
nssm set frl AppRotateOnline 1
nssm set frl AppRotateBytes 10485760

# 停止时给 Ctrl-C 的时间：NSSM 默认只有 1500ms，短于服务端 5s 的会话收尾预算
nssm set frl AppStopMethodConsole 6000

# 崩溃自动重启
nssm set frl AppExit Default Restart

Start-Service frl
Get-Service frl
```

核对参数有没有写歪：`nssm get frl AppParameters`。

等价的一条命令：

```powershell
.\windows-service.ps1 -Action install -Exe C:\frl\frl.exe -Args '--config C:\frl\frl.toml server'
```

脚本做的就是上面的 `nssm` 序列（外加建日志目录、校验 exe 存在、服务重名检查）。客户端把 `-Name` 换成 `frlc`、`-Args` 换成 `--config C:\frlc\frlc.toml` 即可。

### 3.4 停止与优雅退出

`Stop-Service frl`（或 `frl service stop`）→ 服务端走完整流程：置 not-ready → 向每个会话发 GoAway → 等会话收尾（上限 5 秒）→ 刷盘退出。内置注册路径下 SCM 的停止等待由进程自己续期（每 2 秒一次 StopPending），不会像包装器那样有「只等一次」的默认值陷阱。

**别用 `Stop-Service frl -Force`**，它直接 TerminateProcess，跳过上面整段。实在卡住才用；强杀后如果下次启动报完整性检查失败，按 §6 排障表恢复备份。

日志：

```powershell
Get-Content C:\frl\logs\frl.log -Wait -Tail 50     # 服务模式的日志文件
```

WinSW 备选：把 `WinSW-x64.exe` 改名为 `frl-service.exe`，同目录放 `frl-service.xml`（`<executable>` / `<arguments>` / `<workingdirectory>` / `<log mode="roll-by-size">`），然后 `.\frl-service.exe install`。语义与 NSSM 等价，坑也一样。

---

## 4. 客户端

客户端只做出站连接，不需要任何入站防火墙规则；被公司网络挡住时会反复「换下一个候选」，日志里看得到。

### 4.1 接入码放文件，不放进命令行

`--token` 会出现在命令行（前台时 `Get-CimInstance Win32_Process`、shell history 都能看到），
等同于把凭据明文贴在机器上。用 `frlc.toml` 的 `token_file`，并把 token 文件的 ACL 收紧：

```powershell
icacls C:\frlc\client.token /inheritance:r /grant:r "SYSTEM:(R)" "Administrators:(F)"
```

服务模式下这点更彻底：服务参数里只有 `--config`（`sc qc frlc` 看不到任何凭据），
`frlc.toml` 本身不含 token，640 权限即可。

**写文件时避开 BOM**：客户端读文件只做 `trim()`，不剥 UTF-8 BOM。PowerShell 5.1 的 `Set-Content -Encoding utf8` 默认写 BOM，结果文件首字节变成 `EF BB BF`，`frl1://` 不再匹配 scheme、被当成裸 token，转而报「tls 承载必须提供 --pin」——完全指错方向（已实测）。用 `[IO.File]::WriteAllText`（.NET 默认无 BOM）、`Set-Content -Encoding ascii`（接入码是纯 ASCII）或 PowerShell 7 的 `utf8NoBOM`。

反过来，`frl.toml` 带 BOM 不影响：TOML 解析器会剥掉（已用 `--check-config` 实测），所以第 1 节的 `Set-Content -Encoding utf8` 无需改。

### 4.2 装服务 / 前台排障

```powershell
# 服务方式（服务名 frlc，详见 §3.2；参数里只有 --config）
.\frlc.exe service install --config C:\frlc\frlc.toml
Start-Service frlc

# 前台跑（排障时用，Ctrl-C 退出，日志直接打屏幕）
.\frlc.exe --config C:\frlc\frlc.toml --log-level debug
# 想临时换一台服务器而不改配置文件：命令行来源会整块覆盖 [[server]]
.\frlc.exe --token "frl1://…" --server 1.2.3.4:8024 --log-level debug
```

服务模式下客户端日志写 `C:\frlc\logs\frlc.log`；前台运行只写 stdout。

> **多会话与连接上限（可选）**：默认每客户端每传输族 1 条会话。`[[server]]` 可加 `sessions = N`（1..=16，
> 实际取 `min(N, 服务端上限)`）；服务端 `max_sessions_per_client`（普通设置项，默认 `min(CPU 核数, 8)`、
> 可配 1..=16，管理面设置页或 `frl setting set max_sessions_per_client 4`）经 `HelloAck.max_sessions` 通告、
> 下一次握手生效（调小不踢存量；旧服务端缺该字段=0 → 客户端只开槽位 0）。默认 `data_plane = primary_backup`
> 下多条会话只是热备，叠加吞吐需改为 `round_robin`。每条会话占一条接入连接，N 条/族按 N 倍消耗
> `max_conns_per_ip`（默认 128，compat 256）、`max_conns_global`（默认 4096，compat 8192）与握手
> `probe_rate_per_min`（默认 60，按每 IP 每分钟全部准入连接计），同 NAT 出口多客户端或 N 较大时按需调高；
> `max_streams_per_client` / `max_udp_sessions_per_tunnel` / 隧道级 `max_conns` 口径不变。

---

## 5. 日常运维

```powershell
Get-Service frl, frlc                                  # 状态
.\frl.exe service status                                     # 状态 + 启动类型（只读）
Restart-Service frl                                          # 重启（走 SCM 停止 → 优雅退出 → 启动）
Get-Content C:\frl\logs\frl.log -Wait -Tail 50               # 跟日志
```

### 备份

```powershell
cd C:\frl
.\frl.exe --config C:\frl\frl.toml db backup      # VACUUM INTO，不需停服
.\frl.exe --config C:\frl\frl.toml db check       # 完整性 + schema 版本
```

产物在 `C:\frl\data\backups\frl-<unix 秒>.db`。服务端每天自动备一份、保留 7 份，**但备份和库在同一块盘上**，异地备份要自己做。

### 升级

```powershell
Stop-Service frl
Copy-Item C:\frl\frl.exe C:\frl\frl.exe.old       # 留一份回滚用
Copy-Item .\frl.exe.new C:\frl\frl.exe -Force     # 必须先停服务：运行中的 exe 被锁，覆盖会失败
Start-Service frl                                 # 启动时自动跑迁移
```

迁移只增不改，升级是单向的：新版能读旧库，旧版遇到更高的 schema 版本会直接拒绝启动。
升级前可先 `.\frl.exe --config C:\frl\frl.toml db check` 看当前 schema 版本；`0001_init.sql`
已冻结（`AGENTS.md` 4.2），后续改动一律新增 `000N_*.sql`，不要手改任何已应用迁移。

若启动报「由合并前的拆分迁移创建」：该库来自 0.1.0 合并迁移之前的拆分母库，**不支持跨这条线升级**——
把 `C:\frl\data` 整个复制留档，再删掉其中的 `frl.db`（连同 `-wal` / `-shm`）重新初始化。
正常 `0.1.x` 库不会命中。降级须连库一起恢复升级前的备份（见下节「回滚」）。

### 回滚

```powershell
Stop-Service frl
Get-ChildItem C:\frl\data\backups\
.\frl.exe --config C:\frl\frl.toml db restore --in C:\frl\data\backups\frl-1765332000.db --force
Copy-Item C:\frl\frl.exe.old C:\frl\frl.exe -Force
Start-Service frl
```

顺序不能反：先恢复库再启动，否则新二进制会再升一次 schema。

### 管理面怎么进

默认 `127.0.0.1:8080`、不开 TLS，这是安全默认值。远程访问用 SSH 隧道（Win10 起自带 OpenSSH 客户端）：

```powershell
ssh -N -L 8080:127.0.0.1:8080 user@服务器
# 浏览器打开启动日志里的 entry（形如 http://127.0.0.1:8080/<前缀>/）
# 忘了前缀：.\frl.exe --config C:\frl\frl.toml admin path
```

或者 RDP 到服务器本机开浏览器。要让管理面直接对外，按 `docs/deployment.md` §3.3 处理（配反代或 `[admin] tls = true` 加真证书），**别只把 bind 改成 `0.0.0.0`**。
脚本 / 监控不要模拟登录：用 `.\frl.exe --config C:\frl\frl.toml api-token create --name monitor --scope health:read --scope metrics:read`
创建 API 令牌，带 `Authorization: Bearer frl_api_...` 调 `<前缀>/v1/healthz`、`/v1/readyz`、`/v1/metrics`（旧的免鉴权 `/healthz`、`/readyz`、`/metrics` 已移除）。

---

## 6. 排障对照表（Windows 专属）

| 现象 | 先查什么 |
| --- | --- |
| `Start-Service` 报 1053 | 服务命令行里没有 `--run-as-service`（多半是手工 `sc.exe create`）。用 `frl service install` 重新注册。`Get-WinEvent -LogName System -MaxEvents 20` 里能看到 SCM 的 7000/7009 |
| 服务起来了但日志文件是空的 / 不存在 | 确认是服务模式：`C:\frl\logs\frl.log` 由进程自己写（exe 目录下）；目录不可写时会退回 stdout（等于丢日志），日志里的一行 `[WARNING] 打开服务日志文件失败` 会出现在 stderr（服务下看不到）→ 用 `frl.exe --config … service status` 先确认服务项存在 |
| 服务启动即退出，无任何日志 | 先看 `C:\frl\logs\frl.log` 里的 `[service] 服务运行失败: …`（启动早期失败也会追加一行）；再用前台跑同一条命令行复现 |
| 某个功能静默失效（定时开关不触发、管理面请求无响应） | 日志里搜 `线程 panic`：后台任务 panic 会留下 `线程 panic: …` 与源码位置；隧道 accept / 调度任务带自愈，可用 `frl_tunnel_restarts_total` / `frl_schedule_restarts_total` 确认是否发生过重建 |
| 库出现在 `C:\Windows\System32\data` | 旧版包装器/手工 `sc.exe create` 装的（内置入口会切到 exe 目录）。停服务、改绝对路径、把库搬过去（`db backup` → `db restore` 更稳），再用 `frl service install` 重装 |
| 启动报「数据库完整性检查未通过」 | 上次强杀或断电。停服务，从 `C:\frl\data\backups\` 挑最近一份 `db restore --in … --force`（§5 回滚） |
| 启动报 `os error 10013` | 端口落在系统保留段：`netsh int ipv4 show excludedportrange protocol=tcp`。Hyper-V / WSL2 会占掉大段端口，换接入点端口或调整保留段 |
| 启动报端口占用 | `netstat -ano \| findstr :8024` 拿 PID → `Get-Process -Id <pid>` |
| 隧道 `running` 但外网连不上 | 先本机验：`Test-NetConnection 127.0.0.1 -Port 10000`；不过则目标服务/映射有问题，过则是防火墙入站规则漏了 |
| 客户端日志反复「换下一个候选」 | 出站被拦（公司网络/杀软）；UDP `8024` 尤其容易漏放行（quic 用）；服务端防火墙入站规则是否含 UDP |
| 「服务端证书指纹不匹配」 | 换过机器或换过证书 → 重发接入码（pin 变了），不是网络问题 |
| 客户端报「tls 承载必须提供 --pin」 | token 文件带 UTF-8 BOM（`Set-Content -Encoding utf8` 的产物）→ 用 `[IO.File]::WriteAllText` 重写，或 `Set-Content -Encoding ascii` |
| TLS 握手随机失败 | 时钟漂移：`w32tm /resync` |
| 配置检查报未知键 / 路径乱码 | 双引号里的 `\f`、`\t` 被当转义 → 改单引号字面量或正斜杠 |
| 中文路径 / 带空格路径 | 可以用（`service install` 会按 Windows 命令行规则加引号）；改完服务参数用 `sc qc frl` 核对 |

---

## 7. 不要做的事

- **别手工 `sc.exe create` 挂服务**——1053，且没有任何日志；用 `frl service install`（§3.2）。
- **别用 `Stop-Service -Force`** 做日常重启——跳过 GoAway 与会话收尾。
- **别把 `data_dir` 放 OneDrive / 网络盘 / 共享目录**——SQLite 的 WAL 在 SMB 上不可靠。
- **别在服务运行时覆盖 `frl.exe`**——文件被锁，先 `Stop-Service`。
- **别把接入码写进服务参数或脚本**——`sc qc`、事件日志都看得见；用 `--token-file` + `icacls`。
- **别把管理面 `bind` 改成 `0.0.0.0` 又不配 TLS/反代**——明文口令过公网。
- **别手改 `migrations/0001_init.sql`**——已冻结（`AGENTS.md` 4.2），改一个字节旧库就起不来；新改动一律新增 `000N_*.sql`，sqlx 校验 checksum。

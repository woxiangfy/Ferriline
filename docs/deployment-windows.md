# Windows 部署（服务端 + 客户端）

面向 Windows 10/11 与 Windows Server 2019+ 的单机自托管。Linux 版见 `docs/deployment.md`——**命令完全不同，别混用**；协议、配置、数据库两边一致。

全流程约 15 分钟。只想要命令看第 1 节。

先讲清一个前提，后面所有麻烦都从它来：**`frl` 与 `frl-client` 都是普通控制台程序**——只往 stdout 写日志、靠 Ctrl-C 触发优雅退出、没有 Windows 服务入口。所以「装成服务」必须靠一层包装器（NSSM），不能直接 `sc.exe create`。原因见 §3.1。

---

## 1. 一分钟版（服务端）

发版产物是 `frl-<版本>-x86_64-pc-windows-msvc.tar.gz`；Windows 10 1803+ 自带 `tar.exe`，不必装 7-Zip。**用管理员 PowerShell**。

```powershell
$V = '0.1.0'
tar -xzf "frl-$V-x86_64-pc-windows-msvc.tar.gz"
New-Item -ItemType Directory -Force C:\frl\data, C:\frl\logs | Out-Null
Copy-Item "frl-$V-x86_64-pc-windows-msvc\frl.exe" C:\frl\
Copy-Item "frl-$V-x86_64-pc-windows-msvc\packaging\windows-service.ps1" C:\frl\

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

# 取管理面入口路径；客户端与映射都在管理面建（frl-client 只认接入码）
.\frl.exe --config C:\frl\frl.toml admin path

# 注册为服务（需要 nssm.exe，见 §3.2）
.\windows-service.ps1 -Action install -Exe C:\frl\frl.exe -Args '--config C:\frl\frl.toml server'
```

客户端机器（同样管理员 PowerShell，先把同一个压缩包解开）：

```powershell
$V = '0.1.0'
tar -xzf "frl-$V-x86_64-pc-windows-msvc.tar.gz"
New-Item -ItemType Directory -Force C:\frl-client | Out-Null
Copy-Item "frl-$V-x86_64-pc-windows-msvc\frl-client.exe" C:\frl-client\
Copy-Item "frl-$V-x86_64-pc-windows-msvc\packaging\windows-service.ps1" C:\frl-client\

# 接入码写文件：不要用 Set-Content -Encoding utf8（PowerShell 5.1 会写 UTF-8 BOM，
# 客户端只 trim 不剥 BOM，会把接入码误判成裸 token，转而报「必须提供 --pin」）
[IO.File]::WriteAllText('C:\frl-client\client.token', 'frl1://…')
# 只留 SYSTEM 读 + Administrators 读写；接入码等同凭据
icacls C:\frl-client\client.token /inheritance:r /grant:r "SYSTEM:(R)" "Administrators:(F)"

cd C:\frl-client
.\windows-service.ps1 -Action install -Name frl-client -Exe C:\frl-client\frl-client.exe `
  -Args '--token-file C:\frl-client\client.token --server 1.2.3.4:8024'
```

隧道从 `stopped` 变 `running` 后，访问 `服务器IP:10000` 就等于访问客户端的 `127.0.0.1:22`。

---

## 2. 三个 Windows 特有的坑

### 2.1 相对路径会落到 `C:\Windows\System32`

Windows 服务的当前目录是 `C:\Windows\System32`。而 `--config` 的默认值是相对路径 `frl.toml`，`data_dir` 的默认值是 `./data`。两者叠加的后果：

- 服务在 `System32` 下找配置 → 找不到就退回默认配置；
- 在 `System32\data\` 建库、生成证书 → **LocalSystem 有写权限，所以不报错**，只是数据藏在你根本想不起来的地方，备份、迁移、卸载全部漏掉。

两条规矩，缺一不可：

1. `--config` 永远传绝对路径（`packaging/windows-service.ps1` 只是把你的原样参数写进服务，不做补全）；
2. `data_dir` 在 TOML 里写成绝对路径。

`--check-config` 会打印最终解析出的 `db` 与 `tls_dir`，**部署时先看这两行**，是唯一能在启动前发现路径跑偏的手段：

```
db = C:\frl\data\frl.db
tls_dir = C:\frl\data\tls
```

顺带一个 TOML 语法陷阱：`data_dir = "C:\frl\data"` 里的 `\f` 是**换页符转义**，路径会变成 `C:<FF>rl\data` 且不报错。写 Windows 路径用单引号字面量 `data_dir = 'C:\frl\data'`（已验证可用），或者用正斜杠 `"C:/frl/data"`。

### 2.2 没有 journald，stdout 就是日志

进程只写 stdout（`[log] format = "json"` 可换结构化），轮转交给外部——Linux 上是 journald / docker，Windows 上**没有任何收集器**。

以服务身份运行时 stdout 没有控制台可写：进程照样跑，但日志全丢，出问题零线索。必须让 NSSM 把 stdout/stderr 重定向到文件，并按大小轮转（§3.2 已配好）。

### 2.3 防火墙不会弹窗

桌面上双击运行会弹「是否允许访问网络」，以 SYSTEM 身份跑的服务**不会弹**——端口静默被拦，客户端表现为「换下一个候选」、查日志看不出是防火墙。三条入站规则必须手工建（§1 已给）。

默认端口来自接入点播种：单端点 `default`（`0.0.0.0:8024`，TCP 面 TLS/WSS/httpupgrade 同端口按握手区分，UDP 面 `quic` 同端口号——TCP 和 UDP 都要放行）。隧道端口段默认 `10000–20000`，在管理面「设置」里可改；**改了记得同步改防火墙规则**。

---

## 3. 装成服务

### 3.1 为什么不能用 `sc.exe`

`sc.exe create frl binPath= "C:\frl\frl.exe --config C:\frl\frl.toml server"` 能成功建出服务项，但 `Start-Service` 会失败并报 **1053：服务没有及时响应启动或控制请求**。

原因：SCM 要求被拉起的进程在启动后调用 `StartServiceCtrlDispatcher` 向它报到，`frl` 是普通控制台程序，没有这个入口（这是刻意的——保持单二进制、无 Windows 专属代码）。SCM 等约 30 秒后杀掉进程，服务管理器里显示「已停止」，没有任何日志。

> 早期版本的 `packaging/windows-service.ps1` 就是用 `sc.exe` 的，已改为 NSSM；用旧版装过服务的先执行 `-Action uninstall` 清掉。

包装器是 Windows 的通行做法，选 NSSM（单 exe、无需安装、能重定向 stdout 并轮转）或 WinSW（同样单 exe，走 XML 配置）。下面按 NSSM 写。

### 3.2 NSSM 安装步骤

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

脚本做的就是上面的 `nssm` 序列（外加建日志目录、校验 exe 存在、服务重名检查）。客户端把 `-Name` 换成 `frl-client`、`-Args` 换成 `--token-file …` 即可。

### 3.3 停止与优雅退出

`Stop-Service frl` → NSSM 先给控制台发 Ctrl-C → 服务端走完整流程：置 not-ready → 向每个会话发 GoAway → 等会话收尾（上限 5 秒）→ 刷盘退出。

**这里有一个默认值陷阱**：NSSM 给控制台的停止等待默认是 **1500ms**，短于服务端的 5 秒收尾预算。不调的话，会话还没收完就被 `TerminateProcess` 杀掉——看起来「能停」，但最后一批日志和 GoAway 都丢了。所以安装时必须 `nssm set frl AppStopMethodConsole 6000`（脚本已包含；手工装的补上，`nssm get frl AppStopMethodConsole` 可核对）。

**别用 `Stop-Service frl -Force`**，它直接 TerminateProcess，跳过上面整段。实在卡住才用；强杀后如果下次启动报完整性检查失败，按 §6 排障表恢复备份。

日志：

```powershell
Get-Content C:\frl\logs\frl.log -Wait -Tail 50
```

WinSW 备选：把 `WinSW-x64.exe` 改名为 `frl-service.exe`，同目录放 `frl-service.xml`（`<executable>` / `<arguments>` / `<workingdirectory>` / `<log mode="roll-by-size">`），然后 `.\frl-service.exe install`。语义与 NSSM 等价，坑也一样。

---

## 4. 客户端

客户端只做出站连接，不需要任何入站防火墙规则；被公司网络挡住时会反复「换下一个候选」，日志里看得到。

### 4.1 接入码放文件，不放进命令行

`--token` 会留在服务参数里（`nssm get frl-client AppParameters`、`sc qc`、事件日志都能看到），等同于把凭据明文贴在机器上。用 `--token-file`，并把文件 ACL 收紧。地址不进接入码，`--server` 仍需在参数里给出（它不是凭据）：

```powershell
icacls C:\frl-client\client.token /inheritance:r /grant:r "SYSTEM:(R)" "Administrators:(F)"
```

也支持环境变量 `FRL_TOKEN`（`nssm set frl-client AppEnvironmentExtra FRL_TOKEN=frl1://…`），但同样会进服务配置，不如文件。

**写文件时避开 BOM**：客户端读文件只做 `trim()`，不剥 UTF-8 BOM。PowerShell 5.1 的 `Set-Content -Encoding utf8` 默认写 BOM，结果文件首字节变成 `EF BB BF`，`frl1://` 不再匹配 scheme、被当成裸 token，转而报「tls 承载必须提供 --pin」——完全指错方向（已实测）。用 `[IO.File]::WriteAllText`（.NET 默认无 BOM）、`Set-Content -Encoding ascii`（接入码是纯 ASCII）或 PowerShell 7 的 `utf8NoBOM`。

反过来，`frl.toml` 带 BOM 不影响：TOML 解析器会剥掉（已用 `--check-config` 实测），所以第 1 节的 `Set-Content -Encoding utf8` 无需改。

### 4.2 装服务 / 前台排障

```powershell
# 服务方式
.\windows-service.ps1 -Action install -Name frl-client -Exe C:\frl-client\frl-client.exe `
  -Args '--token-file C:\frl-client\client.token --server 1.2.3.4:8024'

# 前台跑（排障时用，Ctrl-C 退出，日志直接打屏幕）
.\frl-client.exe --token-file C:\frl-client\client.token --server 1.2.3.4:8024 --log-level debug
```

客户端日志默认写 `C:\frl-client\logs\frl-client.log`（脚本按 exe 所在目录取 `logs\`）。

---

## 5. 日常运维

```powershell
Get-Service frl, frl-client                                  # 状态
Restart-Service frl                                          # 重启（内部走 Ctrl-C，不是强杀）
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

迁移只增不改，升级是单向的：新版能读旧库，旧版遇到更高的 schema 版本会拒绝启动。

> `0.1.0` 未对外发版前是例外：schema 已合并为单一 `0001_init.sql`，拆分迁移时代建的旧库
> 不能升级——启动会报「由合并前的拆分迁移创建」，按提示复制 `data_dir` 留档后删库重建。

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

---

## 6. 排障对照表（Windows 专属）

| 现象 | 先查什么 |
| --- | --- |
| `Start-Service` 报 1053 | 走了 `sc.exe create`。改 NSSM（§3.1）。`Get-WinEvent -LogName System -MaxEvents 20` 里能看到 SCM 的 7000/7009 |
| 服务起来了但日志文件是空的 / 不存在 | NSSM 的 `AppStdout` 目录不会自动创建 → 先 `New-Item -ItemType Directory C:\frl\logs`；再确认 `nssm get frl AppStdout` |
| 服务启动即退出，无任何日志 | `--config` 不是绝对路径，服务在 `System32` 下找不到文件；`Get-Content C:\frl\logs\frl.log` 空则改用前台跑复现 |
| 库出现在 `C:\Windows\System32\data` | `data_dir` 用了相对路径。停服务、改绝对路径、把库搬过去（`db backup` → `db restore` 更稳） |
| 启动报「数据库完整性检查未通过」 | 上次强杀或断电。停服务，从 `C:\frl\data\backups\` 挑最近一份 `db restore --in … --force`（§5 回滚） |
| 启动报 `os error 10013` | 端口落在系统保留段：`netsh int ipv4 show excludedportrange protocol=tcp`。Hyper-V / WSL2 会占掉大段端口，换接入点端口或调整保留段 |
| 启动报端口占用 | `netstat -ano \| findstr :8024` 拿 PID → `Get-Process -Id <pid>` |
| 隧道 `running` 但外网连不上 | 先本机验：`Test-NetConnection 127.0.0.1 -Port 10000`；不过则目标服务/映射有问题，过则是防火墙入站规则漏了 |
| 客户端日志反复「换下一个候选」 | 出站被拦（公司网络/杀软）；UDP `8024` 尤其容易漏放行（quic 用）；服务端防火墙入站规则是否含 UDP |
| 「服务端证书指纹不匹配」 | 换过机器或换过证书 → 重发接入码（pin 变了），不是网络问题 |
| 客户端报「tls 承载必须提供 --pin」 | token 文件带 UTF-8 BOM（`Set-Content -Encoding utf8` 的产物）→ 用 `[IO.File]::WriteAllText` 重写，或 `Set-Content -Encoding ascii` |
| TLS 握手随机失败 | 时钟漂移：`w32tm /resync` |
| 配置检查报未知键 / 路径乱码 | 双引号里的 `\f`、`\t` 被当转义 → 改单引号字面量或正斜杠 |
| 中文路径 / 带空格路径 | 可以用，但命令里必须加引号；服务参数改完用 `nssm get frl AppParameters` 核对 |

---

## 7. 不要做的事

- **别用 `sc.exe create` 直接挂**——1053，且没有任何日志（§3.1）。
- **别用 `Stop-Service -Force`** 做日常重启——跳过 GoAway 与会话收尾。
- **别把 `data_dir` 放 OneDrive / 网络盘 / 共享目录**——SQLite 的 WAL 在 SMB 上不可靠。
- **别在服务运行时覆盖 `frl.exe`**——文件被锁，先 `Stop-Service`。
- **别把接入码写进服务参数或脚本**——`nssm get`、事件日志都看得见；用 `--token-file` + `icacls`。
- **别把管理面 `bind` 改成 `0.0.0.0` 又不配 TLS/反代**——明文口令过公网。
- **别手改 `migrations/0001_init.sql`**——发版前它是唯一迁移，改完必须删旧开发库重建；sqlx 校验 checksum，动过之后旧库直接起不来。

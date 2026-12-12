# 以 Windows 服务方式运行 ferriline（服务端或客户端）—— NSSM 兜底版
#
# 首选方式已变成内置注册（不需要任何外部工具）：
#   frl --config C:\frl\frl.toml service install
#   frl-client service install --token-file C:\frl-client\client.token --server 1.2.3.4:8024
# 二进制内置 service dispatcher，Start-Service 不再报 1053，日志写 <exe 目录>\logs\。
#
# 本脚本保留给这些场景：
#   - 需要外部包装器把 stdout/stderr 落文件并按大小轮转；
#   - 旧版本二进制（没有 --run-as-service）仍在运行；
#   - 想把停止请求统一翻译成 Ctrl-C 而不是走 SCM 的 STOP 控制。
#
# 前置：nssm.exe（https://nssm.cc/download，win64 目录）放在 PATH 或本脚本同目录。
#
# 安装（管理员 PowerShell）：
#   .\windows-service.ps1 -Action install -Exe 'C:\frl\frl.exe' -Args '--config C:\frl\frl.toml server'
#   .\windows-service.ps1 -Action install -Name frl-client -Exe 'C:\frl\frl-client.exe' -Args '--token-file C:\frl-client\client.token --server 1.2.3.4:8024'
# 卸载：
#   .\windows-service.ps1 -Action uninstall -Name frl
#
# 说明：
# - 服务运行在 LocalSystem 下；数据目录（frl.db、TLS 私钥）与客户端 token 文件的 ACL
#   请只授予 SYSTEM 与 Administrators，见 docs/deployment-windows.md §4.1。
# - -Args 里的路径必须给绝对路径：Windows 服务的当前目录是 C:\Windows\System32，而
#   --config 的默认值与 data_dir 的默认值都是相对的，会落到 System32 下面（不报错，但找不到）。
param(
    [Parameter(Mandatory = $true)][ValidateSet('install', 'uninstall')][string]$Action,
    [string]$Name = 'frl',
    [string]$Exe,
    [string]$Args = 'server',
    [string]$DisplayName,
    [string]$LogDir
)

$ErrorActionPreference = 'Stop'

# 服务管理器里两个服务不能同名：按 -Name 派生默认显示名
if (-not $DisplayName) {
    $DisplayName = if ($Name -like '*client*') { 'ferriline 客户端（零配置接入码）' } else { 'ferriline 服务端' }
}

# NSSM 解析：PATH 优先，其次脚本同目录
function Resolve-Nssm {
    $cmd = Get-Command nssm -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    $local = Join-Path $PSScriptRoot 'nssm.exe'
    if (Test-Path $local) { return $local }
    return $null
}

$nssm = Resolve-Nssm

if ($Action -eq 'uninstall') {
    $svc = Get-Service -Name $Name -ErrorAction SilentlyContinue
    if (-not $svc) {
        Write-Host "服务 $Name 不存在"
        return
    }
    if ($svc.Status -ne 'Stopped') { Stop-Service -Name $Name -Force }
    # NSSM 装的服务优先用 nssm remove 清干净（它登记了 AppExit 等参数）
    if ($nssm) {
        & $nssm remove $Name confirm | Out-Null
    } else {
        & sc.exe delete $Name | Out-Null
    }
    Write-Host "服务 $Name 已删除"
    return
}

if (-not $nssm) {
    throw @'
找不到 nssm.exe。请先下载（https://nssm.cc/download，取 win64/nssm.exe），放到 PATH 或本脚本同目录，然后手动执行：

  nssm install <服务名> "<exe 绝对路径>"
  nssm set <服务名> AppParameters "<参数>"
  nssm set <服务名> AppDirectory "<exe 所在目录>"
  nssm set <服务名> AppStdout "<日志绝对路径>"
  nssm set <服务名> AppStderr "<同上>"
  nssm set <服务名> AppRotateFiles 1
  nssm set <服务名> AppRotateOnline 1
  nssm set <服务名> AppRotateBytes 10485760
  nssm set <服务名> AppStopMethodConsole 6000
  nssm set <服务名> Start SERVICE_AUTO_START
  nssm set <服务名> AppExit Default Restart
  Start-Service <服务名>

为什么不能用 sc.exe：frl 是控制台程序，没有 SCM 的 service dispatcher，Start-Service 会报 1053。
详见 docs/deployment-windows.md §3.1。
'@
}

if (-not $Exe) { throw '安装时必须提供 -Exe（frl.exe 或 frl-client.exe 的绝对路径）' }
if (-not (Test-Path $Exe)) { throw "找不到可执行文件: $Exe" }
$Exe = (Resolve-Path $Exe).Path
$exeDir = Split-Path -Parent $Exe

if (Get-Service -Name $Name -ErrorAction SilentlyContinue) {
    throw "服务 $Name 已存在（先执行 -Action uninstall）"
}

if (-not $LogDir) { $LogDir = Join-Path $exeDir 'logs' }
if (-not (Test-Path $LogDir)) {
    # NSSM 不会自动创建日志目录，缺目录时应用能跑但日志写不出来
    New-Item -ItemType Directory -Force -Path $LogDir | Out-Null
}
$LogDir = (Resolve-Path $LogDir).Path
$logFile = Join-Path $LogDir "$Name.log"

# 分两步：先只给 exe，参数用 AppParameters 单独设，避免引号被拆成多个 token
& $nssm install $Name $Exe | Out-Null
& $nssm set $Name AppParameters $Args | Out-Null
& $nssm set $Name AppDirectory $exeDir | Out-Null
& $nssm set $Name DisplayName $DisplayName | Out-Null
$desc = if ($Name -like '*client*') { 'ferriline 客户端：零配置接入码，出站连接到服务端' } else { 'ferriline 服务端：反向代理 / 端口映射' }
& $nssm set $Name Description $desc | Out-Null
& $nssm set $Name Start SERVICE_AUTO_START | Out-Null
& $nssm set $Name ObjectName LocalSystem | Out-Null

# 日志：stdout/stderr 合并，10 MB 轮转（进程本身只写 stdout，不做文件切割）
& $nssm set $Name AppStdout $logFile | Out-Null
& $nssm set $Name AppStderr $logFile | Out-Null
& $nssm set $Name AppRotateFiles 1 | Out-Null
& $nssm set $Name AppRotateOnline 1 | Out-Null
& $nssm set $Name AppRotateBytes 10485760 | Out-Null

# 停止：NSSM 默认只给 Ctrl-C 1500ms，短于服务端 5s 的会话收尾预算，会被 TerminateProcess 截断。
# 调到 6000ms，让 GoAway + 会话收尾走完。
& $nssm set $Name AppStopMethodConsole 6000 | Out-Null

# 崩溃自动重启
& $nssm set $Name AppExit Default Restart | Out-Null

Start-Service -Name $Name
Write-Host "服务 $Name 已安装并启动"
Write-Host "  可执行文件：$Exe"
Write-Host "  参数：$Args"
Write-Host "  工作目录：$exeDir"
Write-Host "  日志：$logFile"
Write-Host "核对参数：nssm get $Name AppParameters"
Write-Host "跟日志：Get-Content '$logFile' -Wait -Tail 50"
Write-Host "停止：Stop-Service $Name（不要加 -Force，会跳过优雅退出）"

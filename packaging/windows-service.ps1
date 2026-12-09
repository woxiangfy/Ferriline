# 以 Windows 服务方式运行 ferriline（服务端或客户端）
#
# 安装（管理员 PowerShell）：
#   .\windows-service.ps1 -Action install -Exe 'C:\frl\frl.exe' -Args '--config C:\frl\frl.toml server'
#   .\windows-service.ps1 -Action install -Name frl-client -Exe 'C:\frl\frl-client.exe' -Args '--token-file C:\frl\client.token'
# 卸载：
#   .\windows-service.ps1 -Action uninstall -Name frl
#
# 说明：
# - 服务运行在 LocalSystem 下；数据目录权限请只授予管理员（含 frl.db 与 TLS 私钥）。
# - 停止服务时 sc.exe 会发 SERVICE_CONTROL_STOP；ferriline 处理 SIGTERM/Ctrl-C，Windows 服务模式下
#   属于「强制结束进程」，因此连接日志可能有最后一批（≤500ms）丢失。需要零丢失请用
#   `frl server` 配合 NSSM（NSSM 会把停止信号转成 Ctrl-C）。
param(
    [Parameter(Mandatory = $true)][ValidateSet('install', 'uninstall')][string]$Action,
    [string]$Name = 'frl',
    [string]$Exe,
    [string]$Args = 'server',
    [string]$DisplayName
)

$ErrorActionPreference = 'Stop'

# 服务管理器里两个服务不能同名：按 -Name 派生默认显示名
if (-not $DisplayName) {
    $DisplayName = if ($Name -like '*client*') { 'ferriline 客户端（零配置接入码）' } else { 'ferriline 服务端' }
}

if ($Action -eq 'uninstall') {
    if (Get-Service -Name $Name -ErrorAction SilentlyContinue) {
        if ((Get-Service -Name $Name).Status -ne 'Stopped') { Stop-Service -Name $Name -Force }
        & sc.exe delete $Name | Out-Null
        Write-Host "服务 $Name 已删除"
    } else {
        Write-Host "服务 $Name 不存在"
    }
    return
}

if (-not $Exe) { throw '安装时必须提供 -Exe（frl.exe 或 frl-client.exe 的绝对路径）' }
if (-not (Test-Path $Exe)) { throw "找不到可执行文件: $Exe" }
$Exe = (Resolve-Path $Exe).Path

if (Get-Service -Name $Name -ErrorAction SilentlyContinue) {
    throw "服务 $Name 已存在（先执行 -Action uninstall）"
}

$binPath = "`"$Exe`" $Args"
& sc.exe create $Name binPath= $binPath start= auto DisplayName= $DisplayName | Out-Null
$desc = if ($Name -like '*client*') { 'ferriline 客户端：零配置接入码，出站连接到服务端' } else { 'ferriline 服务端：反向代理 / 端口映射' }
& sc.exe description $Name $desc | Out-Null
# 崩溃自动重启：第一次 5s，第二次 10s，之后 30s
& sc.exe failure $Name reset= 86400 actions= restart/5000/restart/10000/restart/30000 | Out-Null
Start-Service -Name $Name
Write-Host "服务 $Name 已安装并启动：$binPath"
Write-Host "查看日志：Get-Content <data_dir>\logs\frl.log -Wait（若配置了文件日志），或使用 services.msc 查看事件"

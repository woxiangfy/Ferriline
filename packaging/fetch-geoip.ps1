#!/usr/bin/env pwsh
<#
.SYNOPSIS
    下载 DB-IP Lite Country CSV，按地址族拆分，供发行包内置或离线更新使用。

.DESCRIPTION
    - 不把 32 MB 的库文件提交进 Git，发版时由 CI 调用本脚本生成。
    - 默认取当月数据；当月地址尚未发布时自动回退到上个月。
    - 输出固定为 country-v4.csv.gz / country-v6.csv.gz，外加 NOTICE.txt（CC BY 4.0 署名）。
    - 只用 .NET 自带能力，不引入 Python / curl / gzip 等外部工具。

.EXAMPLE
    ./packaging/fetch-geoip.ps1 -Out geoip
    ./packaging/fetch-geoip.ps1 -Out geoip -Month 2026-12
    ./packaging/fetch-geoip.ps1 -Out geoip -Url https://mirror.example.com/dbip.csv.gz
#>
param(
    [string]$Month = "",
    [string]$Out = "geoip",
    [string]$Url = ""
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

# Windows PowerShell 5.1 默认可能不带 TLS 1.2，下载 HTTPS 会失败
if ($PSVersionTable.PSEdition -eq 'Desktop') {
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
}

function Get-DbipUrl([string]$value) {
    "https://download.db-ip.com/free/dbip-country-lite-$value.csv.gz"
}

function Save-Dbip([string]$address, [string]$dest) {
    # 手动重试，兼容 Windows PowerShell 5.1（-MaximumRetryCount 只有 7 才有）
    $last = $null
    for ($i = 1; $i -le 3; $i++) {
        try {
            Invoke-WebRequest -Uri $address -OutFile $dest -TimeoutSec 180 -UseBasicParsing
            return
        } catch {
            $last = $_
            if ($i -lt 3) { Start-Sleep -Seconds 5 }
        }
    }
    throw $last
}

$tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("frl-geoip-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path $tmp | Out-Null
try {
    $gz = Join-Path $tmp 'dbip.csv.gz'
    $csv = Join-Path $tmp 'dbip.csv'

    if ($Url) {
        Save-Dbip $Url $gz
        if (-not $Month) { $Month = 'custom' }
    } else {
        $candidates = if ($Month) {
            @($Month)
        } else {
            $now = (Get-Date).ToUniversalTime()
            @($now.ToString('yyyy-MM'), $now.AddMonths(-1).ToString('yyyy-MM'))
        }
        $downloaded = $false
        $lastError = $null
        foreach ($candidate in $candidates) {
            try {
                Save-Dbip (Get-DbipUrl $candidate) $gz
                $Month = $candidate
                $downloaded = $true
                break
            } catch {
                $lastError = $_
                Write-Warning "下载 $candidate 失败：$($_.Exception.Message)"
            }
        }
        if (-not $downloaded) {
            throw "无法下载 DB-IP Lite（尝试 $($candidates -join ', ')）：$($lastError.Exception.Message)"
        }
    }

    # 解压：DB-IP 提供的是单个 gzip 压缩的 CSV，不是 tar 包
    # 注意：局部变量不能叫 $out，PowerShell 大小写不敏感，会覆盖参数 $Out
    $in = [System.IO.File]::OpenRead($gz)
    try {
        $gzip = [System.IO.Compression.GZipStream]::new($in, [System.IO.Compression.CompressionMode]::Decompress)
        try {
            $csvStream = [System.IO.File]::Create($csv)
            try { $gzip.CopyTo($csvStream) } finally { $csvStream.Dispose() }
        } finally { $gzip.Dispose() }
    } finally { $in.Dispose() }

    $outDir = [System.IO.Path]::GetFullPath($Out)
    New-Item -ItemType Directory -Force -Path $outDir | Out-Null
    $v4Path = Join-Path $outDir 'country-v4.csv.gz'
    $v6Path = Join-Path $outDir 'country-v6.csv.gz'

    # 加载器只认前三列，原样保留；按首列是否带冒号分 IPv4 / IPv6。
    # 直接写 gzip，避免先落 32 MB 临时文件。
    $utf8 = [System.Text.UTF8Encoding]::new($false)
    $fs4 = $null; $fs6 = $null; $gz4 = $null; $gz6 = $null; $w4 = $null; $w6 = $null
    $n4 = 0
    $n6 = 0
    try {
        $fs4 = [System.IO.File]::Create($v4Path)
        $fs6 = [System.IO.File]::Create($v6Path)
        $gz4 = [System.IO.Compression.GZipStream]::new($fs4, [System.IO.Compression.CompressionLevel]::Optimal)
        $gz6 = [System.IO.Compression.GZipStream]::new($fs6, [System.IO.Compression.CompressionLevel]::Optimal)
        $w4 = [System.IO.StreamWriter]::new($gz4, $utf8)
        $w6 = [System.IO.StreamWriter]::new($gz6, $utf8)
        # 固定 LF，避免 Windows 上生成 CRLF 影响跨平台产物一致性
        $w4.NewLine = "`n"
        $w6.NewLine = "`n"
        $reader = [System.IO.StreamReader]::new($csv)
        try {
            while ($null -ne ($line = $reader.ReadLine())) {
                if ($line.Length -eq 0) { continue }
                $comma = $line.IndexOf(',')
                if ($comma -lt 0) { continue }
                $start = $line.Substring(0, $comma).Trim('"')
                if ($start.Contains(':')) {
                    $w6.WriteLine($line)
                    $n6++
                } else {
                    $w4.WriteLine($line)
                    $n4++
                }
            }
        } finally { $reader.Dispose() }
    } finally {
        if ($null -ne $w4) { $w4.Dispose() }
        if ($null -ne $w6) { $w6.Dispose() }
        if ($null -ne $gz4) { $gz4.Dispose() }
        if ($null -ne $gz6) { $gz6.Dispose() }
        if ($null -ne $fs4) { $fs4.Dispose() }
        if ($null -ne $fs6) { $fs6.Dispose() }
    }

    if ($n4 -eq 0 -and $n6 -eq 0) {
        throw "拆分后没有数据行，源文件格式可能已变化"
    }

    $notice = @"
DB-IP Lite Country
Source:   https://db-ip.com
Month:    $Month
Fetched:  $((Get-Date).ToUniversalTime().ToString('yyyy-MM-dd HH:mm')) UTC
License:  CC BY 4.0 (https://creativecommons.org/licenses/by/4.0/)
Files:    country-v4.csv.gz ($n4 rows), country-v6.csv.gz ($n6 rows)
Storage:  gzip (frl reads .csv.gz directly)

数据由 DB-IP 提供，使用需保留本署名。
"@
    [System.IO.File]::WriteAllText((Join-Path $outDir 'NOTICE.txt'), $notice, $utf8)

    Write-Host "GeoIP 已准备：$outDir"
    Write-Host "  country-v4.csv.gz  $n4 行"
    Write-Host "  country-v6.csv.gz  $n6 行"
    Write-Host "  NOTICE.txt"
} finally {
    # 清理临时文件；Windows 上偶发句柄释放滞后，重试几次即可，清理失败不能掩盖真正的错误
    for ($i = 0; $i -lt 5; $i++) {
        try {
            if (Test-Path -LiteralPath $tmp) { [System.IO.Directory]::Delete($tmp, $true) }
            break
        } catch {
            Start-Sleep -Milliseconds 200
        }
    }
    if (Test-Path -LiteralPath $tmp) {
        Write-Warning "临时目录未能清理：$tmp"
    }
}

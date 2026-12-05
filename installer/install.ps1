#requires -version 5.1
<#
.SYNOPSIS
    把 Reachly 远程协助安装到当前用户，不需要管理员权限。

.DESCRIPTION
    - 复制 Reachly.exe、LICENSE、README.txt、卸载.cmd、uninstall.ps1 到
      %LOCALAPPDATA%\Programs\Reachly。
    - 创建开始菜单快捷方式「Reachly 远程协助」；桌面快捷方式按询问（默认不建）。
    - 在 HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\Reachly 登记卸载信息，
      让「设置 → 应用 → 安装的应用」能看到并卸载。
    - 只写 HKCU：不写 HKLM、不装服务、不加防火墙规则、不碰开机自启的 Run 值
      （那个值由程序自己的「登录时自动启动」设置负责）。
    - 结束时询问是否立即启动（默认启动）。

.PARAMETER Version
    写入「应用和功能」的版本号；省略时从 Reachly.exe 的版本资源读取。

.PARAMETER DesktopShortcut
    直接创建桌面快捷方式，跳过询问。

.PARAMETER NoLaunch
    安装完成后不启动程序，跳过询问。

.PARAMETER Quiet
    非交互模式：不创建桌面快捷方式、不启动程序。供自动安装使用。

.EXAMPLE
    .\install.ps1 -Quiet
#>
[CmdletBinding()]
param(
    [string]$Version,
    [switch]$DesktopShortcut,
    [switch]$NoLaunch,
    [switch]$Quiet
)

$ErrorActionPreference = 'Stop'

$AppDisplayName = 'Reachly 远程协助'
$AppName = 'Reachly'

# 安装包里的 5 个源文件（与 package.ps1 的清单一致）。安装后不保留安装器本身。
$SourceFiles = @('Reachly.exe', 'LICENSE', 'README.txt', '卸载.cmd', 'uninstall.ps1')

function Get-NormalizedVersion {
    param([string]$Text)
    if ([string]::IsNullOrWhiteSpace($Text)) {
        return $null
    }
    $parts = $Text.Trim().Split('.')
    if ($parts.Length -ge 3) {
        return ($parts[0..2] -join '.')
    }
    return $Text.Trim()
}

$ScriptDir = $PSScriptRoot
$LocalAppData = $env:LOCALAPPDATA
if ([string]::IsNullOrWhiteSpace($LocalAppData)) {
    throw '找不到 LOCALAPPDATA 环境变量，无法确定当前用户的安装目录。'
}
$AppData = $env:APPDATA
if ([string]::IsNullOrWhiteSpace($AppData)) {
    $AppData = [Environment]::GetFolderPath('ApplicationData')
}
if ([string]::IsNullOrWhiteSpace($AppData)) {
    throw '找不到 APPDATA 环境变量，无法创建开始菜单快捷方式。'
}

$Dest = Join-Path $LocalAppData 'Programs\Reachly'
$Exe = Join-Path $Dest 'Reachly.exe'
$UninstallCmd = Join-Path $Dest '卸载.cmd'
$StartMenuDir = Join-Path $AppData 'Microsoft\Windows\Start Menu\Programs'
$StartMenuLnk = Join-Path $StartMenuDir ($AppDisplayName + '.lnk')
$DesktopDir = [Environment]::GetFolderPath('Desktop')
if ([string]::IsNullOrWhiteSpace($DesktopDir)) {
    $DesktopDir = Join-Path $env:USERPROFILE 'Desktop'
}
$DesktopLnk = Join-Path $DesktopDir ($AppDisplayName + '.lnk')
$UninstallKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Reachly'

function New-ReachlyShortcut {
    param(
        [string]$ShortcutPath,
        [string]$TargetPath,
        [string]$WorkingDirectory
    )
    $shell = New-Object -ComObject WScript.Shell
    $shortcut = $null
    try {
        $shortcut = $shell.CreateShortcut($ShortcutPath)
        $shortcut.TargetPath = $TargetPath
        $shortcut.WorkingDirectory = $WorkingDirectory
        $shortcut.IconLocation = $TargetPath
        $shortcut.Description = $AppDisplayName
        $shortcut.Save()
    }
    finally {
        if ($null -ne $shortcut) {
            [void][System.Runtime.InteropServices.Marshal]::ReleaseComObject($shortcut)
        }
        [void][System.Runtime.InteropServices.Marshal]::ReleaseComObject($shell)
    }
}

try {
    # 1. 检查安装包完整性。安装器支持直接被复制到别处，所以源文件必须齐全。
    $missing = @()
    foreach ($name in $SourceFiles) {
        if (-not (Test-Path -LiteralPath (Join-Path $ScriptDir $name))) {
            $missing += $name
        }
    }
    if ($missing.Count -gt 0) {
        throw ('安装包不完整，缺少：' + ($missing -join '、') + '。请重新解压完整安装包后运行 安装.cmd。')
    }

    # 2. 正在运行的旧版本会锁住 exe，先让用户退出（安装器不替用户结束会话）。
    $running = @(Get-Process -Name $AppName -ErrorAction SilentlyContinue)
    if ($running.Count -gt 0) {
        $pids = ($running | ForEach-Object { $_.Id }) -join ', '
        throw ('Reachly 正在运行（PID: ' + $pids + '）。请先退出程序，再重新运行安装。')
    }

    # 3. 版本号：命令行优先，其次 exe 的版本资源，最后退回 0.1.0。
    if ([string]::IsNullOrWhiteSpace($Version)) {
        $sourceExe = Join-Path $ScriptDir 'Reachly.exe'
        $versionInfo = (Get-Item -LiteralPath $sourceExe).VersionInfo
        if ($null -ne $versionInfo) {
            $Version = Get-NormalizedVersion $versionInfo.ProductVersion
        }
    }
    $Version = Get-NormalizedVersion $Version
    if ([string]::IsNullOrWhiteSpace($Version)) {
        $Version = '0.1.0'
    }

    # 4. 复制文件。目录里的旧文件被覆盖，用户数据不在这里。
    New-Item -ItemType Directory -Path $Dest -Force | Out-Null
    foreach ($name in $SourceFiles) {
        Copy-Item -LiteralPath (Join-Path $ScriptDir $name) -Destination (Join-Path $Dest $name) -Force
    }

    # 5. 开始菜单快捷方式（必需），桌面快捷方式（询问，默认不建）。
    New-Item -ItemType Directory -Path $StartMenuDir -Force | Out-Null
    New-ReachlyShortcut -ShortcutPath $StartMenuLnk -TargetPath $Exe -WorkingDirectory $Dest

    $makeDesktopShortcut = $false
    if ($DesktopShortcut) {
        $makeDesktopShortcut = $true
    }
    elseif (-not $Quiet) {
        $answer = Read-Host '是否在桌面上也创建快捷方式？(y/N)'
        if ($answer -match '^(y|yes|是)$') {
            $makeDesktopShortcut = $true
        }
    }
    if ($makeDesktopShortcut) {
        New-Item -ItemType Directory -Path $DesktopDir -Force | Out-Null
        New-ReachlyShortcut -ShortcutPath $DesktopLnk -TargetPath $Exe -WorkingDirectory $Dest
    }

    # 6. 卸载登记：只写 HKCU，当前用户可见，不需要管理员。
    New-Item -Path $UninstallKey -Force | Out-Null
    $stringValues = @{
        DisplayName     = $AppDisplayName
        DisplayVersion  = $Version
        Publisher       = 'Reachly'
        InstallLocation = $Dest
        UninstallString = '"' + $UninstallCmd + '"'
        DisplayIcon     = '"' + $Exe + '"'
    }
    foreach ($name in $stringValues.Keys) {
        New-ItemProperty -Path $UninstallKey -Name $name -Value $stringValues[$name] -PropertyType String -Force | Out-Null
    }
    New-ItemProperty -Path $UninstallKey -Name 'NoModify' -Value 1 -PropertyType DWord -Force | Out-Null
    New-ItemProperty -Path $UninstallKey -Name 'NoRepair' -Value 1 -PropertyType DWord -Force | Out-Null

    # 7. 结果。
    Write-Host ''
    Write-Host ('Reachly 远程协助 ' + $Version + ' 已安装。') -ForegroundColor Green
    Write-Host ('安装目录：' + $Dest)
    Write-Host ('开始菜单：' + $StartMenuLnk)
    if ($makeDesktopShortcut) {
        Write-Host ('桌面快捷方式：' + $DesktopLnk)
    }
    Write-Host ('卸载：设置 → 应用 → 安装的应用 → ' + $AppDisplayName + '，或运行 ' + $UninstallCmd)

    # 8. 启动（询问，默认启动）。安装器不等待程序退出。
    $launch = $false
    if ($NoLaunch -or $Quiet) {
        $launch = $false
    }
    else {
        $answer = Read-Host '现在启动 Reachly？(Y/n)'
        if ($answer -notmatch '^(n|no|否)$') {
            $launch = $true
        }
    }
    if ($launch) {
        Start-Process -FilePath $Exe -WorkingDirectory $Dest
        Write-Host '已启动 Reachly。'
    }

    exit 0
}
catch {
    Write-Host ''
    Write-Host ('安装失败：' + $_.Exception.Message) -ForegroundColor Red
    exit 1
}

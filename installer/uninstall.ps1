#requires -version 5.1
<#
.SYNOPSIS
    卸载当前用户的 Reachly 远程协助。

.DESCRIPTION
    1. 结束 Reachly 进程：先结束 --engine 子进程（隐藏、没有窗口），再关外壳窗口；
       最多等 5 秒，仍未退出则强制结束。
    2. 删除开始菜单与桌面快捷方式、卸载登记键、开机自启的 Run 值、安装目录。
    3. 保留 %LOCALAPPDATA%\Reachly（配置、身份、日志），并打印其路径与删除方法。

    不写 HKLM、不删用户数据、不需要管理员权限。

.PARAMETER Quiet
    非交互模式。卸载脚本本身不提问；该开关用于让 卸载.cmd 不在结尾 pause。

.PARAMETER KeepLauncher
    内部开关，由 卸载.cmd 在「从已打开的 cmd 窗口运行」时传入：先清空安装目录的内容，
    只留下正在执行的 卸载.cmd，再由一个隐藏的短命进程在 cmd 退出后删除文件夹。
    这样 cmd 不会因为批处理文件被删掉而报「系统找不到指定的路径」。

.EXAMPLE
    .\uninstall.ps1 -Quiet
#>
[CmdletBinding()]
param(
    [switch]$Quiet,
    [switch]$KeepLauncher
)

$ErrorActionPreference = 'Stop'

$AppDisplayName = 'Reachly 远程协助'
$AppName = 'Reachly'

$LocalAppData = $env:LOCALAPPDATA
if ([string]::IsNullOrWhiteSpace($LocalAppData)) {
    throw '找不到 LOCALAPPDATA 环境变量，无法确定安装目录。'
}
$AppData = $env:APPDATA
if ([string]::IsNullOrWhiteSpace($AppData)) {
    $AppData = [Environment]::GetFolderPath('ApplicationData')
}
$DesktopDir = [Environment]::GetFolderPath('Desktop')
if ([string]::IsNullOrWhiteSpace($DesktopDir)) {
    $DesktopDir = Join-Path $env:USERPROFILE 'Desktop'
}

$Dest = Join-Path $LocalAppData 'Programs\Reachly'
$DataDir = Join-Path $LocalAppData 'Reachly'
$StartMenuLnk = Join-Path (Join-Path $AppData 'Microsoft\Windows\Start Menu\Programs') ($AppDisplayName + '.lnk')
$DesktopLnk = Join-Path $DesktopDir ($AppDisplayName + '.lnk')
$UninstallKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Reachly'
$RunKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$LauncherName = '卸载.cmd'

function Stop-ReachlyProcesses {
    # Get-CimInstance 能读到 CommandLine，用来区分引擎子进程与外壳；读不到时退回
    # Get-Process（例如权限不足），此时按外壳处理也足够安全。
    $processes = @()
    try {
        $processes = @(Get-CimInstance -ClassName Win32_Process -Filter "Name = 'Reachly.exe'" -ErrorAction Stop)
    }
    catch {
        foreach ($process in @(Get-Process -Name $AppName -ErrorAction SilentlyContinue)) {
            $processes += [pscustomobject]@{ ProcessId = $process.Id; CommandLine = '' }
        }
    }

    $engines = @($processes | Where-Object { $_.CommandLine -and ($_.CommandLine -match '--engine') })
    $shells = @($processes | Where-Object { -not ($_.CommandLine -and ($_.CommandLine -match '--engine')) })

    # 先结束引擎：外壳还在时引擎的 stdin 是打开的，不会自己走 EOF 退出路径。
    foreach ($process in $engines) {
        Stop-Process -Id $process.ProcessId -Force -ErrorAction SilentlyContinue
    }

    # 再关外壳窗口，让它走正常的退出流程（有活动会话时会先弹确认框）。
    foreach ($process in $shells) {
        $running = Get-Process -Id $process.ProcessId -ErrorAction SilentlyContinue
        if ($null -ne $running) {
            try {
                [void]$running.CloseMainWindow()
            }
            catch {
                # 没有主窗口（或已退出）时忽略，下面的等待与强杀会兜底。
            }
        }
    }

    # 最多等 5 秒；超时后强制结束剩下的进程。
    $deadline = (Get-Date).AddSeconds(5)
    while ((Get-Date) -lt $deadline) {
        if (@(Get-Process -Name $AppName -ErrorAction SilentlyContinue).Count -eq 0) {
            break
        }
        Start-Sleep -Milliseconds 200
    }
    $remaining = @(Get-Process -Name $AppName -ErrorAction SilentlyContinue)
    foreach ($process in $remaining) {
        Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue
    }
    if ($remaining.Count -gt 0) {
        Start-Sleep -Milliseconds 300
    }

    $left = @(Get-Process -Name $AppName -ErrorAction SilentlyContinue)
    if ($left.Count -gt 0) {
        $pids = ($left | ForEach-Object { $_.Id }) -join ', '
        throw ('无法结束 Reachly 进程（PID: ' + $pids + '）。请手动退出程序后重试。')
    }
    return $processes.Count
}

function Remove-PathIfExists {
    param([string]$Path)
    if (Test-Path -LiteralPath $Path) {
        Remove-Item -LiteralPath $Path -Recurse -Force
        Write-Host ('已删除：' + $Path)
    }
}

function Remove-UninstallRegistration {
    if (Test-Path $UninstallKey) {
        Remove-Item -Path $UninstallKey -Recurse -Force
        Write-Host ('已删除卸载登记：' + $UninstallKey)
    }
}

function Remove-InstallFolderAfterExit {
    # 只用于 KeepLauncher 模式：同步删掉安装目录里的所有内容，只留下正在被 cmd.exe
    # 读取的 卸载.cmd；随后启动一个隐藏进程，等 cmd 退出后再删空文件夹。
    # 卸载登记最后删：只有目录真的删掉了才移除它，失败时还能从「应用和功能」重试。
    if (-not (Test-Path -LiteralPath $Dest)) {
        Remove-UninstallRegistration
        return
    }
    $children = @(Get-ChildItem -LiteralPath $Dest -Force -ErrorAction SilentlyContinue)
    foreach ($child in $children) {
        if ($child.Name -ne $LauncherName) {
            Remove-Item -LiteralPath $child.FullName -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
    Write-Host ('已清理安装目录内容：' + $Dest)
    Write-Host '卸载脚本所在的空文件夹会在本次卸载窗口关闭后自动删除，随后移除卸载登记。'

    $escapedDest = $Dest.Replace("'", "''")
    $escapedKey = $UninstallKey.Replace("'", "''")
    $cleanup = "Start-Sleep -Milliseconds 1500; Remove-Item -LiteralPath '" + $escapedDest + "' -Recurse -Force -ErrorAction SilentlyContinue; if (-not (Test-Path -LiteralPath '" + $escapedDest + "')) { Remove-Item -LiteralPath '" + $escapedKey + "' -Recurse -Force -ErrorAction SilentlyContinue }"
    $hostExe = $null
    try {
        $hostExe = (Get-Process -Id $PID).Path
    }
    catch {
        $hostExe = $null
    }
    if ([string]::IsNullOrWhiteSpace($hostExe)) {
        $hostExe = [System.Diagnostics.Process]::GetCurrentProcess().MainModule.FileName
    }
    Start-Process -FilePath $hostExe -ArgumentList @('-NoProfile', '-WindowStyle', 'Hidden', '-Command', $cleanup) -WindowStyle Hidden | Out-Null
}

try {
    Write-Host '正在停止 Reachly...'
    $stopped = Stop-ReachlyProcesses
    if ($stopped -gt 0) {
        Write-Host ('已结束 ' + $stopped + ' 个 Reachly 进程。')
    }
    else {
        Write-Host '没有正在运行的 Reachly 进程。'
    }

    # 快捷方式：两个都尝试，没建过桌面快捷方式时只是跳过。
    Remove-PathIfExists -Path $StartMenuLnk
    Remove-PathIfExists -Path $DesktopLnk

    # 程序设置的「登录时自动启动」写在 Run 里；安装器不写它，但卸载必须清掉。
    if (Test-Path $RunKey) {
        $runValue = Get-ItemProperty -Path $RunKey -Name $AppName -ErrorAction SilentlyContinue
        if ($null -ne $runValue) {
            Remove-ItemProperty -Path $RunKey -Name $AppName -ErrorAction Stop
            Write-Host ('已删除开机自启：' + $RunKey + '\' + $AppName)
        }
    }

    # 安装目录先删，卸载登记最后删：目录删不掉时登记还在，用户可以从
    # 「设置 → 应用」再触发一次卸载。
    if ($KeepLauncher) {
        Remove-InstallFolderAfterExit
    }
    else {
        Remove-PathIfExists -Path $Dest
        Remove-UninstallRegistration
    }

    Write-Host ''
    Write-Host 'Reachly 远程协助已卸载。' -ForegroundColor Green
    if (Test-Path -LiteralPath $DataDir) {
        Write-Host ('配置与身份数据保留在：' + $DataDir)
    }
    else {
        Write-Host ('配置与身份数据目录（本次未创建）：' + $DataDir)
    }
    Write-Host '如确认不再使用，可删除该目录：rmdir /s /q "%LOCALAPPDATA%\Reachly"'

    exit 0
}
catch {
    Write-Host ''
    Write-Host ('卸载失败：' + $_.Exception.Message) -ForegroundColor Red
    exit 1
}

param(
    [string]$Exe = "C:\wanghuazheng\reachly\.agents\worktrees\m6-client\target\debug\Reachly.exe",
    [string]$ServerExe = "C:\wanghuazheng\reachly\.agents\worktrees\m6-client\target\debug\reachly-signaling-server.exe"
)

$ErrorActionPreference = "Stop"
Add-Type @'
using System;
using System.Text;
using System.Runtime.InteropServices;

public static class Probe13c {
    public delegate bool EnumProc(IntPtr hwnd, IntPtr lParam);
    [DllImport("user32.dll")]
    public static extern bool EnumWindows(EnumProc cb, IntPtr lParam);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)]
    public static extern int GetWindowText(IntPtr h, StringBuilder sb, int max);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)]
    public static extern int GetClassName(IntPtr h, StringBuilder sb, int max);
    [DllImport("user32.dll")]
    public static extern bool PostMessage(IntPtr h, uint msg, IntPtr w, IntPtr l);
    [DllImport("user32.dll")]
    public static extern bool IsWindow(IntPtr h);
    [DllImport("user32.dll")]
    public static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")]
    public static extern bool IsWindowEnabled(IntPtr h);
    [DllImport("user32.dll")]
    public static extern IntPtr GetDlgItem(IntPtr h, int id);
    [DllImport("user32.dll")]
    public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
}
'@

$script:failures = [System.Collections.Generic.List[string]]::new()
function Check([string]$name, [bool]$ok, [string]$detail = "") {
    if ($ok) { Write-Output ("PASS  {0}  {1}" -f $name, $detail) }
    else {
        Write-Output ("FAIL  {0}  {1}" -f $name, $detail)
        $script:failures.Add($name)
    }
}
function Get-Text([IntPtr]$h) {
    $sb = [System.Text.StringBuilder]::new(1024)
    [void][Probe13c]::GetWindowText($h, $sb, 1024)
    $sb.ToString()
}
function Find-AppWindow([string]$cls, [uint32]$processId, [object]$title = $null, [int]$timeoutMs = 10000) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        $script:wantClass = $cls
        $script:wantPid = $processId
        $script:wantTitle = $title
        $script:foundWindow = [IntPtr]::Zero
        $cb = [Probe13c+EnumProc]{
            param([IntPtr]$h, [IntPtr]$l)
            if ($script:foundWindow -ne [IntPtr]::Zero) { return $true }
            $ownerPid = [uint32]0
            [void][Probe13c]::GetWindowThreadProcessId($h, [ref]$ownerPid)
            if ($ownerPid -ne $script:wantPid) { return $true }
            if (-not [Probe13c]::IsWindowVisible($h)) { return $true }
            $sb = [System.Text.StringBuilder]::new(256)
            [void][Probe13c]::GetClassName($h, $sb, 256)
            if ($sb.ToString() -ne $script:wantClass) { return $true }
            if ($null -ne $script:wantTitle) {
                $tb = [System.Text.StringBuilder]::new(512)
                [void][Probe13c]::GetWindowText($h, $tb, 512)
                if ($tb.ToString() -ne $script:wantTitle) { return $true }
            }
            $script:foundWindow = $h
            return $true
        }
        [void][Probe13c]::EnumWindows($cb, [IntPtr]::Zero)
        if ($script:foundWindow -ne [IntPtr]::Zero) { return $script:foundWindow }
        Start-Sleep -Milliseconds 20
    }
    return [IntPtr]::Zero
}
function Wait-Port([int]$port, [int]$timeoutMs) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        $client = [System.Net.Sockets.TcpClient]::new()
        try {
            $task = $client.ConnectAsync("127.0.0.1", $port)
            if ($task.Wait(300) -and $client.Connected) { return $true }
        } catch { } finally { $client.Dispose() }
        Start-Sleep -Milliseconds 100
    }
    return $false
}
function Get-Children([int]$parentPid) {
    @(Get-CimInstance Win32_Process -Filter "Name='Reachly.exe'" -ErrorAction SilentlyContinue |
        Where-Object { $_.ParentProcessId -eq $parentPid })
}
function Wait-Child([int]$parentPid, [string]$pattern, [int]$timeoutMs) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        $match = Get-Children $parentPid | Where-Object { $_.CommandLine -like $pattern }
        if ($match) { return @($match)[0] }
        Start-Sleep -Milliseconds 50
    }
    return $null
}
function Wait-NoChild([int]$parentPid, [string]$pattern, [int]$timeoutMs) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        if (-not (Get-Children $parentPid | Where-Object { $_.CommandLine -like $pattern })) { return $true }
        Start-Sleep -Milliseconds 50
    }
    return $false
}

$WM_COMMAND = 0x0111
$WM_CLOSE = 0x0010
$tempRoot = Join-Path $env:TEMP ("reachly-task13c-" + [guid]::NewGuid().ToString("N"))
$dataDir = Join-Path $tempRoot "Reachly"
New-Item -ItemType Directory -Path $dataDir -Force | Out-Null
@"
[connection]
signaling=ws://127.0.0.1:8080/ws
turn=

[stream]
quality=smooth
display=0

[app]
autostart=false
"@ | Set-Content -Path (Join-Path $dataDir "config.ini") -Encoding ascii
$exeFull = (Resolve-Path $Exe).Path
$serverFull = (Resolve-Path $ServerExe).Path
$clientLog = Join-Path $dataDir "logs\client.log"
Write-Output ("TEMP={0}" -f $tempRoot)

$script:server = $null
$script:shell = $null
try {
    $script:server = Start-Process -FilePath $serverFull -PassThru -WindowStyle Hidden `
        -RedirectStandardOutput (Join-Path $tempRoot "server.out") `
        -RedirectStandardError (Join-Path $tempRoot "server.err")
    Check "signaling server listens" (Wait-Port 8080 10000) ("pid=" + $script:server.Id)

    $oldLocalAppData = $env:LOCALAPPDATA
    $oldRustLog = $env:RUST_LOG
    $env:LOCALAPPDATA = $tempRoot
    $env:RUST_LOG = "debug"
    try { $script:shell = Start-Process -FilePath $exeFull -PassThru } finally {
        $env:LOCALAPPDATA = $oldLocalAppData
        $env:RUST_LOG = $oldRustLog
    }
    $shellPid = $script:shell.Id
    Write-Output ("SHELL_PID={0}" -f $shellPid)

    $main = Find-AppWindow "ReachlyShellWindow" $shellPid "Reachly" 15000
    Check "main window appears" ($main -ne [IntPtr]::Zero)
    if ($main -eq [IntPtr]::Zero) { throw "no window" }

    # 等 agent 真的发出 evt ready（events 模式下它会同时往 stderr 写人类可读行，落在 agent.log），
    # 然后立刻点「停止被控」。外壳可能还停在 Starting / 尚未处理 Ready 的 50 ms tick 里，
    # 这正是「stop 消费 Exited、下一轮 drain 重放 Ready」的现场。
    $agentLog = Join-Path $dataDir "logs\agent.log"
    $deadline = [DateTime]::UtcNow.AddSeconds(20)
    while ([DateTime]::UtcNow -lt $deadline) {
        if (Test-Path $agentLog) {
            $agentText = Get-Content $agentLog -Raw
            if ($agentText -match 'agent waiting for a controller') { break }
        }
        Start-Sleep -Milliseconds 10
    }
    $readySeen = (Test-Path $agentLog) -and ((Get-Content $agentLog -Raw) -match 'agent waiting for a controller')
    Check "the agent emitted evt ready before the stop" $readySeen
    $procCount = @(Get-Process -Name Reachly -ErrorAction SilentlyContinue).Count
    Check "shell + agent are both alive before the stop" ($procCount -ge 2) ("count=" + $procCount)
    [void][Probe13c]::PostMessage($main, $WM_COMMAND, [IntPtr]1004, [IntPtr]::Zero)
    Check "stop while Starting removes the agent (<= 8 s)" (Wait-NoChild $shellPid "*--engine agent*" 8000)
    # 等几轮 50 ms tick：若死引擎的 Ready 被重放，界面会回到 Waiting 并启用密码复制。
    Start-Sleep -Milliseconds 1500
    $copyPw = [Probe13c]::GetDlgItem($main, 1003)
    $start = [Probe13c]::GetDlgItem($main, 1005)
    $stop = [Probe13c]::GetDlgItem($main, 1004)
    Check "post-exit Ready does not resurrect a dead engine" (-not [Probe13c]::IsWindowEnabled($copyPw))
    Check "the card ends in Idle/Failed with the start button" (([Probe13c]::IsWindowVisible($start)) -and [Probe13c]::IsWindowEnabled($start))
    Check "the stop button is hidden after the stop" (-not [Probe13c]::IsWindowVisible($stop))
    Check "shell survives the stop" (-not $script:shell.HasExited)

    # Important 1：RUST_LOG=debug 时外壳的 client.log 必须真的有内容。
    $deadline = [DateTime]::UtcNow.AddSeconds(5)
    while ([DateTime]::UtcNow -lt $deadline -and -not (Test-Path $clientLog)) { Start-Sleep -Milliseconds 100 }
    Check "client.log exists" (Test-Path $clientLog) $clientLog
    $logText = if (Test-Path $clientLog) { Get-Content $clientLog -Raw } else { "" }
    Check "client.log receives the shell's debug events" ($logText -match 'created the Reachly shell window') ("len=" + $logText.Length)

    # 重新开启被控 → 等待就绪（Waiting，但不属于「活动会话」）。
    [void][Probe13c]::PostMessage($main, $WM_COMMAND, [IntPtr]1005, [IntPtr]::Zero)
    Check "start brings the agent back" ($null -ne (Wait-Child $shellPid "*--engine agent*" 15000))
    $deadline = [DateTime]::UtcNow.AddSeconds(20)
    while ([DateTime]::UtcNow -lt $deadline -and -not [Probe13c]::IsWindowEnabled($copyPw)) { Start-Sleep -Milliseconds 100 }
    Check "the restarted agent reaches Waiting" ([Probe13c]::IsWindowEnabled($copyPw))

    # 仅等待时关窗口：不弹「正在被控」，直接停引擎退出。
    $agentNow = Get-Children $shellPid | Where-Object { $_.CommandLine -like "*--engine agent*" } | Select-Object -First 1
    $agentPid = if ($agentNow) { $agentNow.ProcessId } else { 0 }
    [void][Probe13c]::PostMessage($main, $WM_CLOSE, [IntPtr]::Zero, [IntPtr]::Zero)
    Start-Sleep -Milliseconds 900
    $dialog = Find-AppWindow "#32770" $shellPid "Reachly" 500
    Check "closing while merely waiting shows no exit prompt" ($dialog -eq [IntPtr]::Zero)
    Check "the shell exits without the prompt" ($script:shell.WaitForExit(12000)) ("exit=" + $(if ($script:shell.HasExited) { $script:shell.ExitCode } else { "timeout" }))
    $deadline = [DateTime]::UtcNow.AddSeconds(6)
    while ([DateTime]::UtcNow -lt $deadline -and $agentPid -ne 0 -and $null -ne (Get-Process -Id $agentPid -ErrorAction SilentlyContinue)) { Start-Sleep -Milliseconds 100 }
    Check "closing leaves no engine child after <= 6 s" ($agentPid -eq 0 -or $null -eq (Get-Process -Id $agentPid -ErrorAction SilentlyContinue))
} catch {
    Write-Output ("PROBE_ERROR=" + $_.Exception.Message)
    $script:failures.Add("probe exception")
} finally {
    if ($script:shell -and -not $script:shell.HasExited) { try { $script:shell.Kill() } catch { } }
    if ($script:server -and -not $script:server.HasExited) { try { $script:server.Kill() } catch { } }
    Get-CimInstance Win32_Process -Filter "Name='Reachly.exe'" -ErrorAction SilentlyContinue |
        Where-Object { $_.CommandLine -like "*--engine*" -and $script:shell -and $_.ParentProcessId -eq $script:shell.Id } |
        ForEach-Object { try { Stop-Process -Id $_.ProcessId -Force } catch { } }
    if (Test-Path $clientLog) {
        Copy-Item $clientLog (Join-Path $PSScriptRoot "task-13-fix-client.log") -Force -ErrorAction SilentlyContinue
    }
    if (Test-Path $tempRoot) { Remove-Item -Recurse -Force $tempRoot -ErrorAction SilentlyContinue }
}

if ($script:failures.Count -eq 0) {
    Write-Output "RESULT=PASS"
    exit 0
} else {
    Write-Output ("RESULT=FAIL count={0} names={1}" -f $script:failures.Count, ($script:failures -join ", "))
    exit 1
}

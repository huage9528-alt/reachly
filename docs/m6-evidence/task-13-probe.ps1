param(
    [string]$Exe = "C:\wanghuazheng\reachly\.agents\worktrees\m6-client\target\debug\Reachly.exe",
    [string]$ServerExe = "C:\wanghuazheng\reachly\.agents\worktrees\m6-client\target\debug\reachly-signaling-server.exe",
    [string]$ControllerExe = "C:\wanghuazheng\reachly\.agents\worktrees\m6-client\target\debug\reachly-controller.exe",
    [string]$AgentExe = "C:\wanghuazheng\reachly\.agents\worktrees\m6-client\target\debug\reachly-agent.exe",
    [string]$ShotDir = "C:\wanghuazheng\reachly\.agents\worktrees\m6-client\.superpowers\sdd\2026-12-05-reachly-m6-client"
)

$ErrorActionPreference = "Stop"
Add-Type @'
using System;
using System.Text;
using System.Runtime.InteropServices;

public static class Probe13 {
    public delegate bool EnumProc(IntPtr hwnd, IntPtr lParam);
    [DllImport("user32.dll")]
    public static extern bool EnumWindows(EnumProc cb, IntPtr lParam);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)]
    public static extern int GetWindowText(IntPtr h, StringBuilder sb, int max);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)]
    public static extern int GetClassName(IntPtr h, StringBuilder sb, int max);
    [DllImport("user32.dll", CharSet=CharSet.Unicode, EntryPoint="SendMessageW")]
    public static extern IntPtr SendMessageStr(IntPtr h, uint msg, IntPtr w, string l);
    [DllImport("user32.dll")]
    public static extern IntPtr SendMessage(IntPtr h, uint msg, IntPtr w, IntPtr l);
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
    [void][Probe13]::GetWindowText($h, $sb, 1024)
    $sb.ToString()
}
function Get-Class([IntPtr]$h) {
    $sb = [System.Text.StringBuilder]::new(256)
    [void][Probe13]::GetClassName($h, $sb, 256)
    $sb.ToString()
}
function Find-AppWindow([string]$cls, [uint32]$processId, [object]$title = $null, [int]$timeoutMs = 10000) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        $script:wantClass = $cls
        $script:wantPid = $processId
        $script:wantTitle = $title
        $script:foundWindow = [IntPtr]::Zero
        $cb = [Probe13+EnumProc]{
            param([IntPtr]$h, [IntPtr]$l)
            if ($script:foundWindow -ne [IntPtr]::Zero) { return $true }
            $ownerPid = [uint32]0
            [void][Probe13]::GetWindowThreadProcessId($h, [ref]$ownerPid)
            if ($ownerPid -ne $script:wantPid) { return $true }
            if (-not [Probe13]::IsWindowVisible($h)) { return $true }
            if ((Get-Class $h) -ne $script:wantClass) { return $true }
            if ($null -ne $script:wantTitle -and (Get-Text $h) -ne $script:wantTitle) { return $true }
            $script:foundWindow = $h
            return $true
        }
        [void][Probe13]::EnumWindows($cb, [IntPtr]::Zero)
        if ($script:foundWindow -ne [IntPtr]::Zero) { return $script:foundWindow }
        Start-Sleep -Milliseconds 50
    }
    return [IntPtr]::Zero
}
function Wait-Gone([IntPtr]$h, [int]$timeoutMs = 10000) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        if (-not [Probe13]::IsWindow($h)) { return $true }
        Start-Sleep -Milliseconds 50
    }
    return $false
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
function Wait-Child([int]$parentPid, [string]$commandPattern, [int]$timeoutMs) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        $match = Get-Children $parentPid | Where-Object { $_.CommandLine -like $commandPattern }
        if ($match) { return @($match)[0] }
        Start-Sleep -Milliseconds 100
    }
    return $null
}
function Wait-NoChild([int]$parentPid, [string]$commandPattern, [int]$timeoutMs) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        if (-not (Get-Children $parentPid | Where-Object { $_.CommandLine -like $commandPattern })) { return $true }
        Start-Sleep -Milliseconds 100
    }
    return $false
}
function Get-Clip {
    try { return (Get-Clipboard -Raw -ErrorAction Stop) } catch { return "" }
}
function Click-DialogButton([IntPtr]$dialog, [int]$id) {
    $button = [Probe13]::GetDlgItem($dialog, $id)
    if ($button -ne [IntPtr]::Zero) {
        # BM_CLICK
        [void][Probe13]::SendMessage($button, 0x00F5, [IntPtr]::Zero, [IntPtr]::Zero)
        return $true
    }
    # MessageBox classic dialog procedure also accepts the button id as a WM_COMMAND.
    [void][Probe13]::PostMessage($dialog, 0x0111, [IntPtr]$id, [IntPtr]::Zero)
    return $false
}

$WM_COMMAND = 0x0111
$WM_CLOSE = 0x0010
$WM_SETTEXT = 0x000C

$script:server = $null
$script:shell = $null
$agent2 = $null
$ctlOut = $null
$ctlErr = $null
$tempRoot = Join-Path $env:TEMP ("reachly-task13-" + [guid]::NewGuid().ToString("N"))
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
$controllerFull = (Resolve-Path $ControllerExe).Path
$agentExeFull = (Resolve-Path $AgentExe).Path
Write-Output ("TEMP={0}" -f $tempRoot)
Write-Output ("EXE={0}" -f $exeFull)

try {
    $script:server = Start-Process -FilePath $serverFull -PassThru -WindowStyle Hidden `
        -RedirectStandardOutput (Join-Path $tempRoot "server.out") `
        -RedirectStandardError (Join-Path $tempRoot "server.err")
    Check "signaling server listens on 8080" (Wait-Port 8080 10000) ("pid=" + $script:server.Id)

    $oldLocalAppData = $env:LOCALAPPDATA
    $env:LOCALAPPDATA = $tempRoot
    try { $script:shell = Start-Process -FilePath $exeFull -PassThru } finally { $env:LOCALAPPDATA = $oldLocalAppData }
    $shellPid = $script:shell.Id
    Write-Output ("SHELL_PID={0}" -f $shellPid)

    $main = Find-AppWindow "ReachlyShellWindow" $shellPid "Reachly" 15000
    Check "main window appears with title Reachly" ($main -ne [IntPtr]::Zero) ("hwnd=" + $main)
    if ($main -eq [IntPtr]::Zero) { throw "main window missing" }

    $agent = Wait-Child $shellPid "*--engine agent*" 20000
    Check "agent engine child appears" ($null -ne $agent) ($(if ($agent) { "pid=" + $agent.ProcessId } else { "missing" }))
    if ($null -eq $agent) { throw "agent child missing" }
    Write-Output ("AGENT_CMDLINE=" + $agent.CommandLine)
    Check "agent argv has --events" ($agent.CommandLine -like "*--events*")
    Check "agent argv has --identity" ($agent.CommandLine -like "*--identity*")
    Check "agent argv has no password" ($agent.CommandLine -notlike "*password*")
    Check "two Reachly processes total" (@(Get-Children $shellPid).Count -eq 1) ("children=" + @(Get-Children $shellPid).Count)

    $copyId = [Probe13]::GetDlgItem($main, 1002)
    $copyPw = [Probe13]::GetDlgItem($main, 1003)
    $stop = [Probe13]::GetDlgItem($main, 1004)
    $start = [Probe13]::GetDlgItem($main, 1005)
    $connect = [Probe13]::GetDlgItem($main, 1001)
    $editTarget = [Probe13]::GetDlgItem($main, 1010)
    $editPassword = [Probe13]::GetDlgItem($main, 1011)

    # 等 evt ready 被外壳消费：密码可复制就是证据。
    $deadline = [DateTime]::UtcNow.AddSeconds(25)
    while ([DateTime]::UtcNow -lt $deadline -and -not [Probe13]::IsWindowEnabled($copyPw)) { Start-Sleep -Milliseconds 100 }
    Check "password copy enabled after evt ready" ([Probe13]::IsWindowEnabled($copyPw))

    [void][Probe13]::PostMessage($main, $WM_COMMAND, [IntPtr]1002, [IntPtr]::Zero)
    Start-Sleep -Milliseconds 300
    $deviceId = (Get-Clip).Trim()
    [void][Probe13]::PostMessage($main, $WM_COMMAND, [IntPtr]1003, [IntPtr]::Zero)
    Start-Sleep -Milliseconds 300
    $password1 = (Get-Clip).Trim()
    Write-Output ("DEVICE_ID='{0}' PASSWORD1='{1}'" -f $deviceId, $password1)
    Check "copy ID puts 9 digits on the clipboard" ($deviceId -match '^\d{9}$')
    Check "copy password puts 8 digits on the clipboard" ($password1 -match '^\d{8}$')

    Check "start button hidden while waiting" (-not [Probe13]::IsWindowVisible($start))
    Check "stop button visible and enabled while waiting" (([Probe13]::IsWindowVisible($stop)) -and [Probe13]::IsWindowEnabled($stop))
    Check "connect button enabled while waiting" ([Probe13]::IsWindowEnabled($connect))

    # ---- CLI controller connects to the shell's agent ----
    $ctlOut = Join-Path $tempRoot "controller.out"
    $ctlErr = Join-Path $tempRoot "controller.err"
    $ctl = Start-Process -FilePath $controllerFull -PassThru `
        -ArgumentList @('--url', 'ws://127.0.0.1:8080/ws', '--target', $deviceId, '--password', $password1) `
        -RedirectStandardOutput $ctlOut -RedirectStandardError $ctlErr
    Write-Output ("CONTROLLER_PID={0}" -f $ctl.Id)
    $ctlWindow = Find-AppWindow "ReachlyControllerWindow" $ctl.Id $null 30000
    $ctlExited = $ctl.HasExited
    Check "controller CLI reaches media_ready (video window)" ($ctlWindow -ne [IntPtr]::Zero) ("hwnd=" + $ctlWindow + " exited=" + $ctlExited)
    $logPath = Join-Path $dataDir "logs\agent.log"
    $agentLog = if (Test-Path $logPath) { Get-Content $logPath -Raw } else { "" }
    $ctlErrText = if (Test-Path $ctlErr) { Get-Content $ctlErr -Raw } else { "" }
    Write-Output ("AGENT_LOG_TAIL=" + (($agentLog -split "`r?`n" | Select-Object -Last 4) -join " | "))
    Write-Output ("CONTROLLER_STDERR_TAIL=" + (($ctlErrText -split "`r?`n" | Where-Object { $_ } | Select-Object -Last 4) -join " | "))
    Check "agent log mentions the controller session" ($agentLog -match 'session') ("len=" + $agentLog.Length)

    if ($ctlWindow -ne [IntPtr]::Zero) {
        [void][Probe13]::PostMessage($ctlWindow, $WM_CLOSE, [IntPtr]::Zero, [IntPtr]::Zero)
    } elseif (-not $ctl.HasExited) {
        try { $ctl.Kill() } catch { }
    }
    Check "controller CLI exits after closing its window" ($ctl.WaitForExit(15000)) ("exit=" + $(if ($ctl.HasExited) { $ctl.ExitCode } else { "timeout" }))
    Start-Sleep -Milliseconds 800
    Check "agent survives the controller leaving" ($null -ne (Get-Process -Id $agent.ProcessId -ErrorAction SilentlyContinue))

    # ---- stop / start from the shell buttons ----
    [void][Probe13]::PostMessage($main, $WM_COMMAND, [IntPtr]1004, [IntPtr]::Zero)
    Check "stop button stops the agent engine (<= 7 s)" (Wait-NoChild $shellPid "*--engine agent*" 7000)
    Check "shell survives the stop" (-not $script:shell.HasExited)
    Check "start button appears and is enabled after stop" (([Probe13]::IsWindowVisible($start)) -and [Probe13]::IsWindowEnabled($start))
    Check "stop button hidden after stop" (-not [Probe13]::IsWindowVisible($stop))
    Check "password copy disabled without a password" (-not [Probe13]::IsWindowEnabled($copyPw))
    [void][Probe13]::PostMessage($main, $WM_COMMAND, [IntPtr]1003, [IntPtr]::Zero)
    Start-Sleep -Milliseconds 200
    Check "copy password is a no-op without a password" (((Get-Clip).Trim()) -eq $password1)

    [void][Probe13]::PostMessage($main, $WM_COMMAND, [IntPtr]1005, [IntPtr]::Zero)
    $agent2 = Wait-Child $shellPid "*--engine agent*" 20000
    Check "start button restarts the agent engine" ($null -ne $agent2)
    $deadline = [DateTime]::UtcNow.AddSeconds(25)
    while ([DateTime]::UtcNow -lt $deadline -and -not [Probe13]::IsWindowEnabled($copyPw)) { Start-Sleep -Milliseconds 100 }
    [void][Probe13]::PostMessage($main, $WM_COMMAND, [IntPtr]1003, [IntPtr]::Zero)
    Start-Sleep -Milliseconds 300
    $password2 = (Get-Clip).Trim()
    Write-Output ("PASSWORD2='{0}'" -f $password2)
    Check "restart issues a new password" ($password2 -match '^\d{8}$' -and $password2 -ne $password1)

    # ---- shell's own connect path: a live target rejects the wrong password ----
    # 另起一个独立 agent（CLI 模式，固定密码）当目标，这样外壳的控端引擎要真的走完
    # 信令 + 鉴权才退出；密码故意给错，验证「停被控 → 起控端 → 失败后自动恢复」。
    $agent2Identity = Join-Path $tempRoot "agent2.key"
    $agent2Out = Join-Path $tempRoot "agent2.out"
    $agent2Err = Join-Path $tempRoot "agent2.err"
    $agent2 = Start-Process -FilePath $agentExeFull -PassThru -WindowStyle Hidden `
        -ArgumentList @('--url', 'ws://127.0.0.1:8080/ws', '--identity', $agent2Identity, '--password', '11111111') `
        -RedirectStandardOutput $agent2Out -RedirectStandardError $agent2Err
    $agent2Id = ""
    $deadline = [DateTime]::UtcNow.AddSeconds(20)
    while ([DateTime]::UtcNow -lt $deadline -and $agent2Id -eq "") {
        Start-Sleep -Milliseconds 100
        if (Test-Path $agent2Out) {
            $m = [regex]::Match((Get-Content $agent2Out -Raw), 'agent device id = (\d{9})')
            if ($m.Success) { $agent2Id = $m.Groups[1].Value }
        }
    }
    Check "standalone target agent is registered" ($agent2Id -match '^\d{9}$') ("id=" + $agent2Id)

    $ctlLogPath = Join-Path $dataDir "logs\controller.log"
    $ctlLogBefore = if (Test-Path $ctlLogPath) { (Get-Content $ctlLogPath -Raw) } else { "" }
    [void][Probe13]::SendMessageStr($editTarget, $WM_SETTEXT, [IntPtr]::Zero, $agent2Id)
    [void][Probe13]::SendMessageStr($editPassword, $WM_SETTEXT, [IntPtr]::Zero, "22222222")
    [void][Probe13]::PostMessage($main, $WM_COMMAND, [IntPtr]1001, [IntPtr]::Zero)
    $ctlEngine = Wait-Child $shellPid "*--engine controller*" 25000
    $ctlLogAfter = if (Test-Path $ctlLogPath) { (Get-Content $ctlLogPath -Raw) } else { "" }
    $ctlSpawned = ($null -ne $ctlEngine) -or ($ctlLogAfter.Length -gt $ctlLogBefore.Length -and $ctlLogAfter.Contains($agent2Id))
    Check "connect button spawns the controller engine" $ctlSpawned ($(if ($ctlEngine) { "pid=" + $ctlEngine.ProcessId } else { "log evidence" }))
    if ($null -ne $ctlEngine) {
        Write-Output ("CONTROLLER_ENGINE_CMDLINE=" + $ctlEngine.CommandLine)
        Check "controller engine argv uses --password-stdin" ($ctlEngine.CommandLine -like "*--password-stdin*")
        Check "controller engine argv has no password" ($ctlEngine.CommandLine -notlike "*22222222*")
        Check "the agent engine is stopped while the controller runs" (-not (Get-Children $shellPid | Where-Object { $_.CommandLine -like "*--engine agent*" }))
    }
    Check "controller engine exits after the auth failure (<= 30 s)" (Wait-NoChild $shellPid "*--engine controller*" 30000)
    $deadline = [DateTime]::UtcNow.AddSeconds(20)
    while ([DateTime]::UtcNow -lt $deadline -and $ctlLogAfter -notmatch 'authentication') {
        Start-Sleep -Milliseconds 200
        $ctlLogAfter = if (Test-Path $ctlLogPath) { Get-Content $ctlLogPath -Raw } else { "" }
    }
    Write-Output ("CONTROLLER_ENGINE_LOG=" + (($ctlLogAfter -split "`r?`n" | Where-Object { $_ } | Select-Object -Last 3) -join " | "))
    Check "controller engine hits the wrong-password error" ($ctlLogAfter -match 'authentication|password does not match')
    Check "shell survives the failed connect" (-not $script:shell.HasExited)
    $agent3 = Wait-Child $shellPid "*--engine agent*" 25000
    Check "auto-paused agent is restarted after the failed connect" ($null -ne $agent3)
    $deadline = [DateTime]::UtcNow.AddSeconds(25)
    while ([DateTime]::UtcNow -lt $deadline -and -not [Probe13]::IsWindowEnabled($copyPw)) { Start-Sleep -Milliseconds 100 }
    [void][Probe13]::PostMessage($main, $WM_COMMAND, [IntPtr]1003, [IntPtr]::Zero)
    Start-Sleep -Milliseconds 300
    $password3 = (Get-Clip).Trim()
    Write-Output ("PASSWORD3='{0}'" -f $password3)
    Check "failed outbound restores a freshly started agent" ($password3 -match '^\d{8}$' -and $password3 -ne $password2)
    if ($agent2 -and -not $agent2.HasExited) { try { $agent2.Kill() } catch { } }

    # ---- WM_CLOSE confirmation: No keeps running, Yes stops the engine and exits ----
    $agentNow = Get-Children $shellPid | Where-Object { $_.CommandLine -like "*--engine agent*" } | Select-Object -First 1
    $agentPid = if ($agentNow) { $agentNow.ProcessId } else { 0 }
    [void][Probe13]::PostMessage($main, $WM_CLOSE, [IntPtr]::Zero, [IntPtr]::Zero)
    $dialog = Find-AppWindow "#32770" $shellPid "Reachly" 8000
    Check "closing with an active agent asks for confirmation" ($dialog -ne [IntPtr]::Zero)
    if ($dialog -ne [IntPtr]::Zero) {
        $text = Get-Text ([Probe13]::GetDlgItem($dialog, 0xFFFF))
        Write-Output ("EXIT_DIALOG_TEXT=" + $text)
        Check "exit dialog uses the Chinese confirmation" ($text -like "*正在被控*确定退出*")
        [void](Click-DialogButton $dialog 7)
        Check "No closes the confirmation" (Wait-Gone $dialog 5000)
        Check "shell stays open after No" (-not $script:shell.HasExited)
        Check "engine stays alive after No" ($agentPid -ne 0 -and $null -ne (Get-Process -Id $agentPid -ErrorAction SilentlyContinue))
    }

    [void][Probe13]::PostMessage($main, $WM_CLOSE, [IntPtr]::Zero, [IntPtr]::Zero)
    $dialog = Find-AppWindow "#32770" $shellPid "Reachly" 8000
    Check "second close asks again" ($dialog -ne [IntPtr]::Zero)
    if ($dialog -ne [IntPtr]::Zero) { [void](Click-DialogButton $dialog 6) }
    $exitOk = $script:shell.WaitForExit(12000)
    Write-Output ("SHELL_EXIT_OK={0} EXIT_CODE={1}" -f $exitOk, $(if ($script:shell.HasExited) { $script:shell.ExitCode } else { "timeout" }))
    Check "Yes exits the shell within the 5 s stop + margin" $exitOk
    $childrenGone = $true
    if ($agentPid -ne 0) {
        $deadline = [DateTime]::UtcNow.AddSeconds(6)
        while ([DateTime]::UtcNow -lt $deadline) {
            if ($null -eq (Get-Process -Id $agentPid -ErrorAction SilentlyContinue)) { break }
            Start-Sleep -Milliseconds 100
        }
        $childrenGone = $null -eq (Get-Process -Id $agentPid -ErrorAction SilentlyContinue)
    } else {
        $childrenGone = -not (Get-Children $shellPid)
    }
    Check "closing the shell leaves no engine child after <= 6 s" $childrenGone ("agentPid=" + $agentPid)
} catch {
    Write-Output ("PROBE_ERROR=" + $_.Exception.Message)
    $script:failures.Add("probe exception")
} finally {
    if ($script:shell -and -not $script:shell.HasExited) { try { $script:shell.Kill() } catch { } }
    if ($script:server -and -not $script:server.HasExited) { try { $script:server.Kill() } catch { } }
    if ($agent2 -and -not $agent2.HasExited) { try { $agent2.Kill() } catch { } }
    Get-CimInstance Win32_Process -Filter "Name='Reachly.exe'" -ErrorAction SilentlyContinue |
        Where-Object { $_.CommandLine -like "*--engine*" -and $_.ParentProcessId -eq $(if ($script:shell) { $script:shell.Id } else { -1 }) } |
        ForEach-Object { try { Stop-Process -Id $_.ProcessId -Force } catch { } }
    if (Test-Path $tempRoot) {
        Get-ChildItem (Join-Path $tempRoot "Reachly\logs") -ErrorAction SilentlyContinue | ForEach-Object {
            Copy-Item $_.FullName (Join-Path $ShotDir ("task-13-" + $_.Name)) -Force -ErrorAction SilentlyContinue
        }
        if (Test-Path $ctlOut) { Copy-Item $ctlOut (Join-Path $ShotDir "task-13-controller.out") -Force -ErrorAction SilentlyContinue }
        if (Test-Path $ctlErr) { Copy-Item $ctlErr (Join-Path $ShotDir "task-13-controller.err") -Force -ErrorAction SilentlyContinue }
        Remove-Item -Recurse -Force $tempRoot -ErrorAction SilentlyContinue
    }
}

if ($script:failures.Count -eq 0) {
    Write-Output "RESULT=PASS"
    exit 0
} else {
    Write-Output ("RESULT=FAIL count={0} names={1}" -f $script:failures.Count, ($script:failures -join ", "))
    exit 1
}

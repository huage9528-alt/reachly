param(
    [string]$Root = "C:\wanghuazheng\reachly\.agents\worktrees\m6-client",
    [switch]$ConfigReset
)

$ErrorActionPreference = "Stop"
Add-Type @'
using System;
using System.Text;
using System.Runtime.InteropServices;

public static class ProbeF2 {
    public delegate bool EnumProc(IntPtr hwnd, IntPtr lParam);
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr lParam);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, StringBuilder sb, int max);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassName(IntPtr h, StringBuilder sb, int max);
    [DllImport("user32.dll", CharSet=CharSet.Unicode, EntryPoint="SendMessageW")] public static extern IntPtr SendMessageStr(IntPtr h, uint msg, IntPtr w, string l);
    [DllImport("user32.dll")] public static extern IntPtr SendMessage(IntPtr h, uint msg, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint msg, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] public static extern bool IsWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] public static extern bool IsWindowEnabled(IntPtr h);
    [DllImport("user32.dll")] public static extern IntPtr GetDlgItem(IntPtr h, int id);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr hdc, uint flags);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT rect);
    [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr h);
    public struct RECT { public int Left, Top, Right, Bottom; }
}
'@
Add-Type -AssemblyName System.Drawing

$script:failures = [System.Collections.Generic.List[string]]::new()
function Check([string]$name, [bool]$ok, [string]$detail = "") {
    if ($ok) { Write-Output ("PASS  {0}  {1}" -f $name, $detail) }
    else {
        Write-Output ("FAIL  {0}  {1}" -f $name, $detail)
        $script:failures.Add($name)
    }
}
function Get-Text([IntPtr]$h) {
    $sb = [System.Text.StringBuilder]::new(2048)
    [void][ProbeF2]::GetWindowText($h, $sb, 2048)
    $sb.ToString()
}
function Get-Class([IntPtr]$h) {
    $sb = [System.Text.StringBuilder]::new(256)
    [void][ProbeF2]::GetClassName($h, $sb, 256)
    $sb.ToString()
}
function Find-AppWindow([string]$cls, [uint32]$processId, [object]$title = $null, [int]$timeoutMs = 10000) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        $script:wantClass = $cls
        $script:wantPid = $processId
        $script:wantTitle = $title
        $script:foundWindow = [IntPtr]::Zero
        $cb = [ProbeF2+EnumProc]{
            param([IntPtr]$h, [IntPtr]$l)
            if ($script:foundWindow -ne [IntPtr]::Zero) { return $true }
            $ownerPid = [uint32]0
            [void][ProbeF2]::GetWindowThreadProcessId($h, [ref]$ownerPid)
            if ($ownerPid -ne $script:wantPid) { return $true }
            if (-not [ProbeF2]::IsWindowVisible($h)) { return $true }
            if ((Get-Class $h) -ne $script:wantClass) { return $true }
            if ($null -ne $script:wantTitle -and (Get-Text $h) -ne $script:wantTitle) { return $true }
            $script:foundWindow = $h
            return $true
        }
        [void][ProbeF2]::EnumWindows($cb, [IntPtr]::Zero)
        if ($script:foundWindow -ne [IntPtr]::Zero) { return $script:foundWindow }
        Start-Sleep -Milliseconds 50
    }
    return [IntPtr]::Zero
}
function Wait-Gone([IntPtr]$h, [int]$timeoutMs = 10000) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        if (-not [ProbeF2]::IsWindow($h)) { return $true }
        Start-Sleep -Milliseconds 50
    }
    return $false
}
function Wait-Invisible([IntPtr]$h, [int]$timeoutMs = 10000) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        if (-not [ProbeF2]::IsWindowVisible($h)) { return $true }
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
    $button = [ProbeF2]::GetDlgItem($dialog, $id)
    if ($button -ne [IntPtr]::Zero) {
        [void][ProbeF2]::SendMessage($button, 0x00F5, [IntPtr]::Zero, [IntPtr]::Zero)
        return $true
    }
    [void][ProbeF2]::PostMessage($dialog, 0x0111, [IntPtr]$id, [IntPtr]::Zero)
    return $false
}
function Save-WindowPng([IntPtr]$hwnd, [string]$path) {
    $rect = New-Object 'ProbeF2+RECT'
    [void][ProbeF2]::GetWindowRect($hwnd, [ref]$rect)
    $dpi = [ProbeF2]::GetDpiForWindow($hwnd)
    if ($dpi -le 0) { $dpi = 96 }
    $f = $dpi / 96.0
    $w = [int][Math]::Round(($rect.Right - $rect.Left) * $f)
    $h = [int][Math]::Round(($rect.Bottom - $rect.Top) * $f)
    if ($w -le 0 -or $h -le 0) { return $false }
    $bmp = [System.Drawing.Bitmap]::new($w, $h)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $hdc = $g.GetHdc()
    $ok = [ProbeF2]::PrintWindow($hwnd, $hdc, 2)
    $g.ReleaseHdc($hdc)
    $g.Dispose()
    $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
    $bmp.Dispose()
    return $ok
}
function Wait-WindowEnabled([IntPtr]$h, [int]$timeoutMs) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        if ([ProbeF2]::IsWindowEnabled($h)) { return $true }
        Start-Sleep -Milliseconds 100
    }
    return $false
}

$WM_COMMAND = 0x0111
$WM_CLOSE = 0x0010
$WM_SETTEXT = 0x000C

$exeFull = (Resolve-Path (Join-Path $Root "target\debug\Reachly.exe")).Path
$serverFull = (Resolve-Path (Join-Path $Root "target\debug\reachly-signaling-server.exe")).Path
$agentFull = (Resolve-Path (Join-Path $Root "target\debug\reachly-agent.exe")).Path
$shotDir = Join-Path $Root ".superpowers\sdd\2026-12-05-reachly-m6-client"

$tempRoot = Join-Path $env:TEMP ("reachly-fix2-" + [guid]::NewGuid().ToString("N"))
$dataDir = Join-Path $tempRoot "Reachly"
New-Item -ItemType Directory -Path $dataDir -Force | Out-Null

if ($ConfigReset) {
    # A known key with an illegal value: signaling must start with ws:// or wss://.
    "[connection]`nsignaling=http://nope`n" | Set-Content -Path (Join-Path $dataDir "config.ini") -Encoding ascii
} else {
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
}

$server = $null
$shell = $null
$target = $null
try {
    Write-Output ("MODE={0}" -f $(if ($ConfigReset) { "config-reset" } else { "outbound" }))
    Write-Output ("TEMP={0}" -f $tempRoot)

    if (-not $ConfigReset) {
        $server = Start-Process -FilePath $serverFull -PassThru -WindowStyle Hidden `
            -RedirectStandardOutput (Join-Path $tempRoot "server.out") `
            -RedirectStandardError (Join-Path $tempRoot "server.err")
        Check "signaling server listens on 8080" (Wait-Port 8080 15000) ("pid=" + $server.Id)
    }

    $oldLocalAppData = $env:LOCALAPPDATA
    $env:LOCALAPPDATA = $tempRoot
    try {
        $shell = Start-Process -FilePath $exeFull -PassThru `
            -RedirectStandardOutput (Join-Path $tempRoot "shell.out") `
            -RedirectStandardError (Join-Path $tempRoot "shell.err")
    } finally { $env:LOCALAPPDATA = $oldLocalAppData }
    Write-Output ("SHELL_PID={0}" -f $shell.Id)

    if ($ConfigReset) {
        # The shell shows the reset dialog before it creates the window, so find the dialog first.
        $dialog = Find-AppWindow "#32770" $shell.Id $null 25000
        Check "config reset dialog appears" ($dialog -ne [IntPtr]::Zero) ("hwnd=" + $dialog)
        if ($dialog -eq [IntPtr]::Zero) { throw "reset dialog missing" }

        $caption = Get-Text $dialog
        Write-Output ("DIALOG_CAPTION_IS_REACHLY=" + ($caption -eq "Reachly"))
        $body = Get-Text ([ProbeF2]::GetDlgItem($dialog, 0xFFFF))
        Write-Output ("DIALOG_BODY_LEN=" + $body.Length)
        $cannotRead = [regex]::Unescape('\u914d\u7f6e\u6587\u4ef6\u65e0\u6cd5\u8bfb\u53d6')
        $restored = [regex]::Unescape('\u5df2\u6062\u590d\u9ed8\u8ba4\u8bbe\u7f6e')
        $asksSettings = [regex]::Unescape('\u8bf7\u5728\u8bbe\u7f6e\u91cc\u91cd\u65b0\u586b\u5199')
        Check "dialog caption is Reachly" ($caption -eq "Reachly") $caption
        Check "dialog explains the reset" ($body.Contains($cannotRead) -and $body.Contains($restored) -and $body.Contains($asksSettings))
        Check "dialog shows no INI key name" (-not ($body -like "*-signaling*") -and -not $body.Contains("signaling"))
        [void](Save-WindowPng $dialog (Join-Path $shotDir "fix2-config-reset-dialog.png"))
        $okButton = [ProbeF2]::GetDlgItem($dialog, 1)
        Write-Output ("OK_BUTTON=" + $okButton + " DIALOG_IS_WINDOW=" + [ProbeF2]::IsWindow($dialog))
        [void](Click-DialogButton $dialog 1)
        $closedOnOk = (Wait-Invisible $dialog 8000)
        Check "the dialog closes on OK" $closedOnOk
        if (-not $closedOnOk) {
            Write-Output ("AFTER_OK dialog_is_window=" + [ProbeF2]::IsWindow($dialog) + " visible=" + [ProbeF2]::IsWindowVisible($dialog) + " shell_exited=" + $shell.HasExited)
            $script:wantPid = [uint32]$shell.Id
            $script:dump = [System.Collections.Generic.List[string]]::new()
            $cb = [ProbeF2+EnumProc]{
                param([IntPtr]$h, [IntPtr]$l)
                $ownerPid = [uint32]0
                [void][ProbeF2]::GetWindowThreadProcessId($h, [ref]$ownerPid)
                if ($ownerPid -eq $script:wantPid) {
                    $script:dump.Add("WINDOW class=" + (Get-Class $h) + " text=[" + (Get-Text $h) + "] visible=" + [ProbeF2]::IsWindowVisible($h) + " hwnd=" + $h)
                }
                return $true
            }
            [void][ProbeF2]::EnumWindows($cb, [IntPtr]::Zero)
            foreach ($line in $script:dump) { Write-Output $line }
            if (Test-Path (Join-Path $tempRoot "shell.err")) {
                Write-Output ("SHELL_STDERR=" + ((Get-Content (Join-Path $tempRoot "shell.err") -Raw) -replace "`r?`n", " | "))
            }
            Get-CimInstance Win32_Process -Filter "Name='Reachly.exe'" -ErrorAction SilentlyContinue |
                ForEach-Object { Write-Output ("PROC pid=" + $_.ProcessId + " ppid=" + $_.ParentProcessId + " cmd=" + $_.CommandLine) }
        }
        Start-Sleep -Milliseconds 350
        $main = Find-AppWindow "ReachlyShellWindow" $shell.Id $null 20000
        Check "the shell still opens after a broken config" ($main -ne [IntPtr]::Zero) ("hwnd=" + $main)
        if ($main -ne [IntPtr]::Zero) {
            [void](Save-WindowPng $main (Join-Path $shotDir "fix2-config-reset-notice.png"))
        }
        $agent = Wait-Child $shell.Id "*--engine agent*" 25000
        Check "the shell continues with default config and starts the agent" ($null -ne $agent)
    } else {
        $main = Find-AppWindow "ReachlyShellWindow" $shell.Id $null 20000
        Check "main window appears" ($main -ne [IntPtr]::Zero) ("hwnd=" + $main)
        if ($main -eq [IntPtr]::Zero) { throw "main window missing" }

        $copyPw = [ProbeF2]::GetDlgItem($main, 1003)
        Check "password copy enabled before the outbound session" (Wait-WindowEnabled $copyPw 25000)
        [void][ProbeF2]::PostMessage($main, $WM_COMMAND, [IntPtr]1003, [IntPtr]::Zero)
        Start-Sleep -Milliseconds 300
        $passwordBefore = (Get-Clip).Trim()
        Check "the shell shows an 8 digit password" ($passwordBefore -match '^\d{8}$')

        # A standalone target agent with a fixed password (the task-13 substitute pattern).
        $targetOut = Join-Path $tempRoot "target.out"
        $targetErr = Join-Path $tempRoot "target.err"
        $target = Start-Process -FilePath $agentFull -PassThru -WindowStyle Hidden `
            -ArgumentList @('--url', 'ws://127.0.0.1:8080/ws', '--identity', (Join-Path $tempRoot 'target.key'), '--password', '11111111') `
            -RedirectStandardOutput $targetOut -RedirectStandardError $targetErr
        $targetId = ""
        $deadline = [DateTime]::UtcNow.AddSeconds(25)
        while ([DateTime]::UtcNow -lt $deadline -and $targetId -eq "") {
            Start-Sleep -Milliseconds 100
            if (Test-Path $targetOut) {
                $raw = Get-Content $targetOut -Raw
                if ($raw) {
                    $m = [regex]::Match($raw, 'agent device id = (\d{9})')
                    if ($m.Success) { $targetId = $m.Groups[1].Value }
                }
            }
        }
        Check "standalone target agent is registered" ($targetId -match '^\d{9}$') ("id=" + $targetId)
        if ($targetId -eq "") { throw "target id missing" }

        [void][ProbeF2]::SendMessageStr([ProbeF2]::GetDlgItem($main, 1010), $WM_SETTEXT, [IntPtr]::Zero, $targetId)
        [void][ProbeF2]::SendMessageStr([ProbeF2]::GetDlgItem($main, 1011), $WM_SETTEXT, [IntPtr]::Zero, "11111111")
        [void][ProbeF2]::PostMessage($main, $WM_COMMAND, [IntPtr]1001, [IntPtr]::Zero)

        $ctl = Wait-Child $shell.Id "*--engine controller*" 25000
        Check "connect starts the controller engine" ($null -ne $ctl) ($(if ($ctl) { "pid=" + $ctl.ProcessId } else { "missing" }))
        $ctlWindow = [IntPtr]::Zero
        if ($null -ne $ctl) {
            Write-Output ("CONTROLLER_CMDLINE=" + $ctl.CommandLine)
            $ctlWindow = Find-AppWindow "ReachlyControllerWindow" $ctl.ProcessId "Reachly" 45000
        }
        Check "controller reaches media_ready (video window titled Reachly)" ($ctlWindow -ne [IntPtr]::Zero) ("hwnd=" + $ctlWindow)

        $hidden = $false
        $deadline = [DateTime]::UtcNow.AddSeconds(15)
        while ([DateTime]::UtcNow -lt $deadline) {
            if (-not [ProbeF2]::IsWindowVisible($main)) { $hidden = $true; break }
            Start-Sleep -Milliseconds 50
        }
        Check "the shell hides while the video window is up" $hidden
        if ($ctlWindow -ne [IntPtr]::Zero) {
            [void](Save-WindowPng $ctlWindow (Join-Path $shotDir "fix2-outbound-video.png"))
            [void][ProbeF2]::PostMessage($ctlWindow, $WM_CLOSE, [IntPtr]::Zero, [IntPtr]::Zero)
        }
        Check "closing the video window ends the controller engine" (Wait-NoChild $shell.Id "*--engine controller*" 30000)

        $visible = $false
        $deadline = [DateTime]::UtcNow.AddSeconds(15)
        while ([DateTime]::UtcNow -lt $deadline) {
            if ([ProbeF2]::IsWindowVisible($main)) { $visible = $true; break }
            Start-Sleep -Milliseconds 50
        }
        Check "the shell returns after the session" $visible
        Start-Sleep -Milliseconds 350
        [void](Save-WindowPng $main (Join-Path $shotDir "fix2-outbound-return.png"))

        $agent = Wait-Child $shell.Id "*--engine agent*" 30000
        Check "the auto-paused agent restarts after the outbound session" ($null -ne $agent)
        Check "password copy is enabled again" (Wait-WindowEnabled $copyPw 25000)
        [void][ProbeF2]::PostMessage($main, $WM_COMMAND, [IntPtr]1003, [IntPtr]::Zero)
        Start-Sleep -Milliseconds 300
        $passwordAfter = (Get-Clip).Trim()
        Check "the restarted agent has a new password" ($passwordAfter -match '^\d{8}$' -and $passwordAfter -ne $passwordBefore)
        $ctlErr = Join-Path $dataDir "logs\controller.log"
        if (Test-Path $ctlErr) {
            Write-Output ("CONTROLLER_LOG_TAIL=" + (((Get-Content $ctlErr -Raw) -split "`r?`n" | Where-Object { $_ } | Select-Object -Last 3) -join " | "))
        }
    }
} finally {
    foreach ($proc in @($target, $shell, $server)) {
        if ($null -ne $proc) {
            try { if (-not $proc.HasExited) { $proc.Kill() } } catch { }
        }
    }
    Start-Sleep -Milliseconds 800
    Get-CimInstance Win32_Process -Filter "Name='Reachly.exe'" -ErrorAction SilentlyContinue |
        Where-Object { $_.CommandLine -like "*$tempRoot*" } |
        ForEach-Object { try { Stop-Process -Id $_.ProcessId -Force } catch { } }
    Remove-Item -Recurse -Force $tempRoot -ErrorAction SilentlyContinue
}

Write-Output ("FAILURES={0}" -f $script:failures.Count)
if ($script:failures.Count -gt 0) {
    Write-Output ("FAILED_NAMES=" + ($script:failures -join " | "))
    exit 1
}
exit 0

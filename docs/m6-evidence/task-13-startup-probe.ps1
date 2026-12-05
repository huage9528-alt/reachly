param(
    [string]$Exe = "C:\wanghuazheng\reachly\.agents\worktrees\m6-client\target\debug\Reachly.exe"
)

$ErrorActionPreference = "Stop"
Add-Type @'
using System;
using System.Text;
using System.Runtime.InteropServices;

public static class Probe13b {
    public delegate bool EnumProc(IntPtr hwnd, IntPtr lParam);
    [DllImport("user32.dll")]
    public static extern bool EnumWindows(EnumProc cb, IntPtr lParam);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)]
    public static extern int GetWindowText(IntPtr h, StringBuilder sb, int max);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)]
    public static extern int GetClassName(IntPtr h, StringBuilder sb, int max);
    [DllImport("user32.dll")]
    public static extern IntPtr SendMessage(IntPtr h, uint msg, IntPtr w, IntPtr l);
    [DllImport("user32.dll")]
    public static extern bool PostMessage(IntPtr h, uint msg, IntPtr w, IntPtr l);
    [DllImport("user32.dll")]
    public static extern bool IsWindow(IntPtr h);
    [DllImport("user32.dll")]
    public static extern bool IsWindowVisible(IntPtr h);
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
    [void][Probe13b]::GetWindowText($h, $sb, 1024)
    $sb.ToString()
}
function Find-AppWindow([string]$cls, [uint32]$processId, [object]$title = $null, [int]$timeoutMs = 10000) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        $script:wantClass = $cls
        $script:wantPid = $processId
        $script:wantTitle = $title
        $script:foundWindow = [IntPtr]::Zero
        $cb = [Probe13b+EnumProc]{
            param([IntPtr]$h, [IntPtr]$l)
            if ($script:foundWindow -ne [IntPtr]::Zero) { return $true }
            $ownerPid = [uint32]0
            [void][Probe13b]::GetWindowThreadProcessId($h, [ref]$ownerPid)
            if ($ownerPid -ne $script:wantPid) { return $true }
            if (-not [Probe13b]::IsWindowVisible($h)) { return $true }
            $sb = [System.Text.StringBuilder]::new(256)
            [void][Probe13b]::GetClassName($h, $sb, 256)
            if ($sb.ToString() -ne $script:wantClass) { return $true }
            if ($null -ne $script:wantTitle) {
                $tb = [System.Text.StringBuilder]::new(512)
                [void][Probe13b]::GetWindowText($h, $tb, 512)
                if ($tb.ToString() -ne $script:wantTitle) { return $true }
            }
            $script:foundWindow = $h
            return $true
        }
        [void][Probe13b]::EnumWindows($cb, [IntPtr]::Zero)
        if ($script:foundWindow -ne [IntPtr]::Zero) { return $script:foundWindow }
        Start-Sleep -Milliseconds 50
    }
    return [IntPtr]::Zero
}
function Wait-Gone([IntPtr]$h, [int]$timeoutMs = 10000) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        if (-not [Probe13b]::IsWindow($h)) { return $true }
        Start-Sleep -Milliseconds 50
    }
    return $false
}
function Click-DialogButton([IntPtr]$dialog, [int]$id) {
    $button = [Probe13b]::GetDlgItem($dialog, $id)
    if ($button -ne [IntPtr]::Zero) {
        [void][Probe13b]::SendMessage($button, 0x00F5, [IntPtr]::Zero, [IntPtr]::Zero)
        return $true
    }
    [void][Probe13b]::PostMessage($dialog, 0x0111, [IntPtr]$id, [IntPtr]::Zero)
    return $false
}
function Start-Shell([string]$exePath, [string]$localAppData) {
    $old = $env:LOCALAPPDATA
    $env:LOCALAPPDATA = $localAppData
    try { return Start-Process -FilePath $exePath -PassThru } finally { $env:LOCALAPPDATA = $old }
}
function Close-Shell([object]$process, [IntPtr]$main) {
    if ($process.HasExited) { return $true }
    [void][Probe13b]::PostMessage($main, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)
    Start-Sleep -Milliseconds 800
    $dialog = Find-AppWindow "#32770" $process.Id "Reachly" 3000
    if ($dialog -ne [IntPtr]::Zero) { [void](Click-DialogButton $dialog 6) }
    return $process.WaitForExit(12000)
}
function Copy-Number([IntPtr]$main, [int]$id) {
    [void][Probe13b]::PostMessage($main, 0x0111, [IntPtr]$id, [IntPtr]::Zero)
    Start-Sleep -Milliseconds 300
    return (Get-Clipboard -Raw).Trim()
}
function Run-Exe([string]$exePath, [string[]]$arguments, [string]$tag) {
    $out = Join-Path $tempRoot ("$tag.out")
    $err = Join-Path $tempRoot ("$tag.err")
    $proc = Start-Process -FilePath $exePath -ArgumentList $arguments -PassThru -Wait -WindowStyle Hidden `
        -RedirectStandardOutput $out -RedirectStandardError $err
    [pscustomobject]@{
        Code = $proc.ExitCode
        Out = if (Test-Path $out) { Get-Content $out -Raw } else { "" }
        Err = if (Test-Path $err) { Get-Content $err -Raw } else { "" }
    }
}

$WM_COMMAND = 0x0111
$tempRoot = Join-Path $env:TEMP ("reachly-task13b-" + [guid]::NewGuid().ToString("N"))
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
$identityPath = Join-Path $dataDir "identity.key"
$exeFull = (Resolve-Path $Exe).Path
Write-Output ("TEMP={0}" -f $tempRoot)

$script:shell = $null
try {
    # ---- 1. 命令行分派 ----
    $version = Run-Exe $exeFull @('--version') "version"
    $versionText = ([string]$version.Out).Trim()
    Check "--version is unchanged" ($versionText -match '^Reachly \d+\.\d+\.\d+$') $versionText
    $badAgent = Run-Exe $exeFull @('--engine', 'agent', '--bogus') "bad-agent"
    Check "--engine agent rejects bad args with exit 1" ($badAgent.Code -eq 1) ("exit=" + $badAgent.Code)
    $badController = Run-Exe $exeFull @('--engine', 'controller', '--bogus') "bad-controller"
    Check "--engine controller rejects bad args with exit 1" ($badController.Code -eq 1) ("exit=" + $badController.Code)
    $noRole = Run-Exe $exeFull @('--engine') "no-role"
    Check "--engine without a role is a usage error (exit 2)" ($noRole.Code -eq 2) ("exit=" + $noRole.Code)
    $unknown = Run-Exe $exeFull @('--nonsense') "unknown"
    Check "unknown arguments keep exit 2" ($unknown.Code -eq 2) ("exit=" + $unknown.Code)

    # ---- 2. 首次启动：稳定 ID ----
    $script:shell = Start-Shell $exeFull $tempRoot
    $main = Find-AppWindow "ReachlyShellWindow" $script:shell.Id "Reachly" 15000
    Check "first launch shows the shell window" ($main -ne [IntPtr]::Zero)
    if ($main -eq [IntPtr]::Zero) { throw "no window" }
    $id1 = Copy-Number $main 1002
    Check "first launch shows a 9-digit ID" ($id1 -match '^\d{9}$') ("id=" + $id1)
    Check "first launch writes an identity file" (Test-Path $identityPath)
    $bytes = [System.IO.File]::ReadAllBytes($identityPath)
    $magic = [System.Text.Encoding]::ASCII.GetString($bytes[0..7])
    Check "identity file starts with RCHLK1 magic" ($magic -eq "RCHLK1`0`0") ("magic=" + $magic.Replace("`0", "\0"))
    Check "first launch closes cleanly" (Close-Shell $script:shell $main) ("exit=" + $script:shell.ExitCode)

    # ---- 3. 重启：ID 不变 ----
    $script:shell = Start-Shell $exeFull $tempRoot
    $main = Find-AppWindow "ReachlyShellWindow" $script:shell.Id "Reachly" 15000
    Check "second launch shows the shell window" ($main -ne [IntPtr]::Zero)
    $id2 = Copy-Number $main 1002
    Check "device ID survives a restart" ($id2 -eq $id1) ("first=" + $id1 + " second=" + $id2)
    Check "second launch closes cleanly" (Close-Shell $script:shell $main) ("exit=" + $script:shell.ExitCode)

    # ---- 4. 损坏身份：否 = 退出，不改文件 ----
    [System.IO.File]::WriteAllBytes($identityPath, [byte[]](1, 2, 3, 4, 5, 6, 7, 8, 9, 10))
    $script:shell = Start-Shell $exeFull $tempRoot
    $dialog = Find-AppWindow "#32770" $script:shell.Id "Reachly" 10000
    Check "corrupt identity raises the reset dialog" ($dialog -ne [IntPtr]::Zero)
    if ($dialog -ne [IntPtr]::Zero) {
        $text = Get-Text ([Probe13b]::GetDlgItem($dialog, 0xFFFF))
        Write-Output ("CORRUPT_DIALOG_TEXT=" + $text)
        Check "corrupt dialog uses the Chinese wording" ($text -like "*设备身份无法读取*重置身份*退出*")
        [void](Click-DialogButton $dialog 7)
        Check "No exits the shell" ($script:shell.WaitForExit(8000))
        Check "No leaves a corrupt identity file untouched" ([System.IO.File]::ReadAllBytes($identityPath).Length -eq 10)
    }

    # ---- 5. 损坏身份：是 = 重置并继续 ----
    $script:shell = Start-Shell $exeFull $tempRoot
    $dialog = Find-AppWindow "#32770" $script:shell.Id "Reachly" 10000
    Check "corrupt identity asks again" ($dialog -ne [IntPtr]::Zero)
    if ($dialog -ne [IntPtr]::Zero) { [void](Click-DialogButton $dialog 6) }
    $main = Find-AppWindow "ReachlyShellWindow" $script:shell.Id "Reachly" 15000
    Check "Yes resets the identity and starts the shell" ($main -ne [IntPtr]::Zero)
    if ($main -ne [IntPtr]::Zero) {
        $id3 = Copy-Number $main 1002
        Check "the reset identity has a new 9-digit ID" ($id3 -match '^\d{9}$' -and $id3 -ne $id1) ("old=" + $id1 + " new=" + $id3)
        $deadline = [DateTime]::UtcNow.AddSeconds(15)
        while ([DateTime]::UtcNow -lt $deadline) {
            $child = Get-CimInstance Win32_Process -Filter "Name='Reachly.exe'" -ErrorAction SilentlyContinue |
                Where-Object { $_.ParentProcessId -eq $script:shell.Id -and $_.CommandLine -like "*--engine agent*" }
            if ($child) { break }
            Start-Sleep -Milliseconds 100
        }
        Check "the reset shell started the agent engine" ($null -ne $child)
        Check "the reset shell closes cleanly" (Close-Shell $script:shell $main) ("exit=" + $script:shell.ExitCode)
    }
} catch {
    Write-Output ("PROBE_ERROR=" + $_.Exception.Message)
    $script:failures.Add("probe exception")
} finally {
    if ($script:shell -and -not $script:shell.HasExited) { try { $script:shell.Kill() } catch { } }
    Get-CimInstance Win32_Process -Filter "Name='Reachly.exe'" -ErrorAction SilentlyContinue |
        Where-Object { $_.CommandLine -like "*--engine*" -and $script:shell -and $_.ParentProcessId -eq $script:shell.Id } |
        ForEach-Object { try { Stop-Process -Id $_.ProcessId -Force } catch { } }
    if (Test-Path $tempRoot) { Remove-Item -Recurse -Force $tempRoot -ErrorAction SilentlyContinue }
}

if ($script:failures.Count -eq 0) {
    Write-Output "RESULT=PASS"
    exit 0
} else {
    Write-Output ("RESULT=FAIL count={0} names={1}" -f $script:failures.Count, ($script:failures -join ", "))
    exit 1
}

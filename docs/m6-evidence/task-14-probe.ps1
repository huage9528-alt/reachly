# Task 14 probe: launch the release exe, capture the shell window, verify the
# manifest/theme evidence, single instance and close behaviour, then clean up.
# Not committed (`.superpowers/` is git-ignored); run from the worktree root:
#   pwsh -File .superpowers\sdd\2026-12-05-reachly-m6-client\task-14-probe.ps1
param(
    [string]$Exe = "C:\wanghuazheng\reachly\.agents\worktrees\m6-client\target\release\Reachly.exe",
    [string]$ShotDir = "C:\wanghuazheng\reachly\.agents\worktrees\m6-client\.superpowers\sdd\2026-12-05-reachly-m6-client"
)

$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.Drawing
Add-Type -TypeDefinition @'
using System;
using System.Text;
using System.Runtime.InteropServices;

public static class Probe {
    public delegate bool EnumProc(IntPtr hwnd, IntPtr lParam);
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr lParam);
    [DllImport("user32.dll")] public static extern bool EnumChildWindows(IntPtr parent, EnumProc cb, IntPtr lParam);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, StringBuilder sb, int max);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassName(IntPtr h, StringBuilder sb, int max);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] public static extern int GetDpiForWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr hdc, uint flags);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint msg, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] public static extern bool IsWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] public static extern int GetWindowLong(IntPtr h, int index);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("user32.dll")] public static extern IntPtr GetParent(IntPtr h);
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
}
'@

$script:failures = [System.Collections.Generic.List[string]]::new()

function Check([string]$name, [bool]$ok, [string]$detail = "") {
    if ($ok) {
        Write-Output ("PASS  {0}  {1}" -f $name, $detail)
    } else {
        Write-Output ("FAIL  {0}  {1}" -f $name, $detail)
        $script:failures.Add($name)
    }
}

function Get-Class([IntPtr]$h) {
    $sb = [System.Text.StringBuilder]::new(256)
    [void][Probe]::GetClassName($h, $sb, 256)
    $sb.ToString()
}

function Get-Text([IntPtr]$h) {
    $sb = [System.Text.StringBuilder]::new(1024)
    [void][Probe]::GetWindowText($h, $sb, 1024)
    $sb.ToString()
}

function Get-CtlId([IntPtr]$h) { [Probe]::GetWindowLong($h, -12) }
function Get-CtlStyle([IntPtr]$h) { [Probe]::GetWindowLong($h, -16) }

function Find-Window([string]$cls, [uint32]$processId, [int]$timeoutMs = 20000) {
    $deadline = [DateTime]::UtcNow.AddMilliseconds($timeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        $script:wantClass = $cls
        $script:wantPid = $processId
        $script:foundWindow = [IntPtr]::Zero
        $cb = [Probe+EnumProc]{
            param([IntPtr]$h, [IntPtr]$l)
            if ($script:foundWindow -ne [IntPtr]::Zero) { return $true }
            $ownerPid = [uint32]0
            [void][Probe]::GetWindowThreadProcessId($h, [ref]$ownerPid)
            if ($ownerPid -ne $script:wantPid) { return $true }
            if (-not [Probe]::IsWindowVisible($h)) { return $true }
            $sb = [System.Text.StringBuilder]::new(256)
            [void][Probe]::GetClassName($h, $sb, 256)
            if ($sb.ToString() -ne $script:wantClass) { return $true }
            $script:foundWindow = $h
            return $true
        }
        [void][Probe]::EnumWindows($cb, [IntPtr]::Zero)
        if ($script:foundWindow -ne [IntPtr]::Zero) { return $script:foundWindow }
        Start-Sleep -Milliseconds 40
    }
    return [IntPtr]::Zero
}

function Save-WindowPng([IntPtr]$hwnd, [string]$path) {
    $r = New-Object 'Probe+RECT'
    [void][Probe]::GetWindowRect($hwnd, [ref]$r)
    $dpi = [Probe]::GetDpiForWindow($hwnd)
    if ($dpi -le 0) { $dpi = 96 }
    $f = $dpi / 96.0
    $w = [int][Math]::Round(($r.Right - $r.Left) * $f)
    $h = [int][Math]::Round(($r.Bottom - $r.Top) * $f)
    $bmp = [System.Drawing.Bitmap]::new($w, $h)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $hdc = $g.GetHdc()
    $ok = [Probe]::PrintWindow($hwnd, $hdc, 2)
    $g.ReleaseHdc($hdc)
    $g.Dispose()
    $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
    $bmp.Dispose()
    return ("{0} {1}x{2}" -f $ok, $w, $h)
}

function Get-ReachlyProcesses {
    @(Get-Process -Name Reachly -ErrorAction SilentlyContinue)
}

# ---- precondition: no stale instance ----
foreach ($stale in Get-ReachlyProcesses) {
    Write-Output ("STALE_PROCESS pid={0} stopping" -f $stale.Id)
    $stale.Kill()
    $null = $stale.WaitForExit(5000)
}

$main = $null
try {
    Write-Output "=== launch ==="
    $main = Start-Process -FilePath $Exe -PassThru
    Write-Output ("MAIN_PID={0}" -f $main.Id)

    $hwnd = Find-Window "ReachlyShellWindow" ([uint32]$main.Id) 20000
    Check "shell window created" ($hwnd -ne [IntPtr]::Zero) ("hwnd=" + $hwnd)
    if ($hwnd -eq [IntPtr]::Zero) { throw "shell window not found" }
    Start-Sleep -Milliseconds 300

    Write-Output "=== shell window ==="
    $cr = New-Object 'Probe+RECT'
    [void][Probe]::GetClientRect($hwnd, [ref]$cr)
    $dpi = [Probe]::GetDpiForWindow($hwnd)
    Write-Output ("TITLE='{0}' CLASS='{1}' DPI={2}" -f (Get-Text $hwnd), (Get-Class $hwnd), $dpi)
    Write-Output ("CLIENT={0}x{1}" -f ($cr.Right - $cr.Left), ($cr.Bottom - $cr.Top))

    Write-Output "=== native child controls (styles: BS_* low bits / WS_* high bits) ==="
    $script:ctlLines = [System.Collections.Generic.List[string]]::new()
    $script:shellPid = [uint32]$main.Id
    $cb = [Probe+EnumProc]{
        param([IntPtr]$h, [IntPtr]$l)
        $ownerPid = [uint32]0
        [void][Probe]::GetWindowThreadProcessId($h, [ref]$ownerPid)
        if ($ownerPid -eq $script:shellPid) {
            $style = [Probe]::GetWindowLong($h, -16)
            $script:ctlLines.Add(("CTL id={0} class='{1}' text='{2}' visible={3} style=0x{4:X8}" -f (Get-CtlId $h), (Get-Class $h), (Get-Text $h), [Probe]::IsWindowVisible($h), $style))
        }
        return $true
    }
    [void][Probe]::EnumChildWindows($hwnd, $cb, [IntPtr]::Zero)
    $script:ctlLines | Sort-Object | ForEach-Object { Write-Output $_ }
    $buttonCount = @($script:ctlLines | Where-Object { $_ -like "*class='Button'*" }).Count
    $editCount = @($script:ctlLines | Where-Object { $_ -like "*class='Edit'*" }).Count
    Check "native buttons present" ($buttonCount -ge 3) ("buttons=" + $buttonCount)
    Check "native edits present" ($editCount -ge 2) ("edits=" + $editCount)

    Write-Output "=== process modules (comctl32 v6 comes from WinSxS only when the manifest is embedded) ==="
    $main.Refresh()
    $comctl = @($main.Modules | Where-Object { $_.ModuleName -eq "comctl32.dll" })
    if ($comctl.Count -eq 0) {
        Write-Output "comctl32.dll=not loaded"
        Check "Common-Controls 6.0 loaded" $false "comctl32.dll not loaded"
    } else {
        foreach ($m in $comctl) {
            Write-Output ("comctl32.dll={0}" -f $m.FileName)
        }
        Check "Common-Controls 6.0 loaded" ($comctl[0].FileName -like "*WinSxS*common-controls*") ("path=" + $comctl[0].FileName)
    }
    Write-Output "=== processes ==="
    foreach ($p in Get-ReachlyProcesses) {
        $cmdline = (Get-CimInstance Win32_Process -Filter ("ProcessId=" + $p.Id)).CommandLine
        Write-Output ("PROCESS pid={0} cmdline='{1}'" -f $p.Id, $cmdline)
    }

    Write-Output "=== screenshot ==="
    $shot = Join-Path $ShotDir "task-14-shell-themed.png"
    $shotInfo = Save-WindowPng $hwnd $shot
    Check "PrintWindow screenshot" ((Test-Path $shot) -and ((Get-Item $shot).Length -gt 0)) ($shot + " " + $shotInfo)

    Write-Output "=== single instance ==="
    $beforeWindows = 1
    $second = Start-Process -FilePath $Exe -PassThru
    $secondExited = $second.WaitForExit(15000)
    $secondCode = if ($secondExited) { $second.ExitCode } else { "timeout" }
    Check "second instance exits" $secondExited ("exit=" + $secondCode)
    $secondWindows = @(0)
    $script:shellWindows = [System.Collections.Generic.List[IntPtr]]::new()
    $cb = [Probe+EnumProc]{
        param([IntPtr]$h, [IntPtr]$l)
        $ownerPid = [uint32]0
        [void][Probe]::GetWindowThreadProcessId($h, [ref]$ownerPid)
        if ($ownerPid -eq $script:shellPid -and [Probe]::IsWindowVisible($h) -and (Get-Class $h) -eq "ReachlyShellWindow") {
            $script:shellWindows.Add($h)
        }
        return $true
    }
    [void][Probe]::EnumWindows($cb, [IntPtr]::Zero)
    Write-Output ("SHELL_WINDOWS={0} REACHly_PROCESSES={1}" -f $script:shellWindows.Count, (Get-ReachlyProcesses).Count)
    Check "still one shell window" ($script:shellWindows.Count -eq $beforeWindows) ("windows=" + $script:shellWindows.Count)
    Check "first instance alive" (-not $main.HasExited) ("pid=" + $main.Id)

    Write-Output "=== close ==="
    $posted = [Probe]::PostMessage($hwnd, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)
    $exited = $main.WaitForExit(20000)
    $closeCode = if ($exited) { $main.ExitCode } else { "timeout" }
    Check "WM_CLOSE exits the shell" ($exited -and $closeCode -eq 0) ("posted=" + $posted + " exited=" + $exited + " exit=" + $closeCode)

    $deadline = [DateTime]::UtcNow.AddSeconds(10)
    while ((Get-ReachlyProcesses).Count -gt 0 -and [DateTime]::UtcNow -lt $deadline) {
        Start-Sleep -Milliseconds 100
    }
    $left = @(Get-ReachlyProcesses)
    Check "engine children stop with the shell" ($left.Count -eq 0) ("left=" + $left.Count)

    Write-Output "=== result ==="
    if ($script:failures.Count -eq 0) {
        Write-Output "PROBE_RESULT=PASS"
    } else {
        Write-Output ("PROBE_RESULT=FAIL ({0})" -f ($script:failures -join ", "))
        exit 1
    }
}
finally {
    foreach ($p in Get-ReachlyProcesses) {
        Write-Output ("CLEANUP pid={0} stopping" -f $p.Id)
        $p.Kill()
        $null = $p.WaitForExit(5000)
    }
    Write-Output ("CLEANUP_REMAINING={0}" -f (Get-ReachlyProcesses).Count)
}

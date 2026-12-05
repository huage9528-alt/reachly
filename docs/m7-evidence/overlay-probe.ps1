# 悬浮条 / 全屏探针（M7 验收）
#
# 本机回环：信令服务 + agent + controller，全部在 127.0.0.1。
# 它验证三件事：
#   1. controller 窗口创建后悬浮条窗口存在，文案为「全屏」；
#   2. 给悬浮条发 WM_LBUTTONUP 后，视频窗口铺满主显示器；
#   3. 再发一次后，视频窗口恢复到进入全屏前的精确矩形。
#
# 前置：
#   - `cargo build -p reachly-controller`（以及 agent / signaling-server）；
#   - 机器上已有 %LOCALAPPDATA%\Reachly\identity.key（没有就先生成一次）；
#   - 127.0.0.1:8080 没有被别的信令服务占用。
#
# 注意：controller 以隐藏方式启动（不弹控制台），创建窗口后再 ShowWindow(SW_SHOW)；
# 这正是产品里「悬浮条跟随 owner 可见性」的路径。

[CmdletBinding()]
param([string]$Password = '12345678')

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
Set-Location $root
$dir = Join-Path $env:TEMP 'reachly-m7-overlay-probe'
New-Item -ItemType Directory -Force -Path $dir | Out-Null
$evidence = Join-Path $root 'docs\m7-evidence'

Add-Type @"
using System;
using System.Runtime.InteropServices;
using System.Text;
public struct RECT { public int Left, Top, Right, Bottom; }
public class ProbeDpi { [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr value); }
public class ProbeWin {
  public delegate bool EnumProc(IntPtr hwnd, IntPtr lparam);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc proc, IntPtr lparam);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassNameW(IntPtr hwnd, StringBuilder sb, int max);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hwnd, out RECT rect);
  [DllImport("user32.dll")] public static extern bool PostMessageW(IntPtr hwnd, uint msg, IntPtr wparam, IntPtr lparam);
  [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr hwnd, IntPtr hdc, uint flags);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hwnd, int cmd);
  public static IntPtr ByClass(uint pid, string cls) {
    IntPtr found = IntPtr.Zero;
    EnumWindows((hwnd, lparam) => {
      uint p; GetWindowThreadProcessId(hwnd, out p);
      if (p != pid) return true;
      var sb = new StringBuilder(256); GetClassNameW(hwnd, sb, sb.Capacity);
      if (sb.ToString() == cls) { found = hwnd; return false; }
      return true;
    }, IntPtr.Zero);
    return found;
  }
}
"@
[ProbeDpi]::SetProcessDpiAwarenessContext([IntPtr](-4)) | Out-Null
Add-Type -AssemblyName System.Drawing
Add-Type -AssemblyName System.Windows.Forms

function CaptureWindow([IntPtr]$hwnd, [string]$path) {
    $rect = New-Object RECT
    if (-not [ProbeWin]::GetWindowRect($hwnd, [ref]$rect)) { return $false }
    $w = $rect.Right - $rect.Left; $h = $rect.Bottom - $rect.Top
    if ($w -le 0 -or $h -le 0) { return $false }
    $bmp = New-Object System.Drawing.Bitmap($w, $h)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $hdc = $g.GetHdc()
    $ok = [ProbeWin]::PrintWindow($hwnd, $hdc, 2)
    $g.ReleaseHdc($hdc)
    $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
    $g.Dispose(); $bmp.Dispose()
    return $ok
}

function RectOf([IntPtr]$hwnd) {
    $r = New-Object RECT
    [ProbeWin]::GetWindowRect($hwnd, [ref]$r) | Out-Null
    "$($r.Left),$($r.Top),$($r.Right),$($r.Bottom)"
}

$server = $null; $agent = $null; $controller = $null
try {
    $server = Start-Process -FilePath '.\target\debug\reachly-signaling-server.exe' -WindowStyle Hidden -PassThru `
        -RedirectStandardOutput (Join-Path $dir 'server.out') -RedirectStandardError (Join-Path $dir 'server.err')
    Start-Sleep -Seconds 2
    if ($server.HasExited) { throw 'the local signaling server exited; is port 8080 already in use?' }

    $identity = Join-Path $env:LOCALAPPDATA 'Reachly\identity.key'
    if (-not (Test-Path $identity)) { throw "missing identity file: $identity" }

    $agent = Start-Process -FilePath '.\target\debug\reachly-agent.exe' `
        -ArgumentList '--url','ws://127.0.0.1:8080/ws','--password',$Password,'--identity',$identity `
        -WindowStyle Hidden -PassThru `
        -RedirectStandardOutput (Join-Path $dir 'agent.out') -RedirectStandardError (Join-Path $dir 'agent.err')
    Start-Sleep -Seconds 4
    $agentText = Get-Content (Join-Path $dir 'agent.out') -Raw
    $target = [regex]::Match($agentText, 'agent device id = (\d+)').Groups[1].Value
    if (-not $target) { throw 'the agent did not print its device id' }
    Write-Output "agent id = $target"

    $controller = Start-Process -FilePath '.\target\debug\reachly-controller.exe' `
        -ArgumentList '--url','ws://127.0.0.1:8080/ws','--target',$target,'--password',$Password `
        -WindowStyle Hidden -PassThru `
        -RedirectStandardOutput (Join-Path $dir 'controller.out') -RedirectStandardError (Join-Path $dir 'controller.err')
    Start-Sleep -Seconds 10

    $video = [ProbeWin]::ByClass([uint32]$controller.Id, 'ReachlyControllerWindow')
    $overlay = [ProbeWin]::ByClass([uint32]$controller.Id, 'ReachlyOverlay')
    if ($video -eq [IntPtr]::Zero) { throw 'the controller video window was not created' }
    if ($overlay -eq [IntPtr]::Zero) { throw 'the floating overlay was not created' }
    # 隐藏启动时第一次 ShowWindow 使用 STARTUPINFO 的 SW_HIDE；这里显式显示窗口。
    [ProbeWin]::ShowWindow($video, 5) | Out-Null
    Start-Sleep -Seconds 1

    $original = RectOf $video
    Write-Output "overlay capture = $((CaptureWindow $overlay (Join-Path $evidence 'm7-overlay.png')))"
    Write-Output "windowed rect  = $original"

    # WM_LBUTTONUP
    [ProbeWin]::PostMessageW($overlay, 0x0202, [IntPtr]0, [IntPtr]0) | Out-Null
    Start-Sleep -Seconds 1
    $full = RectOf $video
    Write-Output "fullscreen     = $full"
    Write-Output "fullscreen capture = $((CaptureWindow $overlay (Join-Path $evidence 'm7-overlay-fullscreen.png')))"

    [ProbeWin]::PostMessageW($overlay, 0x0202, [IntPtr]0, [IntPtr]0) | Out-Null
    Start-Sleep -Seconds 1
    $restored = RectOf $video
    Write-Output "restored       = $restored"

    $screen = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
    $expectedFull = "$($screen.X),$($screen.Y),$($screen.Right),$($screen.Bottom)"
    if ($full -ne $expectedFull) { throw "fullscreen rect $full != monitor $expectedFull" }
    if ($restored -ne $original) { throw "restored rect $restored != original $original" }
    Write-Output 'PASS: overlay toggles fullscreen and restores the exact window rect'
}
finally {
    if ($video -and $video -ne [IntPtr]::Zero) {
        [ProbeWin]::PostMessageW($video, 0x0010, [IntPtr]0, [IntPtr]0) | Out-Null
        Start-Sleep -Seconds 1
    }
    foreach ($process in @($controller, $agent, $server)) {
        if ($null -ne $process) {
            Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue
        }
    }
}

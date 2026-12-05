# 关屏 + WGC 探针（M7 验收）
#
# 它回答一个硬件问题：显示器被 SC_MONITORPOWER 关掉后，WGC 还能不能继续出帧。
# 本机实测（2026-12-05，AMD RX 6750 GRE + 1920×1080）：6 秒内 160 帧、尺寸不变，
# 说明「显示器睡眠」不会截断采集；但显示器是否真的熄灭、被键鼠唤醒后多久再关，
# 需要在屏幕前的人用眼睛确认。
#
# 注意：本脚本会让显示器睡眠约 7 秒（末尾自动恢复）。运行前先确认手边没有不能中断的工作。
#
# 前置：`cargo build -p reachly-capture-win --bin capture_frames`。

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
Set-Location $root
$dir = Join-Path $env:TEMP 'reachly-m7-screen-off'
New-Item -ItemType Directory -Force -Path $dir | Out-Null
$capture = Join-Path $root 'target\debug\capture_frames.exe'
if (-not (Test-Path $capture)) { throw "missing $capture; build reachly-capture-win's capture_frames bin first" }

Add-Type @"
using System;
using System.Runtime.InteropServices;
public class MonitorPower {
  [DllImport("user32.dll", SetLastError=true)]
  static extern IntPtr SendMessageTimeout(IntPtr hWnd, uint Msg, IntPtr wParam, IntPtr lParam, uint fuFlags, uint uTimeout, out IntPtr lpdwResult);
  public static bool Off() {
    IntPtr result;
    return SendMessageTimeout((IntPtr)0xffff, 0x0112, (IntPtr)0xF170, (IntPtr)2, 2, 2000, out result) != IntPtr.Zero;
  }
  public static bool On() {
    IntPtr result;
    return SendMessageTimeout((IntPtr)0xffff, 0x0112, (IntPtr)0xF170, (IntPtr)(-1), 2, 2000, out result) != IntPtr.Zero;
  }
}
"@

# 一个持续变化的窗口，保证 WGC 有帧可出（WGC 是变化驱动的）。
$anim = Join-Path $dir 'anim.ps1'
@'
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$form = New-Object System.Windows.Forms.Form
$form.FormBorderStyle = 'None'
$form.StartPosition = 'Manual'
$form.TopMost = $true
$form.Width = 160
$form.Height = 160
$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 40
$i = 0
$timer.Add_Tick({
  $script:i++
  $form.Left = 60 + ($script:i % 60) * 10
  $form.Top = 60 + ($script:i % 60) * 6
  $form.BackColor = [System.Drawing.Color]::FromArgb(255, ($script:i * 13) % 255, ($script:i * 7) % 255, 0)
})
$timer.Start()
$form.Show()
[System.Windows.Forms.Application]::Run($form)
'@ | Set-Content -Encoding UTF8 -Path $anim

$powershell = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
$animation = Start-Process -FilePath $powershell `
    -ArgumentList '-NoProfile','-STA','-ExecutionPolicy','Bypass','-WindowStyle','Hidden','-File',$anim `
    -PassThru
try {
    Start-Sleep -Seconds 2
    Write-Output "display off returned: $([MonitorPower]::Off())"
    Start-Sleep -Seconds 1
    $output = & $capture --display 0 --seconds 6 2>&1 | Out-String
    Write-Output $output
    $frames = [regex]::Match($output, 'frames: (\d+)').Groups[1].Value
    if (-not $frames -or [int]$frames -le 0) {
        throw 'WGC produced no frame while the display was powered off'
    }
    Write-Output "PASS: WGC still produced $frames frames while the display was off (manual: confirm the panel was actually dark)"
}
finally {
    Write-Output "display on returned: $([MonitorPower]::On())"
    Stop-Process -Id $animation.Id -Force -ErrorAction SilentlyContinue
}

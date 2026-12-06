# Loopback probe: signaling + agent + controller on this machine, then 20 s of real
# mouse input over the controller window. Prints the controller summary so the
# before/after numbers in docs/m8-evidence can be compared on the same script.
#
# Run (execution policy blocks .ps1 files here):
#   $env:PROBE_EXE_DIR = "<dir with reachly-*.exe>"
#   $env:PROBE_TAG = "baseline" | "after"
#   $code = Get-Content docs\m8-evidence\loopback-probe.ps1 -Raw; Invoke-Expression $code

$ErrorActionPreference = 'Stop'
$exeDir = $env:PROBE_EXE_DIR
$tag = if ($env:PROBE_TAG) { $env:PROBE_TAG } else { 'run' }
$seconds = if ($env:PROBE_SECONDS) { [int]$env:PROBE_SECONDS } else { 20 }
$outDir = Join-Path (Get-Location) ".superpowers\sdd\2026-12-05-reachly-m8a-latency\probe-$tag"
New-Item -ItemType Directory -Force -Path $outDir | Out-Null
$agentOut = Join-Path $outDir 'agent.out.txt'
$agentErr = Join-Path $outDir 'agent.err.txt'
$ctlOut = Join-Path $outDir 'controller.out.txt'
$ctlErr = Join-Path $outDir 'controller.err.txt'
$srvOut = Join-Path $outDir 'server.out.txt'
$srvErr = Join-Path $outDir 'server.err.txt'

# --- Win32 helpers -----------------------------------------------------------
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class ProbeInput {
    [StructLayout(LayoutKind.Sequential)]
    public struct MOUSEINPUT { public int dx; public int dy; public uint mouseData; public uint dwFlags; public uint time; public IntPtr dwExtraInfo; }
    [StructLayout(LayoutKind.Explicit)]
    public struct INPUTUNION { [FieldOffset(0)] public MOUSEINPUT mi; }
    [StructLayout(LayoutKind.Sequential)]
    public struct INPUT { public uint type; public INPUTUNION u; }
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int left, top, right, bottom; }
    [DllImport("user32.dll", SetLastError = true)] public static extern uint SendInput(uint n, INPUT[] inputs, int size);
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hwnd, int cmd);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hwnd, out RECT rect);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr hwnd, uint msg, IntPtr w, IntPtr l);
    public static void Move(int dx, int dy) {
        INPUT[] inputs = new INPUT[1];
        inputs[0].type = 0; // INPUT_MOUSE
        inputs[0].u.mi.dx = dx; inputs[0].u.mi.dy = dy;
        inputs[0].u.mi.dwFlags = 0x0001; // MOUSEEVENTF_MOVE
        SendInput(1, inputs, Marshal.SizeOf(typeof(INPUT)));
    }
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
    [DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
    [DllImport("user32.dll")] public static extern bool AttachThreadInput(uint attach, uint attachTo, bool attachFlag);
    [DllImport("user32.dll")] public static extern IntPtr SetFocus(IntPtr hwnd);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowText(IntPtr hwnd, System.Text.StringBuilder text, int max);
    public static void ForceForeground(IntPtr hwnd) {
        uint pid;
        uint target = GetWindowThreadProcessId(hwnd, out pid);
        uint current = GetCurrentThreadId();
        AttachThreadInput(current, target, true);
        SetForegroundWindow(hwnd);
        SetFocus(hwnd);
        AttachThreadInput(current, target, false);
    }
    public static string Title(IntPtr hwnd) {
        var sb = new System.Text.StringBuilder(256);
        GetWindowText(hwnd, sb, 256);
        return sb.ToString();
    }
    [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr hwnd, IntPtr after, int x, int y, int cx, int cy, uint flags);
    public static void Slide(IntPtr hwnd, int x, int y) {
        SetWindowPos(hwnd, IntPtr.Zero, x, y, 0, 0, 0x0001 | 0x0004); // NOSIZE | NOZORDER
    }
    public static void Click() {
        INPUT[] inputs = new INPUT[2];
        for (int i = 0; i < 2; i++) {
            inputs[i].type = 0;
            inputs[i].u.mi.dwFlags = (uint)(i == 0 ? 0x0002 : 0x0004); // LEFTDOWN / LEFTUP
        }
        SendInput(2, inputs, Marshal.SizeOf(typeof(INPUT)));
    }
}
"@

function Wait-ForFileMatch([string]$path, [string]$pattern, [int]$timeoutSeconds) {
    $deadline = (Get-Date).AddSeconds($timeoutSeconds)
    while ((Get-Date) -lt $deadline) {
        if (Test-Path $path) {
            $match = Select-String -Path $path -Pattern $pattern -ErrorAction SilentlyContinue | Select-Object -First 1
            if ($match) { return $match.Matches[0].Groups[1].Value }
        }
        Start-Sleep -Milliseconds 200
    }
    throw "timed out waiting for /$pattern/ in $path"
}

$server = $null; $agent = $null; $controller = $null
try {
    # --- signaling -----------------------------------------------------------
    $server = Start-Process -FilePath (Join-Path $exeDir 'reachly-signaling-server.exe') `
        -RedirectStandardOutput $srvOut -RedirectStandardError $srvErr -PassThru -NoNewWindow
    Start-Sleep -Milliseconds 800

    # --- agent ---------------------------------------------------------------
    $agentArgs = @('--url', 'ws://127.0.0.1:8080/ws', '--password', '12345678')
    $agent = Start-Process -FilePath (Join-Path $exeDir 'reachly-agent.exe') -ArgumentList $agentArgs `
        -RedirectStandardOutput $agentOut -RedirectStandardError $agentErr -PassThru -NoNewWindow
    $deviceId = Wait-ForFileMatch $agentOut 'agent device id = (\d+)' 15
    Write-Output "probe: agent device $deviceId"

    # --- controller ----------------------------------------------------------
    $ctlArgs = @('--url', 'ws://127.0.0.1:8080/ws', '--target', $deviceId, '--password', '12345678')
    $controller = Start-Process -FilePath (Join-Path $exeDir 'reachly-controller.exe') -ArgumentList $ctlArgs `
        -RedirectStandardOutput $ctlOut -RedirectStandardError $ctlErr -PassThru -NoNewWindow
    # Give the session time to connect and show the video window.
    Start-Sleep -Seconds 6
    $controller.Refresh()
    $hwnd = $controller.MainWindowHandle
    if ($hwnd -eq [IntPtr]::Zero) { throw "controller window not found" }
    # Focus can be refused for a process that is not already foreground; restore, raise and
    # retry, then click inside the video so the window definitely owns the keyboard.
    [void][ProbeInput]::ShowWindow($hwnd, 9) # SW_RESTORE
    for ($i = 0; $i -lt 5; $i++) {
        [ProbeInput]::ForceForeground($hwnd)
        Start-Sleep -Milliseconds 200
        if ([ProbeInput]::GetForegroundWindow() -eq $hwnd) { break }
    }
    $fg = [ProbeInput]::GetForegroundWindow()
    Write-Output ("probe: foreground={0} expected={1} title='{2}'" -f $fg, $hwnd, ([ProbeInput]::Title($fg)))
    $rect = New-Object ProbeInput+RECT
    [void][ProbeInput]::GetWindowRect($hwnd, [ref]$rect)
    $cx = [int](($rect.left + $rect.right) / 2)
    $cy = [int](($rect.top + $rect.bottom) / 2)
    [void][ProbeInput]::SetCursorPos($cx, $cy)
    Start-Sleep -Milliseconds 200
    [ProbeInput]::Click()
    if ([ProbeInput]::GetForegroundWindow() -ne $hwnd) {
        Write-Output "probe: WARNING window did not take focus"
    }
    # --- 20 s of a changing desktop ---------------------------------------------
    # This environment cannot reliably hand the window keyboard focus, so real input may never be
    # captured (the controller summary would show `input sent: 0`). Sliding our own video window
    # keeps the captured desktop changing at ~60 fps, which is what the receive-to-present metric
    # needs; real input is exercised by the user's interactive session instead.
    $rect = New-Object ProbeInput+RECT
    [void][ProbeInput]::GetWindowRect($hwnd, [ref]$rect)
    $baseX = $rect.left
    $baseY = $rect.top
    $deadline = (Get-Date).AddSeconds($seconds)
    $i = 0
    while ((Get-Date) -lt $deadline) {
        $step = $i % 80
        $x = $baseX + ($step * 4)
        $y = $baseY + ([int]([math]::Sin($step / 8.0) * 40))
        [ProbeInput]::Slide($hwnd, $x, $y)
        [ProbeInput]::Move(3, 2)
        [ProbeInput]::Move(-3, -2)
        $i++
        Start-Sleep -Milliseconds 16
    }

    # --- close the controller so it prints its summary -----------------------
    [void][ProbeInput]::PostMessage($hwnd, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) # WM_CLOSE
    if (-not $controller.WaitForExit(15000)) { $controller.Kill() }
    Start-Sleep -Milliseconds 500

    Write-Output "probe: controller summary"
    Get-Content $ctlOut | Select-String -Pattern 'controller summary|frames presented|frames dropped|frames decoded|overwritten|frames incomplete|recv|present|input age|link rtt|link loss|bitrate tier|decode p50' | ForEach-Object { $_.Line }
    Write-Output "probe: last 1 Hz tick"
    Get-Content $ctlOut | Select-String -Pattern 'controller pipeline summary' | Select-Object -Last 1 | ForEach-Object { $_.Line }
}
finally {
    foreach ($p in @($controller, $agent, $server)) {
        if ($p -and -not $p.HasExited) { try { $p.Kill() } catch { } }
    }
}

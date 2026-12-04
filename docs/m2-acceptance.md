# M2 验收记录（端到端画面通路：受控端采集/编码 → WebRTC → 控端解码/呈现）

- 验收日期：2026-12-05（00:25–00:32 +08:00）
- 被测代码：`2cd9e4b feat(m2): wire agent and controller binaries for live loopback screen sharing`
  （父提交 `85e1302` 已有采集/编码、传输、会话、解码与渲染各层）
- 评审修复：`fix(agent): end the session when the controller disconnects and reject an empty password`（Disconnected 结束会话的复测见下方「评审修复复测」）
- 分支：`m2-screen-path`
- 验收标准：spec §8 M2 —— 「局域网内控端看到实时画面」
- 验收方式：**单机回环**（signaling + agent + controller 三个进程都在本机，媒体走本机
  WebRTC/UDP）。真正的两台机器局域网验收需要用户在两台机器上执行，见文末。

## 环境

| 项 | 值 |
| --- | --- |
| OS | Microsoft Windows 11 专业版 10.0.26300（64-bit） |
| CPU | Intel(R) Core(TM) i5-14400F（10 核 / 16 线程） |
| GPU（渲染/编码） | AMD Radeon RX 6750 GRE 10GB，驱动 32.0.21045.29003 |
| 其他显示适配器 | GameViewer Virtual Display Adapter 15.6.5.199 |
| 显示器 | `\\.\DISPLAY19`，1920×1080，主屏（`virtual=false`） |
| rustc / cargo | 1.100.1（2026-11-25 / 2026-11-05），`x86_64-pc-windows-gnu` |
| 构建 | `cargo build`（debug，默认 profile） |
| agent 编码器 | `AMDh264Encoder`，`backend=hardware`，`hardware_available=true` |
| controller 解码上报 | `backend=software`（见「测量口径与限制」） |
| 媒体端点 | 本机 UDP host candidate；无 STUN/TURN |

环境备注：

- agent 与 controller 都是本机进程，WebRTC 的 ICE/DTLS 也真实走了本机 UDP 回环，不是用
  fake 后端模拟；但**没有跨机器**，所以本记录能证明「端到端装配与画面通路成立」，不能代替
  spec §8 的两机局域网验收。
- WGC 是变化驱动的：静止桌面只有个位数帧/秒。为了让 60fps 场景可测，验收期间另起一个
  400×260、16ms 定时器的置顶 WinForms 动画窗口（独立进程，不计入被测进程），持续制造
  屏幕变化。M1 用的是 ffplay，本机没有 ffmpeg 安装，因此改用这个等价的变化源。
- 设备身份仍是 M0/P0 的进程内临时身份：每次启动 agent 都生成新的 Ed25519 密钥，设备 ID
  随之变化（见 spec §4.2）。因此下面命令里的 `--target` 是本次运行打印的 ID，不能跨进程复用。

## 验收命令原文

预先构建（三个进程共用同一份 debug 产物，避免 `cargo run` 互相等锁）：

```powershell
$env:PATH = "C:\Users\huage\.cargo\bin;C:\msys64\mingw64\bin;$env:PATH"
cargo build -p reachly-signaling-server -p reachly-agent -p reachly-controller
```

终端 A（信令，本机 18080）：

```powershell
$env:REACHLY_LISTEN = "127.0.0.1:18080"
cargo run -p reachly-signaling-server
```

终端 B（受控端；本次实际执行的是同一参数下的 `target\debug\reachly-agent.exe`）：

```powershell
cargo run -p reachly-agent -- --url ws://127.0.0.1:18080/ws --password 12345678 --bitrate 8000000 --display 0
```

终端 C（控端；`--target` 用 B 打印的 9 位设备 ID，本次为 `345069672`）：

```powershell
cargo run -p reachly-controller -- --url ws://127.0.0.1:18080/ws --target 345069672 --password 12345678
```

实际执行时三个进程都已经构建好，运行的是等价的：

```powershell
.\target\debug\reachly-signaling-server.exe
.\target\debug\reachly-agent.exe --url ws://127.0.0.1:18080/ws --password 12345678 --bitrate 8000000 --display 0
.\target\debug\reachly-controller.exe --url ws://127.0.0.1:18080/ws --target 345069672 --password 12345678
```

屏幕变化源（独立进程）：

```powershell
# 400x260 无边框置顶窗口，每 16 ms 换背景色并递增数字；脚本见
# .superpowers/m2-artifacts/ 下的验收日志同目录（未入库）
powershell -Command "Add-Type -AssemblyName System.Windows.Forms; ... Application::Run($form)"
```

关闭 controller 窗口（本 agent 无法点击窗口，用 `WM_CLOSE` 程序化关闭；用户可正常点右上角 ×，
效果相同）：

```powershell
# 对 controller 进程的 MainWindowHandle 调用 PostMessageW(WM_CLOSE, 0, 0)
# 本 harness 的 PowerShell 是 DPI-unaware，窗口句柄从 Get-Process 取，坐标不参与发送
```

agent 的 Ctrl-C：后台任务没有可交互的 Ctrl-C，因此用一个小 helper
（`GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0)`，先 `AttachConsole` 到 agent 自己的控制台）发送
真实的控制台 Ctrl-C 事件；这与用户在终端 B 按 Ctrl-C 走的是同一条 tokio signal 路径。

## 主链路结果

### 连接与协商

- agent 注册成功并打印设备 ID `345069672`，信令服务监听 `127.0.0.1:18080`。
- controller 从 `have-remote-offer` 走到 `stable`，`Connected` 用时约 0.2 s；随后第一个 RTP
  包到达，`remote video receiver ready`，窗口渲染器在 AMD Radeon 上创建，client 1280×720。
- 会话 ID `sess-2`；信令服务日志只有一行 `signaling server listening`（媒体不经过它）。

agent 控制台（原样节选）：

```text
display[0]: \\.\DISPLAY19 1920x1080 primary=true virtual=false
2026-12-04T16:27:27.309395Z  INFO capture source ready display=\\.\DISPLAY19 width=1920 height=1080
2026-12-04T16:27:27.312978Z  INFO agent registered device_id=345069672
agent device id = 345069672
agent one-time password = 12345678
agent waiting for a controller (Ctrl-C to stop)
2026-12-04T16:27:34.092991Z  INFO signaling state changed to have-local-offer
2026-12-04T16:27:34.309504Z  INFO controller negotiated a media session session_id=sess-2
```

（`controller negotiated` 这一行来自 controller；agent 侧对应
`2026-12-04T16:27:34.319057Z INFO agent pipeline started session_id=sess-2`。）

controller 控制台（原样节选）：

```text
2026-12-04T16:27:34.080252Z  INFO controller connected to signaling target=345069672
2026-12-04T16:27:34.094354Z  INFO signaling state changed to have-remote-offer
2026-12-04T16:27:34.309369Z  INFO peer connection state changed: connected
2026-12-04T16:27:34.309504Z  INFO controller negotiated a media session session_id=sess-2
2026-12-04T16:27:34.605553Z  INFO remote video receiver ready
2026-12-04T16:27:34.690896Z  INFO controller renderer ready adapter=AMD Radeon RX 6750 GRE 10GB width=1280 height=720
2026-12-04T16:27:35.758800Z  INFO controller pipeline summary event="tick" seconds=1.0005289 fps=39.97885518349345 presented=40 dropped=0 decoded=40 overwritten=10 decode_p50_ms=3.504499912261963 decode_p95_ms=6.440700054168701 backend="software"
2026-12-04T16:27:36.764052Z  INFO controller pipeline summary event="tick" seconds=1.0052873 fps=59.684430510561505 presented=100 dropped=0 decoded=100 overwritten=10 decode_p50_ms=3.2862000465393066 decode_p95_ms=5.727700233459473 backend="software"
```

第一秒的 40fps 是窗口创建、解码器 warm-up 与启动期的混合窗口；第二秒起稳定在 ~60fps。

稳态（任意一秒，节选）：

```text
2026-12-04T16:27:45.778696Z  INFO controller pipeline summary event="tick" seconds=1.0011165 fps=59.93308471092026 presented=640 dropped=0 decoded=640 overwritten=10 decode_p50_ms=3.1491000652313232 decode_p95_ms=5.760900020599365 backend="software"
2026-12-04T16:27:47.780599Z  INFO controller pipeline summary event="tick" seconds=1.001043 fps=59.937485202933345 presented=760 dropped=0 decoded=760 overwritten=10 decode_p50_ms=3.1647000312805176 decode_p95_ms=5.673799991607666 backend="software"
```

### 关闭窗口后的最终统计

```text
2026-12-04T16:27:58.631400Z  INFO controller pipeline summary event="stopped" seconds=23.8730476 fps=59.02053326446683 presented=1409 dropped=0 decoded=1409 overwritten=10 decode_p50_ms=3.2546000480651855 decode_p95_ms=6.017600059509277 backend="software"

==== controller summary ====
target         : 345069672
session        : sess-2
result         : WindowClosed
frames presented: 1409
frames dropped  : 0
frames decoded  : 1409
overwritten     : 10
decode p50/p95  : 3.25 / 6.02 ms
backend         : software
```

`WM_CLOSE` 之后进程以 `WindowClosed` 正常退出（后台作业返回码 0），没有 panic；controller
随后主动关闭 PeerConnection。修复后的 agent 在 WebRTC 报 `Disconnected` 时立即结束会话
（停管线、关连接、回到待机），不再等 `Failed` 或人工 Ctrl-C，复测见下节。

### 受控端统计（同一次运行）

```text
2026-12-04T16:27:38.312324Z  INFO agent pipeline summary event="tick" seconds=1.0010957 fps=59.93432995466867 captured=223 encoded=223 sent=223 dropped=0 encode_errors=0 send_errors=0 rebuilds=0 encode_p50_ms=6.297399997711182 encode_p95_ms=7.189599990844727 backend="hardware"
2026-12-04T16:27:39.310622Z  INFO agent session summary event="tick" captured=282 encoded=282 sent=282 dropped=0 encode_errors=0 send_errors=0 rebuilds=0 encode_p50_ms=6.289000034332275 encode_p95_ms=6.8480000495910645 backend="hardware" hardware_available=true capture_arrived=717 capture_published=717 capture_empty_gets=0 capture_copy_errors=0 capture_rebuilds=0
```

- 编码：`AMDh264Encoder`，硬件后端，encode p50 ≈ 6.3 ms / p95 ≈ 7.2 ms（1080p）
- 发送：`sent` 与 `encoded` 同步增长，`samples_dropped=0`、`send_errors=0`
- 采集：`capture_arrived` 与 `capture_published` 同步，`copy_errors=0`、`rebuilds=0`

### 测量口径与限制

- **fps** 是 `frames presented / 墙上时间`，由 `ControllerPipeline` 在 `Present(1,0)` 返回后
  计数；稳态 59.9–60.0fps。
- **frames decoded == frames presented == 1409，frames dropped = 0**：每个被解码的 access unit
  都完成了一次呈现，没有解码失败或「解码了但没显示」的帧。
- **overwritten = 10**：启动阶段接收槽被更新覆盖的 10 帧（最多 10 个未消费帧），稳态不再增长；
  这不是丢弃，而是「最新值生效」语义。
- **backend = software**：`reachly-decode-win` 逐帧上报的后端是软件路径（输出不在显存，需要
  CPU 解码后上传纹理）。本机没有走到硬件解码上报路径；decode p50 3.25ms、p95 6.02ms 足以支撑
  1080p60，但「硬解可用」**未被本次验收证明**，见「未覆盖」。
- 无法用本 agent 的肉眼确认窗口画面内容：验收证据是「decoded 与 presented 计数一致且以 60fps
  增长」——它证明解码成功、`Present` 成功、窗口线程没有卡死；像素级正确性（无花屏/黑屏）只能由
  人工目视确认，见「未覆盖」。

### 重复运行

另一次同参数运行（先关闭 controller、再 Ctrl-C agent）作为重复性对照：

| 运行 | 渲染时长 | presented / decoded | dropped | 稳态 fps | decode p50/p95 | backend | overwritten |
| --- | --- | --- | --- | --- | --- | --- | --- |
| A（本记录主运行） | 23.87 s | 1409 / 1409 | 0 | 59.9 | 3.25 / 6.02 ms | software | 10 |
| B（重复） | 32.22 s | 1911 / 1911 | 0 | 59.9 | 2.97 / 5.59 ms | software | 11 |

两次都无解码错误、无丢帧、无 panic；两侧总帧数差异来自运行时长不同，不是丢帧。

### 评审修复复测：controller 断开后 agent 回到待机（2026-12-05 00:43）

评审指出旧实现把 `Disconnected` 当成「可能恢复」，controller 关闭后 agent 还会继续编码，
不能及时回到 `accept_one`。修复后 `Disconnected` 与 `Failed` 一样直接结束会话。本次复测：
controller 在 `16:43:16.05` 收到 `WM_CLOSE` 并退出；agent 在 `16:43:20.66` 收到
`Disconnected`，随即停管线、关连接并打印等待下一位控端：

```text
2026-12-04T16:43:20.663474Z  INFO [controlling]: Setting new connection state: Disconnected
2026-12-04T16:43:20.663583Z  INFO peer connection state changed: disconnected
2026-12-04T16:43:20.663672Z  INFO media transport ended the session; returning to accept_one session_id=sess-1 reason=ControllerGone
2026-12-04T16:43:20.663831Z  INFO agent pipeline summary event="stopped" seconds=13.0922239 fps=0.0 captured=768 encoded=768 sent=768 dropped=0 encode_errors=0 send_errors=0 rebuilds=0 encode_p50_ms=6.125199794769287 encode_p95_ms=7.287600040435791 backend="hardware"
2026-12-04T16:43:20.671742Z  INFO agent session summary event="final" captured=768 encoded=768 sent=768 dropped=0 encode_errors=0 send_errors=0 rebuilds=0 encode_p50_ms=6.125199794769287 encode_p95_ms=7.287600040435791 backend="hardware" hardware_available=true capture_arrived=1124 capture_published=1123 capture_empty_gets=0 capture_copy_errors=0 capture_rebuilds=0
2026-12-04T16:43:20.671880Z  INFO [controlling]: Setting new connection state: Closed
2026-12-04T16:43:20.673148Z  INFO controller session ended session_id=sess-1 end=ControllerGone
2026-12-04T16:43:20.673209Z  INFO waiting for a controller
```

`SessionEnd::ControllerGone` 与 `Failed` 走同一条关闭路径（`stop()` → final 统计 → `close()`），
只是日志原因不同；agent 进程此后仍存活并停在 `accept_one` 的待机等待上（`Get-Process` 可见，
最终由 Ctrl-C 退出）。从 controller 关闭到 `Disconnected` 的约 4.6 秒是 WebRTC 自身的断线
检测时间，不是应用层加的固定延迟；事件到达后 bin 在同一次循环里结束会话。

### Ctrl-C 清理验证（另一次 9 秒会话）

在 agent 自己的控制台里发送真实 `CTRL_C_EVENT`（helper 见「验收命令」），agent 在编码/发送
进行中优雅停止：

```text
2026-12-04T16:28:41.239709Z  INFO Ctrl-C received; shutting down
2026-12-04T16:28:41.240001Z  INFO agent pipeline summary event="stopped" seconds=8.9774718 fps=0.0 captured=520 encoded=520 sent=520 dropped=0 encode_errors=0 send_errors=0 rebuilds=0 encode_p50_ms=6.278299808502197 encode_p95_ms=7.499499797821045 backend="hardware"
2026-12-04T16:28:41.248605Z  INFO agent session summary event="final" captured=520 encoded=520 sent=520 dropped=0 encode_errors=0 send_errors=0 rebuilds=0 encode_p50_ms=6.278299808502197 encode_p95_ms=7.499499797821045 backend="hardware" hardware_available=true capture_arrived=874 capture_published=873 capture_empty_gets=0 capture_copy_errors=0 capture_rebuilds=0
2026-12-04T16:28:41.248790Z  INFO peer connection state changed: closed
2026-12-04T16:28:41.249779Z  INFO controller session ended session_id=sess-3 end=Shutdown
2026-12-04T16:28:41.249824Z  INFO agent stopped
```

先 `pipeline summary event="stopped"`（编码线程 join 完成），再 `session summary event="final"`，
再关闭 PeerConnection 并打印 `agent stopped`，顺序符合「先停管线、再关会话」。该 helper 启动的
进程没有把退出码回传给父 `cmd.exe`（`start` 语义），所以退出码未记录；日志证明清理序列完整执行。

## 本机验收未覆盖的内容

1. **两台机器的局域网**：本次是单机回环；没有验证跨机器路由、防火墙、真实 RTT、丢包与
   NAT/防火墙策略。
2. **输入注入、光标、剪贴板**：M3/M4 范围，完全未实现、未验证。
3. **多显示器**：只采集 `--display 0` 的单个显示器；显示器热插拔、跨适配器拓扑、同时采集多屏
   未验证。
4. **TURN/NAT 穿透**：只用本机 host candidate；STUN/TURN、对称 NAT、打洞失败降级未验证。
5. **硬件解码**：本次 controller 上报 `backend=software`；硬解 MFT 的选择、4K/HEVC、HDR 未验证。
6. **HDR / 10bit / 色彩准确性**：只走 SDR BGRA8→NV12→BT.709 limited range；色域、色调映射、
   实际观感未验证。
7. **跨机器延迟**：本记录只有「编码/解码 p50/p95 与呈现 fps」，没有 spec §7.1 的采集→显示
   端到端延迟；按计划在 M5 做跨机测量。
8. **画面像素正确性**：本 agent 无法目视确认窗口内容；`decoded==presented` 只证明解码与呈现
   调用成功，不证明画面没有花屏/黑屏/色偏。需要人工目视一次。
9. **长稳与资源**：只跑了 9–32 秒量级；8 小时 RSS/显存曲线、句柄泄漏未验证。
10. **断线/异常退出后的恢复**：M2 把 `Disconnected` 当作会话结束（停管线、关连接、回待机），
    controller 异常退出也能让 agent 恢复待机；没有自动重连/会话续传，网络瞬断同样会结束会话，
    未验证 M5 的恢复路径。
11. **多台控端并发**：agent 会话是串行的（一台结束再接下一位），并发控端未验证。
12. **锁屏/UAC/独占全屏游戏**：未验证。

## 结论

**功能（spec §8 M2「局域网内控端看到实时画面」）：在本机回环范围内通过。**

证据：controller 在 23.87 秒内解码并呈现 1409 帧（`frames_decoded == frames_presented == 1409`，
`frames_dropped == 0`），稳态 59.9–60.0fps；agent 侧 `AMDh264Encoder` 硬件编码、
`encode p50 6.3ms/p95 7.2ms`，无采集复制错误、无发送错误、无丢帧；三段进程都没有 panic，
controller 收到 `WM_CLOSE` 后正常退出，agent 在 `Disconnected` 后结束会话并回到
`waiting for a controller`；Ctrl-C 路径按「停管线 → 关会话」顺序清理。

**仍然未证的**：这不是两台机器的局域网验收，且 controller 走的是软件解码上报路径；画面像素
正确性、跨机延迟、NAT/TURN、输入/光标/剪贴板、多显示器、HDR、长稳与重连都不在本记录范围内。
在把这些说成「M2 完成」之前，至少还需要（a）用户在两台机器上按上面的命令跑一次，
（b）人工目视确认画面内容，（c）确认硬解是否可用或有明确降级理由。

## 附：产物与复现

- 原始日志（不入库，`.superpowers/` 在 `.gitignore` 里）：
  - `.superpowers/m2-artifacts/signaling.log`：信令服务启动日志
  - `.superpowers/m2-artifacts/agent-run2.log`、`controller-run2.log`：主运行（23.9 s）
  - `.superpowers/m2-artifacts/agent.log`、`controller.log`：重复运行（32.2 s）
  - `.superpowers/m2-artifacts/agent-run3.log`：Ctrl-C 清理验证（9 s 会话）
  - `.superpowers/m2-artifacts/agent-fix.log`、`controller-fix.log`、`signaling-fix.log`：
    评审修复后的 Disconnected 复测（controller 关闭 → agent 回待机）
  - `.superpowers/m2-artifacts/SendCtrlC.exe`：向独立控制台发送真实 Ctrl-C 的 helper（临时产物）
- 本机没有 ffmpeg/ffplay，屏幕变化源改为 WinForms 动画窗口；它的刷新不参与被测进程统计。
- 复现时注意：设备 ID 每次启动都变；`--target` 必须用当次 agent 打印的值，`--password` 两边一致。

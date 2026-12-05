# M3 验收记录（端到端远程键鼠：控端转发 → ctrl DataChannel → 受控端注入）

- 验收日期：2026-12-05（02:41–02:43 +08:00；日志时间戳为 UTC）
- 被测代码：`c11c412 feat(m3): add input acceptance hooks and cursor probes`（父提交
  `122a5fd feat(agent): inject received input events with a rate limit`，Task 1–7 已包含输入
  线格式、Raw Input 捕获、`SendInput` 注入、ctrl DataChannel 与两端接线）
- 分支：`m3-input`
- 验收标准：spec §8 M3 ——「键鼠可远程操作对方机器」
- 验收方式：**单机回环**（signaling + agent + controller 三个进程都在本机，媒体与 ctrl 都走
  本机 WebRTC/UDP）。真正的两台机器验收需要用户在两台机器上执行，见文末。

## 环境

| 项 | 值 |
| --- | --- |
| OS | Microsoft Windows 11 专业版 10.0.26300（64-bit） |
| CPU | Intel(R) Core(TM) i5-14400F（10 核 / 16 线程） |
| GPU | AMD Radeon RX 6750 GRE 10GB，驱动 32.0.21045.29003 |
| 其他显示适配器 | GameViewer Virtual Display Adapter 15.6.5.199（未激活为显示器） |
| 显示器 | `\\.\DISPLAY19`，1920×1080，主屏（`virtual=false`） |
| 桌面缩放 | 150%（DPI-unaware 进程看到 1280×720；agent/helper 为 per-monitor DPI aware，看到物理 1920×1080） |
| 虚拟桌面 | `x=0 y=0 w=1920 h=1080`（单显示器；`MOUSEEVENTF_VIRTUALDESK` 与 `GetCursorPos` 的坐标系） |
| rustc / cargo | 1.100.1（2026-11-25 / 2026-11-05），`x86_64-pc-windows-gnu` |
| 构建 | `cargo build`（debug，默认 profile） |
| agent 编码器 | hardware MFT（日志只记录 `backend=hardware` / `hardware_available=true`，未记录 MFT 名称） |
| controller 解码上报 | `backend=software`（同 M2，见 M2 验收记录） |
| 媒体端点 | 本机 UDP host candidate；无 STUN/TURN |

环境备注：

- 回环里 agent 与 controller 共享同一个桌面，所以控端注入的键鼠会真实作用于本机桌面；这既是
  本记录能证明「注入生效」的原因，也是它不能代替两机验收的原因（见「未覆盖」）。
- `--test-input` 的目标坐标按**受控端虚拟桌面**归一化，不受控端窗口大小影响：脚本里的
  75% / 60% 在本机就是 1920×1080 上的 (1439, 647)。
- 设备身份仍是 M0/P0 的进程内临时身份：每次启动 agent 都生成新密钥，设备 ID 随之变化。
  下面命令里的 `--target` 是当次运行打印的 ID，不能跨进程复用。

## 验收钩子：`reachly-controller --test-input`

`--test-input` 是**仅用于验收**的布尔开关（`--help` 与代码注释都标注了这一点，产品路径不读
它）。ctrl 通道打开后，它把下面 7 条固定序列**逐条**喂给真实的
[`InputForwarder`](../crates/reachly-controller/src/input.rs)：

| # | 事件 | 值 |
| --- | --- | --- |
| 1 | `Move` | x=16384, y=16384（25% / 25%） |
| 2 | `Move` | x=49151, y=39321（75% / 60%） |
| 3 | `Button` | Left down |
| 4 | `Button` | Left up |
| 5 | `Key` | scancode `0x1E`（物理 A 键）down |
| 6 | `Key` | scancode `0x1E` up |
| 7 | `ReleaseAll` | — |

每条事件单独调用一次 `InputForwarder::on_events`，等价于一次窗口 pump 的批次；否则合并器会把
两条 `Move` 合成最后一条，脚本就少一条证据。这样验收走的是**真实**的
`InputForwarder` → 有界队列 → ctrl writer → `CtrlSender` 链路，只有 Raw Input 捕获这一层被
脚本替代（Raw Input 见「未覆盖」）。

## 验收命令原文

预先构建（三个进程共用同一份 debug 产物）：

```powershell
$env:PATH = "C:\Users\huage\.cargo\bin;C:\msys64\mingw64\bin;$env:PATH"
cargo build -p reachly-signaling-server -p reachly-agent -p reachly-controller
```

终端 A（信令，本机 18080）：

```powershell
$env:REACHLY_LISTEN = "127.0.0.1:18080"
.\target\debug\reachly-signaling-server.exe
```

终端 B（受控端）：

```powershell
.\target\debug\reachly-agent.exe --url ws://127.0.0.1:18080/ws --password 12345678 --bitrate 8000000 --display 0
```

终端 C（控端；`--target` 用 B 打印的 9 位设备 ID，本次主运行为 `639168072`）：

```powershell
.\target\debug\reachly-controller.exe --url ws://127.0.0.1:18080/ws --target 639168072 --password 12345678 --test-input
```

为了让「移动」可量化，主运行前把光标放到已知起点（helper 见「附：产物与复现」）：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .superpowers\m3-artifacts\win-helper.ps1 -Action setcursor -X 60 -Y 1010
# cursor set to 60,1010
powershell -NoProfile -ExecutionPolicy Bypass -File .superpowers\m3-artifacts\win-helper.ps1 -Action metrics
# virtual_desktop x=0 y=0 w=1920 h=1080
```

关闭 controller 窗口（本 agent 无法点击窗口，用 `WM_CLOSE` 程序化关闭；用户可正常点右上角 ×，
效果相同）：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .superpowers\m3-artifacts\win-helper.ps1 -Action close -ProcessId <controller pid>
# posted WM_CLOSE to reachly-controller pid=37764 hwnd=21824942
```

杀掉 agent（模拟受控端异常退出）：

```powershell
$agent = Get-Process reachly-agent -ErrorAction Stop
"killing agent pid=$($agent.Id)"
Stop-Process -Id $agent.Id -Force
# killing agent pid=16644
```

helper 的 PowerShell/C# 只调用 `GetCursorPos`/`SetCursorPos`/`GetSystemMetrics`（先
`SetProcessDpiAwarenessContext(-4)`，与 agent 的物理像素一致）、`PostMessage(WM_CLOSE)` 与
`SetForegroundWindow`。它不属于产品代码，`.superpowers/` 在 `.gitignore` 里。

## 主运行：7 条脚本事件经真实链路生效

### 控端

```text
2026-12-04T18:41:44.344126Z  INFO controller media session ready session_id="sess-1"
2026-12-04T18:41:44.344155Z  INFO controller input channel ready elapsed_ms=648
2026-12-04T18:41:44.430270Z  INFO controller renderer ready adapter=AMD Radeon RX 6750 GRE 10GB width=1280 height=720
2026-12-04T18:41:44.507956Z  INFO feeding the scripted acceptance input through the real forwarder events=7
...
2026-12-04T18:41:55.682052Z  INFO controller pipeline summary event="stopped" seconds=11.1739218 fps=58.08166654611812 presented=649 dropped=0 decoded=649 overwritten=1 decode_p50_ms=2.5869998931884766 decode_p95_ms=5.403500080108643 backend="software"
2026-12-04T18:41:55.682330Z  INFO sent the final ReleaseAll after the session ended

==== controller summary ====
target         : 639168072
session        : sess-1
result         : WindowClosed
frames presented: 649
frames dropped  : 0
frames decoded  : 649
overwritten     : 1
input ctrl open : 648 ms after launch
input sent      : 7
input dropped   : 0 moves, 0 events
input release   : sent
decode p50/p95  : 2.59 / 5.40 ms
backend         : software
luma            : min=0 max=237 mean=130.9 variance=3200.7 pixels=2088960 uniform=false
```

### 受控端

脚本在 `18:41:44.50` 喂入；`18:41:44.95` 的 1 Hz 行已经显示 `input_applied=7`。窗口在
`18:41:55.68` 收到 `WM_CLOSE`，随后 `input_applied` 变成 8，最终汇总如下：

```text
2026-12-04T18:41:44.346344Z  INFO input bridge started session_id=sess-1 max_events_per_sec=1000
2026-12-04T18:41:44.952246Z  INFO agent session summary event="tick" captured=38 encoded=38 sent=38 dropped=0 encode_errors=0 send_errors=0 input_applied=7 input_dropped=0 input_invalid=0 cursor_before=(60,1010) cursor_after=<unavailable> rebuilds=0 ... backend="hardware"
2026-12-04T18:41:55.953599Z  INFO agent session summary event="tick" captured=697 encoded=696 sent=696 dropped=0 encode_errors=0 send_errors=0 input_applied=8 input_dropped=0 input_invalid=0 cursor_before=(60,1010) cursor_after=<unavailable> rebuilds=0 ... backend="hardware"
2026-12-04T18:41:59.054168Z  INFO peer connection state changed: disconnected
2026-12-04T18:41:59.054238Z  INFO media transport ended the session; returning to accept_one session_id=sess-1 reason=ControllerGone
2026-12-04T18:41:59.067842Z  INFO agent session summary event="final" captured=883 encoded=883 sent=883 dropped=0 encode_errors=0 send_errors=0 input_applied=8 input_dropped=0 input_invalid=0 cursor_before=(60,1010) cursor_after=(1439,647) rebuilds=0 encode_p50_ms=5.600299835205078 encode_p95_ms=6.612400054931641 backend="hardware" hardware_available=true capture_arrived=1932 capture_published=1932 capture_empty_gets=0 capture_copy_errors=0 capture_rebuilds=0
```

（上面的 tick 行省略了与输入无关的 `encode_p50_ms`/`capture_*` 等字段；`final` 行是原样全文。）

### 光标证据

- 注入的第二个 `Move` 是归一化 `(49151, 39321)`：
  `49151 / 65535 = 74.9996%`，`39321 / 65535 = 59.9995%`。
- 本机虚拟桌面是 `(0,0,1920,1080)`；`MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` 的
  端点映射是 `x = round(0.749996 × (1920−1)) = 1439`、`y = round(0.599995 × (1080−1)) = 647`。
- `GetCursorPos` 实测：`cursor_before=(60,1010)` → `cursor_after=(1439,647)`，与注入目标完全一致
  （±1 px 内）。位移 `Δx=+1379`、`Δy=−363`，欧氏距离约 **1426 px**（约屏宽的 74%），
  不是「轻微抖动」可以解释的。
- 第一条 `Move(25%,25%)` 与两次键鼠按键在 `GetCursorPos` 上不可见（光标随后被第二条 Move
  覆盖，A 键与点击不改变位置），它们的生效由 `input_applied` 从 0→7 证明；受控端没有
  `input_dropped` / `input_invalid`，7 条全部应用。

### 测量口径

- **controller `input sent`**：`ForwardStats::sent`，即交给 ctrl writer 的记录数，不含退出时
  直接补发的那条 `ReleaseAll`；主运行为 7（脚本 7 条），`dropped_moves=0`、`dropped_events=0`。
- **`input ctrl open`**：从进程启动到 `ControllerSession::wait_ctrl` 返回的墙钟毫秒数。有日志的
  三次运行分别为 648 / 534 / 542 ms；原记录里的 `522 ms` 没有对应日志，已从证据中移除。
- **agent `input_applied`**：`InputBridge` 成功注入并计数的**线上**事件数，包含 `ReleaseAll`；
  主运行 7 条脚本 + 关闭窗口时控端补发的 1 条 `ReleaseAll` = 8。agent 侧 bridge 停止时的
  `release_all()` 是收尾保护，不计数（与 Task 7 的实现一致）。
- **`cursor_before` / `cursor_after`**：`GetCursorPos` 在会话开始/结束时各读一次；最终汇总里的
  `cursor_after` 在输入桥接停止之后采样，因此是「所有注入落定后」的位置。
- 两端计数都来自内存计数器（agent 的 1 Hz 汇总，controller 的退出汇总），不是逐事件日志。

## 关闭窗口：最终 `ReleaseAll` 被受控端应用

为了把「关窗补发」和脚本事件分开，另跑一次**不带** `--test-input` 的会话（同一 agent 进程，
`--target` 不变，会话 `sess-2`），只用 `WM_CLOSE` 关闭窗口。

控端：

```text
2026-12-04T18:42:20.061972Z  INFO controller input channel ready elapsed_ms=534
2026-12-04T18:42:28.010199Z  INFO sent the final ReleaseAll after the session ended

==== controller summary ====
target         : 639168072
session        : sess-2
result         : WindowClosed
...
input sent      : 0
input dropped   : 0 moves, 0 events
input release   : sent
```

受控端最终汇总：

```text
2026-12-04T18:42:32.856833Z  INFO agent session summary event="final" captured=768 encoded=768 sent=768 dropped=0 encode_errors=0 send_errors=0 input_applied=1 input_dropped=0 input_invalid=0 cursor_before=(1439,647) cursor_after=(1439,647) rebuilds=0 ... backend="hardware"
```

这次会话没有任何脚本事件（`input sent: 0`），controller 窗口也从未取得前台焦点（见下一节，
前台被 `PickerHost` 持有），所以受控端应用的 **1** 条事件只能是关窗后补发的 `ReleaseAll`。
agent 收尾的 `release_all()` 不增加 `input_applied`，因此这一条是真实走完 ctrl 通道并被注入的。
光标前后不变 `(1439,647)`，符合「释放全部」的语义。

## 杀掉 agent：控端报告流结束

另起一个 controller（`sess-3`），会话正常后对 agent 进程执行 `Stop-Process -Force`
（agent 后台作业退出码 1）。控端在约 4 秒的 WebRTC 断线检测后报告 `Disconnected`，随即以
`StreamEnded` 打印最终统计并正常退出（记录的是会话结果；`$LASTEXITCODE` 未单独保存，因此不引用
退出码）：

```text
2026-12-04T18:42:57.611315Z  INFO controller pipeline summary event="tick" seconds=1.0011146 fps=56.93653853414984 presented=515 dropped=0 decoded=515 overwritten=2 ... backend="software"
2026-12-04T18:42:58.612206Z  INFO controller pipeline summary event="tick" seconds=1.0008979 fps=0.0 presented=515 dropped=0 decoded=515 overwritten=2 ... backend="software"
2026-12-04T18:43:01.168260Z  INFO [controlled]: Setting new connection state: Disconnected
2026-12-04T18:43:01.169909Z  INFO controller pipeline summary event="stream-ended" seconds=12.5706304 fps=40.96851021886698 presented=515 dropped=0 decoded=515 overwritten=2 ... backend="software"
2026-12-04T18:43:01.170230Z  INFO sent the final ReleaseAll after the session ended

==== controller summary ====
target         : 639168072
session        : sess-3
result         : StreamEnded
frames presented: 515
frames dropped  : 0
frames decoded  : 515
overwritten     : 2
input ctrl open : 542 ms after launch
input sent      : 0
input dropped   : 0 moves, 0 events
input release   : sent
...
```

杀进程命令与结果：

```text
killing agent pid=16644
0
```

（第二行是 `Get-Process reachly-agent` 的剩余进程数。）注意这次 `input release: sent` 只表示
`CtrlSender` 在 DataChannel 层接受了入队：agent 已被强杀，对端不可能再应用它；本条记录证明的是
「对端消失时 controller 仍能结束会话并退出」，不是 release 的送达。

`StreamEnded` 后 controller 没有冻结在最后一帧：pump 在 `Disconnected` 上设置 stream-end 标志，
`ControllerPipeline::run` 返回，进程正常结束（退出码未单独留证）。

## 失焦释放（补充说明）

失焦 → 恰好一次 `ReleaseAll` 的窗口状态机由 GPU/桌面无关的单元测试覆盖：
`crates/reachly-controller/tests/input_wiring.rs::losing_focus_emits_exactly_one_release_all`
（`InputBuffer` 在第一次 `WM_KILLFOCUS` 后 `take()` 出一条 `ReleaseAll`，重复失焦不重复发）。
本次无人值守会话**没有**实机复测「焦点切走再回来」：桌面前台被 `PickerHost`
（pid 22996）持有，helper 的 `SetForegroundWindow` 返回 `False`（即使附加了前台线程的输入队列），
所以无法在不注入合成点击（会污染输入计数）的前提下改变前台窗口。这是明确的未覆盖项。

## 本机验收未覆盖的内容

1. **两台机器的局域网/公网**：本次是单机回环；没有验证跨机器路由、防火墙、真实 RTT、丢包、
   NAT/TURN 与输入在真实网络抖动下的时延/顺序。
2. **真人 Raw Input 捕获路径**：`--test-input` 直接喂 `InputForwarder`，绕过了
   `WM_INPUT` → `RawInputCapture` → `Coalescer`。该层由 Task 2/3/6 的单元测试与
   `Window` 的 focus 状态机测试覆盖，但**没有**在本次验收里由真人移动鼠标/敲键盘驱动一次。
3. **人工目视确认「在另一个应用里打字」**：脚本注入的 A 键确实走 `SendInput`，但没有一个
   前台文本编辑器让人确认字符落点、键盘布局与修饰键组合；`input_applied` 只证明注入调用成功。
4. **IME / 中文输入**：未实现（spec §3.7 的 MVP 走剪贴板粘贴兜底，属后续里程碑），未验证。
5. **光标叠加**：画面不含远端光标，控端不绘制远端光标（spec §3.4，后续里程碑）；本次只验证
   受控端系统光标被移动。
6. **多显示器映射**：只验证了「归一化坐标 → 受控端虚拟桌面」这一级；虚拟桌面跨多个显示器、
   负坐标原点、混合 DPI、热插拔下的逐显示器映射未验证。
7. **UAC / 安全桌面 / 锁屏**：`SendInput` 在这些桌面上会失败；agent 的失败策略（`warn!` 后
   结束本会话的输入桥接、视频继续）只有 fake 注入器单测，没有在提权窗口/安全桌面上实测。
8. **输入洪峰的实际限速**：agent 的 1000 events/s token bucket、超限丢弃与
   `ReleaseAll` 不丢，均由 Task 7 的 fake-clock 单测覆盖；本次没有从控端制造洪峰。
9. **焦点切换的实机路径**：见上一节，前台窗口被 `PickerHost` 持有，无法脚本化切换。
10. **长稳**：单次会话 7.8–33.2 秒；数小时的按键/光标操作、内存与句柄增长未验证。
11. **视频侧回归**：本次顺带看到 controller 解码呈现 649/515 帧、`dropped=0`、luma
    `uniform=false`，但 M3 不重新验收 M2 的画面指标；硬解、HDR、颜色准确性等仍以 M2 记录为准。

## 结论

**功能（spec §8 M3「键鼠可远程操作对方机器」）：在本机回环范围内通过。**

证据：`--test-input` 把 7 条脚本事件（两次绝对移动、左键按下/抬起、A 键按下/抬起、
`ReleaseAll`）逐条喂给真实 `InputForwarder`；控端汇总 `input sent=7`、`dropped=0`、ctrl 通道
648 ms 打开；受控端 `input_applied` 从 0 → 7（脚本后）→ 8（关窗后），最终
`input_dropped=0`、`input_invalid=0`，`GetCursorPos` 从 `(60,1010)` 移到 `(1439,647)`，
与注入的 75% / 60%（1920×1080 虚拟桌面上的 (1439,647)）一致，位移约 1426 px。另一次不带脚本的
会话 `input sent=0` 但 `input_applied=1`，证明关窗补发的最终 `ReleaseAll` 被受控端应用；
强制杀掉 agent 后 controller 在约 4 秒内报告 `Disconnected`、以 `StreamEnded` 正常结束（退出码
未单独留证）。
失焦状态机的单测通过。

**仍然未证的**：这不是两机验收；脚本绕过了真人 Raw Input 捕获；没有人工目视确认键入另一个
应用；IME、光标叠加、多显示器逐屏映射、UAC/安全桌面、限速洪峰与长稳都不在本记录范围内。
在把这些说成「M3 完成」之前，至少还需要（a）用户在两台机器上各跑一次真实键鼠操作，
（b）人工在受控端文本编辑器里确认字符与快捷键，（c）在真实网络下观察顺序与延迟。

## 评审后修复（验收之后）

本记录的主运行发生在下列修复之前；这些改动**由单元测试覆盖，没有重新跑回环验收**：

1. **输入坐标按视频矩形映射**（letterbox / pillarbox）：`client_to_normalized` 现在接收渲染器
   每帧的 `last_fit` viewport，落在黑边上的 Move、按键与滚轮被拒绝；第一帧呈现之前没有
   viewport，所有指针事件都不转发。单元测试见 `reachly-input-win/tests/geometry.rs`
   （letterbox、pillarbox、精确贴合、黑边拒绝、边缘取整）与 `capture.rs` 的 viewport 过滤测试。
   `--test-input` 直接喂 `InputForwarder`、不经过这条映射，所以本记录的 `(1439,647)` 落点不受
   影响；新的映射**没有**在回环里重新证明。黑边按键/滚轮拒绝与「还没读到光标位置就点击」的丢弃
   也只有 `capture.rs` 单元测试覆盖，不在回环验收范围内。
2. **有界退出**：controller 关窗/流结束后，ctrl writer join 与最终 `ReleaseAll` 各有 1 s 上限；
   peer 停止排空 SCTP 时先关闭媒体连接再重试 join。最终 `ReleaseAll` 因此降级为 best-effort，
   不再声称「保证写到线上」。单元测试：`reachly-controller` 的
   `shutdown_waits_are_bounded_instead_of_hanging`。
3. **诊断日志门控**：agent 的 `cursor_before` / `cursor_after` 只在 `--diagnostic-cursor` 下输出。
   复现上面的受控端日志需要给 agent 加该开关；默认运行不再有 cursor 字段。
4. **ctrl 通道规则**：agent 拒绝 peer 多开的 `ctrl`；controller 只接受第一条。回环测试：
   `reachly-transport` 的 `a_peer_created_second_ctrl_channel_is_rejected_by_the_agent`。

这些修复没有改变本记录已经证明的功能结论（7 条脚本事件经真实 ctrl 通道生效、关窗补发的
`ReleaseAll` 被应用、杀掉 agent 后 controller 结束会话）；它们证明的是修复后的**单元行为**，
不是新的端到端验收。

## 附：产物与复现

- 验收 helper（不入库，`.superpowers/` 在 `.gitignore` 里）：
  - `.superpowers/m3-artifacts/win-helper.ps1`：per-monitor-DPI-aware 的
    `GetCursorPos` / `SetCursorPos` / `GetSystemMetrics` 探针，以及 `WM_CLOSE`、
    `SetForegroundWindow`。
  - `.superpowers/m3-artifacts/{fmt,clippy,test}.txt`：本任务三条门禁命令的原始输出。
- 复现要点：
  1. 先构建三个 bin，再按上面的顺序起 signaling → agent → controller。
  2. `--target` 必须用当次 agent 打印的 9 位设备 ID；`--password` 两边一致。
  3. 主运行前先把光标放到已知起点，否则 `cursor_before` 只反映当时的真实位置，
     「移动到 (1439,647)」的判据仍然成立，但位移量会不同。
  4. `--test-input` 只在 ctrl 通道打开后才喂脚本；没有 ctrl 通道时会被忽略（警告一次）。版本混用
     规则见 spec §3.7「版本混用」：M3 控端等不到 M2 agent 的 ctrl 时，5 s 后降级为仅视频；M3
     agent 等不到 M2 控端的 ctrl 时，10 s 后继续只发视频。
  5. 关窗用 `WM_CLOSE` 与用户点 × 等价；agent 的 `Ctrl-C` 路径见 M2 记录，本任务未重复。

# M4 验收记录（体验完善：多屏切换 / 剪贴板 / 静态降档 / 码率自适应）

- 验收日期：2026-12-05（11:36–11:44 +08:00；日志时间戳为 UTC）
- 被测代码：`57ea5c8 feat(agent): adapt bitrate to loss and rtt`（分支 `m4-experience`，M4 Task 1–8
  已包含 ctrl 控制记录、切屏、剪贴板文本同步、静态降档与码率自适应）
- 验收标准：spec §8 M4 ——「多屏切换、剪贴板、静态降档、码率自适应」
- 验收方式：**单机回环**（signaling + agent + controller 三个进程都在本机，媒体、ctrl、clip 都走
  本机 WebRTC/UDP）。真正的两台机器/弱网验收不在本记录范围内，见「未覆盖」。
- 本机关键限制：**只有 1 个显示器**（`\\.\DISPLAY1` 1920×1080），因此**没有执行过真实的
  WGC 换源切屏**；切屏只验证了热键 → ctrl 记录 → agent 侧索引校验/拒绝。**WGC 换源、编码器
  按新显示器重建、新流 IDR 都没有单元测试，也没有端到端执行**；有单测的只是纯索引选择、
  合并队列，以及切屏后「把配置帧率/自适应档位重新推给编码器与 sink」的速率重绑逻辑
  （`pipeline::apply_source_change`）。

## 环境

| 项 | 值 |
| --- | --- |
| OS | Microsoft Windows 11 专业版 10.0.26300（64-bit） |
| CPU | Intel(R) Core(TM) i5-14400F（10 核 / 16 线程） |
| GPU | AMD Radeon RX 6750 GRE 10GB，驱动 32.0.21045.29003 |
| 其他显示适配器 | GameViewer Virtual Display Adapter 15.6.5.199（未激活为显示器） |
| 显示器 | `\\.\DISPLAY1`，1920×1080，主屏（`virtual=false`）；**共 1 个** |
| 桌面缩放 | 150%（`HKCU\Control Panel\Desktop\WindowMetrics\AppliedDPI=144`） |
| 虚拟桌面 | `x=0 y=0 w=1920 h=1080`（单显示器） |
| rustc / cargo | 1.100.1（2026-11-25 / 2026-11-05），`x86_64-pc-windows-gnu` |
| 构建 | `cargo build`（debug，默认 profile） |
| agent 编码器 | hardware MFT（`backend="hardware"`，`hardware_available=true`，本机为 `AMDh264Encoder`） |
| controller 解码 | `backend="software"`（与 M2 记录一致；M4 不重新验收解码后端） |
| 媒体端点 | 本机 UDP host candidate；无 STUN/TURN，无丢包/延迟注入 |
| 会话时长 | 417.4 s（controller 启动到关窗） |

环境备注：

- 回环里 agent 与 controller 共享同一个桌面和**同一个 Windows 剪贴板**。这既是能证明剪贴板
  双向传输的原因，也是本记录里出现「回环回声」与「Raw Input 自激」两个假象的原因；两者都不是
  两机行为（见「回环特有的两个假象」）。
- 设备身份仍是 M0/P0 的进程内临时身份：每次启动 agent 都生成新密钥，设备 ID 随之变化。下面的
  `--target 183141763` 是当次运行打印的 ID，不能跨进程复用。
- 本任务**没有新增验收钩子**：`reachly-controller --test-input` 与
  `reachly-agent --diagnostic-cursor` 仍是仅有的两个验收开关，M4 验收也没有使用它们。静态场景
  与热键用 `.superpowers/m4-artifacts/` 下的外部 helper（PowerShell + Win32）驱动，不属于产品
  代码，`.superpowers/` 在 `.gitignore` 里。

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

终端 C（控端；`--target` 用 B 打印的 9 位设备 ID）：

```powershell
.\target\debug\reachly-controller.exe --url ws://127.0.0.1:18080/ws --target 183141763 --password 12345678
```

列出显示器：

```powershell
.\target\debug\list_displays.exe
```

受控端启动时也会打印同一份 `enumerate_displays()` 结果：

```text
display[0]: \\.\DISPLAY1 1920x1080 primary=true virtual=false
2026-12-05T03:36:46.907661Z  INFO capture source ready display=\\.\DISPLAY1 width=1920 height=1080
2026-12-05T03:36:46.913053Z  INFO agent registered device_id=183141763
```

> `list_displays.exe` 是 M1 的采集探针，不是 agent 的参数；agent 没有 `--displays` 开关，它只在
> 启动时打印 `display[i]:` 列表并用 `--display <index>` 选初始显示器。

## 显示器列表与切屏

### 窗口标题 = `active+1/count`

agent 在 ctrl 打开后下发 `InputEvent::DisplayList { active, count }`，controller 把
`count << 8 | active` 交给窗口线程，标题格式为 `Reachly — 显示器 {active+1}/{count}`。本机实测：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .superpowers\m4-artifacts\win-helper.ps1 -Action title -ProcessId 20124
```

```text
Reachly — 显示器 1/1
```

> 这条标题证据**早于任何热键操作**：`1/1` 是 ctrl 打开后 agent 首次下发 `DisplayList` 的结果，
> 不能用来证明「同索引热键 → 重发 DisplayList」。本记录没有一次在打热键后重新读取标题来
> 隔离该分支；同索引重发现在由 `display_switch_resends` 计数，但本次运行早于该计数，
> 因此**同索引重发在本机回环中没有被验证**，需要重跑。

### `Ctrl+Alt+1..9` 热键路径

热键只在 controller 窗口获得焦点时生效，且只认物理主键盘行 `1..9`（scancode `0x02..=0x0A`，
不认小键盘）。本机用 `SendInput` 产生真实键盘 Raw Input 报文（不是 `--test-input`），
helper 依次按下/抬起 Ctrl、Alt、数字键：

```powershell
# Ctrl+Alt+1：本机唯一合法索引，agent 只重发 DisplayList，不重建采集源
powershell ... -File .superpowers\m4-artifacts\win-helper.ps1 -Action hotkey1
# sent Ctrl+Alt+1
powershell ... -File .superpowers\m4-artifacts\win-helper.ps1 -Action title -ProcessId 20124
# Reachly — 显示器 1/1

# Ctrl+Alt+2：索引越界，controller 照发 SelectDisplay{1}，agent 丢弃并计数
powershell ... -File .superpowers\m4-artifacts\win-helper.ps1 -Action hotkey2
# sent Ctrl+Alt+2
```

controller 1 Hz 行（两次热键后）：

```text
2026-12-05T03:43:40.006005Z  INFO controller pipeline summary event="tick" ... display_switches_sent=2 clipboard_sent=1842 clipboard_received=1842 clipboard_dropped=7
```

agent 1 Hz 行（同一时刻）：

```text
2026-12-05T03:43:39.821239Z  INFO agent session summary event="tick" captured=17013 encoded=16057 sent=16057 dropped=0 ... display_switches=0 display_switch_coalesced=0 display_switch_failures=0 ... control_ignored=1 ... static_mode="normal" ...
```

结论：

- 按键路径本身成立：controller 的专用热键 writer 把两条 `SelectDisplay` 写进了 ctrl
  （`display_switches_sent=2`），它们绕过了 `InputForwarder` 的丢帧/限速。
- `Ctrl+Alt+1` 的 `index=0` 与当前显示器相同：agent 走「重发 DisplayList、不重启 WGC」分支，
  所以 `display_switches` 仍为 0，标题仍为 `1/1`。
- `Ctrl+Alt+2` 的 `index=1` 越界：agent 在 `switch_once` 里计 `control_records_ignored=1`（不是
  `display_switch_failures`，后者留给枚举/采集/超时失败），**没有** 钳制到显示器 0，当前流继续。
- **本机没有第二个显示器，因此没有真正换过采集源。** 「切换成功 → 新显示器、编码器重建、新流
  以 IDR 开始、controller 标题更新」**没有单元测试，也没有在本机回环中执行**。单测覆盖的只有：
  纯索引 → 显示器选择（`select_display`）、请求合并队列、以及切屏后的速率重绑 seam
  （`pipeline::apply_source_change`，记录 `on_source_changed` 调用并把配置帧率/自适应档位
  重新交给编码器与 RTP sink）。`pipeline_drop::a_post_switch_rebuild_failure_ends_the_pipeline_and_is_counted`
  用 fake encoder 伪造 `switch_failures` 计数，验证的是失败收尾，不是真实换源。这是本记录
  最重要的未覆盖项。

## 剪贴板：双向文本与统计

### 启动顺序

`clip` DataChannel 由 agent（offerer）创建，controller（answerer）在 `on_data_channel` 里收下；
controller 的有界等待是 2 s，agent 是 5 s，超时都只降级「无剪贴板同步」，不影响视频/输入。本次
两次启动都在 1 s 内就绪：

```text
2026-12-05T03:36:56.820194Z  INFO controller negotiated a media session session_id="sess-1"
2026-12-05T03:36:57.019349Z  INFO clipboard sync started session_id=sess-1
2026-12-05T03:36:57.267009Z  INFO controller input channel ready elapsed_ms=712
2026-12-05T03:36:57.267138Z  INFO controller clipboard sync started
```

即：**剪贴板 worker 只在 `ClipOpened` 之后启动**；本机从进程启动到 controller 剪贴板任务开始约
712 ms，远低于 2 s 上限。两边都是 200 ms 轮询（spec §3.5）。

测试方法：先把剪贴板设成文件拖放 `CF_HDROP`（`Get-Clipboard` 为空；两个 worker 对非文本 ack
后不再发送），建立安静基线；随后分别设一个唯一文本并观察方向。**任何唯一文本设置之前的**
安静基线（03:43:10.8–03:43:15.8，两次采样完全不变）：

```text
2026-12-05T03:43:10.821479Z  INFO agent session summary event="tick" ... clipboard_sent=1753 clipboard_received=1749 clipboard_dropped=3 ...
2026-12-05T03:43:15.821094Z  INFO agent session summary event="tick" ... clipboard_sent=1753 clipboard_received=1749 clipboard_dropped=3 ...
2026-12-05T03:43:10.973710Z  INFO controller pipeline summary event="tick" ... clipboard_sent=1751 clipboard_received=1751 clipboard_dropped=6
2026-12-05T03:43:15.978330Z  INFO controller pipeline summary event="tick" ... clipboard_sent=1751 clipboard_received=1751 clipboard_dropped=6
```

（这段基线在第一次设置唯一文本之前；本记录早先引用的是 03:43:22/24 的 tick，那已经在
agent→controller 测试之后，不能当基线。`clipboard_dropped` 的 3/6 是此前 `ClipboardOpen`
竞争跳过的轮询累计，不是内容丢失。）

### agent → controller

在基线之后于 03:43:16 左右设置唯一文本：

```powershell
Set-Clipboard -Value agent-to-controller-114316
Get-Clipboard -Raw
# agent-to-controller-114316
```

```text
2026-12-05T03:43:16.821044Z  INFO agent session summary event="tick" ... clipboard_sent=1755 clipboard_received=1750 ...
2026-12-05T03:43:17.821313Z  INFO agent session summary event="tick" ... clipboard_sent=1760 clipboard_received=1755 ...
2026-12-05T03:43:16.981365Z  INFO controller pipeline summary event="tick" ... clipboard_sent=1753 clipboard_received=1753 ...
2026-12-05T03:43:17.982057Z  INFO controller pipeline summary event="tick" ... clipboard_sent=1758 clipboard_received=1758 ...
```

相对基线（agent 1753/1749、controller 1751/1751）：controller `clipboard_received` 增加
（1751 → 1753 → 1758），说明有 `clip` 消息到达并被写入。**但回环里两个进程共享同一个
Windows 剪贴板，对端的写入也会推进同一个序列号**，所以这个增量只能证明「有双向流量」，
不能证明到达的正是 `agent-to-controller-114316`；也不能用共享剪贴板上的 `Get-Clipboard`
归因到某一方。精确文本的送达/写入由 fake clipboard 单测覆盖（两个 worker 的
「远端写入成功并记录 last_applied」「瞬时写失败重试」用例）。

### controller → agent

在同一段安静期后（03:43:22–24.99，回声停止后的平台）于 03:43:25 左右设置唯一文本：

```powershell
Set-Clipboard -Value controller-to-agent-114325
Get-Clipboard -Raw
# controller-to-agent-114325
```

```text
2026-12-05T03:43:24.822306Z  INFO agent session summary event="tick" ... clipboard_sent=1770 clipboard_received=1766 ...
2026-12-05T03:43:25.821384Z  INFO agent session summary event="tick" ... clipboard_sent=1774 clipboard_received=1769 ...
2026-12-05T03:43:24.990845Z  INFO controller pipeline summary event="tick" ... clipboard_sent=1768 clipboard_received=1768 ...
2026-12-05T03:43:25.991746Z  INFO controller pipeline summary event="tick" ... clipboard_sent=1772 clipboard_received=1772 ...
```

相对平台（agent 1770/1766、controller 1768/1768）：agent `clipboard_received` 增加
（1766 → 1769），说明有反方向 `clip` 消息到达并被写入；但同样受共享剪贴板回声影响，
本记录只下「两个方向都有流量」的结论，不声称回环里精确文本的单次送达。

### 最终统计

controller 退出汇总：

```text
target         : 183141763
session        : sess-1
result         : WindowClosed
...
display switches: 2 sent
clipboard       : 1916 sent, 1917 received, 7 skipped
input ctrl open : 712 ms after launch
input sent      : 13324
...
```

agent 最终汇总：

```text
2026-12-05T03:43:59.817974Z  INFO agent session summary event="final" captured=18175 encoded=17130 sent=17130 dropped=0 ... input_applied=13321 input_dropped=4 input_invalid=0 display_switches=0 display_switch_coalesced=0 display_switch_failures=0 clipboard_sent=1919 clipboard_received=1914 clipboard_dropped=3 control_ignored=1 static_mode="normal" static_throttle_enters=60 static_throttle_exits=60 ...
```

这些绝对数**不能**当作「一条文本只发一次」的证据：见下一节。

### 回环假象 1：共享剪贴板的回声

本机 agent 与 controller 共用同一个 Windows 剪贴板。`should_send` 的防回声依赖
`GetClipboardSequenceNumber` 与「本进程最后一次写入产生的序列号」，但回环里**对端的写入也会
改变同一个全局序列号**，于是每个进程都把对端的写当成新的本地变化再发一次。现象是：设置一个
文本后两边 `clipboard_sent` / `clipboard_received` 以约 5 条/秒持续增长，直到把剪贴板换成
非文本才停止（上面的安静基线）。两机部署时剪贴板与序列号彼此独立，这个回声不会出现；防回声
逻辑本身由 fake clipboard 单测覆盖（`clipboard.rs` 的「自发不回声」「远端写入不回声」）。
本记录因此只对「两个方向各有一条文本到达并被应用」下结论，不对回环下的增量计数下结论。

## 静态画面：5 fps / 500 kbps 与输入恢复

### 为什么需要构造场景

- 空白静态桌面会让 WGC **停止产帧**：把整屏盖成纯黑后 `captured` / `capture_arrived` 完全不再
  增长，没有帧就没有编码，静态策略自然不会触发（Task 7 已记录这个边界）。
- 回环里 controller 窗口本身在 agent 的采集范围内；如果窗口可见并在播放视频，画面永远在变。
- 因此验收用一个 **topmost、非激活的纯黑全屏 overlay** 盖住桌面（桌面静止、controller 窗口被
  遮住），再叠一个 **2×2 像素、50 ms 翻转的黑白小窗**：它让 WGC 继续产帧，但它在 16×16
  降采样里只改变约 4/8100 个像素，落在 8 bit 量化以下，16×16 签名保持不变。

helper（`.superpowers/m4-artifacts/`，不提交）：`overlay.ps1`、`flicker.ps1`。

### 降档

flicker 启动后约 4–5 s 进入 throttled（2×2 闪烁只让 WGC 产约 15 帧/秒，签名采样为每 4 帧一次、
约 3.75 Hz，所以 10 个相同样本约 2.5 s；满 60 fps 时只需约 0.67 s）。稳定的 throttled tick：

```text
2026-12-05T03:41:51.833771Z  INFO agent session summary event="tick" captured=11767 encoded=11281 sent=11281 dropped=0 ... static_mode="throttled" static_throttle_enters=36 static_throttle_exits=35 ... rebuilds=55 ...
2026-12-05T03:41:52.831513Z  INFO agent session summary event="tick" captured=11783 encoded=11285 sent=11285 dropped=0 ... static_mode="throttled" ... rebuilds=55 ...
2026-12-05T03:41:53.829189Z  INFO agent session summary event="tick" captured=11799 encoded=11289 sent=11289 dropped=0 ... static_mode="throttled" ... rebuilds=55 ...
2026-12-05T03:41:54.821066Z  INFO agent session summary event="tick" captured=11815 encoded=11294 sent=11294 dropped=0 ... static_mode="throttled" ... rebuilds=55 ...
```

编码器重建日志（`fps=5`、`bitrate_bps=500000`）：

```text
2026-12-05T03:41:51.627274Z  INFO agent encoder recreated for a new capture resolution, display or stream rate width=1920 height=1080 fps=5 bitrate_bps=500000 rebuilds=55 encoder="AMDh264Encoder"
```

测量口径：

- `captured` 每次 tick 增加 16（WGC 仍在产帧），`encoded` 每次增加 4–5，即**实际编码约 4–5
  fps**；
- 编码器重建参数是 `fps=5, bitrate_bps=500000`：500 kbps 是 spec §5 给静态档的**码率上限**，
  同时作为 H.264 CBR 的目标参数传给编码器；两者不矛盾——编码器不会超过它，而纯黑画面的
  实际 payload 远低于它；
- 同一时段 controller 的 1 Hz 行 `inbound=0.0 Mbps`、`bitrate_tier=2 Mbps`（按入向 payload 取最近
  的 8/4/2 档）。0.0 Mbps 只说明实际 payload 远低于 500 kbps 上限，不是对 500 kbps 下限的测量。
  controller 窗口此时被最小化（见「回环假象 2」），`fps=0` 表示没有 present，不代表没有解码；
  `decoded` 仍在增长。

### 输入恢复

在 throttled 期间，用 helper 把 controller 窗口恢复到屏幕上、取得焦点（overlay 仍然 topmost，
所以采集画面不变），把光标放到窗口视频矩形内 `(400,300)`，再用 `SendInput` 发一次真实鼠标移动：

```powershell
powershell ... -File .superpowers\m4-artifacts\win-helper.ps1 -Action focus -ProcessId 20124
# focus pid=20124 hwnd=263886 foreground=True
powershell ... -File .superpowers\m4-artifacts\win-helper.ps1 -Action moveto -Dx 400 -Dy 300
# moved cursor to 400,300 then +1,+1
```

下一个 tick 与编码器日志：

```text
2026-12-05T03:42:04.825053Z  INFO agent session summary event="tick" captured=11980 encoded=11342 sent=11342 dropped=0 ... input_applied=106 ... static_mode="normal" static_throttle_enters=36 static_throttle_exits=36 ... rebuilds=56 ...
2026-12-05T03:42:05.821306Z  INFO agent session summary event="tick" captured=11996 encoded=11357 sent=11357 dropped=0 ... input_applied=106 ... static_mode="normal" static_throttle_exits=36 ...
2026-12-05T03:42:04.400626Z  INFO agent encoder recreated for a new capture resolution, display or stream rate width=1920 height=1080 fps=60 bitrate_bps=8000000 rebuilds=56 encoder="AMDh264Encoder"
```

即：`input_applied` 105 → 106（恰好一条输入），`static_throttle_exits` 35 → 36，编码器在
**03:42:04.400** 就恢复为 `fps=60 / 8000000`（下一次 1 Hz tick 之前）；下一次 tick 的 `encoded`
从约 4/s 跳到 15/s，因为
此时场景只有 2×2 闪烁带来的约 15 个捕获帧/秒，不是满运动的桌面。随后杀掉 overlay 与 flicker、
恢复真实桌面运动，连续 tick：

```text
2026-12-05T03:42:12.831054Z  INFO agent session summary event="tick" captured=12109 encoded=11402 ... static_mode="normal" ...
2026-12-05T03:42:13.829949Z  INFO agent session summary event="tick" captured=12163 encoded=11456 ... static_mode="normal" ...
2026-12-05T03:42:14.834196Z  INFO agent session summary event="tick" captured=12215 encoded=11508 ... static_mode="normal" ...
```

`encoded` 每个 tick 增加 54 / 52，controller 同时 `fps=52.99 / 53.96`、`inbound=5.7 / 4.2 Mbps`。
因此「输入后立即恢复到 60 fps 目标」有编码器设置与恢复到满运动后的编码/呈现两侧证据；恢复瞬间
的实际帧率受测试场景只有 15 个变化帧/秒限制，不宣称那一秒就是 60 fps。

### 最终 `static_throttle_enters=60/exits=60/rebuilds=88` 的解释

这组数不是「构造的静态测试触发了 60 次」。构造测试阶段只从 36 涨到 37（03:42:06 首次降档），
之后做剪贴板/标题/热键操作时，helper 窗口、controller 标题变化、剪贴板工具都在刷新桌面：
WGC 继续产帧，而 16×16 签名在两次 UI 重绘之间仍可能连续 10 个样本相同（60 fps 下约 0.67 s），
于是反复 `enter → 下一次内容变化/输入 → exit`，每对 enter/exit 都会通过同一 `EncodeState`
路径重建编码器（rebuilds 相应增长）。所以 60/60 是**回环桌面在「静止 < 1 s」与「微小变化」
之间抖动**的结果，不是 60 次独立的人工切静态场景；88 次 rebuild 里还包含构造测试的 5 fps
重建与恢复。真正的两机静态桌面不会每秒重绘，但这条日志也暴露了真实风险：**16×16 签名 +
10 样本确认对间歇性 UI 活动过于敏感**。把「频繁 rebuild」列为后续工作（例如给静态进入加
最小驻留时间或更长确认窗口），M4 不声称这个抖动已调优。

## 码率自适应：本机无法产生弱网

本机回环没有丢包、没有真实 RTT，因此**无法在回环上触发降档**，也没有用 `clumsy`/驱动注入
伪造丢包。注意：**agent 的 1 Hz 行没有 `rtt`/`loss` 字段**——`transport_stats()` 只被喂给
`AdaptivePolicy`，agent 行只打印 `adaptive_bitrate_bps` / `adaptive_weak_ms` / step 计数。
controller 的 1 Hz 行才是 `rtt=unknown loss=0.0%`：这条栈上 RTT 始终是 `None`（无出向 RTP
的 RTCP 测量），所以本会话里**只有 loss 能驱动自适应**，而实测 loss 一直是 0.0%。本记录的
证据只有单元/集成测试：

```text
cargo test -p reachly-agent --lib adaptive --quiet
running 13 tests
test result: ok. 13 passed; 0 failed; 0 ignored; 0 measured; 45 filtered out

cargo test -p reachly-agent --test adaptive --quiet
running 3 tests
test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out
```

覆盖的规则（`crates/reachly-agent/src/adaptive.rs`）：丢包 **>5%** 或 RTT **>150 ms** 连续 **2 s**
降一档；连续 **10 s** good 升一档；两次动作间隔 **≥5 s**；阶梯以配置码率为顶档，8 Mbps 配置为
8→4→2、5 Mbps 为 5→4→2、**12 Mbps 为 12→8→4→2**（不会跳过 8 Mbps 档），配置 <2 Mbps 时不升不降；
`None`/非法统计视为未知，不构成弱网也不重置计时。`adaptive_steps_*` 只统计**真正改变了有效
设置**的档位切换：静态 500 kbps 封顶期间的降档请求只改变策略目标，不改变编码器设置，因此不计数。
弱网下的真实降档、恢复与 TURN 4 Mbps 锁定**留待 M5/TURN 里程碑**，本机验收不声称已覆盖。

## 回环特有的两个假象

### 1. 共享剪贴板回声

见「剪贴板」一节：对端写入会推进同一个全局剪贴板序列号，防回声记账在单机上无法区分，导致约
5 条/秒的持续双向回声。安静基线通过换成非文本建立；结论只基于「消息到达 + 被应用」，不基于
单机增量绝对值。

### 2. Raw Input 自激

agent 用 `SendInput` 把 controller 发来的 Move 注入同一个桌面；controller 窗口获得焦点时，
Raw Input 又会看到这次注入并再次转发，形成自激循环。本次运行中只要 controller 保持前台，
`input_applied` 就从 105 持续涨到 13321，最终 controller 汇总 `input sent: 13324`，光标也在移动。
这不是产品在两机部署下的行为（受控端注入不会回到控端），但会污染任何「输入计数」和静态画面
验收。处理方式：静态测量期间把焦点移开/最小化 controller 窗口；恢复测试时用 overlay 遮住采集
画面、只注入**一次**鼠标报文。本记录不把 13321/13324 当作人工输入量。

## 本机验收未覆盖的内容

1. **真实多屏切换**：本机只有 1 个显示器。热键发送与越界拒绝已验证；同索引重发未验证
   （新增的 `display_switch_resends` 计数需要重跑）。WGC 换源、编码器按新尺寸重建、新流 IDR、
   切屏后 `DisplayList` 更新都没有端到端执行，也没有单元测试；多屏合并/混合 DPI/负坐标未验证。
2. **分辨率降档 1080p→720p**：M4 未实现（Ruling R5），spec §5 已标注延后；本记录不把它算作
   通过。
3. **弱网/TURN**：回环无丢包、无 RTT，码率自适应只有单测；`clumsy`/驱动注入、TURN 中继的
   4 Mbps / 720p 锁定、弱网回升都留待 M5/TURN 里程碑。
4. **自适应 60→30 帧率档**：当前策略只调码率；帧率回退只有静态画面的 60→5。spec §5 的 ③
   自适应帧率档未实现。
5. **两台机器的局域网/公网**：没有跨机器路由、防火墙、NAT、真实 RTT、剪贴板隔离与真实
   Raw Input 的验证。
6. **HDR**：未实现/未验证（M2 起沿用 SDR 路径）。
7. **远端光标叠加**：画面不含远端光标，controller 不绘制远端光标（spec §3.4，后续里程碑）。
8. **IME / 中文输入**：未实现；MVP 仍只有「剪贴板文本 + 受控端 Ctrl+V」的兜底思路。
9. **剪贴板图片/HTML/文件**：只同步 `CF_UNICODETEXT`，1 MiB 上限；富格式不在 M4 范围。
10. **16×16 静态检测的误判/漏判**：小面积变化（光标、文本插入符）可能被 16×16 平均掉；本记录
    只证明了「稳定静止 → 5 fps」「一条输入 → 恢复」，没有扫不同内容/不同分辨率。
11. **controller 窗口被遮挡时的呈现**：overlay/最小化期间 controller `fps=0`、`presented` 冻结，
    但 `decoded` 继续增长；这是验收构造的副作用，不是产品缺陷，也未单独验证「遮挡时是否应该
    继续 present」。
12. **长稳**：单次会话 417 s；数小时的切屏/剪贴板/静态切换、内存与句柄增长未验证。
13. **真人物理输入**：热键与恢复用的都是 `SendInput` 产生的真实 Raw Input 报文，没有真人按键/
    移动鼠标；`--test-input` 未参与 M4 验收。

## 结论

**spec §8 M4「多屏切换、剪贴板、静态降档、码率自适应」在本机回环范围内：剪贴板文本双向与静态
降档通过；多屏切换与码率自适应没有端到端证据，不能声称整项通过。**

逐项：

- **剪贴板文本**：`clip` 通道打开后启动 worker（controller 从进程启动到 worker 开始 712 ms，
  低于 2 s 上限）；测试前基线稳定；设置 `agent-to-controller-114316` 与
  `controller-to-agent-114325` 后两个方向的 `clipboard_received` 都有增加，证明 `clip` 双向
  流量到达。controller 最终 `1916 sent / 1917 received / 7 skipped`，agent 最终
  `1919 sent / 1914 received / 3 dropped`。回环共享剪贴板会造成约 5 条/秒的回声，**本次运行
  不能证明「哪一条精确文本由哪一方写入」**；精确文本送达/写入、读失败重试与写失败重试由
  fake clipboard 单测覆盖（两个 worker 镜像）。
- **静态降档**：稳定静止场景下 agent 实际编码 4–5 fps、编码器重建为 `fps=5 / 500000 bps`；
  `static_mode="throttled"`，构造测试期间 `static_throttle_enters=36/exits=35`；controller
  `inbound=0.0 Mbps`（实际 payload 远低于 500 kbps 上限）。一次真实鼠标 Raw Input 后
  `input_applied` +1、`static_throttle_exits` +1，编码器在 0.8 s 内重建为 `fps=60 / 8000000`；
  恢复真实桌面运动后 agent 编码 52–54 fps、controller 呈现 52–54 fps、入向 4.2–5.7 Mbps。
  最终 60/60 的 enter/exit 抖动见上文解释，已列为后续调优项。
- **多屏切换**：本机只有 1 个显示器，未执行真实换源。已验证热键 → ctrl 的发送
  （`display_switches_sent=2`）、越界索引的 `control_ignored=1` 与流不中断；同索引重发在
  本次运行中**没有验证**（当时无 `display_switch_resends` 计数，标题 `1/1` 早于热键）。
  换源本身（WGC swap、编码器重建、IDR）**既没有单元测试也没有端到端执行**；单测只覆盖
  索引选择、合并队列与切屏后的速率重绑。
- **码率自适应**：回环无丢包/RTT，未触发任何降档；`adaptive_steps_down=0`、
  `adaptive_steps_up=0`、`adaptive_bitrate_bps=8000000`。规则由 13 个 lib 测试 + 3 个集成测试
  覆盖，弱网验收明确延后到 M5/TURN。

因此：M4 的**剪贴板文本**与**静态降档**可以按本记录验收；**多屏切换**与**弱网码率自适应**在
补上第二台显示器/真实弱网（或 TURN）之前，不能作为 M4 已整体通过的依据。

## 附：产物与复现

- 验收 helper（均不入库，`.superpowers/` 在 `.gitignore` 里）：
  - `.superpowers/m4-artifacts/win-helper.ps1`：窗口标题、焦点（`AttachThreadInput` +
    `SetForegroundWindow`）、`SendInput` 鼠标/键盘、`WM_CLOSE`、显示器指标。
  - `.superpowers/m4-artifacts/overlay.ps1`：topmost、非激活的纯黑全屏 overlay。
  - `.superpowers/m4-artifacts/flicker.ps1`：2×2、50 ms 翻转的小窗，让 WGC 持续产帧但不改变
    16×16 签名。
  - `.superpowers/m4-artifacts/run1/{signaling,agent,controller}.{out,err}`：本次三个进程的原始
    日志；helper 自身输出在 `.superpowers/m4-artifacts/{overlay,flicker}.{out,err}`。
- 复现要点：
  1. 先构建三个 bin，再按 signaling → agent → controller 的顺序启动；`--target` 用当次 agent
     打印的 9 位 ID，`--password` 两边一致。
  2. 剪贴板测试要先用非文本（`Set-Clipboard -Path <file>`）建立安静基线，再设唯一文本；否则
     回环回声会让计数持续增长。
  3. 静态测试必须盖住所有会变的窗口（本机是 Edge / DSH / 设置等），并保留一个低于 16×16
     量化的微小变化让 WGC 产帧；纯静止桌面会让 WGC 停帧，永远不触发降档。
  4. 恢复测试用 overlay 遮住画面后再聚焦 controller、把光标放到视频矩形内，只注入一次鼠标
     报文；否则 Raw Input 自激会让 `input_applied` 持续增长，无法判断恢复由哪条输入触发。
  5. 关闭 controller 用 `WM_CLOSE`（与用户点 × 等价），随后 agent 会在约 4 s 内报告
     `ControllerGone` 并回到 accept 循环。

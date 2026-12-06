# Reachly M8：低延迟与远端 Windows 快捷键（设计）

- 日期：2026-12-05
- 状态：待评审
- 前置：M7 已交付（`docs/m7-acceptance.md`）
- 影响面：`reachly-controller`、`reachly-capture-win`、`reachly-client`、`reachly-transport`、
  `reachly-input-win`、`reachly-agent`（仅日志口径）、`deploy/reachly/`
- 不改：采集/编码的 GPU 路径、`reachly-session` 的握手与鉴权、`reachly-signaling`、
  线协议（`protocol_version` 保持 1）

## 1. 问题与证据

用户报两件事：**远程控制好卡**（进一步确认是「操作延迟高」），以及**快捷键要能发到远端**
（现在按 `Win`、`Alt+Tab` 这类键，动的是本机）。

### 1.1 从本机日志读到的现场

`%LOCALAPPDATA%\Reachly\logs\controller.log`，最近一次会话 2026-12-05 15:21:44–15:28:43
（383 秒），配置为「流畅」档（30 fps / 3 Mbps）：

| 观测 | 值 |
|---|---|
| 路径 | `relay=true`（全程中继） |
| 实际呈现帧率 | 活动时 **15–19 fps**（目标 30） |
| 停顿 | 3 段各 **25–80 秒**画面完全不动（`fps=0`、`inbound=0.0 Mbps`） |
| 入向丢包 | 本次 0%；更早 14:05–14:25 的会话到过 **10–25%** |
| 控端 RTT | 全程 **unknown** |
| 解码 | `backend=software`，p50 2.1 ms / p95 6.9 ms |
| 累计 | 2095 帧呈现、0 帧丢弃、67 帧被覆盖 |

### 1.2 网络实测

- 本机 → `101.37.215.153`：ping **14 ms**（4/4 回包）。
- 同一地址 `:3479` 发 STUN Binding Request：**Binding Success，22 ms**。
  也就是说 coturn 本来就在兼做 STUN，只是两端从来没配过 `--stun`。
- 客户端与引擎都只传 `--turn`（`reachly-client/src/config.rs` 的 `push_turn` 是唯一出口），
  远端同理。所以跨公网**直连从未被尝试**，中继是唯一路径。

### 1.3 这些数字说明什么

1. **可观测性缺口**：控端拿不到 RTT（统计只读 RTCP `remote-inbound-rtp`，接收侧没有这个
   报告），「慢在哪一段」现在只能猜。没有这个，任何优化都无法验收（AGENTS.md §5）。
2. **路径固定**：没有 STUN 就没有 srflx 候选，P2P 不可能成功；一台便宜的云主机同时承担
   信令、TURN 和带宽，是延迟与丢包的单点。
3. **本地链路有确定性延迟**：控端 `Present(1, 0)` 每帧等垂直同步（最长 16.7 ms）期间不分发
   消息，输入只能等它返回；空闲时 `sleep(1 ms)` 实际按 15.6 ms 定时器粒度醒来；受控端采集
   线程同样用 1 ms park 轮询。三处叠加约 20–30 ms，与网络无关。
4. **帧率只有目标的一半**：15–19 fps 不是丢包造成的（本次 loss=0），需要两端日志对账
   （受控端 `captured/encoded/sent/dropped`）才能区分「采集没帧 / 编码跟不上 / 发送被反压」。
   被控端 `agent.log` 还没拿到，这是本设计唯一保留的证据缺口（§8）。

## 2. 目标

1. **能看见**：控端实时显示直连/中继、RTT、**实测**呈现帧率；1 Hz 日志与退出摘要给出
   「解码+呈现」延迟、输入从采集到转发出去的年龄、不完整帧数。
2. **优先直连**：两端在 ICE 阶段尝试 P2P；能直连就不走中继。直连不可用时行为与今天完全
   一致（回退中继，标题照旧提示降质）。
3. **去掉本地固定延迟**：控端不再因为等垂直同步而压住输入；受控端采集线程按事件唤醒而不是
   按定时器轮询。
4. **Windows 快捷键发到远端**：会话窗口聚焦时，`Win`、`Alt+Tab`、`Ctrl+Shift+Esc`、
   `Win+D` 等系统快捷键作用在远端，本机不再响应；随时可以「交还本机键盘」。
5. **随时能拿回本机键盘**：一个本地组合键与悬浮条开关，把键盘从远端切回本机，再切回去。

## 3. 非目标

- **`Ctrl+Alt+Del`（SAS）**：`SendSAS` 只对服务进程、或带 `uiAccess` 且经 Authenticode
  签名、安装在 `\Program Files\` / `System32\` 的进程生效；`SoftwareSASGeneration` 只是选择
  哪一类可以尝试。Reachly 是 asInvoker、未签名、装在 `%LOCALAPPDATA%` 的用户进程，策略
  改成 3 也不够。这依赖 P1 的服务模型（主 spec §2 已记录），M8 不做；见 `docs/ideas/`。
- 720p 分辨率降档（spec R5）、FEC、拥塞控制重写、自适应策略重做——留到看到 M8 数据之后再定。
- 音频、光标形状/位置流（spec §3.4 仍未实现）、多控端、移动端。
- `Win+L` 的转发：它是 SAS，拦不住；按下会锁**本机**，文档写明。
- 远端登录界面/UAC 安全桌面下的输入（采集与注入都需要交互式桌面）。

## 4. 反目标

- 用「看起来更快」换正确性：丢点击、丢按键、打乱键序、把延迟从一处搬到另一处。
- 为了让指标好看而改测量口径。
- 新增第三方外发流量：STUN 只发给**用户已经配置的中继服务器**，不引入公共 STUN。
- 让快捷键钩子在窗口失焦后仍然吞键（那会抢走整台机器的键盘）。

## 5. 约束

- AGENTS.md 红线：热路径不阻塞、不逐帧刷日志、帧不排队；`unsafe` 只在 `*-win`（controller /
  client / agent 的例外已记录，且 **agent 除 `dpapi.rs` 外不得新增 unsafe**；本次不改 agent 的
  代码，只改它的统计读取方）。
- 线协议不变：新增的键盘事件仍走现有 `Key` 记录（`scancode + extended + down`），
  `protocol_version` 保持 1。
- 热路径改动必须给出前后测量；测量口径写在这里，数据写进 `docs/m8-acceptance.md`。
- 不新增 Rust 依赖（全部用现有 crate 与 Win32）。

## 6. 已选方案

### 6.1 观测：RTT、分阶段延迟、标题（先做）

**RTT 兜底**。`reachly-transport/src/stats.rs` 的 `from_report` 增加第三来源：
选中 `candidate-pair` 的 `current_round_trip_time`（秒，rtc 0.21 已有）。优先级保持
「RTCP 测量 > ICE pair」：前者是端到端，后者是链路层，`rtt_ms` 的语义不变。

**控端 1 Hz 摘要新增字段**（`ControllerStats`）：

| 字段 | 口径 |
|---|---|
| `incomplete` | `VideoReceiver::incomplete_units()`：组装失败丢掉的 AU 数（现在只有内部计数） |
| `recv_to_present_p50/p95_ms` | `AccessUnit.received_at` → `Present` 返回；「解码 + 呈现」的真实延迟 |
| `present_p50/p95_ms` | 单次 `present_nv12_visible` 的耗时 |
| `input_age_p50/p95_ms` | 事件在窗口侧入队的时刻 → 被 `take_input_events` 取走的时刻 |

`input_age` 才是「输入等下一轮循环」的直接证据（改前最坏 16.7 ms，改后目标 ≤1 ms）；
`pump` 到 `pump` 的间隔不作为指标，因为它包含新循环里的阻塞等待，会被定义误导。
每批事件只在入口取一次 `Instant::now()`，不是每事件一次；热路径仍然只有整数累加。

**标题**。把现在分两次改标题（`apply_display_title` / `apply_relay_mode`）合成一个纯函数：

```text
Reachly — 显示器 2/3 — 直连 — 18fps · 48ms
Reachly — 显示器 2/3 — 中继·画质已降低 — 15fps · 120ms
```

- `18fps` 是**上一秒实测呈现帧率**（`presented` 的差值），不是配置档位——本次故障正是
  「配置 30、实际 15–19」，标题必须能暴露它。
- 没有显示器列表时省略该段；RTT 未知时省略 `· 48ms`；直连时明确写「直连」。
- `中继·画质已降低` 保持 M5 spec 的语义与测试锚点（`relay=true` 才出现）。
- 1 Hz 更新，与现有统计 tick 同一个位置，不新增定时器。

### 6.2 直连：从 TURN 派生 STUN

- `reachly-client/src/config.rs` 增加 `stun_urls()`：只从**能回答 STUN 的** TURN 条目派生。
  - 跳过 `turns:` 与 `?transport=tcp` 的条目（端口上没有 UDP 监听的风险）；
  - 缺端口时用 `3478`；
  - 只取第一条合格条目（一个 STUN 足够；多一条不通的就多一次超时等待）；
  - 没有任何合格条目（含 `turn=` 为空）时返回空，行为与今天一致。
- `agent_args` / `controller_args` 各追加 `--stun <url>`（引擎已支持，可重复）。
- 实测：coturn 3479 对 STUN Binding 回 `Binding Success`（§1.2）；realm/密钥不参与 STUN。
- ICE 策略保持 `AllowRelay`：直连失败原样回退中继；`relay` 采样、30 fps 锁、标题后缀都不变。
- 直连成功后 `relay=false`，中继的 30 fps / 8 Mbps 上限不再生效，画质档位按设置走。
- 启动时记一条 `derived stun url from turn`（一次性，不是热路径）。
- 风险：服务器若关闭 STUN，ICE gathering 会多等一次 STUN 事务超时（秒级）才 Complete。
  用现有 `--stun` 超时兜底；破网环境实测后写进验收。

### 6.3 控端：呈现与输入循环

目标是把「输入最多等一帧垂直同步」和「空闲时按 15.6 ms 粒度醒来」同时去掉。

1. **Swapchain**：创建时加 `DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT`，
   `SetMaximumFrameLatency(1)`，`Present(0, 0)`。每次呈现前等一次帧延迟对象句柄（该帧已在
   解码期间显示完，通常立即返回），因此**不引入撕裂，也不再让线程在 `Present` 里睡一整帧**。
2. **等待协议**（区分「有帧要呈现」与「空闲」两种状态，避免在无 `Present` 时误用帧延迟句柄）：
   - **空闲**：`MsgWaitForMultipleObjectsEx(None, 100 ms, QS_ALLINPUT)`。新帧、键盘钩子、
     鼠标 `WM_INPUT` 都通过窗口消息把它叫醒；100 ms 只是检查 `stream_ended` / `stop` 的上限。
   - **有待呈现帧**：先 `take` + 解码，再 `WaitForSingleObject(帧延迟句柄, 100 ms)`，
     然后 `Present(0, 0)`。超时就照常呈现并计入 `present_timeouts`。
   - **叫醒源**：`LatestSlot::store` 在存帧后 `PostMessageW(hwnd, WM_APP_FRAME_READY)`；
     `KeyHook` 在入队键事件后 `PostMessageW(hwnd, WM_APP_KEY_READY)`（同一批次只投一次，
     用 `AtomicBool wake_pending` 去重）。两个消息的处理都是「什么都不做」，只用来唤醒等待。
3. **降级**：waitable 对象创建失败（旧驱动/远程会话 GPU）时保持今天的 `Present(1, 0)` +
   短睡，日志一次 `swapchain waitable unavailable; falling back to vsync present`，并计入摘要。
4. 输入路径本身不变：仍然在 `pump` 后立刻 `on_input`，只是循环不再被 `Present` 卡住，
   且 `WaitForSingleObject` / `MsgWaitForMultipleObjectsEx` 会被 `WM_INPUT` 立即打断。

### 6.4 受控端：采集唤醒

- `reachly-capture-win/src/channel.rs` 的 `LatestSender/LatestReceiver` 增加 `Condvar`：
  `send` 后 `notify_one`，新增 `LatestReceiver::wait_timeout(d)`。
- 编码循环不再 `thread::park_timeout(1 ms)`：先 `try_recv`，没有帧再
  `wait_timeout(50 ms)`。有帧时立即返回；50 ms 是检查 `stop` 与显示重建的上限。
- 为保持 `FrameSource` 的测试替身简单：trait 增加默认空实现的 `wait_frame(&mut self, timeout)`，
  `CaptureSource` 实现为等 `Condvar`，`AgentPipeline::stop` 通过 `close + notify_all` 唤醒。
- 逐项确认：`next_frame` 每次仍会做重建检查；空闲等待 50 ms 不改变重建语义（分辨率变化本身
  会伴随帧或 item 关闭）。断帧期间 `signature` 采样与静态降档策略不受影响。

### 6.5 远端 Windows 快捷键

**所有权**：键盘事件在会话窗口聚焦时由新的低级键盘钩子独占，鼠标仍走现有 Raw Input。

```text
Render window thread            Keyhook thread
  pump ──► take_input_events      WH_KEYBOARD_LL callback
            ▲   │                     │ classify(focused, mode, key, modifiers)
            │   └─► hook queue ◄──────┘ enqueue InputEvent / LocalAction
            │        (Mutex<VecDeque>)   PostMessage(WM_APP_KEY_READY)
            └── on_input ──► InputForwarder ──► ctrl
```

- 新模块 `reachly-input-win/src/keyhook.rs`：
  - `KeyHook::start(hwnd) -> Result<KeyHook, InputError>`：起专用线程，装 `WH_KEYBOARD_LL`，
    该线程自己跑 `GetMessage` 循环；回调里只做「判断 + 入队 + 返回」，绝不阻塞。
  - `Arc<KeyHookShared>`：事件队列（`Mutex<VecDeque<InputEvent>>`）、本地动作队列
    （`VecDeque<LocalAction>`）、`AtomicU64 dropped`、`AtomicU8 mode`（远端键盘 / 本机键盘）、
    `wake_pending`。
  - 纯函数 `classify(&KeyEvent, modifiers, foreground, mode) -> Route`
    （`Forward` / `Local(LocalAction)` / `PassThrough`），单测覆盖全部表项，不碰 Win32。
- **焦点判定**：钩子里直接比 `GetForegroundWindow() == session hwnd`，不依赖
  `WM_SETFOCUS` 消息（窗口刚创建、或窗口线程正在解码时，消息可能还没到；用消息标志会在
  「刚连上还没点过窗口」时失效，也会在失焦后短暂误吞别的程序的键）。悬浮条是
  `WS_EX_NOACTIVATE`，点它不会改变前台窗口。
- **修饰键状态**：由钩子自己的事件流维护 Ctrl/Alt/Shift 的按下/抬起（focus 或模式切换时
  清零），不用 `GetAsyncKeyState`——本功能的全部前提就是这些键没有被系统正常处理。切换时
  用 `GetAsyncKeyState` 做一次对账，防止漏事件导致状态卡住。
- **接线**：
  - 窗口创建后启动 hook；hook 成功 → 改注册**只含鼠标**的 Raw Input（新增
    `RawInputCapture::register_mouse`）；hook 失败 → 保留现有键盘 Raw Input，记录一次错误，
    功能降级为「系统键发不过去」。
  - `Window::take_input_events` 合并顺序固定为：**钩子队列 → Raw Input 批次（其末尾可能是
    `ReleaseAll`）**。这样焦点丢失时排队的 `ReleaseAll` 永远在最后，不会出现「先 release 再
    key-down」导致的粘键。
  - 本地动作由管线循环在 `pump` 后统一取走（沿用 `take_display_hotkeys` 的位置），不跨线程
    调用 `toggle_fullscreen` 这类窗口操作。
- **热键归属**：hook 生效期间键盘不再走 Raw Input，窗口过程里现有的 `hotkey_for` /
  `HotkeyFilter`（`Ctrl+Alt+1..9`）在这条路径上**不参与**——`classify` 必须覆盖它并产出同样
  的 `SelectDisplay` 结果。两套过滤不同时活着，避免同一个按键被判定两次。

**键位表**（模式=远端键盘，窗口聚焦）：

| 输入 | 行为 |
|---|---|
| 任何普通键 / 组合键 | 转发远端（吞掉本机） |
| `LWin` / `RWin`（单独或与任意键） | 转发远端（本机开始菜单不再弹出） |
| `Alt+Tab` / `Shift+Alt+Tab` | 转发远端（本机不切窗口） |
| `Alt+Esc`、`Alt+F4` | 转发远端 |
| `Ctrl+Esc`、`Ctrl+Shift+Esc` | 转发远端 |
| `F11` | **本地**：切换全屏 |
| `Ctrl+Alt+1..9` | **本地**：切换显示器（M4 行为不变） |
| `Ctrl+Alt+Shift+L` | **本地**：切换键盘模式 |
| `Ctrl+Alt+Del` | 拦不住（SAS）：本机安全界面，文档写明（§3） |
| `Win+L` | 拦不住（SAS）：**会锁本机**，文档写明（§3） |

**本机键盘模式**：只吞 `Ctrl+Alt+Shift+L`，其余全部放行、不转发。悬浮条上的模式指示同步。
切换时写一条 `info!`。

**释放规则**：

- 远端 → 本机：钩子先向队列追加一条 `ReleaseAll`，再切模式（远端不会留按下的键）。
- 检测到前台不再是我们：追加 `ReleaseAll`，本次会话进入放行状态，直到再次聚焦。
- 会话结束仍走现有的最终 `ReleaseAll`（M6 行为不变）。

**已知取舍**：会话窗口聚焦时 `Alt+Tab` 不再切本机窗口——这是本功能的目的；要切本机就用
`Ctrl+Alt+Shift+L` 交还键盘。

### 6.6 悬浮条

`reachly-controller/src/overlay.rs` 在现有「全屏」按钮旁加一个模式开关：

```text
[ 全屏 ]  [ 键盘：远端 ▾ ]
```

- 按钮文字即状态：`键盘：远端` / `键盘：本机`，点击与 `Ctrl+Alt+Shift+L` 等价。
- 点击仍不转发指针事件（M7 行为保持）；悬浮条的显隐规则不变。

### 6.7 `Ctrl+Alt+Del` 为什么不在 M8

`SendSAS` 的调用者必须是服务进程，或 manifest 带 `uiAccess=true` 且经 Authenticode 签名、
安装在 `\Program Files\` / `System32\` 的进程；`SoftwareSASGeneration` 只决定哪一类可以尝试
（1=服务，2=UIAccess 应用，3=两者）。Reachly 的 agent 是 asInvoker、未签名、装在
`%LOCALAPPDATA%` 的用户进程，把策略改成 3 也不会成功；而且 `SendSAS` 返回 `VOID`，调用方
拿不到失败原因，只能靠预检猜测。

结论：**M8 不做**，写进 `docs/ideas/`，等 P1 的服务/签名模型。常用的替代路径已经可用：
`Ctrl+Shift+Esc`（任务管理器）、`Win`、`Alt+F4` 都能转发到远端。

## 7. 被否方案

| 方案 | 为什么不做 |
|---|---|
| 只调画质/码率 | 用户已经在最低档（3 Mbps）仍然卡；治标，且掩盖真实瓶颈 |
| 换传输 / 加 FEC / 重写拥塞控制 | 证据不足，成本远超 M8；先有 M8 的数字再谈 |
| 中继默认降到 2 Mbps + 720p（原 C 档） | 需要重做编码器重建与切屏路径；等 M8 数据确认网络是主因再上 |
| 只做快捷键面板 | 用户明确要「按快捷键」，面板不解决 `Win` / `Alt+Tab` |
| 全局钩子不判焦点 | 会抢走整台机器的键盘，反目标 |
| 用消息标志代替前台窗口判断 | 窗口刚创建或窗口线程忙时标志是旧值，会漏吞或误吞 |
| 在 M8 里发 `Ctrl+Alt+Del` | 需要服务/uIAccess 签名进程，当前进程模型做不到（§6.7） |
| 把光标画进采集画面 | spec §3.4 已论证会破坏静态检测与码率；应做的是光标流，不在 M8 |

## 8. 未决问题（需要人拍板 / 需要证据）

1. **被控端 `agent.log`**：还没拿到。它决定 6.4 之后是否还要动发送端（`samples_dropped`
   高 = 网络反压；`encoded` 低 = 采集/编码）。没有它，M8 只动控端与路径；有了它可能追加一项。
2. ~~标题里的统计~~：**已定 2026-12-05，放标题**（§6.1）。
3. ~~`F11` 全屏~~：**已定 2026-12-05，做**（§6.5）。

## 9. 验收与测量

**仪器**（前后都要有数）：

| 指标 | 位置 | 改前 | 改后（2026-12-05 实测） |
|---|---|---|---|
| `input_age` p95 | 标题/摘要 | 旧口径下不可测（≈0） | 结构上 ≤1 ms 的等待，但**本机没有真实样本**（见下） |
| `recv_to_present` p95 | 摘要 | 10.24 ms | 6.88 ms（同一脚本两次运行；p50 3.64 → 3.40） |
| `present` p95 | 摘要 | 0.52 ms | 0.50 ms |
| 实测 fps（同一段操作） | 标题/摘要 | 43.96 | 44.39 |
| `rtt` | 标题/摘要 | unknown | 有数值（loopback 0.7 ms） |
| `relay` | 标题 | true | 视网络：能直连则 false |

**测量结果与目标的偏差（2026-12-05 修订）**：`recv_to_present` 只降了约 3.4 ms，不是表里的
15–25 ms。原因是呈现侧的等待并没有消失，而是**从 `Present` 里搬到了它前面**：帧延迟句柄仍然要
等上一帧显示完，解码+显示的固有节奏不变；本项改动买到的是**窗口线程在等待期间可以抽消息**，
也就是输入的响应性，而不是视频本身的延迟。`input_age` 的收益因此**只是结构性的**：本机
loopback 无法把控制器窗口拿到前台（前台被系统窗口占着，`SetForegroundWindow`/`AttachThreadInput`
都被拒），控制器摘要始终是 `input sent: 0`，没有真实样本。两项 `perf` 提交的正文也没有附数据
（见 `docs/m8-acceptance.md` §2 的说明）。真实的 `input_age` 与跨公网数据要由用户交互式会话补，
未拿到之前不要把 ≤1 ms 当成已验证的事实。

**步骤**：

1. 单机 loopback（同机 agent + controller，本地 signaling + `--url ws://127.0.0.1`）：采改前
   基线；改后同脚本重跑。这一段把网络排除，只看 6.3/6.4。
2. 跨公网中继：用户两台机器各跑一次，抓两端日志，记录 RTT/丢包/fps/标题。
3. 跨公网直连：确认标题出现「直连」、`relay=false`；若打不通，记录候选类型并确认回退中继正常。
4. 快捷键手工清单：`Win`、`Win+D`、`Alt+Tab`、`Ctrl+Shift+Esc`、`Alt+F4`、`F11`、
   `Ctrl+Alt+1..9`、`Ctrl+Alt+Shift+L`（往返切换，含按住键时切换）。
5. 0 fps 长段复现：开启「被控时关闭屏幕」，本机 loopback 观察采集是否停帧（怀疑与 §1.1 的
   停顿有关）。确认后单独立项，不塞进 M8。
6. 交互式会话补 `input_age`：在用户自己的桌面跑一次连接，读标题 fps/RTT 与
   `controller.log` 的 `input_age_p50_ms/p95_ms`；这是唯一能把输入延迟从「结构上更好」变成
   「测出来更好」的一步。

**门禁**：`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、
`cargo test --workspace` 全绿；`classify` 全表、RTT 兜底、标题格式、采集唤醒、STUN 派生都有单测。

## 10. 同步清单

- `docs/superpowers/specs/2026-12-04-reachly-remote-desktop-design.md`
  - §3.5 传输：补「STUN 由 TURN 地址派生」与直连时不受中继上限约束。
  - §3.7 输入：补「键盘钩子独占 + 交还本机键盘」与 SAS 的限制说明。
  - §6 错误处理：钩子安装失败的回退。
  - §7 性能目标：补 M8 的测量口径（`input_age` / `recv_to_present`）。
- `deploy/reachly/README.md`：coturn 兼做 STUN 的说明（客户端不用改配置）。
- `docs/m8-acceptance.md`：本设计 §9 的证据。
- `docs/ideas/README.md`：`Ctrl+Alt+Del`（SAS）等 P1 服务/签名模型；光标流。
- `AGENTS.md` §2：`input-win` 新增 `keyhook` 的职责一句话。

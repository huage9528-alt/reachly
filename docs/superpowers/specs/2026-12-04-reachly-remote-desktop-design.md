# Reachly：Windows 跨公网远程桌面 — 设计文档

- 日期：2026-12-04
- 状态：待用户评审
- 作者：lead（与用户共同确定）
- 范围：首期 MVP（P0），Windows 双端，自用

---

## 1. 背景与目标

用户需要一套自用的、跨公网的 Windows 远程桌面软件，性能优先（"流畅"是首要诉求），不依赖商业授权。已确认的核心约束：

| 约束 | 结论 |
|---|---|
| 控制场景 | 电脑控电脑的远程桌面 |
| 网络环境 | 跨公网任意两台电脑（存在 NAT / CGNAT） |
| 平台 | 首期仅 Windows 双端 |
| 用途 | 自用 / 小团队内部使用，非对外商业产品 |
| 功能期望 | 多显示器、剪贴板、文件传输、无人值守、UAC/锁屏可控（音频不要） |
| 服务器 | 可自购 VPS（信令 + 中继） |
| 性能诉求 | 流畅、低延迟 |

**路线选择**：自研核心链路，但首期砍出最小可用集（MVP），不追求一次性做齐全部功能。商业成品（Parsec / RDP / RustDesk 自建）作为对照基线，不作为交付物。

### 目标（成功标准）

1. 两台 Windows 机器在公网环境（家庭宽带 ↔ 公司网络）能建立连接：优先 P2P 打洞，失败时自动回退 TURN 中继。
2. 1080p60 画面传输，局域网端到端延迟 p95 < 100ms，跨省 P2P p95 < 150ms，中继 p95 < 250ms。
3. 能远程完成日常操作：点击、拖动、滚轮、键盘输入、多显示器切换、剪贴板文字双向同步。
4. 网络劣化时自动降级而非卡死；网络恢复后自动回升，不出现延迟累积。
5. 连续运行 8 小时不断线，RSS 无持续增长。

### 非目标（明确不做）

- 音频传输
- macOS / Linux / 移动端客户端
- 多租户 SaaS、计费、账号体系
- 会话录像与审计
- 文件传输、无人值守服务态、UAC/锁屏控制（均为 P1，二期）
- 全屏独占游戏场景的稳定捕获（二期考虑 DXGI DD 回退）

---

## 2. 架构总览

```
┌── 控端 controller (Windows GUI) ──┐         ┌── 受控端 agent (Windows) ──┐
│ D3D11 渲染 ← MF 解码 ← SRTP        │         │ WGC 采集 → 硬编 H.264 → SRTP │
│ 键鼠捕获 → DataChannel             │  P2P    │ 输入注入 (SendInput)         │
│ 剪贴板 → DataChannel               │◄──────► │ 剪贴板                      │
└──────────────┬─────────────────────┘  打洞   └──────────────┬──────────────┘
               │ ICE / Candidate                                │
        ┌──────▼────────────── VPS ──────────────┐              │
        │ signaling (axum + WebSocket)            │◄─────────────┘
        │ coturn (TURN 中继，打洞失败时兜底)       │
        └────────────────────────────────────────┘
```

- 信令服务只做「牵线」：注册、寻址、转发 SDP 与 ICE candidate、下发 TURN 凭据。**媒体流永不过信令服务。**
- 中继使用现成的 coturn，不自研 relay。
- 音视频不经过应用层自定义协议，走 WebRTC（ICE + DTLS + SRTP + DataChannel）。

### 受控端进程模型（P1 才落地，但架构现在预留）

| 进程 | 权限 | 职责 |
|---|---|---|
| `agent-service` | SYSTEM 服务 | 开机自启、鉴权、枚举会话、拉起 session helper |
| `agent-session` | 用户态，每会话一个 | 屏幕采集、编码、输入注入、剪贴板 |

必须分离的原因：**屏幕采集只能在交互式会话内完成**（服务态拿不到桌面图像），而**锁屏/UAC 安全桌面的输入注入需要 SYSTEM 权限**。二者天然不在同一进程。

MVP 阶段只实现 `agent-session` 的等效功能（用户手动启动的单进程），但协议、鉴权、连接流程按服务态设计，P1 补齐时不需要重写协议层。

### M6 客户端进程模型

M6 起对最终用户只发一个 `Reachly.exe`，同一个文件按 argv 分三种角色（设计细节见 M6 spec）：

| argv | 进程 | 职责 |
|---|---|---|
| 无参数 | 外壳（Win32 窗口，`windows` 子系统） | 配置、设备身份显示、设置、引擎监督；**不联网** |
| `--engine agent` | 隐藏子进程 | 受控端引擎，沿用 m2–m5 的采集/编码/传输/注入管线 |
| `--engine controller` | 隐藏子进程（自己开视频窗口） | 控端引擎，沿用 m3–m5 的解码/渲染/输入管线 |

- 外壳与引擎之间只有一条**本机行协议**：外壳往引擎 stdin 写 `stop`、`password <8 位数字>`（仅控端）；引擎往 stdout 写 `evt ...`。其余 stdout 行一律丢弃，引擎日志走 stderr，由外壳转写进 `agent.log` / `controller.log`。
- 外壳总是带 `--events` 拉起引擎，引擎因此进入被监督模式：stdin 读到 `stop` 或 **EOF**（外壳被强杀）就优雅退出，`release_all` 照常执行。
- 仍然是**没有服务、没有无人值守**：两个引擎都是前台用户的普通进程，P1 的服务态架构不受影响。
- 引擎是同一个 exe 的子进程，所以「进程隔离」保留：一个引擎崩了不影响外壳与另一个角色；独立 CLI 的 `reachly-agent.exe` / `reachly-controller.exe` 也继续保留，m0–m5 的验收命令照旧可复现。

### M7 体验与隐私增强（不改进程模型）

M7 在 M6 的三角色上增加四项能力，**没有新增进程、没有改线协议**：

- **被控时关闭屏幕**由外壳负责：`reachly-capture-win::power` 发 `SC_MONITORPOWER`，`reachly-client::screen` 在 50 ms tick 里根据输入再次关闭，并注册逃生热键 `Ctrl+Alt+Shift+F12`；热键注册失败就不关屏。这是显示器睡眠，不是虚拟显示器黑屏（本版本不带驱动）。
- **固定密码**由 `reachly-agent::password` 用 DPAPI 存 `%LOCALAPPDATA%\Reachly\password.key`；外壳只在 agent argv 里传路径，密码不进 `config.ini`/argv/日志。固定密码仍由受控端校验；认证被拒后 `SessionConfig.rejection_delay` 让受控端冷却 2 秒再接下一个连接。
- **开机自启**仍是 `HKCU\...\Run`，外壳启动时对账 `config.ini` 与 Run 值，主界面与设置各有一个开关。
- **控端悬浮条 + 全屏**在 `reachly-controller::overlay` / `window`：一个颜色键透明的 owned popup，点击切换无边框全屏；指针在按钮上时 `take_input_events` 丢弃指针事件。

### 技术选型

| 层 | 选择 | 备选 / 理由 |
|---|---|---|
| 语言 | Rust（stable，MSRV 随最新 stable） | 性能接近 C++，内存安全，`windows` crate 绑定完整，单人开发效率高 |
| 采集 | Windows.Graphics.Capture（WGC） | Win10 1903+ 通用；可按显示器/窗口捕获 |
| 编码 | Media Foundation H.264 MFT（硬编优先） | 零额外 SDK 依赖；备选 NVENC 直连（后期为极限延迟） |
| 传输 | `webrtc-rs`（ICE/DTLS/SRTP/DataChannel） | 备选：`str0m`（更轻，但需自行实现带宽估计）；极坏情况换 Go Pion sidecar |
| 中继 | coturn | 成熟、可直接部署 |
| 信令 | `axum` + WebSocket + TLS | 单二进制部署 |
| 渲染 | D3D11 + Media Foundation 解码到纹理 | 零拷贝路径 |
| GUI | 原生窗口 + 独立 swapchain | 4K 画面不走 UI 框架绘制路径 |

选择 WebRTC 而非自研 UDP 的理由：ICE 打洞、TURN 中继、DTLS/SRTP 加密、NACK 重传、拥塞反馈均为现成能力。自研这部分会让 MVP 工期增加 1–2 个月，且弱网表现大概率不如成熟实现。

---

## 3. 组件设计

### 3.1 项目结构（Cargo workspace）

```
reachly/
├─ Cargo.toml                 # workspace
├─ crates/
│  ├─ reachly-protocol/       # 共享消息定义（prost/protobuf）+ 版本协商
│  ├─ reachly-capture-win/    # WGC 采集、帧池、显示器枚举
│  ├─ reachly-encode-win/     # MF H.264 编码器封装 + 能力探测
│  ├─ reachly-decode-win/     # MF H.264 解码器封装
│  ├─ reachly-input-win/      # SendInput 注入、键鼠捕获（控端）
│  ├─ reachly-transport/      # WebRTC 封装，trait 化
│  ├─ reachly-signaling/      # 信令客户端
│  ├─ reachly-session/        # 鉴权 + SDP 协商的状态机与异步门面
│  ├─ reachly-agent/          # 受控端 bin
│  ├─ reachly-controller/     # 控端 bin
│  ├─ reachly-client/         # M6 客户端：单 exe 三角色（Win32 外壳 + `--engine agent|controller` 子进程）
│  ├─ reachly-engine-events/  # 外壳↔引擎 `evt` 行协议的唯一定义（零依赖、纯字符串编解码）
│  └─ reachly-signaling-server/  # 部署 VPS 的信令服务 bin
├─ docs/superpowers/specs/
└─ scripts/
```

crate 边界即接口边界：`capture`、`encode`、`transport` 各自暴露窄接口 + 薄封装，可单独替换与测试。

依赖方向（按各 crate 的 `Cargo.toml` 逐条核对，与 AGENTS.md §2 一致；**AGENTS.md §2 是唯一权威表**，本块只是摘录）：

```
reachly-controller ──► protocol, decode-win, input-win, transport, session, engine-events
reachly-agent      ──► capture-win, encode-win, input-win, transport, session, protocol, engine-events
reachly-client     ──► agent, controller, engine-events, protocol, capture-win
reachly-engine-events ──► （不依赖任何其他 reachly-* crate；纯字符串编解码）
reachly-session    ──► transport, signaling, protocol
reachly-transport  ──► （不依赖任何其他 reachly-* crate；不得依赖 capture/encode/decode/input）
reachly-*-win      ──► windows crates（只有 input-win 还依赖 protocol）
reachly-signaling  ──► protocol
reachly-signaling-server ──► protocol
```

两个 bin 只做装配：信令实现细节由 `reachly-session` 持有，画面路径 crate 不依赖会话层，服务端只依赖
`protocol`，因此服务端可在没有 Windows 依赖的机器上单独编译。

M7 不新增 crate、不新增依赖边：关屏原语在 `reachly-capture-win::power`，策略与热键在
`reachly-client::screen`，固定密码存储在 `reachly-agent::password`（复用 `identity` 的 DPAPI 原语），
悬浮条与全屏在 `reachly-controller::overlay` / `window`。各 bin 的依赖方向与上表一致。

### 3.2 采集（`reachly-capture-win`）

- 通过 `IGraphicsCaptureItemInterop::CreateForMonitor(HMONITOR, IID_PPV_ARGS(&item))` 为单个显示器创建捕获项；`Direct3D11CaptureFramePool::CreateFreeThreaded`（B8G8R8A8），池容量 2。
- 每帧 `CopyResource` 到自持纹理，避免 frame pool 回收后纹理失效。
- `IsCursorCaptureEnabled = false`：光标不烘焙进画面（见 3.4）。
- Win11 22H2+ 通过 `IsBorderRequired = false` 去掉捕获边框；不可用时忽略（无功能影响）。
- 产出接口：`fn next_frame(&mut self) -> Option<Frame>`，`Frame` 携带纹理引用 + `QPC` 采集时间戳。
- 显示器切换 / 分辨率变化：监听 `GraphicsCaptureItem::Closed` 与池尺寸变化，重建整条管线并发送关键帧请求。

### 3.3 编码（`reachly-encode-win`）

- 用 `MFTEnumEx` 枚举 `MFVideoFormat_H264` 且置位 `MF_SA_D3D11_AWARE` 的 MFT，优先硬件。
- 输入格式 NV12：GPU shader 完成缩放 + ARGB→NV12 转换，**不读回 CPU**。
- 关键参数：
  - `MF_MT_LOW_LATENCY = 1`，`CODECAPI_AVEncCommonLowLatency = 1`
  - 码率控制 CBR：`CODECAPI_AVEncCommonRateControlMode = eAVEncCommonRateControlMode_CBR` + `CODECAPI_AVEncCommonMeanBitRate`
  - 无 B 帧：`CODECAPI_AVEncMPVDefaultBPictureCount = 0`
  - GOP：`CODECAPI_AVEncMPVGOPSize = 120`（2 秒 @60fps）
- 能力探测：MFT 不接受上述参数时降级到稳态参数；仍失败则回退软件编码（x264），并向控端上报一次"已降级"事件。
- **M2 不做软件编码回退**：只接受 D3D11-aware 的 H.264 MFT；找不到时记录一条致命日志并结束会话（软件 MFT 需要每帧 GPU→CPU 回读，违反红线 1）。软件编码（x264）随 P1 的降级策略重新评估，落地前不得声称支持。
- 输出为 Annex-B，直接交给 `webrtc-rs` 的 `TrackLocalStaticSample` + `H264Payloader`（其已处理 RTP 打包与分片），无需自写 RTP 打包。

### 3.4 光标处理

画面中不含光标。控端通过 `ctrl` 通道以约 30Hz 接收远端光标归一化坐标 + 光标形状摘要（形状按 hash 缓存，仅在变化时下发位图），在控端本地叠加绘制。

理由：光标烘焙进画面会导致每一帧都"有变化"，静态检测失效、码率浪费，且光标移动会触发全画面重编码。

### 3.5 传输（`reachly-transport`）

- 一条 `RTCPeerConnection`，多条 DataChannel：

| Channel | 语义 | 用途 |
|---|---|---|
| `ctrl` | ordered + reliable | 键鼠事件（M3）、光标、心跳、会话控制、关键帧请求 |
| `clip` | ordered + reliable | 剪贴板文本（≤1MB/条） |
| `stat` | unordered + unreliable | 接收端统计反馈、码率调节 |

- `ctrl` 由**受控端**（SDP offerer）在 `create_offer` 之前创建，控端在 `on_data_channel` 里按
  label 收下；控端不从自己的方向创建它（M3 裁定 R1：SCTP 由 offerer 的 `m=application` 协商，
  answerer 在连接后创建可能没有关联）。通道规则是**按角色收口**的：agent（offerer）已经自己
  建了 `ctrl`，对端在 `on_data_channel` 里再开的同名通道一律记录一次并关闭；controller
  （answerer）只安装**第一条** `ctrl`，后来的同名通道既不替换接收端，也不再广播
  `CtrlOpened`。
- `ctrl` 的**每条消息恰好是一条定长记录**（小端；一条事件一条消息，不打包、不拼接）。
  记录长度由 kind 决定：kind 1–5 为键鼠（`Move` 5、`Button` 3、`Wheel` 4、`Key` 5、
  `ReleaseAll` 1 字节）；kind 6–8 为 M4 会话控制（`SelectDisplay{index}` 2、
  `RequestKeyframe` 1、`DisplayList{active,count}` 3 字节），见 `reachly-protocol::input`。
  键鼠与控制记录共用 `ctrl`，由 `InputEvent::is_control()` 分流。这些记录是 ctrl DataChannel
  的载荷，**不是信令消息**，因此不进入 §4.3，`protocol_version` 保持 1。
- `SelectDisplay{index}` 是 controller → agent 的切屏请求。controller 只在窗口聚焦时响应
  `Ctrl+Alt+1..9`（只认物理主键盘行 `1..9`，scancode `0x02..=0x0A`，不认小键盘），经独立的
  有界 writer 直接写 `ctrl`，绕过 `InputForwarder` 的合并/丢帧/限速，并单独计
  `display_switches_sent`。agent 对越界索引丢弃并计 `control_records_ignored`，绝不钳制到别的
  显示器；索引与当前显示器相同时只重发 `DisplayList`、不重启采集。真正切屏时先在编码线程启动
  新采集源，成功后才丢弃旧源（失败保留当前流），converter/encoder 按新设备与尺寸重建，新建的
  H.264 流天然以 IDR 开始。agent 在 ctrl 打开、切屏成功与重连后下发
  `DisplayList{active,count}`；controller 用它把窗口标题设为 `Reachly — 显示器 {active+1}/{count}`
  （不传显示器名）。快速连按的请求在 agent 侧合并为「第一条 + 最新一条」，覆盖次数计
  `display_switch_coalesced`。
- `RequestKeyframe` 在 M4 是 **inert**：`reachly-encode-win` 没有 forced-IDR API，agent 只计数
  （`control_records_ignored`）并忽略，不伪造关键帧、不重建编码器（Ruling R7）。真实 IDR 只在
  切屏/编码器重建时天然产生；等编码器暴露 forced-IDR 后才会真正响应。
- `clip` 通道同样按角色收口：agent（offerer）在 `create_offer` 之前创建，controller
  （answerer）在 `on_data_channel` 里按 label `"clip"` 收下；label 字面量只钉在
  `reachly-transport`（它有意不依赖 protocol）。两个方向都可收发。一条消息就是一段 UTF-8
  剪贴板文本，上限 1 MiB；因为 SCTP 默认 max-message-size 是 64 KiB，transport 自己分片：
  每片 7 字节帧头（version=1、fragment_index、fragment_count、u32 LE total_len）+ 至多
  32 KiB 载荷，最多 32 片。接收端严格校验分片数/总长，任何不一致只丢当前消息并计
  `dropped_fragments`；2 s 无进展的半条消息计 `dropped_messages`。发送端按整条消息排队
  （容量 8），分片不与另一条消息交错。文本只同步 `CF_UNICODETEXT`，空/非文本内容 ack 后跳过。
- 媒体轨道：单条 H.264 视频轨。
- 接口 trait 化（`Transport`），使 `webrtc-rs` 可被整体替换而不影响上层业务逻辑。
- 会话层 `reachly-session` 位于 `transport` 之上：它完成注册、HMAC 挑战应答、SDP 交换与连接状态
  编排，依赖方向为 `reachly-session → transport, signaling, protocol`；`transport` 不反向依赖会话
  层，也不认识 capture/encode/decode/input。
- M2 只使用一条视频轨；M3 落地 `ctrl`；M4 落地 `clip`。`stat` 仍未实现：M4 的码率自适应直接读
  RTCP 统计，不经过 `stat` 通道。会话层的门面把 offer / answer 的方向差异收敛在 `MediaBackend`
  后面（见 §4.1）。

### 3.6 控端渲染（`reachly-controller`）

- WebRTC 收 RTP → jitter buffer（依赖 `webrtc-rs` 的 nack 拦截器做丢包重传）→ H.264 → MF 解码 MFT（硬解优先）→ NV12 纹理 → D3D11 shader 转 RGB 并绘制到独立 swapchain 窗口。
- 渲染帧率与显示器刷新率对齐（VSync），画面比例保持，不做拉伸变形。

### 3.7 输入（`reachly-input-win`）

- 控端：仅在画面窗口获得焦点时捕获键鼠（Raw Input），发送归一化坐标（0.0–1.0），使分辨率变化与
  DPI 缩放下依然正确。
  - Raw Input **不**注册 `RIDEV_INPUTSINK`；窗口失焦后系统不再投递 `WM_INPUT`，`InputBuffer`
    在第一次 `WM_KILLFOCUS` 时**立刻**入队恰好一条 `ReleaseAll`（不是等到下一次 take）；失焦与
    重新获得焦点发生在同一帧时，新事件因此排在 release 之后。失焦期间不转发任何事件。
  - 窗口关闭、远端流结束与会话结束时，bin 会**尝试**补发一条 `ReleaseAll`：writer join 与这次
    发送都受 1 s 上限约束，peer 停止排空 SCTP 时先关闭媒体连接再重试 join。因此它是
    **best-effort**，不保证写到线上；真正保证不残留按键的是受控端在 ctrl 通道关闭/停止时自己
    `release_all()`（计划裁定 R3）。
  - 鼠标移动在控端按「最新值生效」合并（同一批里只保留最后一条 Move），按钮/滚轮/按键保序不合并。
    有界队列满时的真实策略：Move 直接丢弃并计数（队列没有容量时连编码都跳过）；非 Move 事件先转入
    容量 64 的有界 backlog，backlog 满、或已有 `ReleaseAll` 挂起时又有新事件到达，则丢弃并计数
    （后者若重试会排到 release 前面，破坏顺序）。`ReleaseAll` 永不丢：队列满时挂起，一有空间就
    优先重发。
  - 指针坐标按渲染器**实际显示视频的矩形**（letterbox/pillarbox 后的 viewport）映射：
    `round((px - vx) * 65535 / (vw - 1))`，`(px, py)` 落在矩形外（含黑边）一律拒绝；按键/滚轮沿用
    上一次已知光标位置，位置在矩形外时整包丢弃。第一帧呈现之前没有 viewport，所有指针事件都不
    转发（键盘不受影响）。窗口比例与视频比例不一致时，这避免了等比错位和「点黑边 = 点画面边缘」。
- 受控端：`SendInput` + `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` 注入绝对坐标。
  - 归一化坐标是 `u16`（0..=65535）：控端按上面的视频矩形映射，受控端原样交给 Win32，不做第二套
    缩放，因此分辨率/DPI 变化不影响正确性。
  - 映射范围是**受控端整个虚拟桌面**（含负坐标原点与多显示器）；M3 只保证这一级，逐显示器/
    跨屏比例差异留待后续（见验收记录的「未覆盖」）。
- 键盘：**发送 scancode 而非虚拟键码**（跨键盘布局更可靠）。
  - `SendInput` 用 `KEYEVENTF_SCANCODE` 且 `wVk=0`，扩展键（方向键、Insert/Delete、小键盘等）
    带 `KEYEVENTF_EXTENDEDKEY`；字符由受控端系统按当前布局从扫描码翻译。
- 限速与容错：受控端输入桥接是独立的 tokio 任务，token bucket 默认上限 1000 events/s
  （容量 1 秒额度）；超限事件丢弃并计数，`ReleaseAll` 与非法记录不消耗额度，且 `ReleaseAll`
  永不丢。非法记录每条都计数，但**只记录第一条**（避免恶意对端刷日志）；`ReleaseAll` 的应用
  永远不受限，其日志同样只记录状态变化。`SendInput` 失败（UIPI、安全桌面等）结束本会话的输入
  桥接并 `warn!`，视频继续，不 panic、不影响下一个会话。
- 版本混用：agent 对没有 ctrl 的 M2 控端等 10 s 后继续只发视频；controller 对没有 ctrl 的 M2
  agent 等 5 s 后 `warn!` 一次并降级为仅视频（不退出、不接受输入）。`--test-input` 在没有 ctrl
  时被忽略（只警告一次）。
- 中文等 IME 输入：MVP 走"剪贴板粘贴兜底"（控端文字 → 剪贴板同步 → 受控端 Ctrl+V），不做 IME
  代理。此为已知限制，写入界面提示。

> M3 验收（`docs/m3-acceptance.md`）用 `reachly-controller --test-input` 作为**仅验收用**的钩子：
> ctrl 通道打开后把固定 7 条输入记录逐条喂给真实 `InputForwarder`，不经过 Raw Input 捕获，
> 让单机回环也能拿到受控端 `input_applied` 与 `GetCursorPos` 前后值；产品路径不读该开关。
> 受控端的 `GetCursorPos` 前后值由 `reachly-agent --diagnostic-cursor` 开启（默认关，不写产品日志）。

---

## 4. 连接建立与鉴权

### 4.1 连接流程

```
1. 受控端 agent 启动 → WS 连 signaling → 注册 ID → 心跳保活
2. 控端输入 ID + 密码 → WS 连 signaling → 发起连接请求
3. signaling 转发 offer/answer 与（打洞阶段的）candidates；M2 是非 trickle，候选已包含在 SDP 里
4. 两端直连建立 DTLS-SRTP → 媒体走 P2P
5. 打洞失败 → signaling 下发 TURN 凭据 → 走 coturn 中继
```

从 M2 起，SDP offer 由**受控端（媒体发送方）在鉴权通过后**生成，控端回 answer（recvonly
transceiver）。M0 探针里由控端出 offer 只是为了验证信令转发，不是产品方向；会话层
（`reachly-session`）负责把这一方向约束固化在状态机里，收到方向相反的消息会明确报错。

**Trickle ICE（M5）**：两端都用非阻塞的 `create_offer_trickle` / `accept_offer_trickle`
先交换 SDP，之后本端候选逐条作为 `IceCandidate` 消息转发；远端 SDP 应用之前到达的候选先
缓冲，应用后按到达顺序补发。会话建立后由 `reachly-session` 的会话期 ICE 管道继续转发
候选，直到媒体传输析构。候选与 SDP 不等待 ICE gathering 完成，因此不会把公网 STUN/TURN
的收集时间加进握手。

**TURN 凭据时序（M5）**：TURN URL 是客户端运维配置（`--turn`），不经过信令；信令服务在
`AuthResult{ok:true}` 之后分别向控端与受控端各下发一次 `TurnCredentials`（短期用户名/密码，
coturn REST 方案）。两端在创建 PeerConnection **之前**有界等待凭据
（`min(handshake_timeout, 500 ms)`）：拿到就按本地配置的 `--turn` URL 组出带凭据的 ICE
server；超时则按 host/STUN-only 继续并计数，不重试、不把半条 TURN 配置交给 ICE。传输建好
后才到的凭据被忽略并计数（PeerConnection 的 ICE server 列表创建时已固定）。凭据只在本次
会话内有效，不会写入日志。

**STUN 派生（M8）**：外壳从配置的第一条 `turn:`、且不是 `?transport=tcp` 的地址派生
`stun:<host>:<port>`（缺端口补 3478），作为 `--stun` 传给两个引擎；没有合格条目时不传。
coturn 在同一端口上同时回答 STUN，所以不需要新增配置项。有了 srflx 候选，ICE 会真正尝试
P2P；打洞失败仍按上面的时序回退 TURN，中继时的 30 fps / 码率上限不变。直连成功时
`relay=false`，中继的降质上限不生效。

M0 已有以下两条传输层约束：

- 连接角色在首次注册（受控端）或首条非注册消息（控端）后固定，不可切换；控端**不得**注册，否则会被当成受控端，后续 `ConnectRequest` 会被拒绝。
- 单条信令消息与单个 WebSocket 帧上限 64 KiB，超限由传输层直接断开连接。

### 4.2 身份与鉴权

| 项 | 方案 |
|---|---|
| 设备 ID | Ed25519 公钥 SHA-256 前若干位映射为 9 位数字；公钥由受控端本地生成并持久化 |
| 会话密码 | 受控端每次启动生成 8 位随机数字（临时密码），显示在受控端窗口 |
| 校验位置 | **受控端**校验密码；信令服务只转发，不接触密码明文 |
| 防重放 | 每次连接使用控端用 CSPRNG 生成的一次性 nonce；密码走 challenge-response，不传明文 |
| 中间人 | DTLS 指纹经信令传递并由两端互校 |
| 传输加密 | 媒体与 DataChannel 均由 DTLS-SRTP 端到端加密；coturn 中继看不到内容 |

M0/P0 阶段的设备身份仅驻留进程内存：受控端每次启动都会重新生成 Ed25519 密钥对，设备 ID 随之变化，这是已知限制。M2 的受控端 bin 仍沿用这一临时身份（每次启动重新生成设备 ID）；持久化（含密钥落盘位置、文件权限与密钥保护）随受控端安装与无人值守能力在 P1 实现。M0 的验收只要求两台机器能在信令服务上互相发现，进程内稳定的设备 ID 已足够覆盖。

M0 的信令服务端在注册时只校验三件事：`public_key` 恰好 32 字节、`device_id` 为 9 位十进制数字、`device_id == derive_device_id(public_key)`（设备 ID 由公钥 SHA-256 前 4 字节映射到 9 亿空间）。它既不校验这 32 字节是否为合法的 Ed25519 点，也不做任何签名挑战。因此攻击者不需要他人的公钥：只要离线预计算一个 32 字节串，使其派生出的设备 ID 命中 9 亿空间中的任意目标 ID（单次命中率约 9 亿分之一，可反复试），就能注册并顶替该在线设备 ID。由此有三点必须明确：

- 设备 ID **不是身份凭证**，不能作为判断「对方是谁」的依据；
- 注册只保证「申报自洽」，不保证公钥归属或在线设备的真实性；
- 该风险由 M2/M5 的 DTLS 指纹互校与 agent 签名关闭，M0 的验收不包含身份不可伪造。

M0 的鉴权挑战由服务端在会话建立时合成：控端在 `ConnectRequest` 中提交 nonce，服务端把它原样拷贝进 `AuthChallenge` 并发给受控端。挑战的新鲜度因此由控端保证——控端必须使用 CSPRNG 生成一次性 nonce；受控端自己发起挑战会被 `Hub` 以 `Unexpected` 拒绝，由受控端出挑战属于 M1/M2 的协议变更，M0 不实现。

### 4.3 信令消息（`reachly-protocol`）

信令消息使用 Protobuf 定义。顶层只有一个信封 `Envelope`，所有消息（请求与响应）都封装在它里面，通过 `message_id` 配对：

- `Envelope { protocol_version, message_id, body }`：`protocol_version` 为 u32（当前值为 1）；`message_id` 为 u64，用于请求/响应配对与关联；`body` 为 oneof，取下列 12 个变体之一。

`Envelope.body` 的 12 个变体及字段：

- `RegisterRequest { public_key, device_id }`：受控端向信令注册；`public_key` 为 Ed25519 公钥，`device_id` 为 9 位数字设备 ID。
- `RegisterResponse { ok, error }`：注册结果；失败时 `error` 说明原因。
- `ConnectRequest { target_device_id, nonce }`：控端请求连接目标设备；`nonce` 为控端用 CSPRNG 生成的一次性随机数，服务端原样放入 `AuthChallenge`。
- `ConnectResponse { ok, error, session_id }`：信令对连接请求的应答；成功时返回 `session_id`。
- `AuthChallenge { session_id, nonce }`：服务端在会话建立时发给受控端的鉴权挑战；`session_id` 由服务端分配，`nonce` 由控端在 `ConnectRequest` 中提供、服务端原样转发。
- `AuthResponse { session_id, proof }`：控端返回鉴权证明；`proof` 的算法见下。
- `AuthResult { session_id, ok, error }`：受控端返回鉴权结果；失败时 `error` 说明原因。
- `SessionDescription { session_id, sdp_type, sdp }`：SDP 交换；`sdp_type` 为 `SdpType` 枚举，取值 0=`Unspecified`、1=`Offer`、2=`Answer`。
- `IceCandidate { session_id, candidate, sdp_mid, sdp_mline_index }`：trickle ICE 候选；`sdp_mid` 与 `sdp_mline_index` 标识该候选所属的媒体描述。
- `TurnCredentials { username, password, ttl_seconds }`：TURN 中继凭据；`password` 为短期凭据密码，`ttl_seconds` 为有效期（秒）。
- `Heartbeat { seq }`：心跳保活；`seq` 单调递增。
- `Abort { session_id, reason }`：中止会话；携带 `session_id` 与原因 `reason`。

服务端对每条会话消息做参与方校验：控端与受控端只能操作自己所属的会话；`SessionDescription` / `IceCandidate` / `Abort` 的发送方必须是该会话的参与方，`AuthResult` 只接受会话所属受控端提交，其他来源返回 `NotAuthorized`。会话 ID 由服务端递增生成、可预测，因此这项校验是跨会话隔离的唯一保障。

鉴权证明算法：`proof = HMAC-SHA256(password, session_id || 0x00 || nonce)`；其中 `password` 为受控端生成的临时会话密码。控端用 `ConnectResponse` 返回的 `session_id` 与自己生成并随 `ConnectRequest` 提交的 `nonce` 计算证明，受控端用 `AuthChallenge` 中的 `session_id` 与 `nonce` 校验，两侧取值必须一致。证明由受控端校验，信令服务不接触密码明文。

**带签名的 SDP 属性（M5）**：信令服务能看到并改写 SDP，所以 DTLS 指纹不能只靠 SDP 自证。
受控端在发出 offer 前用设备身份的 Ed25519 私钥对 `session_id || 0x00 || 指纹` 签名，并把
签名与公钥作为两条 SDP 属性追加到 offer：`a=x-reachly-sig:<base64>`、
`a=x-reachly-pubkey:<base64>`。控端在把 offer 交给 WebRTC 之前校验：属性可解析、签名覆盖
当前 `session_id` 与新 SDP 的 `a=fingerprint:sha-256`、公钥派生出的设备 ID 等于用户输入的
目标。任何一步失败都中止会话，**没有**未签名回退。建连后控端再从传输统计读出对端实际
DTLS 证书指纹，与签名覆盖的指纹比对；读不到也算不匹配（fail closed）。ICE restart 的新
offer 走同一条签名路径，因此重协商不会降级掉这项保证。这两条属性是 SDP 文本字段，不是
protobuf 消息，`protocol_version` 不变。

**服务端下发的 TURN 凭据（M5）**：`TurnCredentials` 只由信令服务在会话鉴权成功后生成并发
出（见 §4.1 的时序）；客户端不得发送该消息，服务端收到会以 `Unexpected` 拒绝。凭据用
coturn REST 方案（`username = "{expiry}:{session_id}:{role}"`，`password = base64(HMAC-SHA1(secret, username))`），
secret 只存在于服务器进程环境与 coturn 配置中。信令服务不校验也不保存密码明文；媒体永远
不经过信令服务。

所有消息携带 `protocol_version`；版本不匹配时**丢弃该帧并保持连接**（不做跨版本兼容）。不回错误、不断连：该路径不产生任何可观测差异，避免被用于探测服务端版本或放大攻击。M5 的全部新增能力（TURN 凭据、trickle 候选、签名属性、ICE restart）都在既有 12 个消息类型与 SDP 文本内完成，**`protocol_version` 保持 1**。

**本地身份导出（M6）**：`reachly-protocol` 新增的 `DeviceIdentity::to_seed(&self) -> [u8; 32]` 是把 Ed25519 私钥导出为 32 字节 seed 的**本地 API**，只服务于 `reachly-agent` 的 DPAPI 持久化（M6 spec §8）与本机进程内的身份复用。它不产生消息、不改任何字段、不经过网络与命令行，**不是线格式变更**，`protocol_version` 保持 1。

---

## 5. 自适应与降级

按顺序、带滞回触发，避免抖动。M4 的落地范围：①码率阶梯与静态画面降档**已实现**；②分辨率档
**未实现**（Ruling R5，留待 M5/TURN）；③自适应帧率档**未实现**——当前策略只改码率，帧率回退
只有静态画面的 60→5。M5 的中继降档把码率上限改为可配（默认 8 Mbps），仍只降帧率与码率。

```
丢包 > 5% 或 RTT > 150ms（连续 2s）
  ① 降码率：8 → 4 → 2 Mbps（M4 已实现）
  ② 降分辨率：1080p → 720p（M4 未实现，R5 延后）
  ③ 降帧率：60 → 30（M4 未实现）
恢复：连续 10s good 升一档；两次动作间隔 ≥5s；
      阶梯不低于 2 Mbps，也不高于配置码率（配置 5 Mbps 时 5→4→2）
```

- 码率档的阈值是严格大于：`fraction_lost > 5%` 或 `rtt_ms > 150`。`None`/非有限字段是「无测量」，
  不构成弱网；整份 `TransportStats` 读取失败时跳过该采样，不重置 weak/good 计时。会话开始时的
  配置档不占用 5 s dwell，所以会话一开始就弱网的链路 2 s 后可降档。
- 中继模式（TURN 生效）**已实现**（M5）：每秒的 `TransportStats` 采样同时给出选中的
  candidate pair 是否经过 relay；受控端把 `relay=true` 的流锁定在 **30 fps**，码率上限由
  `--relay-bitrate` 配置（默认 **8 Mbps**），并再受 `--max-bitrate` 约束（两者取 min），
  控端标题追加 `— 中继模式·画质已降低`。上限是「只降不升」：静态画面的 5 fps / 500 Kbps
  与更低的码率档不会被抬高；采样未知（读取失败、没有选中 pair）时保持当前模式，不抖动。
- **720p 分辨率档仍未实现**（Ruling R5）：M5 的 relay cap 只覆盖帧率与码率，没有做
  1080p→720p 的分辨率切换。中继模式因此在 1080p 采集下仍以 30 fps / 默认 8 Mbps 发送，
  带宽上限由 `--relay-bitrate`/`--max-bitrate` 控制，但分辨率降档留待后续里程碑（需要与
  编码器重建、切屏路径一起做）。
- 静态画面（M4 已实现）：GPU 侧 16×16 网格降采样 hash，**每 4 个捕获帧**采样一次（60 fps 下
  ≈15 Hz，不随降档后的编码帧率变化），连续 **10 个相同样本** → 帧率上限 **5 fps**、码率上限
  **500 Kbps**；降档期间距上次编码不足 **200 ms** 的捕获帧只采样不编码。任一 applied 或
  被限速计数的输入事件、或下一个 hash 变化 → **下一次循环迭代立即**恢复配置帧率/码率（不等
  200 ms tick）。决策只在状态变化时触发编码器重建（与分辨率/切屏同一条 `EncodeState` 路径），
  新流以 IDR 开始；重建失败回退旧设置并 warn，不中断推流。签名读取失败只关闭本会话的静态优化。
  完全静止到 WGC 不再投递帧时没有帧可编码，降档自然不触发（不是错误）。
- 关键帧：编码器重建（切屏、分辨率/码率/fps 变化）会产生新的 IDR；`RequestKeyframe` 经
  `CODECAPI_AVEncVideoForceKeyFrame` 把下一帧强制为 IDR，编码器不支持该 API 时计数并 warn，
  由自然 GOP 兜底（R7 已由 M5 修复，见 §3.5）。
- 背压策略：采集侧队列深度固定为 1，网络发送阻塞时**丢弃旧帧**（latest-frame-wins），绝不堆帧。

---

## 6. 错误处理

| 故障 | 行为 |
|---|---|
| 信令连接断开（M5） | 指数退避重连 1s→2s→4s…封顶 30s，带 50%–100% 抖动；重试次数可配（默认 8 次）。重连只换信令 socket：已建立的媒体流不受影响，受控端在新连接上自动重新注册。握手期间断线则中止本次握手（服务端已销毁该 `session_id`），由调用方重新发起完整会话 |
| 网络切换（WiFi ↔ 4G，M5） | 媒体传输 `Disconnected` 持续 ≥5s 后由受控端发起 ICE restart（两次重启至少间隔 30s）：重新生成并**重新签名** offer，经信令作为新 `SessionDescription{Offer}` 发送；控端验签、把新 offer 当重协商应用并回 answer，会话 ID、ctrl/clip 通道与键鼠状态保留。重启 offer 发出后 10s 内没有回到 `Connected`，或重启后 60s 内再次 `Disconnected`，则关闭会话并给出原因（控端同样最多等 60s） |
| 控端正常退出（M6 修复） | 控端在**正常结束路径**（用户关窗、用户停止、外壳 `stop`/EOF 经 `WM_CLOSE`）向受控端发送 `Abort{session_id}` 后退出；受控端收到后把 ICE restart 状态发布为 `Closed("the controller left")`，会话循环据此结束会话，ICE 管道同时交还信令接收端并把会话结束后收到的 `AuthChallenge` 留给下一次 `accept_one`。因此同一受控端在上一台控端离开后可以继续接受新控端，而不必等传输析构——媒体后端可能为了取视频接收端而保留传输，且关闭传输本身不会产生会话循环能观察到的终止事件。 |
| 受控端采集失败 | 回退 DXGI Desktop Duplication（P1）；仍失败则上报错误并保持信令在线 |
| 编码器失败 | 回退软件编码 + 上报"已降级"事件 |
| 控端长时间无画面 | 30s 无帧则请求关键帧；再 30s 无响应则断开并提示 |
| 密码错误 | 受控端返回失败，3 次错误后锁定 60s |
| 版本不匹配 | 丢弃该帧，保持连接（不回错误、不断连，避免被用于探测与放大） |

---

## 7. 性能目标与度量

### 7.1 目标

| 指标 | 目标 |
|---|---|
| 分辨率/帧率 | 1080p60（P2P）；720p30（中继） |
| 端到端延迟 p95 | 局域网 < 100ms；跨省 P2P < 150ms；中继 < 250ms |
| 带宽 | P2P 4–8Mbps；静态画面 < 500Kbps |
| 受控端 CPU | < 15%（硬编） |
| 受控端 GPU | 编码 + 转换占用 < 25% |

### 7.2 端到端延迟的测量方法

不比较两端本地时钟。每帧携带采集时刻的 `QPC` 时间戳；接收端用 NTP 四步法（多次往返取样取中位数）估计两端时钟偏移，端到端延迟 = 渲染时刻 −（采集时刻 + 估计偏移）。控端 UI 常驻显示 p50 / p95。

### 7.3 验证方式

| 验证项 | 方法 |
|---|---|
| 网络基线对比 | 同环境下运行 Parsec 与自带 RDP，记录延迟/码率作为参照 |
| 弱网 | Windows `clumsy` 注入 100ms 延迟 + 2% 丢包 + 限速，验证降级触发与回升 |
| 稳定性 | 连续 8 小时，RSS 曲线平稳；切显示器 / 改分辨率 20 次不崩 |
| 单测（TDD） | 协议编解码往返、码率控制器状态机、时钟偏移估计器、ICE 状态机（mock 驱动） |
| 集成 | 采集→编码 20 秒：断言帧数、关键帧间隔、无 panic（需真实桌面，标记为手动/自托管 runner） |

与 OS 强耦合的采集与注入不做自动化覆盖，改为维护手动冒烟清单。

---

## 8. 里程碑

| 阶段 | 工期 | 验收标准 |
|---|---|---|
| M0 骨架 | 1 周 | workspace 可编译；两台机器能在信令服务上互相发现 |
| M1 采集编码 | 2–3 周 | 桌面录成 `.h264` 文件且可正常播放（不涉及网络） |
| M2 画面通路 | 2 周 | 局域网内控端看到实时画面（暂不做 NAT 打洞） |
| M3 远程操作 | 2 周 | 键鼠可远程操作对方机器 |
| M4 体验完善 | 1–2 周 | 多屏切换、剪贴板、静态降档、码率自适应。回环验收（`docs/m4-acceptance.md`）：剪贴板只证明双向流量（共享剪贴板无法归因精确文本，文本送达/重试由 fake clipboard 单测覆盖）；静态降档（5 fps / 500 kbps 上限，输入即恢复）通过；多屏切换因验收机只有 1 个显示器，只验证热键→ctrl 与越界拒绝，**WGC 换源/编码器重建/IDR 既无单测也无端到端验收**（单测仅覆盖索引选择、合并队列与切屏后的速率重绑）；码率自适应因回环无丢包/RTT 仅单测，弱网/TURN 留 M5 |
| M5 公网可用 | 2 周 | 公网 + coturn 中继 + 鉴权 + 弱网调优。**已达成（应用层）**：`wss://ws.wehuag.top/ws`（Caddy + Let's Encrypt）与 coturn（`turn:101.37.215.153:3479`，服务端签发短期凭据）已部署并通过服务端自检；两端 `--ice-policy relay` 验收证明媒体确实经过 TURN（双方 `relay=true`、控端 369 帧、标题显示中继降档），`--ice-policy direct` 对照证明 host 直连仍可用（531 帧、agent `relay=false`）；SDP 签名指纹在初始 offer 与 ICE restart offer 上都验证；信令重连与 ICE restart 策略有纯状态机测试 + 门面测试。**验收网络的 `wss://` 被路径中间盒重置**（经典 TLS 握手被 RST，PQ 混合密钥交换可通；见 `docs/m5-acceptance.md` §1），因此中继验收经 SSH 端口转发访问同一部署实例完成，TLS 问题作为基础设施缺陷记录而不是改客户端绕过。**未覆盖**：真正的两台机器跨 NAT 打洞、真实 WiFi→4G 切换、连续 8 小时稳定性、IPv6、证书轮换——这些需要第二台机器与更长窗口 |
| M6 可分发客户端 | 1–2 周 | 一个 `Reachly.exe`（无参 = Win32 外壳，`--engine agent\|controller` = 隐藏引擎子进程），中文界面、稳定设备 ID、5 项配置、per-user 安装/卸载脚本。**已交付（单机验收范围）**：三条交付命令全绿，11 条手工验收的实测范围与未覆盖项逐条记在 `docs/m6-acceptance.md`。**未覆盖**：真实两台机器跨公网、连续 8 小时、SmartScreen（无签名证书）、按住的键在强杀后的释放 |
| M7 体验与隐私 | 3–5 天 | 被控时显示器睡眠（输入后重关、逃生热键、失败不关屏）、开机自启对账 + 主界面开关、可选固定密码（DPAPI 文件、8 位、认证失败冷却 2 秒）、控端悬浮全屏按钮（按钮上不转发指针事件）。**已交付（单机验收范围）**：三条交付命令全绿，逐条证据与未覆盖项记在 `docs/m7-acceptance.md`。**未覆盖**：真实第二台机器、真实显示器对 `SC_MONITORPOWER` 的响应差异、副屏全屏的 DPI 组合 |

合计约 10–12 周（单人 + AI 辅助，顺利情况）。NAT 打洞刻意推迟到 M5：它是最容易长时间卡住的环节，先让"画面 + 操作"主链路跑通可降低整体风险。

---

## 9. 风险与缓解

| 风险 | 影响 | 缓解 |
|---|---|---|
| `webrtc-rs` API 变动快、生态成熟度不足 | 传输层返工 | `transport` crate trait 化；必要时拆出 Go + Pion 的 sidecar 进程 |
| 不同 GPU 的 MF 硬编参数支持不一致 | 部分机器无法硬编 | 能力探测 + 参数降级 + 软编回退 + UI 提示 |
| P1 的无人值守/UAC 注入需签名驱动或 token 提权 | 二期出现重大不确定性 | MVP 主动回避；P1 单独立项评估，不阻塞 P0 |
| H.264 硬编在部分老旧机器上质量差 | 画面观感下降 | 提供"画质优先/流畅优先"两档参数 |
| VPS 中继流量成本 | 中继模式下费用上升 | 中继模式强制降档 + 使用量可见化（统计面板显示中继时长与流量） |

---

## 10. 已决事项（无待定项）

1. 传输层使用 WebRTC，不自研 UDP —— 已确认。
2. 光标不烘焙进画面，控端本地叠加 —— 已确认。
3. NAT 打洞推迟到 M5 —— 已确认。
4. 文件传输、无人值守、UAC/锁屏控制为 P1 —— 已确认。
5. 音频不做 —— 已确认。
6. 中继不自研，使用 coturn —— 本设计决定。
7. 设备 ID 用 Ed25519 公钥指纹映射，密码在受控端校验 —— 本设计决定。
8. M6：**单 exe 多角色**（方案 1.5）—— 无参是外壳，`--engine agent|controller` 是隐藏子进程；仍然没有服务态 —— 已确认。
9. M6 只做**有人值守**（远程协助：对方把 ID 与临时密码念给你），不做无人值守、不做开机即在线 —— 已确认。
10. **同一时刻只允许一个活动会话**：桌面只有一个光标、Raw Input 会看到注入事件、两个剪贴板 worker 会回环 —— 本设计决定。
11. **M6 不实现认证失败速率限制**（本 spec §6 的「3 次错误锁 60 秒」）：全局锁定等于给攻击者自伤开关，按来源锁定要在协议里带来源标识；已确认本期不补，想法记在 `docs/ideas/`。
12. M7 关屏使用 `SC_MONITORPOWER` 显示器睡眠，**不使用虚拟显示器**（用户 2026-12-05 决定）：没有内核驱动、没有签名问题；代价是输入会点亮显示器，程序在输入后再次关闭，且少数显示器/驱动可能不响应 —— 本设计决定。
13. M7 固定密码为 **8 位数字 + DPAPI 独立文件**，不进 `config.ini`/argv/日志；认证被拒后冷却 2 秒，不做锁定 —— 本设计决定。
14. M7 悬浮条只在**控端**，只做全屏；不拦截 `Esc`/`F11`，不新增第二份输入协议 —— 本设计决定。
15. M7 仍然**只做有人值守**：锁屏/无人登录仍然连不上，固定密码 + 开机自启不等于无人值守 —— 已确认。

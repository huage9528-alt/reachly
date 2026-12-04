# Reachly M3 — 远程操作 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax.

**Goal:** 控端窗口获得焦点时捕获键鼠，经 `ctrl` DataChannel 发到受控端并用 `SendInput` 注入，实现 spec §8 的 M3 验收标准「键鼠可远程操作对方机器」。

**Architecture:** 三个新增面：`reachly-protocol::input`（纯二进制线格式，无平台依赖）、`reachly-input-win`（控端 Raw Input 捕获 + 受控端 SendInput 注入，trait 抽象可测）、`reachly-transport` 的 `ctrl` DataChannel（agent 作为 offerer 创建，controller 接收）。两个 bin 负责把捕获/注入接到已有会话与管线；不引入新协议消息、不改 `protocol_version`、媒体流仍不过信令。

**Tech Stack:** 现有栈 + `windows` 0.101（`Win32_UI_Input`、`Win32_UI_WindowsAndMessaging`、`Win32_UI_Input_KeyboardAndMouse`）+ `bytes`（DataChannel 载荷）。

**Spec:** `docs/superpowers/specs/2026-12-04-reachly-remote-desktop-design.md` §3.5（ctrl 通道）、§3.7（输入）、§8（M3）

## Global Constraints

- 三条命令全绿；构建前置：`$env:PATH = "C:\Users\huage\.cargo\bin;C:\msys64\mingw64\bin;$env:PATH"`，不需要任何 `CARGO_*`。
- 线格式禁止 JSON/serde；输入事件用定长小端记录，热路径零分配（`BytesMut` 复用）。
- 输入不能丢状态：按钮/按键的 up 事件必须送达；鼠标移动允许按「最新值」合并，且合并计数可见。
- 采集/注入线程不得阻塞：捕获线程只做解析与 `try_send`；注入线程不得被网络等待卡住。
- `unsafe` 只在 `*-win` crate 与已豁免的 `reachly-controller`，每块 `// SAFETY:`。
- 非测试代码禁止 `unwrap()`/`expect()`；时间逻辑不 `sleep`（测试用可控时钟）。
- 新增 crate/依赖/公开接口 → 同一提交内更新 AGENTS.md §2 或 spec。
- 输入只在已鉴权会话内注入；会话结束/失焦必须发 `ReleaseAll`，不得留下按住的键。

## Review Focus

1. **按住的键在失焦/断线后卡住**：`ReleaseAll` 必须在失焦、窗口关闭、会话结束三条路径都发出并在受控端执行（Task 6/7 测试）。
2. **坐标映射错误**：DPI 缩放、多显示器虚拟桌面、非 16:9 窗口下，归一化坐标到 `MOUSEEVENTF_ABSOLUTE|VIRTUALDESK` 的映射必须可逆且带边界钳制（Task 3 纯函数测试 + Task 7 真机检查）。
3. **事件顺序与合并**：移动可合并，但按下→抬起顺序不得颠倒、不得丢失（Task 4/6 测试）。
4. **注入风暴**：恶意/失控控端连发事件不得打满受控端 CPU（速率上限 + 计数，Task 7）。
5. **扩展键与键盘布局**：方向键/Insert/Delete/小键盘等扩展扫描码必须带 `KEYEVENTF_EXTENDEDKEY`，中文/非美式布局下按 scancode 仍正确（Task 2 映射测试）。

---

## File Structure

```
crates/
├─ reachly-protocol/src/input.rs        # 新：定长输入记录编解码（纯逻辑）
├─ reachly-input-win/                   # 新 crate
│  ├─ src/lib.rs                        # InputEvent 重导出、trait、错误
│  ├─ src/error.rs
│  ├─ src/capture.rs                    # Raw Input 注册、WM_INPUT 解析、焦点门控
│  ├─ src/inject.rs                     # SendInput 注入 + 释放全部
│  ├─ src/geometry.rs                   # 客户端坐标 ↔ 归一化 ↔ 虚拟桌面 的纯函数
│  ├─ src/coalesce.rs                   # 移动合并器（纯逻辑）
│  └─ tests/{geometry,coalesce,codec}.rs
├─ reachly-transport/src/ctrl.rs        # 新：ctrl DataChannel（agent 创建 / controller 接收）
├─ reachly-session/                     # 改：AcceptedSession / ControllerSession 暴露 ctrl 端点
├─ reachly-controller/                  # 改：窗口 WM_INPUT → 合并 → ctrl 发送；失焦 ReleaseAll
├─ reachly-agent/                       # 改：ctrl 接收 → 注入；结束释放全部；速率上限
└─ docs/m3-acceptance.md                # 验收记录
```

依赖方向新增：

```
reachly-controller ──► input-win（新增）
reachly-agent      ──► input-win（新增）
reachly-input-win  ──► windows crates, protocol   （不得依赖 transport/session）
transport          ──► protocol（ctrl 通道不认识输入语义，只搬字节）
```

---

### Task 1: 输入线格式（`reachly-protocol::input`）

**Files:**
- Create: `crates/reachly-protocol/src/input.rs`
- Modify: `crates/reachly-protocol/src/lib.rs`（`pub mod input;`）
- Create: `crates/reachly-protocol/tests/input_codec.rs`

**Interfaces:**
- Produces:
  - `pub enum InputEvent { Move { x: u16, y: u16 }, Button { button: Button, down: bool }, Wheel { delta: i16, horizontal: bool }, Key { scancode: u16, extended: bool, down: bool }, ReleaseAll }`
  - `pub enum Button { Left, Right, Middle, X1, X2 }`
  - `pub const MAX_EVENT_SIZE: usize = 6;`
  - `pub fn encode(event: &InputEvent, out: &mut bytes::BytesMut)`
  - `pub fn decode(frame: &[u8]) -> Result<InputEvent, InputError>`（拒绝未知 kind、长度不符、坐标越界）
  - `pub const CTRL_LABEL: &str = "ctrl";`

布局：`[kind u8][payload]`，小端；Move=5 字节（x,y 各 u16 归一化 0..=65535）、Button=3、Wheel=4、Key=5、ReleaseAll=1。

- [ ] **Step 1: 写失败的往返/拒绝测试**（每个变体往返；截断、未知 kind、多余字节都报错）
- [ ] **Step 2: 跑测试确认失败** → **Step 3: 实现** → **Step 4: 跑测试通过**
- [ ] **Step 5: 提交** `feat(protocol): add compact input event wire format`

---

### Task 2: `reachly-input-win` 注入（受控端）

**Files:**
- Create: `crates/reachly-input-win/{Cargo.toml,src/{lib,error,inject,geometry}.rs}`
- Create: `crates/reachly-input-win/tests/{geometry,inject_logic}.rs`

**Interfaces:**
- Produces:
  - `pub trait Injector: Send { fn inject(&mut self, event: InputEvent) -> Result<(), InputError>; fn release_all(&mut self) -> Result<(), InputError>; }`
  - `pub struct SendInputInjector { .. }`（真实实现，`!Send` 也可接受，由调用方单线程持有）
  - `pub fn to_absolute(x: u16, y: u16) -> (i32, i32)`（0..=65535 → 0..=65535 虚拟桌面坐标，钳制）
  - `pub fn scancode_flags(scancode: u16, extended: bool, down: bool) -> (u16, u32)`（返回 (scan, dwFlags)）
  - `pub struct CountingInjector { .. }`（测试用 fake，记录事件序列）

- [ ] **Step 1: 写失败的纯函数测试**

```rust
#[test] fn absolute_maps_full_range() { assert_eq!(to_absolute(0,0), (0,0)); assert_eq!(to_absolute(65535,65535), (65535,65535)); }
#[test] fn extended_keys_set_the_extended_flag() { let (_, f) = scancode_flags(0x48, true, true); assert_ne!(f & KEYEVENTF_EXTENDEDKEY, 0); }
#[test] fn key_up_sets_keyup() { let (_, f) = scancode_flags(0x1E, false, false); assert_ne!(f & KEYEVENTF_KEYUP, 0); }
#[test] fn release_all_emits_only_pressed_keys() { /* fake 记录按下 A/B，release_all 后只有 A,B 的 up */ }
```

- [ ] **Step 2: 确认失败 → Step 3: 实现 geometry + inject（SendInput 真实现 + fake）→ Step 4: 通过**
- [ ] **Step 5: 提交** `feat(input): add SendInput injector with scancode mapping`

---

### Task 3: 控端捕获（Raw Input）与坐标/合并逻辑

**Files:**
- Create: `crates/reachly-input-win/src/{capture,coalesce}.rs`
- Create: `crates/reachly-input-win/tests/coalesce.rs`

**Interfaces:**
- Produces:
  - `pub struct Coalescer { .. }`：`push(&mut self, InputEvent) -> Option<InputEvent>`（Move 只保留最新；Button/Key/Wheel 立即返回，且返回前若队列里有 pending Move 先交出 Move？——**规则**：非 Move 事件到达时，先交出挂起的 Move 再交出该事件，保证顺序）
  - `pub fn client_to_normalized(px: i32, py: i32, w: u32, h: u32) -> Option<(u16, u16)>`（越界返回 None）
  - `pub struct RawInputCapture { .. }`：`register(hwnd) -> Result<Self>`、`handle_wm_input(lparam) -> Option<InputEvent>`（只在窗口有焦点时产出事件，由调用方保证）

- [ ] **Step 1: 写失败的合并/坐标测试**（移动合并成最新、非移动事件冲刷挂起移动、顺序保持、越界 None、极端宽高）
- [ ] **Step 2: 失败 → Step 3: 实现纯逻辑 → Step 4: 实现 Raw Input（`RIDEV_INPUTSINK` 不用于焦点门控；用 `WM_INPUT` + 调用方焦点判断）→ Step 5: 通过**
- [ ] **Step 6: 提交** `feat(input): capture raw keyboard and mouse input for the controller`

---

### Task 4: `ctrl` DataChannel（transport）

**Files:**
- Create: `crates/reachly-transport/src/ctrl.rs`
- Modify: `crates/reachly-transport/src/{lib,peer}.rs`
- Create: `crates/reachly-transport/tests/ctrl_channel.rs`

**Interfaces:**
- Produces:
  - `pub struct CtrlSender { .. }`：`pub async fn send(&self, bytes: bytes::Bytes) -> Result<(), TransportError>`（有序可靠；内部有界队列满时等待，不丢控制事件）
  - `pub struct CtrlReceiver { .. }`：`pub async fn recv(&mut self) -> Option<bytes::Bytes>`
  - `WebrtcTransport::ctrl(&self) -> Option<CtrlSender>`（controller 侧，通道打开后可用）
  - `WebrtcTransport::take_ctrl_receiver(&self) -> Option<CtrlReceiver>`（agent 侧）
  - `TransportEvent::CtrlOpened`
- 实现要点：**agent（offerer）在 `create_offer` 之前 `create_data_channel("ctrl", None)`**；controller 在 `on_data_channel` 里按 label 收下。

- [ ] **Step 1: 写失败的回环测试**（两个 peer 连上后 ctrl 通道打开，controller 发 3 条消息，agent 侧按序收到）
- [ ] **Step 2: 失败 → Step 3: 实现 → Step 4: 通过**
- [ ] **Step 5: 提交** `feat(transport): add the ctrl data channel for input events`

---

### Task 5: session 暴露 ctrl 端点

**Files:**
- Modify: `crates/reachly-session/src/{lib,agent,controller}.rs`
- Modify: `crates/reachly-session/tests/facade_loopback.rs`

**Interfaces:**
- Produces:
  - `AcceptedSession::ctrl_receiver(&self) -> Option<CtrlReceiver>`
  - `ControllerSession::ctrl_sender(&self) -> Option<CtrlSender>`
  - `SessionEvent::CtrlReady`（controller 侧通道打开）
- 现有 `MediaBackend` fake 需要扩展出 fake ctrl（测试用），保持无 GPU 可测。

- [ ] **Step 1: 扩展 facade loopback 测试**（fake transport 上打开 ctrl，断言从 controller 到 agent 的字节顺序）
- [ ] **Step 2: 失败 → Step 3: 实现 → Step 4: 通过**
- [ ] **Step 5: 提交** `feat(session): expose the ctrl channel on both facades`

---

### Task 6: 控端窗口输入接线

**Files:**
- Modify: `crates/reachly-controller/src/{window,pipeline,main}.rs`
- Modify: `crates/reachly-controller/tests/render_math.rs`（或新增 `input_wiring.rs`）

**Interfaces:**
- Produces:
  - `Window::input_events(&mut self) -> Vec<InputEvent>`（在 `pump()` 里收集；无焦点时返回空且发一次 `ReleaseAll`）
  - `InputForwarder { .. }`：`fn on_events(&mut self, events: Vec<InputEvent>)`（合并 Move → 编码 → `try_send` 到 ctrl；失败计数；失焦/关闭发 `ReleaseAll`）

- [ ] **Step 1: 写失败的纯逻辑测试**（焦点丢失产生一次 ReleaseAll 且不重复；移动合并；发送失败计数）
- [ ] **Step 2: 失败 → Step 3: 实现 Window 捕获 + InputForwarder → Step 4: 通过**
- [ ] **Step 5: 提交** `feat(controller): forward focused keyboard and mouse input to the agent`

---

### Task 7: 受控端注入接线

**Files:**
- Modify: `crates/reachly-agent/src/main.rs`（或新增 `input.rs`）
- Create: `crates/reachly-agent/tests/input_bridge.rs`

**Interfaces:**
- Produces:
  - `InputBridge { max_events_per_sec: u32 }`：`run(receiver: CtrlReceiver, injector: impl Injector, stop: Arc<AtomicBool>)`；超速率丢弃并计数；结束时 `release_all()`。
  - `AgentStats` 增加 `input_events_applied`、`input_events_dropped`。

- [ ] **Step 1: 写失败的 bridge 测试**（fake receiver 发 3 条 → injected 3；超过上限的事件被丢弃并计数；stop 触发 release_all 一次）
- [ ] **Step 2: 失败 → Step 3: 实现 → Step 4: 通过**
- [ ] **Step 5: 提交** `feat(agent): inject received input events with a rate limit`

---

### Task 8: 端到端验收与文档

**Files:**
- Modify: `crates/reachly-controller/src/main.rs`、`crates/reachly-agent/src/main.rs`
- Create: `docs/m3-acceptance.md`
- Modify: spec §3.5/§3.7、`AGENTS.md` §2

- [ ] **Step 1: 接线并跑回环**：起 signaling + agent + controller；在控端窗口里移动鼠标、点击、输入；记录两端计数（sent/applied/dropped）与 `GetCursorPos` 前后值；截图/逐步观察写进验收文档。
- [ ] **Step 2: 失焦与断线检查**：控端点别的窗口再回来 → 受控端不残留按住键；直接关 controller → agent 收到结束并 `release_all`。
- [ ] **Step 3: 写 `docs/m3-acceptance.md`**（命令、原始输出、覆盖/未覆盖：光标叠加未做、IME 未做、多显示器映射仅虚拟桌面级、跨机 LAN 未验证）。
- [ ] **Step 4: 同步 spec §3.5（ctrl 通道消息=定长输入记录）、§3.7（scancode/绝对坐标实现）、AGENTS §2（input-win 依赖边）**
- [ ] **Step 5: 三条命令 + 提交** `feat(m3): wire remote keyboard and mouse control`

---

## Self-Review Notes

- 覆盖：§3.5 ctrl 通道（T4）、§3.7 捕获/注入（T2/T3/T6/T7）、§8 M3 验收（T8）。光标叠加、剪贴板、IME 属 M4，不做。
- 不做：光标形状/位置下发（M4）、多显示器扩展映射（虚拟桌面级已够 M3）、输入加密（DTLS 已保证）、快捷键拦截（M4 再谈）。
- 风险：Raw Input 的 `WM_INPUT` 在窗口消息循环里处理，与现有 `pump()` 的配合需要细看 `window.rs`；`SendInput` 对 UAC/锁屏无效（M5 才涉及）。

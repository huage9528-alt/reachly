# Reachly M8b：远端 Windows 快捷键 实现计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 会话窗口聚焦时，`Win`、`Alt+Tab`、`Ctrl+Shift+Esc`、`Win+D` 这类 Windows 系统快捷键作用在远端而不是本机；随时可以用 `Ctrl+Alt+Shift+L` 或悬浮条把键盘交还本机。

**Architecture:** `reachly-input-win` 新增低级键盘钩子（专用线程 + `WH_KEYBOARD_LL`），在窗口聚焦且处于「远端键盘」模式时独占键盘：普通键转发给受控端，系统组合键吞掉本机后转发，产品本地动作（`F11`、`Ctrl+Alt+1..9`、模式切换）进本地动作队列。控制器改为「键盘走钩子、鼠标走 Raw Input」，钩子事件在 `take_input_events` 里先于 Raw Input 批次合并，`ReleaseAll` 永远最后。

**Tech Stack:** Rust 2024、windows 0.101；无新依赖；`protocol_version` 保持 1（键盘仍用现有 `Key` 记录，不加 ctrl 记录）。

**Spec:** `docs/superpowers/specs/2026-12-05-reachly-m8-latency-hotkeys-design.md` §6.5–§6.7、§9 步骤 4。

## Global Constraints

- 构建前置：`$env:PATH = "C:\Users\huage\.cargo\bin;C:\msys64\mingw64\bin;$env:PATH"`，工作目录 `C:\wanghuazheng\reachly`。
- 门禁：`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`。
- `unsafe` 只出现在 `*-win` 与已记录的例外 crate；每块 `// SAFETY:`。控制器业务逻辑（`pipeline.rs`/`app.rs`）不得新增 unsafe——钩子线程的回调在 `input-win`，`PostMessageW` 走 `window.rs`。
- 钩子必须满足：回调只做「判定 + 入队 + 返回」；窗口失焦时**一律放行**；`Ctrl+Alt+Del`、`Win+L` 拦不住（SAS），文档写明。
- 热路径：不每帧日志、不阻塞；钩子失败必须回退到现有 Raw Input 键盘路径并记一次 `info!`。
- `Ctrl+Alt+1..9`、`F11`、模式切换只在**按下**触发，对应的抬起也要吞掉（不能让远端收到孤立 key-up）。

## Review Focus

- **失焦瞬间按下的键**：焦点丢失后，钩子队列里残留的 key-down 必须先被 `ReleaseAll` 关掉，不能粘在远端。
- **模式来回切换**：远端→本机前必须发 `ReleaseAll`；本机模式下普通键不转发，但 `Ctrl+Alt+Shift+L` 仍能切回。
- **钩子安装失败/被卸载**：Windows 可能静默移除超时的低级钩子；必须回退到 Raw Input 且不双发。
- **Raw Input 与钩子的重复投递**：钩子生效时键盘 Raw Input 必须注销，否则同一个键发两次。
- **悬浮条点击**：`WS_EX_NOACTIVATE` 不抢焦点，但按钮点击不能穿透成远端的鼠标事件。

---

### Task 1: 纯分类器（无 Win32）

**Files:**
- Create: `crates/reachly-input-win/src/keyhook.rs`
- Modify: `crates/reachly-input-win/src/lib.rs`（`pub mod keyhook;` 与导出）
- Test: `crates/reachly-input-win/tests/keyhook_logic.rs`（或模块内单测）

**Interfaces:**
- Produces:
  - `pub enum KeyboardMode { Remote, Local }`
  - `pub enum LocalAction { ToggleFullscreen, SelectDisplay(u8), ToggleKeyboardMode }`
  - `pub enum Route { Forward, Local(LocalAction), PassThrough }`
  - `pub struct KeyEvent { pub scancode: u16, pub extended: bool, pub down: bool, pub vk: u16 }`
  - `pub struct Modifiers { pub ctrl: bool, pub alt: bool, pub shift: bool }`（Win 键不作为修饰键要求）
  - `pub struct KeyRouter { … }` + `pub fn route(&mut self, event: KeyEvent, modifiers: Modifiers, foreground: bool, mode: KeyboardMode) -> Route`

- [ ] **Step 1: 写失败测试（表驱动）**

覆盖：`Ctrl+Alt+1..9` 按下→`Local(SelectDisplay(0..8))`、抬起→`PassThrough` 被吞的等价位；`F11` 按下→`Local(ToggleFullscreen)`；`Ctrl+Alt+Shift+L`→`Local(ToggleKeyboardMode)`；普通键→`Forward`；`foreground=false`→`PassThrough`；`mode=Local` 时除切换键外全部 `PassThrough`；`Win`/`Alt+Tab`→`Forward`（吞掉本机由调用方负责）；`Ctrl+Alt+Shift+L` 在 Local 模式下仍返回 `Local(ToggleKeyboardMode)`。

- [ ] **Step 2: 跑测试确认失败**（方法不存在）。

- [ ] **Step 3: 实现 `KeyRouter`**

内部保存「本地动作键已吞下」的 scancode，抬起时同样返回吞咽（`PassThrough` 语义由调用方解释为「吞掉、不转发」——精确接口在实现时定：抬起返回 `Swallow` 变体或 `Route::Local` 的哑动作，选一种并写进文档）。数字键用 scancode `0x02..=0x0A` 判定（与 `digit_vk` 同一张表）。

- [ ] **Step 4: 跑测试确认通过**。

- [ ] **Step 5: 提交** `feat(input): add the remote-keyboard classifier`。

---

### Task 2: 钩子线程与队列

**Files:**
- Modify: `crates/reachly-input-win/src/keyhook.rs`、`Cargo.toml`（windows feature：`Win32_UI_WindowsAndMessaging` 已有）
- Modify: `crates/reachly-controller/src/window.rs`（加 `post_key_ready`，复用 `post_frame_ready` 的模式）
- Test: 模块内单测（队列/模式/唤醒计数），Win32 部分手工验证

**Interfaces:**
- Produces:
  - `pub struct KeyHook { … }`、`KeyHook::start() -> Result<KeyHook, InputError>`、`KeyHook::shared(&self) -> Arc<KeyHookShared>`、`KeyHook::stop(&mut self)`
  - `KeyHookShared::take_events(&self) -> Vec<InputEvent>`、`take_actions(&self) -> Vec<LocalAction>`、`set_wake_hwnd(HWND)`、`set_mode(KeyboardMode)`/`mode()`、`push_release_all()`
- Consumes: Task 1 的 `KeyRouter`、`reachly_protocol::input::InputEvent`。

- [ ] **Step 1: 写失败测试（纯部分）**：`take_events` 一次取完、模式切换写入可见、`push_release_all` 追加到最后。

- [ ] **Step 2: 跑测试确认失败**。

- [ ] **Step 3: 实现**：专用线程 `SetWindowsHookExW(WH_KEYBOARD_LL, ...)` + `GetMessage` 循环；回调里 `GetForegroundWindow()` 与 `session hwnd` 比较（hwnd 由 `set_foreground_hwnd` 提供），修饰键状态由自己的事件流维护（focus/模式切换清零，切换时 `GetAsyncKeyState` 对账）；入队后 PostMessage 唤醒（`AtomicBool wake_pending` 去重）。钩子安装失败返回 `InputError`，不 panic。`stop()` 通过 `PostThreadMessage(WM_QUIT)` 退出线程并 `UnhookWindowsHookEx`。

- [ ] **Step 4: 跑测试确认通过**；手工：起一个会话，按键能在受控端生效（Task 4 完成后一起验）。

- [ ] **Step 5: 提交** `feat(input): run a low-level keyboard hook for remote keys`。

---

### Task 3: 鼠标-only Raw Input

**Files:**
- Modify: `crates/reachly-input-win/src/capture.rs`
- Test: `crates/reachly-controller/tests/input_wiring.rs`（现有）保持绿

**Interfaces:**
- Produces: `RawInputCapture::register_mouse(hwnd) -> Result<Self, InputError>`（只注册 `HID_USAGE_GENERIC_DESKTOP` 鼠标；键盘用 `RIDEV_REMOVE` 注销）。

- [ ] **Step 1: 先写一个失败测试**：`register_mouse` 不存在（编译失败即 RED）。
- [ ] **Step 2: 实现**（重复 `register` 的设备数组，去掉键盘项）；`Window::enable_input_capture` 增加参数或在控制器侧选择。
- [ ] **Step 3: 提交** `feat(input): allow mouse-only raw input registration`。

---

### Task 4: 控制器接线

**Files:**
- Modify: `crates/reachly-controller/src/window.rs`、`pipeline.rs`、`app.rs`
- Test: `crates/reachly-controller/src/window.rs` 内（合并顺序、ReleaseAll 最后、本地动作）

**Interfaces:**
- Consumes: Task 2/3 的 `KeyHook`/`KeyHookShared`、`register_mouse`。
- Produces: `Window::take_local_actions(&mut self) -> Vec<LocalAction>`；`Window::keyboard_mode() -> KeyboardMode`。

- [ ] **Step 1: 失败测试**：`take_input_events_with_age` 合并顺序为「钩子事件 → Raw Input 批次（ReleaseAll 最后）」；失焦时 `ReleaseAll` 排在所有 key-down 之后。
- [ ] **Step 2: 接线**：窗口创建后 `KeyHook::start()`；成功 → `register_mouse` + 保留钩子，失败 → 现有 `register` 并 `info!`；`WM_SETFOCUS`/`WM_KILLFOCUS` 写入钩子共享状态（并 `push_release_all`）；`pipeline` 每轮 drain 钩子事件与本地动作，`F11` 调 `toggle_fullscreen`，`SelectDisplay` 进 `hotkey_pending`，`ToggleKeyboardMode` 切模式并同步悬浮条。
- [ ] **Step 3: 跑测试** + 手工清单（`Win`、`Alt+Tab`、`Ctrl+Shift+Esc`、`Win+D`、`F11`、`Ctrl+Alt+1..9`、`Ctrl+Alt+Shift+L` 往返）。
- [ ] **Step 4: 提交** `feat(controller): route windows system keys to the remote`。

---

### Task 5: 悬浮条键盘开关

**Files:**
- Modify: `crates/reachly-controller/src/overlay.rs`、`window.rs`
- Test: overlay 的纯布局/标签函数

**Interfaces:**
- Produces: `Overlay::take_keyboard_request() -> bool`；`pub fn keyboard_label(mode: KeyboardMode) -> &'static str`。

- [ ] **Step 1: 失败测试**：`keyboard_label(Remote) == "键盘：远端"`、`Local == "键盘：本机"`；`pill_rect` 对两个按钮互不重叠。
- [ ] **Step 2: 实现**：第二个 pill 的绘制/命中；点击只改模式并 `ReleaseAll`，不转发指针事件。
- [ ] **Step 3: 提交** `feat(controller): add the keyboard-mode switch to the overlay`。

---

### Task 6: 验收与文档

**Files:**
- Modify: `docs/m8-acceptance.md`、`AGENTS.md` §2（input-win 职责一句）
- Test: 手工清单

- [ ] **Step 1: 手工清单**（用户桌面）：每个键在远端生效、本机不响应；`Ctrl+Alt+Shift+L` 往返；`Alt+Tab` 在远端切换窗口；`F11` 全屏；悬浮条点击不穿透。
- [ ] **Step 2: 记录** 到 `docs/m8-acceptance.md`（含未覆盖：SAS、Win+L、UAC 安全桌面）。
- [ ] **Step 3: 门禁三条全绿**，提交 `docs(m8b): record the remote-key acceptance`。

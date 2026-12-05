# Reachly M7 实现计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 在 M6 客户端上交付四项能力：被控时显示器睡眠（含输入后重关与逃生热键）、可靠的开机自启、可选的固定密码、控端悬浮按钮与全屏。

**Architecture:** 关屏与自启在外壳（`reachly-client`）里做，因为只有外壳有窗口、50 ms tick 与 `AgentCard` 状态机；固定密码由 `reachly-agent` 用 DPAPI 存独立文件并在受控端校验；悬浮条是 `reachly-controller` 的 owned layered popup（颜色键透明 + GDI），全屏由视频窗口自己切换。不新增 crate、不改线协议、不引入内核驱动。

**Tech Stack:** Rust 2024、`windows` 0.101（Win32/GDI/注册表/DPAPI）、tokio、现有 workspace 的 WGC 采集与 D3D11 渲染。

**Spec:** `docs/superpowers/specs/2026-12-05-reachly-m7-comfort-design.md`

## Global Constraints

- 平台：Windows 10/11 x64，目标 `x86_64-pc-windows-gnu`；构建前设置
  `$env:PATH = "C:\Users\huage\.cargo\bin;C:\msys64\mingw64\bin;$env:PATH"`。
- 交付命令必须全绿：`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`。
- 不新增 crate、不新增第三方依赖；所有 `windows` feature 都在已有列表内。
- 不新增任何外发网络请求；关屏、自启、悬浮条全本地。
- 不改线协议、不改 `protocol_version`。
- `unsafe` 只出现在 `*-win` crate 或已记录的 `reachly-client` / `reachly-controller` 例外；每个块写 `// SAFETY:`，说明为什么成立。
- 非测试代码禁止 `unwrap()` / `expect()`；bin 启动期例外必须注释。
- 固定密码只出现在内存、`password.key` 的 DPAPI 密文、`evt ready` 管道行；不进 `config.ini`、argv、日志。
- UI 文案用中文，主动语态，说发生了什么、怎么修；同义动作全流程同一个词。
- 每个任务先写失败测试，再实现，再跑测试，再提交；提交信息用 Conventional Commits。
- 任务结束后跑 `cargo fmt --all`；涉及 clippy 的改动在最终任务统一跑一次全量。

## Review Focus

1. **关屏失败不能让本地用户失去操作手段。** 开启关屏后热键被占用、`SC_MONITORPOWER` 被驱动忽略、或关屏调用失败时，界面不能显示「已关闭」，也不能让屏幕黑着而热键不可用；必须自动降级为不关屏，并给一条本地可见的提示。
2. **固定密码文件的缺失/损坏不能被静默替换。** 引擎启动时 `password.key` 不存在或解密失败，必须 `evt fatal code=config`；不能偷偷生成一个临时密码，否则控端拿着固定密码永远连不上。
3. **固定密码开关与已存在的密码文件不能打架。** 用户关掉「使用固定密码」后，下一次引擎启动不能因为文件还在而继续用固定密码；`config.ini` 的 `fixed_password` 是唯一开关。
4. **高 DPI / 多显示器全屏必须回到原来的窗口。** 在副屏进入全屏要铺满该副屏，退出后恢复原窗口的位置、尺寸与样式；渲染器要按新的客户区重算纵横比，不能拉伸。
5. **鼠标停在悬浮条上时，点击与移动不能漏到远端。** 按钮上的一次点击不能同时变成远端的一次点击；键盘仍要正常转发；透明区域不能吞掉视频区域的正常点击。

---

### Task 1: 显示器电源原语

**Files:**
- Create: `crates/reachly-capture-win/src/power.rs`
- Modify: `crates/reachly-capture-win/src/lib.rs`

**Interfaces:**
- Consumes: `windows` 0.101（已有 `Win32_Foundation` 与 `Win32_UI_WindowsAndMessaging` feature）。
- Produces:
  - `pub fn set_display(on: bool) -> Result<(), PowerError>`
  - `pub struct PowerError`（`thiserror`，`Display` 含 Win32 错误码）
  - `fn power_lparam(on: bool) -> isize`（模块私有，测试用）

- [ ] **Step 1: 写失败测试**

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_maps_to_two_and_on_maps_to_minus_one() {
        assert_eq!(power_lparam(false), 2);
        assert_eq!(power_lparam(true), -1);
    }

    #[test]
    fn the_error_mentions_the_display_request() {
        let message = PowerError::Send(5).to_string();
        assert!(message.contains("display"), "{message}");
    }
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p reachly-capture-win power`
Expected: 编译失败，`power_lparam` / `PowerError` 不存在。

- [ ] **Step 3: 实现**

`power.rs`：

```rust
use std::io;
use windows::Win32::Foundation::{GetLastError, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    HWND_BROADCAST, SC_MONITORPOWER, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SYSCOMMAND,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PowerError {
    #[error("the display power request could not be delivered (Win32 error {0})")]
    Send(u32),
}

pub fn set_display(on: bool) -> Result<(), PowerError> {
    let mut result = 0usize;
    // SAFETY: HWND_BROADCAST 是 Win32 预定义句柄；wparam/lparam 是标量；result 是本地 out 参数，
    // 在同步调用期间有效。SMTO_ABORTIFHUNG + 200 ms 只影响投递等待，不改变消息内容。
    let delivered = unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SYSCOMMAND,
            WPARAM(SC_MONITORPOWER as usize),
            LPARAM(power_lparam(on)),
            SMTO_ABORTIFHUNG,
            200,
            Some(&mut result),
        )
    };
    if delivered.0 == 0 {
        // SAFETY: GetLastError 只读当前线程的最后错误码。
        let code = unsafe { GetLastError() }.0;
        return Err(PowerError::Send(code));
    }
    let _ = io::Error::last_os_error();
    Ok(())
}

fn power_lparam(on: bool) -> isize {
    if on { -1 } else { 2 }
}
```

`lib.rs` 增加 `pub mod power;`。

- [ ] **Step 4: 跑测试确认通过**

Run: `cargo test -p reachly-capture-win power`
Expected: 2 passed。

- [ ] **Step 5: 提交**

```bash
git add crates/reachly-capture-win/src/power.rs crates/reachly-capture-win/src/lib.rs
git commit -m "feat(capture): add the display power primitive"
```

---

### Task 2: 关屏策略与 Win32 适配

**Files:**
- Create: `crates/reachly-client/src/screen.rs`
- Modify: `crates/reachly-client/src/lib.rs`
- Test: `crates/reachly-client/src/screen.rs`（模块内测试）

**Interfaces:**
- Consumes: `reachly_capture_win::power::set_display`；`crate::ui_state::AgentCard`。
- Produces:
  - `pub trait DisplayPower { fn set(&self, on: bool) -> Result<(), String>; }`
  - `pub trait Hotkey { fn register(&mut self) -> Result<(), String>; fn unregister(&mut self); }`
  - `pub struct ScreenPolicy`：`new()`、`is_active()`、`activate(now: Duration, last_input: u32)`、`deactivate()`、`on_tick(now: Duration, last_input: u32) -> Tick`
  - `pub enum Tick { None, TurnOff }`
  - `pub enum ScreenEvent { Off, HotkeyUnavailable, PowerFailed }`
  - `pub struct ScreenGuard`：`new(power: Box<dyn DisplayPower>, hotkey: Box<dyn Hotkey>)`、`update(should_off: bool, now: Duration, last_input: u32) -> Option<ScreenEvent>`、`deactivate(&mut self)`
  - `pub struct WindowsDisplayPower; impl DisplayPower`
  - `pub struct WindowsHotkey`：`new(hwnd: HWND)`
  - `pub const ESCAPE_HOTKEY_ID: i32 = 0x4D37;`
  - `pub fn should_turn_off(enabled: bool, agent: &AgentCard) -> bool`
  - `pub fn last_input_tick() -> u32`
  - `pub fn ensure_display_on() -> Result<(), String>`

- [ ] **Step 1: 写失败测试**

```rust
fn connected() -> AgentCard {
    AgentCard::Connected { password: "12345678".to_owned() }
}

#[test]
fn only_a_connected_agent_with_the_setting_on_turns_the_screen_off() {
    assert!(should_turn_off(true, &connected()));
    assert!(!should_turn_off(false, &connected()));
    assert!(!should_turn_off(true, &AgentCard::Waiting { password: "12345678".to_owned() }));
    assert!(!should_turn_off(true, &AgentCard::Stopping));
}
```

```rust
#[derive(Default)]
struct FakePower {
    calls: std::sync::Mutex<Vec<bool>>,
    fail: bool,
}
impl DisplayPower for FakePower {
    fn set(&self, on: bool) -> Result<(), String> {
        self.calls.lock().unwrap().push(on);
        if self.fail { Err("power failed".to_owned()) } else { Ok(()) }
    }
}

#[derive(Default)]
struct FakeHotkey {
    registered: bool,
    calls: std::sync::Mutex<Vec<&'static str>>,
    fail: bool,
}
impl Hotkey for FakeHotkey {
    fn register(&mut self) -> Result<(), String> {
        self.calls.lock().unwrap().push("register");
        if self.fail { return Err("hotkey busy".to_owned()); }
        self.registered = true;
        Ok(())
    }
    fn unregister(&mut self) {
        self.calls.lock().unwrap().push("unregister");
        self.registered = false;
    }
}

#[test]
fn activation_registers_the_hotkey_then_turns_the_display_off() {
    let power = std::sync::Arc::new(FakePower::default());
    let hotkey = std::sync::Arc::new(std::sync::Mutex::new(FakeHotkey::default()));
    // 用 Arc 包装的适配器把两个 fake 交给 guard；测试里读取 calls。
    // 具体适配器名在实现步骤 3 给出。
}

#[test]
fn new_input_turns_the_display_off_again() { /* 激活后 update(true, 1s, 7) → None；update(true, 1.1s, 8) → None 且多一次 set(false) */ }

#[test]
fn one_second_without_input_is_a_fallback_turn_off() { /* update(true, 2.1s, 7) 多一次 set(false) */ }

#[test]
fn deactivation_turns_the_display_on_and_unregisters() { /* update(false, ...) → set(true), unregister */ }

#[test]
fn a_busy_hotkey_blocks_screen_off_and_does_not_touch_the_display() { /* register fail → HotkeyUnavailable，power.calls 为空；再 update(true) 不重试；update(false) 清 blocked */ }

#[test]
fn a_power_failure_unregisters_and_reports_once() { /* set(false) fail → PowerFailed，unregister 调用，blocked */ }
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p reachly-client screen`
Expected: 编译失败，`screen` 模块不存在。

- [ ] **Step 3: 实现**

- `ScreenPolicy::on_tick`：`!active` → `Tick::None`；`last_input != self.last_input` 或
  `now.saturating_sub(self.last_off) >= Duration::from_secs(1)` → 更新 `last_input`/`last_off` 并返回 `Tick::TurnOff`；否则 `Tick::None`。
- `ScreenGuard::update`：
  1. `!should_off`：若 active 则 `deactivate()`；`blocked = false`；返回 `None`。
  2. `blocked`：返回 `None`。
  3. active：`on_tick` 要关且 `power.set(false)` 失败 → `deactivate()`、`blocked = true`、返回 `Some(PowerFailed)`；否则 `None`。
  4. 未 active：`hotkey.register()` 失败 → `blocked = true`、`Some(HotkeyUnavailable)`；`power.set(false)` 失败 → `hotkey.unregister()`、`blocked = true`、`Some(PowerFailed)`；成功 → `policy.activate(now, last_input)`、`Some(Off)`。
- `ScreenGuard::deactivate`：`hotkey.unregister()`；若 active 则 `let _ = power.set(true);`；`policy.deactivate()`。
- `Drop`：`self.deactivate()`。
- `WindowsDisplayPower::set`：`reachly_capture_win::power::set_display(on).map_err(|e| e.to_string())`。
- `WindowsHotkey::register`：`RegisterHotKey(Some(self.hwnd), ESCAPE_HOTKEY_ID, MOD_CONTROL | MOD_ALT | MOD_SHIFT, VK_F12.0 as u32)`，错误转字符串；`unregister` 调 `UnregisterHotKey` 并忽略错误。
- `last_input_tick`：`LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 }`；`GetLastInputInfo(&mut info)` 失败返回 0。
- `ensure_display_on`：`WindowsDisplayPower.set(true)`。
- `lib.rs` 增加 `pub mod screen;`。

- [ ] **Step 4: 跑测试确认通过**

Run: `cargo test -p reachly-client screen`
Expected: 全部通过。

- [ ] **Step 5: 提交**

```bash
git add crates/reachly-client/src/screen.rs crates/reachly-client/src/lib.rs
git commit -m "feat(client): add the screen-off policy and Win32 adapters"
```

---

### Task 3: 配置字段、Startup 路径与引擎参数

**Files:**
- Modify: `crates/reachly-client/src/config.rs`
- Modify: `crates/reachly-client/src/shell.rs`（`Startup` 与 `agent_args` 调用）
- Modify: `crates/reachly-client/src/main.rs`（`Startup` 构造）
- Modify: `crates/reachly-client/src/settings.rs`（`SettingsForm` 保留两个新字段）
- Test: 各模块内测试

**Interfaces:**
- Produces:
  - `Config { screen_off: bool, fixed_password: bool }`
  - `Config::agent_args(&self, identity: &Path, password: &Path) -> Vec<String>`（fixed 时在 `--identity` 之后、`--events` 之前加 `--fixed-password <path>`）
  - `Startup { password_path: PathBuf }`
  - `SettingsForm` 私有字段 `screen_off`、`fixed_password`，`build` 原样带回

- [ ] **Step 1: 写失败测试**

`config.rs`：

```rust
#[test]
fn defaults_keep_screen_off_and_fixed_password_off() {
    let config = Config::default();
    assert!(!config.screen_off);
    assert!(!config.fixed_password);
}

#[test]
fn the_new_flags_round_trip_through_the_ini() {
    let config = Config { screen_off: true, fixed_password: true, ..Config::default() };
    let parsed = Config::parse(&config.to_ini()).expect("parse the serialized config");
    assert_eq!(parsed, config);
    assert!(config.to_ini().contains("[privacy]"));
    assert!(config.to_ini().contains("screen_off=true"));
    assert!(config.to_ini().contains("[security]"));
    assert!(config.to_ini().contains("fixed_password=true"));
}

#[test]
fn a_fixed_password_adds_its_path_before_events() {
    let config = Config { fixed_password: true, ..Config::default() };
    let args = config.agent_args(Path::new("id.key"), Path::new("pw.key"));
    let flag = args.iter().position(|a| a == "--fixed-password").expect("flag");
    assert_eq!(args[flag + 1], "pw.key");
    assert_eq!(args.last().map(String::as_str), Some("--events"));
}
```

`settings.rs`：`SettingsForm::new` 之后 `form.build(1).expect("valid")` 的两个字段与输入配置相同。

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p reachly-client config settings`
Expected: 编译失败，字段/参数不存在。

- [ ] **Step 3: 实现**

- `Config` 加两个 `bool` 字段；`Default` 为 `false`；`apply` 接受 `"screen_off"` / `"fixed_password"`
  （只接受 `true`/`false`，否则 `ConfigError::Invalid`）；`to_ini` 增加：
  ```ini
  [privacy]
  screen_off=false

  [security]
  fixed_password=false
  ```
- `agent_args` 增加 `password: &Path` 参数；`fixed_password` 为真时 push `--fixed-password` 与路径。
- `Startup` 加 `password_path: PathBuf`；`main.rs` 用 `data_dir.join("password.key")`；`shell.rs` 的 `agent_args` 调用传 `&self.startup.password_path`。
- `SettingsForm` 加私有字段并在 `new`/`build` 中保留；不添加控件（Task 8 再做 UI）。
- 更新所有 `Config { ... }` 字面量与 `Startup { ... }` 字面量（编译器会指出）。

- [ ] **Step 4: 跑测试确认通过**

Run: `cargo test -p reachly-client`
Expected: 全部通过。

- [ ] **Step 5: 提交**

```bash
git add crates/reachly-client/src/config.rs crates/reachly-client/src/shell.rs crates/reachly-client/src/main.rs crates/reachly-client/src/settings.rs
git commit -m "feat(client): add screen-off and fixed-password config keys"
```

---

### Task 4: 外壳接上关屏

**Files:**
- Modify: `crates/reachly-client/src/shell.rs`
- Test: `screen.rs` 的 `should_turn_off`（Task 2 已覆盖）；外壳 Win32 行为手工验收

**Interfaces:**
- Consumes: `crate::screen::{ScreenGuard, ScreenEvent, WindowsDisplayPower, WindowsHotkey, should_turn_off, last_input_tick, ensure_display_on, ESCAPE_HOTKEY_ID}`。
- Produces: `ShellState { screen: Option<ScreenGuard>, started: Instant }`；`WM_HOTKEY` 处理；`run` 启动时 `ensure_display_on()`。

- [ ] **Step 1: 写失败测试**

`screen.rs` 的 `should_turn_off` 已在 Task 2 覆盖；本任务再加一个纯函数测试（放在 `shell.rs` 的 `#[cfg(test)]`）：

```rust
#[test]
fn the_screen_setting_is_only_effective_when_the_agent_is_connected() {
    use crate::ui_state::AgentCard;
    assert!(crate::screen::should_turn_off(true, &AgentCard::Connected { password: "1".into() }));
    assert!(!crate::screen::should_turn_off(false, &AgentCard::Connected { password: "1".into() }));
}
```

- [ ] **Step 2: 跑测试确认失败（如果函数签名未定）**

Run: `cargo test -p reachly-client the_screen_setting_is_only_effective`
Expected: 通过或编译失败；若编译失败，先按 Task 2 的接口修正。

- [ ] **Step 3: 实现**

- `ShellState` 加 `screen: Option<ScreenGuard>`、`started: Instant`；`ShellState::new` 初始化 `screen: None`、`started: Instant::now()`。
- `ShellState::tick` 末尾调用 `self.update_screen()`。
- `update_screen`：
  ```rust
  fn update_screen(&mut self) {
      let should_off = should_turn_off(
          self.startup.config.screen_off,
          &self.model.agent,
      );
      let mut guard = match self.screen.take() {
          Some(guard) => guard,
          None => ScreenGuard::new(
              Box::new(WindowsDisplayPower),
              Box::new(WindowsHotkey::new(self.hwnd)),
          ),
      };
      let event = guard.update(should_off, self.started.elapsed(), last_input_tick());
      self.screen = Some(guard);
      match event {
          Some(ScreenEvent::HotkeyUnavailable) => self.show_notice(SCREEN_HOTKEY_BUSY),
          Some(ScreenEvent::PowerFailed) => self.show_notice(SCREEN_POWER_FAILED),
          _ => {}
      }
  }
  ```
  常量：`SCREEN_HOTKEY_BUSY = "无法关闭屏幕：逃生热键被占用"`、`SCREEN_POWER_FAILED = "无法关闭屏幕：系统调用失败"`。
- `WM_TIMER` 不变（`tick` 里已经调用）。
- 窗口过程加 `WM_HOTKEY`：
  ```rust
  WM_HOTKEY => {
      if wparam.0 as i32 == ESCAPE_HOTKEY_ID
          && let Some(state) = unsafe { state_pointer(hwnd).as_mut() }
      {
          state.handle_click(ID_STOP);
      }
      LRESULT(0)
  }
  ```
- `run` 在创建窗口前：
  ```rust
  if let Err(error) = ensure_display_on() {
      debug!(%error, "could not restore the display power state on startup");
  }
  ```
- `ShellState::shutdown_engines` 或 `Drop` 不需要额外处理：`ScreenGuard` 的 `Drop` 会关屏恢复。

- [ ] **Step 4: 跑测试确认通过**

Run: `cargo test -p reachly-client`
Expected: 全部通过。

- [ ] **Step 5: 手工冒烟（可选，验收时必做）**

Run（管理员不需要）：
```powershell
$env:PATH = "C:\Users\huage\.cargo\bin;C:\msys64\mingw64\bin;$env:PATH"
cargo run -p reachly-client -- --engine agent --password 12345678 --events
```
确认启动时显示器保持点亮；Ctrl-C 退出后仍然点亮。

- [ ] **Step 6: 提交**

```bash
git add crates/reachly-client/src/shell.rs
git commit -m "feat(client): turn the display off while a controller is connected"
```

---

### Task 5: 开机自启对账与主界面开关

**Files:**
- Modify: `crates/reachly-client/src/startup.rs`
- Modify: `crates/reachly-client/src/shell.rs`
- Modify: `crates/reachly-client/src/settings.rs`
- Test: `startup.rs` 模块内测试

**Interfaces:**
- Produces:
  - `pub fn sync(autostart: &mut dyn Autostart, enabled: bool) -> Result<(), String>`
  - `pub fn apply(enabled: bool) -> Result<(), String>`（`current_exe` + `RegistryAutostart`）
  - `ID_AUTOSTART: i32 = 1007`（`shell.rs` 私有）
  - `Controls.autostart: HWND`
  - `Automstart` 主界面复选框文案「登录 Windows 时自动启动」

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn sync_enables_and_disables_idempotently() {
    let mut autostart = FakeAutostart::default();
    sync(&mut autostart, true).expect("enable");
    assert!(autostart.enabled);
    sync(&mut autostart, true).expect("enable again");
    sync(&mut autostart, false).expect("disable");
    assert!(!autostart.enabled);
    assert_eq!(autostart.calls, vec![true, true, false]);
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p reachly-client startup`
Expected: 编译失败，`sync` 不存在。

- [ ] **Step 3: 实现**

- `startup.rs`：
  ```rust
  pub fn sync(autostart: &mut dyn Autostart, enabled: bool) -> Result<(), String> {
      autostart.set(enabled)
  }

  pub fn apply(enabled: bool) -> Result<(), String> {
      let exe = std::env::current_exe().map_err(|e| format!("cannot locate the executable: {e}"))?;
      sync(&mut RegistryAutostart::new(exe), enabled)
  }
  ```
- `shell.rs`：
  - `ID_AUTOSTART: i32 = 1007`；`AUTOSTART: Dip = Dip { x: MARGIN + 96, y: 560, width: 200, height: 30 }`。
  - `Controls` 加 `autostart: HWND`；`create_controls` 用 `create_button(..., "登录 Windows 时自动启动", ID_AUTOSTART, BS_AUTOCHECKBOX as i32)?`（`BS_AUTOCHECKBOX` 是 `BUTTON_STYLE`；用 `.0 as i32`）。
  - 加 `set_checkbox`/`checkbox_checked` 辅助（`BM_SETCHECK` / `BM_GETCHECK`）。
  - `sync_controls` 设置复选框状态为 `self.startup.config.autostart`。
  - `WM_COMMAND` 在 `ID_SETTINGS` 之外加 `ID_AUTOSTART` 分支，调用 `state.toggle_autostart()`。
  - `toggle_autostart`：
    1. `let enabled = checkbox_checked(self.controls.autostart);`
    2. 克隆 config、设置 `autostart`、`save`；失败 `show_error_box("无法保存设置，请重试。")`、`sync_controls()` 回退。
    3. 成功则替换 `self.startup.config`；`startup::apply(enabled)` 失败只弹提示（config 保留，下次启动对账）。
    4. `sync_controls()`、`invalidate()`。
  - `run` 启动时：`if let Err(error) = startup::apply(startup.config.autostart) { warn!(%error, ...); }`。
- `settings.rs`：`handle_save` 的自启写入改为 `crate::startup::apply(config.autostart)`；删除本模块的 `apply_autostart` 与 `RegistryAutostart` 导入。
- 更新 `settings.rs` 里 `crate::startup::{Autostart, RegistryAutostart}` 的导入（只留需要的）。

- [ ] **Step 4: 跑测试确认通过**

Run: `cargo test -p reachly-client`
Expected: 全部通过。

- [ ] **Step 5: 提交**

```bash
git add crates/reachly-client/src/startup.rs crates/reachly-client/src/shell.rs crates/reachly-client/src/settings.rs
git commit -m "feat(client): reconcile the autostart value and expose it on the main window"
```

---

### Task 6: DPAPI 原语抽取与固定密码存储

**Files:**
- Create: `crates/reachly-agent/src/dpapi.rs`
- Create: `crates/reachly-agent/src/password.rs`
- Modify: `crates/reachly-agent/src/identity.rs`
- Modify: `crates/reachly-agent/src/lib.rs`
- Test: `password.rs` 模块内测试；`identity.rs` 现有测试保持

**Interfaces:**
- Produces:
  - `pub const MAGIC: [u8; 8] = *b"RCHLPW1\0";`
  - `pub enum PasswordError { Invalid, Corrupt(String), Io(String), Crypto(String) }`
  - `pub trait PasswordStore { fn load(&self) -> Result<Option<String>, PasswordError>; fn save(&self, password: &str) -> Result<(), PasswordError>; fn delete(&self) -> Result<(), PasswordError>; }`
  - `pub struct DpapiPasswordStore { path: PathBuf }` + `new`
  - `pub struct MemoryPasswordStore` + `new` / `with_corrupt`
  - `pub fn validate(password: &str) -> bool`
- `dpapi.rs`（模块私有）：
  - `pub(crate) fn protect(plaintext: &[u8], description: PCWSTR) -> Result<Vec<u8>, String>`
  - `pub(crate) fn unprotect(blob: &[u8]) -> Result<Vec<u8>, String>`
  - `pub(crate) fn wipe(bytes: &mut [u8])`

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn only_eight_ascii_digits_are_a_valid_fixed_password() {
    assert!(validate("12345678"));
    assert!(!validate("1234567"));
    assert!(!validate("123456789"));
    assert!(!validate("1234567a"));
    assert!(!validate("１２３４５６７８"));
}

#[test]
fn a_memory_store_round_trips_and_deletes() {
    let store = MemoryPasswordStore::new();
    assert_eq!(store.load().expect("load"), None);
    store.save("87654321").expect("save");
    assert_eq!(store.load().expect("load"), Some("87654321".to_owned()));
    store.delete().expect("delete");
    assert_eq!(store.load().expect("load"), None);
}

#[test]
fn saving_rejects_a_password_of_the_wrong_shape() {
    let store = MemoryPasswordStore::new();
    assert!(matches!(store.save("1234567"), Err(PasswordError::Invalid)));
    assert_eq!(store.load().expect("load"), None);
}

#[test]
fn a_foreign_magic_is_reported_as_corrupt() {
    let dir = temp_dir("password-foreign-magic");
    let path = dir.join("password.key");
    std::fs::write(&path, b"NOTRCHLP-and-then-some").expect("write");
    let store = DpapiPasswordStore::new(&path);
    assert!(matches!(store.load(), Err(PasswordError::Corrupt(_))));
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p reachly-agent password`
Expected: 编译失败，`password` 模块不存在。

- [ ] **Step 3: 实现**

- 把 `identity.rs` 里的 `DpapiBlob`、`protect`、`unprotect`、`wipe`、`temporary_path` 移到 `dpapi.rs`；`protect`/`unprotect` 的错误改为 `String`，`description` 参数化；`identity.rs` 调用 `dpapi::protect(&plaintext, w!("Reachly device identity"))` 与 `dpapi::unprotect(...)`，测试不变。
- `lib.rs` 加 `mod dpapi; pub mod password;` 并把 `password` 的公开项 re-export。
- `password.rs`：
  - `DpapiPasswordStore::load`：`fs::read`；`NotFound` → `Ok(None)`；长度 ≤ 8 或魔数不符 → `Corrupt`；`unprotect` 失败 → `Corrupt`；UTF-8 失败或 `!validate` → `Corrupt`。
  - `save`：`validate` 失败 → `Invalid`；`dpapi::protect(password.as_bytes(), w!("Reachly fixed password"))`；魔数 + blob；创建父目录；临时文件 + rename；明文 `Vec` 用 `dpapi::wipe` 清零。
  - `delete`：`remove_file`；`NotFound` 成功；其它 `Io`。
  - `MemoryPasswordStore` 用 `Mutex<Option<String>>`；`Debug` 手写，密码渲染为 `<redacted>`。
  - `with_corrupt` 的 `load` 返回 `Corrupt`。
- `save` 的临时文件路径复用 `dpapi::temporary_path`（把它从 `identity.rs` 移过去或公开 `pub(crate)`）。

- [ ] **Step 4: 跑测试确认通过**

Run: `cargo test -p reachly-agent password identity`
Expected: 全部通过；identity 的 DPAPI 测试仍标 `#[ignore]`。

- [ ] **Step 5: 提交**

```bash
git add crates/reachly-agent/src/dpapi.rs crates/reachly-agent/src/password.rs crates/reachly-agent/src/identity.rs crates/reachly-agent/src/lib.rs
git commit -m "feat(agent): store the fixed password behind DPAPI"
```

---

### Task 7: 引擎 `--fixed-password` 与认证失败冷却

**Files:**
- Modify: `crates/reachly-agent/src/app.rs`
- Modify: `crates/reachly-agent/src/main.rs`
- Modify: `crates/reachly-session/src/config.rs`
- Modify: `crates/reachly-session/src/agent.rs`
- Modify: `crates/reachly-session/Cargo.toml`（dev-dependency 加 `test-util`，若采用 paused-time 测试）
- Test: 各模块内测试

**Interfaces:**
- `AgentOptions { fixed_password: Option<PathBuf> }`（`Default` 为 `None`）
- `parse_options` 接受 `--fixed-password <path>`；与 `--password` 互斥；空路径报错
- `session_config` 在 `fixed_password.is_some()` 时设 `rejection_delay = Duration::from_secs(2)`
- `SessionConfig { rejection_delay: Duration }`（默认 `Duration::ZERO`）
- `AgentSession::accept_one` 在密码拒绝（`run_session` 返回 `Ok(None)`）后 `sleep(rejection_delay)`

- [ ] **Step 1: 写失败测试**

`app.rs`：

```rust
#[test]
fn a_fixed_password_flag_is_parsed_and_conflicts_with_password() {
    let options = parse_options(args(&["--fixed-password", "pw.key"])).expect("parse");
    assert_eq!(options.fixed_password, Some(PathBuf::from("pw.key")));

    let conflict = parse_options(args(&["--password", "12345678", "--fixed-password", "pw.key"]))
        .expect_err("conflict");
    assert!(conflict.contains("mutually exclusive"), "{conflict}");
}

#[test]
fn a_fixed_password_sets_the_rejection_delay() {
    let options = AgentOptions {
        fixed_password: Some(PathBuf::from("pw.key")),
        ..AgentOptions::default()
    };
    assert_eq!(session_config(&options).rejection_delay, Duration::from_secs(2));
    assert_eq!(session_config(&AgentOptions::default()).rejection_delay, Duration::ZERO);
}
```

`config.rs`：`assert_eq!(SessionConfig::default().rejection_delay, Duration::ZERO);`

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p reachly-agent fixed_password ; cargo test -p reachly-session rejection_delay`
Expected: 编译失败，字段不存在。

- [ ] **Step 3: 实现**

- `AgentOptions` 加 `fixed_password: Option<PathBuf>`；`Default` 为 `None`；所有测试里的 `AgentOptions { ... }` 字面量补 `fixed_password: None`。
- `parse_options`：
  ```rust
  "--fixed-password" => {
      let path = next_value(&mut args, "--fixed-password")?;
      if path.is_empty() { return Err("--fixed-password must not be empty".to_owned()); }
      options.fixed_password = Some(PathBuf::from(path));
  }
  ```
  循环后：若 `password.is_some() && fixed_password.is_some()` → `Err("--password and --fixed-password are mutually exclusive")`。
- `session_config`：`if options.fixed_password.is_some() { config.rejection_delay = Duration::from_secs(2); }`。
- `app::run` 的密码选择：
  ```rust
  let password = match (options.password.as_deref(), options.fixed_password.as_deref()) {
      (Some(password), _) => password.to_owned(),
      (None, Some(path)) => fatal_on(out, ErrorCode::Config, load_fixed_password(path))?,
      (None, None) => fatal_on(out, ErrorCode::Internal, random_one_time_password())?,
  };
  ```
  新增：
  ```rust
  fn load_fixed_password(path: &Path) -> Result<String, String> {
      match DpapiPasswordStore::new(path).load() {
          Ok(Some(password)) => Ok(password),
          Ok(None) => Err(format!("the fixed password file {} is missing", path.display())),
          Err(error) => Err(error.to_string()),
      }
  }
  ```
- `main.rs` 的 usage 加一行：
  `  --fixed-password <path>     load the fixed password from this DPAPI file`
- `SessionConfig` 加 `pub rejection_delay: Duration`；`Default`/`with_ice_urls` 初始化为 `Duration::ZERO`；测试里的结构体更新式字面量（`..SessionConfig::default()`）不受影响。
- `agent.rs` 的 `accept_one`：在 `run_session` 返回 `Ok(None)` 后、`tracing::info!("controller was rejected...")` 前：
  ```rust
  if !self.config.rejection_delay.is_zero() {
      tokio::time::sleep(self.config.rejection_delay).await;
  }
  ```
- 若写 paused-time 测试：`Cargo.toml` 加 `tokio = { workspace = true, features = ["test-util"] }` 到 `[dev-dependencies]`，测试：
  ```rust
  #[tokio::test(start_paused = true)]
  async fn the_rejection_delay_really_waits() {
      let started = tokio::time::Instant::now();
      let handle = tokio::spawn(async { tokio::time::sleep(Duration::from_secs(2)).await; });
      tokio::time::advance(Duration::from_secs(2)).await;
      handle.await.expect("join");
      assert!(started.elapsed() >= Duration::from_secs(2));
  }
  ```

- [ ] **Step 4: 跑测试确认通过**

Run: `cargo test -p reachly-agent ; cargo test -p reachly-session rejection_delay`
Expected: 全部通过。

- [ ] **Step 5: 提交**

```bash
git add crates/reachly-agent/src/app.rs crates/reachly-agent/src/main.rs crates/reachly-session/src/config.rs crates/reachly-session/src/agent.rs crates/reachly-session/Cargo.toml
git commit -m "feat(agent): load a fixed password and slow down rejected attempts"
```

---

### Task 8: 设置窗口与外壳的固定密码/关屏 UI

**Files:**
- Modify: `crates/reachly-client/src/settings.rs`
- Modify: `crates/reachly-client/src/shell.rs`
- Modify: `crates/reachly-client/src/ui_state.rs`（密码提示的纯函数）
- Test: `settings.rs`、`ui_state.rs`、`shell.rs` 模块内测试

**Interfaces:**
- `SettingsForm`：`new(config: &Config, current_password: Option<&str>)`；`screen_off()` / `set_screen_off(bool)`；`fixed_password()` / `set_fixed_password(bool)`；`fixed_password_value()` / `set_fixed_password_value(&str)`；`build(display_count)` 校验固定密码
- `SettingsError::Password` 文案「固定密码需要 8 位数字」
- `settings::show(parent, dpi, current: &Config, current_password: Option<&str>) -> Option<Config>`
- `ui_state::password_labels(fixed: bool) -> (&'static str, &'static str)` → `("固定密码", "固定密码，重启后不变")` / `("临时密码", "本次开启有效，停止即失效")`
- `ShellState.agent_fixed_password: bool`（启动引擎时的配置快照）

- [ ] **Step 1: 写失败测试**

`settings.rs`：

```rust
#[test]
fn fixed_password_requires_eight_digits_when_enabled() {
    let mut form = SettingsForm::new(&Config::default(), None);
    form.set_fixed_password(true);
    form.set_fixed_password_value("1234567");
    assert_eq!(form.build(1).expect_err("short"), SettingsError::Password);
    form.set_fixed_password_value("12345678");
    assert!(form.build(1).expect("valid").fixed_password);
}

#[test]
fn fixed_password_is_ignored_when_disabled() {
    let mut form = SettingsForm::new(&Config::default(), None);
    form.set_fixed_password(false);
    form.set_fixed_password_value("");
    assert!(!form.build(1).expect("valid").fixed_password);
}

#[test]
fn screen_off_tracks_the_checkbox() {
    let mut form = SettingsForm::new(&Config::default(), None);
    assert!(!form.screen_off());
    form.set_screen_off(true);
    assert!(form.build(1).expect("valid").screen_off);
}
```

`ui_state.rs`：

```rust
#[test]
fn the_password_labels_follow_the_engine_setting() {
    assert_eq!(password_labels(true), ("固定密码", "固定密码，重启后不变"));
    assert_eq!(password_labels(false), ("临时密码", "本次开启有效，停止即失效"));
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p reachly-client settings password_labels`
Expected: 编译失败，方法/函数不存在。

- [ ] **Step 3: 实现**

- `settings.rs`：
  - `CLIENT_HEIGHT = 500`；新增布局常量（按 spec §5）：关屏复选框 `y=332`、固定密码复选框 `y=360`、密码输入 `y=384`、生成按钮同排；按钮行 `y=456`。
  - `SettingsForm` 新字段/方法；`build`：
    ```rust
    if self.fixed_password && !reachly_agent::password::validate(&self.fixed_password_value) {
        return Err(SettingsError::Password);
    }
    ```
    `Config { ..., screen_off: self.screen_off, fixed_password: self.fixed_password }`。
  - `show` 签名加 `current_password: Option<&str>`；`DialogState::new` 把它交给 `SettingsForm`。
  - 新控件 ID：`ID_SCREEN_OFF = 2106`、`ID_FIXED_PASSWORD = 2107`、`ID_FIXED_PASSWORD_EDIT = 2108`、`ID_GENERATE_PASSWORD = 2109`；`Controls` 字段；`create_controls` 创建复选框/EDIT/BUTTON；`set_control_font` 包含它们；`read_form` 读复选框与 EDIT。
  - 复选框切换时启用/禁用密码 EDIT 与生成按钮（`BN_CLICKED`）；生成按钮用 `reachly_agent::app::random_one_time_password()` 填 EDIT。
  - `handle_save`：
    1. `read_form` → `build`；
    2. 若 `config.fixed_password`，`DpapiPasswordStore::new(&data_dir().join("password.key")).save(form.fixed_password_value())`；失败弹「无法保存固定密码」并保持窗口打开；
    3. `config.save`；
    4. `startup::apply(config.autostart)`；
    5. 若 `!config.fixed_password`，`let _ = DpapiPasswordStore::new(path).delete();`（失败只 `debug!`）；
    6. `mark_closed`。
  - `SettingsError::Password` 的 `message()`。
- `ui_state.rs`：加 `pub fn password_labels(fixed: bool) -> (&'static str, &'static str)`。
- `shell.rs`：
  - `ShellState.agent_fixed_password: bool`，`ShellState::new` 为 `false`。
  - `apply_effects` 的 `SpawnAgent` 分支在启动引擎前：
    `self.agent_fixed_password = self.startup.config.fixed_password;`
  - `paint_double_buffered` 的密码区：`let (label, hint) = ui_state::password_labels(state.agent_fixed_password);`；`LABEL_PASSWORD` 画 `label`；hint 用返回值；无密码时 hint 保持「开启被控后生成」。
  - `WM_COMMAND` 的 `ID_SETTINGS` 分支：读配置时同时加载密码：
    ```rust
    let password = state.startup.config.fixed_password
        .then(|| DpapiPasswordStore::new(&state.startup.password_path).load().ok().flatten())
        .flatten();
    let inputs = (state.dpi, state.startup.config.clone(), password);
    ```
    `settings::show(hwnd, dpi, &current, password.as_deref())`；返回后 `state.startup.config = config; state.sync_controls(); state.show_notice(...); state.invalidate();`。
  - `agent_args` 已经传 `password_path`（Task 3）。

- [ ] **Step 4: 跑测试确认通过**

Run: `cargo test -p reachly-client`
Expected: 全部通过。

- [ ] **Step 5: 提交**

```bash
git add crates/reachly-client/src/settings.rs crates/reachly-client/src/shell.rs crates/reachly-client/src/ui_state.rs
git commit -m "feat(client): expose screen-off and fixed-password settings"
```

---

### Task 9: 控端全屏与输入抑制

**Files:**
- Modify: `crates/reachly-controller/src/window.rs`
- Test: `window.rs` 模块内测试

**Interfaces:**
- Produces:
  - `pub struct Fullscreen`（内部状态；`Window` 持有）
  - `Window::toggle_fullscreen(&mut self) -> Result<bool, WindowError>`
  - `Window::is_fullscreen(&self) -> bool`
  - `Window::set_pointer_over_overlay(&mut self, over: bool)`
  - `pub fn fullscreen_rect(monitor: RECT) -> (i32, i32, i32, i32)`
  - `pub fn suppresses_pointer(overlay: Rect, point: (i32, i32)) -> bool`
- `take_input_events` 在 `pointer_over_overlay` 时丢弃 `Move`/`Button`/`Wheel`，保留 `Key`/`ReleaseAll`。

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn fullscreen_covers_the_monitor_exactly() {
    let rect = RECT { left: 1920, top: 0, right: 3840, bottom: 1080 };
    assert_eq!(fullscreen_rect(rect), (1920, 0, 1920, 1080));
}

#[test]
fn a_point_inside_the_overlay_is_suppressed() {
    let rect = Rect { x: 100, y: 10, width: 112, height: 30 };
    assert!(suppresses_pointer(rect, (150, 20)));
    assert!(!suppresses_pointer(rect, (50, 20)));
    assert!(!suppresses_pointer(rect, (150, 50)));
}

#[test]
fn pointer_events_are_dropped_while_over_the_overlay() {
    // 构造 WindowState 的 InputBuffer 不适合；用纯 helper：
    // suppress_pointer_events(vec![Move, Button, Key, ReleaseAll], true) 只留 Key/ReleaseAll。
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p reachly-controller fullscreen suppresses_pointer`
Expected: 编译失败，函数不存在。

- [ ] **Step 3: 实现**

- `Fullscreen` 结构保存 `saved_placement: Option<WINDOWPLACEMENT>`、`saved_style: isize`、`active: bool`；`toggle(hwnd)`：
  - 进入：`GetWindowPlacement`；`GetWindowLongPtrW(GWL_STYLE)`；`MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST)`；`GetMonitorInfoW`；`SetWindowLongPtrW(GWL_STYLE, (WS_POPUP | WS_VISIBLE).0 as isize)`；`SetWindowPos(hwnd, None, rect.left, rect.top, width, height, SWP_NOZORDER | SWP_FRAMECHANGED | SWP_NOACTIVATE)`。
  - 退出：恢复 style；`SetWindowPlacement`；`SetWindowPos(..., SWP_NOZORDER | SWP_FRAMECHANGED | SWP_NOACTIVATE)`；清空保存值。
- `WindowState` 加 `fullscreen: Fullscreen`、`pointer_over_overlay: bool`；`Window::new` 初始化。
- `toggle_fullscreen`：`let active = self.state.fullscreen.toggle(self.hwnd)?; self.state.resized = true; Ok(active)`。
- `take_input_events`：
  ```rust
  pub fn take_input_events(&mut self) -> Vec<InputEvent> {
      let mut events = self.state.inputs.take();
      if self.state.pointer_over_overlay {
          events.retain(|event| !matches!(
              event,
              InputEvent::Move { .. } | InputEvent::Button { .. } | InputEvent::Wheel { .. }
          ));
      }
      events
  }
  ```
- `set_pointer_over_overlay` 设置标志。
- 纯函数 `fullscreen_rect`、`suppresses_pointer`、`suppress_pointer_events`；测试。

- [ ] **Step 4: 跑测试确认通过**

Run: `cargo test -p reachly-controller`
Expected: 全部通过。

- [ ] **Step 5: 提交**

```bash
git add crates/reachly-controller/src/window.rs
git commit -m "feat(controller): add fullscreen and pointer suppression"
```

---

### Task 10: 控端悬浮条

**Files:**
- Create: `crates/reachly-controller/src/overlay.rs`
- Modify: `crates/reachly-controller/src/lib.rs`
- Modify: `crates/reachly-controller/src/window.rs`
- Test: `overlay.rs` 模块内测试 + 手工验收

**Interfaces:**
- Produces:
  - `pub struct Overlay`：`new(owner: HWND, dpi: u32) -> Result<Self, OverlayError>`、`layout(owner: HWND, client: (u32, u32), dpi: u32)`、`set_fullscreen(bool)`、`set_visible(bool)`、`take_fullscreen_request() -> bool`、`screen_rect() -> Rect`、`destroy()`
  - `pub fn pill_rect(client: (u32, u32), dpi: u32, width_label: &str) -> Rect`
  - `pub fn pill_label(fullscreen: bool) -> &'static str`
  - `pub const OVERLAY_COLOR_KEY: COLORREF`
- `Window.overlay: Option<Overlay>`；`Window::pump` 更新布局/指针/可见性/全屏请求；`take_input_events` 使用 `pointer_over_overlay`。

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn the_pill_is_centered_on_the_top_edge() {
    let client = (1920, 1080);
    let rect = pill_rect(client, 96, pill_label(false));
    assert_eq!(rect.width, 112);
    assert_eq!(rect.height, 30);
    assert_eq!(rect.x, (1920 - 112) / 2);
    assert_eq!(rect.y, 10);
}

#[test]
fn the_fullscreen_label_is_wider() {
    assert_eq!(pill_label(true), "退出全屏");
    assert_eq!(pill_label(false), "全屏");
    let client = (1920, 1080);
    assert!(pill_rect(client, 96, pill_label(true)).width > pill_rect(client, 96, pill_label(false)).width);
}

#[test]
fn dpi_scales_the_pill() {
    let rect = pill_rect((1920, 1080), 144, pill_label(false));
    assert_eq!(rect.height, 45); // 30 * 144 / 96
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p reachly-controller overlay`
Expected: 编译失败，`overlay` 模块不存在。

- [ ] **Step 3: 实现**

- `overlay.rs`：
  - 注册类 `ReachlyOverlay`（`RegisterClassW`，`hbrBackground` 为空，`hCursor` = `IDC_HAND`）。
  - `Overlay::new`：`CreateWindowExW(WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, WS_POPUP, ..., owner)`；`SetLayeredWindowAttributes(hwnd, OVERLAY_COLOR_KEY, 0, LWA_COLORKEY)`；创建字体/画刷/pen；`GWLP_USERDATA` 存 `Box<OverlayState>`。
  - `OverlayState { fullscreen: bool, hover: bool, requested: bool, dpi: u32, font: HFONT, background: HBRUSH, hover_background: HBRUSH, key_brush: HBRUSH, border: HPEN, accent: HPEN }`；`Drop` 删除 GDI 对象。
  - `WM_PAINT`：`GetClientRect`；`FillRect(key_brush)`；`RoundRect` 背景与边框；`SetBkMode(TRANSPARENT)`；`DrawTextW` 标签（`DT_CENTER | DT_VCENTER | DT_SINGLELINE`）；四角图标用 `MoveToEx`/`LineTo` 或 `FillRect` 小矩形。
  - `WM_ERASEBKGND` 返回 1。
  - `WM_MOUSEMOVE`：首次 `TrackMouseEvent(TME_LEAVE)`；`hover = true`；`InvalidateRect`。
  - `WM_MOUSELEAVE`：`hover = false`；`InvalidateRect`。
  - `WM_LBUTTONUP`：`requested = true`。
  - `Overlay::layout`：`pill_rect`；`ClientToScreen(owner, POINT)`；`SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE)`；尺寸/DPI 变化时重建字体。
  - `set_visible`：`ShowWindow(SW_SHOWNA/SW_HIDE)`。
  - `screen_rect`：`GetWindowRect` 转 `Rect`。
  - `take_fullscreen_request`：读并清 `requested`。
  - `destroy`：清 `GWLP_USERDATA`、`DestroyWindow`。
- `window.rs`：
  - `Window` 加 `overlay: Option<Overlay>`、`pointer_over_overlay: bool`。
  - `Window::new` 在 `refresh_client_size()` 之后尝试 `Overlay::new(hwnd, dpi)`；失败 `debug!` 并 `None`，不阻断窗口。
  - `Window::pump` 末尾：
    ```rust
    let dpi = unsafe { GetDpiForWindow(self.hwnd) };
    if let Some(overlay) = self.overlay.as_mut() {
        overlay.layout(self.hwnd, self.state.client, dpi);
        let cursor = cursor_position();
        let over = suppresses_pointer(overlay.screen_rect(), cursor);
        self.set_pointer_over_overlay(over);
        let near_top = cursor.1 <= overlay_top_threshold(...);
        let visible = !self.state.fullscreen.is_active() || near_top || over;
        overlay.set_visible(visible);
        if overlay.take_fullscreen_request() {
            let _ = self.toggle_fullscreen();
            overlay.set_fullscreen(self.state.fullscreen.is_active());
        }
    }
    ```
  - 全屏切换后 `overlay.set_fullscreen(...)`、`overlay.layout(...)`。
  - `Window::Drop` 先 `if let Some(overlay) = self.overlay.as_mut() { overlay.destroy(); }` 再销毁主窗口。
- `lib.rs` 加 `pub mod overlay;` 并 re-export `Overlay`, `pill_rect`, `pill_label`。

- [ ] **Step 4: 跑测试确认通过**

Run: `cargo test -p reachly-controller`
Expected: 全部通过。

- [ ] **Step 5: 手工冒烟（验收时必做）**

用现有 `--test-input`/本地 signaling 拉起控端，确认：窗口顶部出现「全屏」按钮；点击进入无边框全屏；再点退出；鼠标在按钮上点击不改变远端画面。

- [ ] **Step 6: 提交**

```bash
git add crates/reachly-controller/src/overlay.rs crates/reachly-controller/src/lib.rs crates/reachly-controller/src/window.rs
git commit -m "feat(controller): add the floating fullscreen button"
```

---

### Task 11: 文档、验收与三条交付命令

**Files:**
- Modify: `docs/superpowers/specs/2026-12-04-reachly-remote-desktop-design.md`（§2/§3.1/§8/§10）
- Modify: `AGENTS.md`（§2 依赖表、§3 unsafe 例外）
- Modify: `README.txt`（`installer/README.txt` 或打包源）与 `installer/` 相关文案
- Create: `docs/m7-acceptance.md`
- Test: 三条命令 + 手工验收

**Interfaces:**
- 无新代码接口；记录 Task 1–10 的实际实现与验收证据。

- [ ] **Step 1: 更新 spec 与 AGENTS.md**

- 主 spec §2 增「M7 关屏/固定密码由外壳与 agent 分别承担」一段；§3.1 不新增 crate，只列出 `reachly-capture-win::power`、`reachly-client::screen`、`reachly-agent::password`、`reachly-controller::overlay`；§8 加 M7 行；§10 加「关屏不用虚拟显示器」「固定密码 8 位 + DPAPI」「悬浮条只做全屏」三条决策。
- AGENTS.md §2 在依赖表下补 M7 的模块边界（`reachly-client` 用 `capture-win::power`，`reachly-agent::password` 与 DPAPI，`reachly-controller::overlay` 只依赖 windows）；§3 的 unsafe 例外补 `reachly-client::screen`、`reachly-controller::overlay`。

- [ ] **Step 2: 更新 README 与安装包文案**

- 设置项从 5 项变 7 项，补「被控时关闭屏幕」「使用固定密码」。
- 隐私一节：固定密码存 DPAPI 文件、关闭时删除；关屏是显示器睡眠，不是虚拟显示器黑屏；被控时按 `Ctrl+Alt+Shift+F12` 停止并恢复。
- 主界面页脚的「登录 Windows 时自动启动」。
- 安装包 README 里的设置数量/隐私段落同步。

- [ ] **Step 3: 写 `docs/m7-acceptance.md`**

按 spec §7.2 的 10 条手工验收逐条记录：命令、实际输出、结论（证实/部分证实/未覆盖）。必须包含：
- 关屏 + 输入重关 + 热键停止；
- 固定密码跨重启/停止不变，关闭后恢复临时密码；
- 错误密码后 2 秒冷却；
- 自启删除 `Run` 值后自愈；
- 悬浮条全屏/退出/按钮上点击不落到远端；
- `Get-CimInstance Win32_Process` 命令行无密码；日志 grep 无密码明文。

- [ ] **Step 4: 跑三条命令**

```powershell
$env:PATH = "C:\Users\huage\.cargo\bin;C:\msys64\mingw64\bin;$env:PATH"
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Expected: 三条全部退出码 0；把输出摘要写进 `docs/m7-acceptance.md`。

- [ ] **Step 5: 提交**

```bash
git add docs/superpowers/specs/2026-12-04-reachly-remote-desktop-design.md AGENTS.md README.txt installer docs/m7-acceptance.md
git commit -m "docs(m7): record the comfort milestone and its acceptance"
```

---

## 自审记录（写计划时执行）

- **Spec 覆盖**：spec §3.1→Task 1/2/4；§3.2→Task 5；§3.3→Task 6/7/8；§3.4→Task 9/10；§5→Task 3/8；§6→Task 1/5/6/7；§7→Task 11。没有遗漏。
- **步骤粒度**：每个任务都有「失败测试 → 跑 → 实现 → 跑 → 提交」；实现步骤只给签名、常量和关键顺序，不写完整函数体。
- **类型一致**：`ScreenGuard::update` 的 `(bool, Duration, u32)`、`SettingsForm::new(&Config, Option<&str>)`、`Overlay::new(HWND, u32)`、`Config::agent_args(&Path, &Path)` 在各任务中一致。
- **Review Focus 对应测试**：1→Task 2（热键/电源失败）与 Task 4（不显示成功）；2→Task 7（`load_fixed_password` 缺失/损坏→Config fatal）；3→Task 8（关闭后删文件 + 配置为唯一开关）；4→Task 9（`fullscreen_rect`）与 Task 10（手工副屏）；5→Task 9（`suppresses_pointer` / 事件过滤）与 Task 10（手工按钮上点击）。
- **比例**：计划约 700 行，spec 约 300 行；代码块只放测试断言、签名与关键顺序，不转录实现。

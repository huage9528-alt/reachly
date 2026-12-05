//! 被控期间的显示器电源策略。
//!
//! 外壳在 50 ms tick 里喂入「当前是否应该关屏」、单调时间与 [`GetLastInputInfo`] 的 tick：
//!
//! - [`ScreenPolicy`] 是纯状态机，决定什么时候需要再次关闭显示器；
//! - [`ScreenGuard`] 把策略与 [`DisplayPower`] / [`Hotkey`] 两个接缝串起来，并在失败时降级；
//! - [`WindowsDisplayPower`] / [`WindowsHotkey`] 是生产实现（Win32），测试用 fake。
//!
//! # 安全边界
//!
//! 关屏是**尽力而为**的显示器睡眠，不是虚拟显示器。显示器/驱动可以忽略它，本地或远端注入的
//! 键鼠会把它重新点亮；所以策略在 `dwTime` 变化时再次关闭，并每秒兜底一次。若逃生热键注册
//! 失败，[`ScreenGuard`] **不会**关屏：屏幕黑着却无法停止被控是不可接受的。

use std::time::Duration;

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetLastInputInfo, LASTINPUTINFO, MOD_ALT, MOD_CONTROL, MOD_SHIFT, RegisterHotKey,
    UnregisterHotKey, VK_F12,
};

use crate::ui_state::AgentCard;

/// 逃生热键的 ID；外壳的 `WM_HOTKEY` 用它区分自家热键与其它窗口的消息。
pub const ESCAPE_HOTKEY_ID: i32 = 0x4D37;

/// 一次 tick 的决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tick {
    /// 不需要动作。
    None,
    /// 显示器可能又被点亮了，再关一次。
    TurnOff,
}

/// 屏幕上发生的、外壳需要给用户看的边沿事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenEvent {
    /// 本次 tick 刚刚关屏成功（外壳不需要提示）。
    Off,
    /// 逃生热键注册失败，本次被控期间不关屏。
    HotkeyUnavailable,
    /// 关屏/恢复调用失败，已降级为不关屏。
    PowerFailed,
}

/// 只有「被控已连接」且设置打开时才关屏；这是外壳 tick 的输入。
pub fn should_turn_off(enabled: bool, agent: &AgentCard) -> bool {
    enabled && matches!(agent, AgentCard::Connected { .. })
}

/// 纯策略：什么时候该再次关闭显示器。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenPolicy {
    active: bool,
    last_input: u32,
    last_off: Duration,
}

impl ScreenPolicy {
    /// 未激活的空策略。
    pub fn new() -> Self {
        Self {
            active: false,
            last_input: 0,
            last_off: Duration::ZERO,
        }
    }

    /// 是否正在保持关屏。
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// 激活：记录当前输入 tick 与关屏时刻，作为下一次比较的基准。
    pub fn activate(&mut self, now: Duration, last_input: u32) {
        self.active = true;
        self.last_input = last_input;
        self.last_off = now;
    }

    /// 取消激活。
    pub fn deactivate(&mut self) {
        self.active = false;
    }

    /// 每个 tick 调用一次；输入变化或距上次关屏 ≥1 秒时返回 [`Tick::TurnOff`]。
    pub fn on_tick(&mut self, now: Duration, last_input: u32) -> Tick {
        if !self.active {
            return Tick::None;
        }
        let input_changed = last_input != self.last_input;
        let fallback = now.saturating_sub(self.last_off) >= Duration::from_secs(1);
        if input_changed || fallback {
            self.last_input = last_input;
            self.last_off = now;
            Tick::TurnOff
        } else {
            Tick::None
        }
    }
}

impl Default for ScreenPolicy {
    fn default() -> Self {
        Self::new()
    }
}

/// 显示器电源的接缝；生产实现是 [`WindowsDisplayPower`]，测试用 fake。
pub trait DisplayPower {
    /// `on = false` 请求睡眠，`on = true` 请求恢复。
    fn set(&self, on: bool) -> Result<(), String>;
}

/// 逃生热键的接缝；生产实现是 [`WindowsHotkey`]，测试用 fake。
pub trait Hotkey {
    /// 注册热键；失败时调用方不得关屏。
    fn register(&mut self) -> Result<(), String>;

    /// 注销热键；未注册时调用也必须安全（幂等）。
    fn unregister(&mut self);
}

/// 关屏的状态机 + 两个 Win32 接缝。
///
/// 调用方每个 tick 调 [`ScreenGuard::update`]：`should_off` 来自
/// [`should_turn_off`]，`now` 是外壳启动以来的单调时间，`last_input` 是
/// [`GetLastInputInfo`] 的 `dwTime`。返回的 [`ScreenEvent`] 只在需要用户看见时出现。
pub struct ScreenGuard {
    power: Box<dyn DisplayPower>,
    hotkey: Box<dyn Hotkey>,
    policy: ScreenPolicy,
    /// 本次 `should_off` 期间已经失败过：不再重试，避免每 50 ms 弹一次提示。
    blocked: bool,
}

impl ScreenGuard {
    /// 用两个接缝构造；不注册热键、不动显示器。
    pub fn new(power: Box<dyn DisplayPower>, hotkey: Box<dyn Hotkey>) -> Self {
        Self {
            power,
            hotkey,
            policy: ScreenPolicy::new(),
            blocked: false,
        }
    }

    /// 驱动一次状态转换。
    pub fn update(
        &mut self,
        should_off: bool,
        now: Duration,
        last_input: u32,
    ) -> Option<ScreenEvent> {
        if !should_off {
            if self.policy.is_active() {
                self.deactivate();
            }
            self.blocked = false;
            return None;
        }
        if self.blocked {
            return None;
        }
        if self.policy.is_active() {
            if self.policy.on_tick(now, last_input) == Tick::TurnOff
                && self.power.set(false).is_err()
            {
                self.deactivate();
                self.blocked = true;
                return Some(ScreenEvent::PowerFailed);
            }
            return None;
        }
        if self.hotkey.register().is_err() {
            self.blocked = true;
            return Some(ScreenEvent::HotkeyUnavailable);
        }
        if self.power.set(false).is_err() {
            self.hotkey.unregister();
            self.blocked = true;
            return Some(ScreenEvent::PowerFailed);
        }
        self.policy.activate(now, last_input);
        Some(ScreenEvent::Off)
    }

    /// 立即恢复显示器并注销热键；幂等。
    pub fn deactivate(&mut self) {
        self.hotkey.unregister();
        if self.policy.is_active() {
            let _ = self.power.set(true);
        }
        self.policy.deactivate();
    }
}

impl Drop for ScreenGuard {
    fn drop(&mut self) {
        if self.policy.is_active() {
            self.deactivate();
        }
    }
}

/// 生产实现：调用 `reachly_capture_win::power::set_display`。
pub struct WindowsDisplayPower;

impl DisplayPower for WindowsDisplayPower {
    fn set(&self, on: bool) -> Result<(), String> {
        reachly_capture_win::power::set_display(on).map_err(|error| error.to_string())
    }
}

/// 生产实现：`RegisterHotKey` / `UnregisterHotKey`，热键为 `Ctrl+Alt+Shift+F12`。
pub struct WindowsHotkey {
    hwnd: HWND,
}

impl WindowsHotkey {
    /// 把热键登记到外壳自己的窗口上。
    pub fn new(hwnd: HWND) -> Self {
        Self { hwnd }
    }
}

impl Hotkey for WindowsHotkey {
    fn register(&mut self) -> Result<(), String> {
        // SAFETY: hwnd 是外壳自己的窗口，调用发生在外壳的消息线程；修饰键与 VK_F12 是常量，
        // 注册失败返回错误而不是崩溃；热键由同一线程的 UnregisterHotKey 注销。
        unsafe {
            RegisterHotKey(
                Some(self.hwnd),
                ESCAPE_HOTKEY_ID,
                MOD_CONTROL | MOD_ALT | MOD_SHIFT,
                VK_F12.0 as u32,
            )
        }
        .map_err(|error| format!("RegisterHotKey failed: {error}"))
    }

    fn unregister(&mut self) {
        // SAFETY: 同 register；注销一个未登记的热键只返回错误，忽略即可。
        let _ = unsafe { UnregisterHotKey(Some(self.hwnd), ESCAPE_HOTKEY_ID) };
    }
}

/// 当前用户的最后一次输入时间（毫秒 tick）；查询失败返回 0。
pub fn last_input_tick() -> u32 {
    let mut info = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: info 是本地已初始化的 out 参数；GetLastInputInfo 只写 cbSize/dwTime，
    // 不保留指针，调用期间 info 一直有效。
    if unsafe { GetLastInputInfo(&mut info) }.as_bool() {
        info.dwTime
    } else {
        0
    }
}

/// 启动时确保显示器是亮的：修复上一次外壳被强杀时留下的黑屏。
pub fn ensure_display_on() -> Result<(), String> {
    WindowsDisplayPower.set(true)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Clone, Default)]
    struct FakePower {
        calls: Arc<Mutex<Vec<bool>>>,
        fail: Arc<AtomicBool>,
    }

    impl FakePower {
        fn calls(&self) -> Vec<bool> {
            self.calls.lock().expect("power lock").clone()
        }
    }

    impl DisplayPower for FakePower {
        fn set(&self, on: bool) -> Result<(), String> {
            self.calls.lock().expect("power lock").push(on);
            if self.fail.load(Ordering::SeqCst) {
                Err("power failed".to_owned())
            } else {
                Ok(())
            }
        }
    }

    #[derive(Clone, Default)]
    struct FakeHotkey {
        calls: Arc<Mutex<Vec<&'static str>>>,
        fail: Arc<AtomicBool>,
    }

    impl FakeHotkey {
        fn calls(&self) -> Vec<&'static str> {
            self.calls.lock().expect("hotkey lock").clone()
        }
    }

    impl Hotkey for FakeHotkey {
        fn register(&mut self) -> Result<(), String> {
            self.calls.lock().expect("hotkey lock").push("register");
            if self.fail.load(Ordering::SeqCst) {
                Err("hotkey busy".to_owned())
            } else {
                Ok(())
            }
        }

        fn unregister(&mut self) {
            self.calls.lock().expect("hotkey lock").push("unregister");
        }
    }

    fn guard(power: &FakePower, hotkey: &FakeHotkey) -> ScreenGuard {
        ScreenGuard::new(Box::new(power.clone()), Box::new(hotkey.clone()))
    }

    fn connected() -> AgentCard {
        AgentCard::Connected {
            password: "12345678".to_owned(),
        }
    }

    #[test]
    fn only_a_connected_agent_with_the_setting_on_turns_the_screen_off() {
        assert!(should_turn_off(true, &connected()));
        assert!(!should_turn_off(false, &connected()));
        assert!(!should_turn_off(
            true,
            &AgentCard::Waiting {
                password: "12345678".to_owned()
            }
        ));
        assert!(!should_turn_off(true, &AgentCard::Stopping));
        assert!(!should_turn_off(true, &AgentCard::Idle));
    }

    #[test]
    fn activation_registers_the_hotkey_then_turns_the_display_off() {
        let power = FakePower::default();
        let hotkey = FakeHotkey::default();
        let mut guard = guard(&power, &hotkey);

        assert_eq!(
            guard.update(true, Duration::ZERO, 7),
            Some(ScreenEvent::Off)
        );
        assert_eq!(power.calls(), vec![false]);
        assert_eq!(hotkey.calls(), vec!["register"]);
    }

    #[test]
    fn new_input_turns_the_display_off_again() {
        let power = FakePower::default();
        let hotkey = FakeHotkey::default();
        let mut guard = guard(&power, &hotkey);
        guard.update(true, Duration::ZERO, 7);

        assert_eq!(guard.update(true, Duration::from_millis(500), 8), None);
        assert_eq!(power.calls(), vec![false, false]);
    }

    #[test]
    fn one_second_without_input_is_a_fallback_turn_off() {
        let power = FakePower::default();
        let hotkey = FakeHotkey::default();
        let mut guard = guard(&power, &hotkey);
        guard.update(true, Duration::ZERO, 7);

        assert_eq!(guard.update(true, Duration::from_millis(999), 7), None);
        assert_eq!(power.calls(), vec![false]);
        assert_eq!(guard.update(true, Duration::from_secs(1), 7), None);
        assert_eq!(power.calls(), vec![false, false]);
    }

    #[test]
    fn deactivation_turns_the_display_on_and_unregisters() {
        let power = FakePower::default();
        let hotkey = FakeHotkey::default();
        let mut guard = guard(&power, &hotkey);
        guard.update(true, Duration::ZERO, 7);

        assert_eq!(guard.update(false, Duration::from_secs(1), 7), None);
        assert_eq!(power.calls(), vec![false, true]);
        assert_eq!(hotkey.calls(), vec!["register", "unregister"]);
        assert!(!guard.policy.is_active());
    }

    #[test]
    fn a_busy_hotkey_blocks_screen_off_and_does_not_touch_the_display() {
        let power = FakePower::default();
        let hotkey = FakeHotkey::default();
        hotkey.fail.store(true, Ordering::SeqCst);
        let mut guard = guard(&power, &hotkey);

        assert_eq!(
            guard.update(true, Duration::ZERO, 7),
            Some(ScreenEvent::HotkeyUnavailable)
        );
        assert!(power.calls().is_empty());

        assert_eq!(guard.update(true, Duration::from_secs(1), 8), None);
        hotkey.fail.store(false, Ordering::SeqCst);
        assert_eq!(guard.update(false, Duration::from_secs(1), 8), None);
        assert_eq!(
            guard.update(true, Duration::from_secs(2), 9),
            Some(ScreenEvent::Off)
        );
    }

    #[test]
    fn a_power_failure_unregisters_and_blocks_retries() {
        let power = FakePower::default();
        let hotkey = FakeHotkey::default();
        power.fail.store(true, Ordering::SeqCst);
        let mut guard = guard(&power, &hotkey);

        assert_eq!(
            guard.update(true, Duration::ZERO, 7),
            Some(ScreenEvent::PowerFailed)
        );
        assert_eq!(power.calls(), vec![false]);
        assert_eq!(hotkey.calls(), vec!["register", "unregister"]);

        assert_eq!(guard.update(true, Duration::from_secs(1), 8), None);
        assert_eq!(power.calls(), vec![false]);
    }

    #[test]
    fn a_failed_reoff_restores_the_display_and_blocks() {
        let power = FakePower::default();
        let hotkey = FakeHotkey::default();
        let mut guard = guard(&power, &hotkey);
        guard.update(true, Duration::ZERO, 7);

        power.fail.store(true, Ordering::SeqCst);
        assert_eq!(
            guard.update(true, Duration::from_secs(1), 8),
            Some(ScreenEvent::PowerFailed)
        );
        assert_eq!(power.calls(), vec![false, false, true]);
        assert_eq!(hotkey.calls(), vec!["register", "unregister"]);
    }

    #[test]
    fn dropping_an_active_guard_restores_the_display() {
        let power = FakePower::default();
        let hotkey = FakeHotkey::default();
        {
            let mut guard = guard(&power, &hotkey);
            guard.update(true, Duration::ZERO, 7);
        }
        assert_eq!(power.calls(), vec![false, true]);
    }
}

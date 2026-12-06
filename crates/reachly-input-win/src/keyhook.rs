//! 低级键盘钩子：让 Windows 系统快捷键作用在**远端**。
//!
//! Raw Input 只能看见按键，拦不住系统动作：`Win` 会弹出开始菜单、`Alt+Tab` 会切本机窗口。
//! 因此会话窗口聚焦且处于「远端键盘」模式时，这里用 `WH_KEYBOARD_LL` 独占键盘：
//!
//! - 普通键：吞掉本机处理，按 `Key` 记录转发给受控端（远端由它自己的 OS 执行 `Ctrl+C` 等）；
//! - 系统组合键（`Win`、`Alt+Tab`、`Ctrl+Shift+Esc`、`Win+D` …）：同样吞掉并转发；
//! - 产品本地动作（`F11`、`Ctrl+Alt+1..9`、`Ctrl+Alt+Shift+L`）：吞掉并进本地动作队列；
//! - 窗口失焦或处于「本机键盘」模式：一律放行，钩子不改变本机行为。
//!
//! # 线程与代价
//!
//! 钩子必须在**装它的线程**上跑消息循环，所以这里起一个专用线程（`reachly-keyhook`），
//! 回调只做「判断 + 入队 + PostMessage」，绝不阻塞。窗口线程用
//! [`KeyHookShared::take_events`] / [`take_actions`](KeyHookShared::take_actions) 取走。
//!
//! # 已知限制
//!
//! `Ctrl+Alt+Del` 与 `Win+L` 是 SAS（Secure Attention Sequence），内核在钩子之前处理，
//! 任何用户态钩子都拦不住：前者会打开本机安全界面，后者会锁**本机**。这是 Windows 的
//! 硬限制，不是本模块的缺陷（设计 §3）。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicIsize, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use reachly_protocol::input::InputEvent;
use tracing::{debug, info};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_MENU, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetForegroundWindow, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT,
    LLKHF_EXTENDED, LLKHF_INJECTED, MSG, PostMessageW, PostThreadMessageW, SetWindowsHookExW,
    TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_KEYUP, WM_QUIT,
    WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use crate::error::InputError;

/// Posted to the controller window after a hook batch is queued.
pub const WM_APP_KEY_READY: u32 = WM_APP + 2;

/// 键盘归属模式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KeyboardMode {
    /// 按键发给远端（默认）。
    #[default]
    Remote,
    /// 按键留给本机；只有切换组合键仍被吞掉。
    Local,
}

impl KeyboardMode {
    const fn to_u8(self) -> u8 {
        match self {
            Self::Remote => 0,
            Self::Local => 1,
        }
    }

    const fn from_u8(value: u8) -> Self {
        if value == 1 {
            Self::Local
        } else {
            Self::Remote
        }
    }
}

/// 由本地执行、不转发给远端的动作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalAction {
    /// `F11`：切换无边框全屏。
    ToggleFullscreen,
    /// `Ctrl+Alt+1..9`：切换受控端显示器（0 起）。
    SelectDisplay(u8),
    /// `Ctrl+Alt+Shift+L`：在远端键盘 / 本机键盘之间切换。
    ToggleKeyboardMode,
}

/// 一个按键事件该走哪条路。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// 吞掉本机处理，并作为 `Key` 记录转发给远端。
    Forward,
    /// 吞掉，不转发（本地动作键的抬起、自动重复）。
    Swallow,
    /// 吞掉，并产出一个本地动作。
    Local(LocalAction),
    /// 不碰：交给系统与本机应用。
    PassThrough,
}

/// 一条键盘事件（钩子回调解析后的纯数据）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyEvent {
    /// 物理扫描码（与 ctrl 线格式一致）。
    pub scancode: u16,
    /// `RI_KEY_E0` 等价的扩展键标志。
    pub extended: bool,
    /// `true` = 按下。
    pub down: bool,
    /// 钩子报告的虚拟键码，只用于判断修饰键。
    pub vk: u16,
    /// 由 `SendInput` 等注入的事件：一律放行，避免把自己注入的键再转发一次。
    pub injected: bool,
}

/// 钩子自己维护的修饰键状态。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    /// Ctrl 是否按下。
    pub ctrl: bool,
    /// Alt 是否按下。
    pub alt: bool,
    /// Shift 是否按下。
    pub shift: bool,
}

impl Modifiers {
    /// 按一条事件更新状态；返回更新后的值。
    fn update(&mut self, event: KeyEvent) -> Self {
        let vk = event.vk;
        let pressed = event.down;
        if vk == VK_CONTROL.0 || vk == 0xA2 || vk == 0xA3 {
            self.ctrl = pressed;
        } else if vk == VK_MENU.0 || vk == 0xA4 || vk == 0xA5 {
            self.alt = pressed;
        } else if vk == VK_SHIFT.0 || vk == 0xA0 || vk == 0xA1 {
            self.shift = pressed;
        }
        *self
    }

    /// 从系统实时状态重建一次（焦点恢复、模式切换时对账用）。
    fn sync_from_async_state() -> Self {
        // SAFETY: GetAsyncKeyState only reads the state of the given virtual key.
        let down = |vk: u16| unsafe { GetAsyncKeyState(i32::from(vk)) } < 0;
        Self {
            ctrl: down(VK_CONTROL.0),
            alt: down(VK_MENU.0),
            shift: down(VK_SHIFT.0),
        }
    }
}

/// 扫描码：主键盘行 `1`..`9`，与 `reachly-controller::window::digit_vk` 同一张表。
const DIGIT_1: u16 = 0x02;
/// 主键盘行 `9`。
const DIGIT_9: u16 = 0x0A;
/// `L`（`Ctrl+Alt+Shift+L` 的最后一个键）。
const SCANCODE_L: u16 = 0x26;
/// `F11`。
const SCANCODE_F11: u16 = 0x57;

/// 纯状态机：把一条按键映射成 [`Route`]。
///
/// 只保存「本地动作键已经按下、它的抬起还要吞掉」这一份状态；修饰键由调用方传入。
/// 焦点丢失时 `foreground = false` 会清掉这份状态，避免下一轮把一次普通按键当成抬起吞掉。
#[derive(Debug, Default)]
pub struct KeyRouter {
    /// 按下被本地动作消费掉的键；它的抬起必须吞掉，不能给远端留一个孤立 key-up。
    armed: Option<u16>,
}

impl KeyRouter {
    /// 新建一个空路由器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前是否有本地动作键处于按下状态（诊断用）。
    pub fn armed(&self) -> Option<u16> {
        self.armed
    }

    /// 焦点或模式变化时清空状态。
    pub fn reset(&mut self) {
        self.armed = None;
    }

    /// 决定一条按键的去向。
    pub fn route(
        &mut self,
        event: KeyEvent,
        modifiers: Modifiers,
        foreground: bool,
        mode: KeyboardMode,
    ) -> Route {
        if event.injected {
            return Route::PassThrough;
        }
        if !foreground {
            self.armed = None;
            return Route::PassThrough;
        }
        let toggle = self.is_toggle(event, modifiers);
        if mode == KeyboardMode::Local {
            if toggle {
                if event.down {
                    self.armed = Some(event.scancode);
                    return Route::Local(LocalAction::ToggleKeyboardMode);
                }
                if self.armed == Some(event.scancode) {
                    self.armed = None;
                }
                return Route::Swallow;
            }
            return Route::PassThrough;
        }
        // 远端模式：本地动作键的抬起先吞掉，再处理普通键。
        if !event.down && self.armed == Some(event.scancode) {
            self.armed = None;
            return Route::Swallow;
        }
        if toggle {
            if event.down {
                self.armed = Some(event.scancode);
                return Route::Local(LocalAction::ToggleKeyboardMode);
            }
            return Route::Swallow;
        }
        if event.down {
            if let Some(index) = digit_shortcut(event, modifiers) {
                self.armed = Some(event.scancode);
                return Route::Local(LocalAction::SelectDisplay(index));
            }
            if event.scancode == SCANCODE_F11 && !event.extended {
                self.armed = Some(event.scancode);
                return Route::Local(LocalAction::ToggleFullscreen);
            }
        }
        Route::Forward
    }

    fn is_toggle(&self, event: KeyEvent, modifiers: Modifiers) -> bool {
        event.scancode == SCANCODE_L
            && !event.extended
            && modifiers.ctrl
            && modifiers.alt
            && modifiers.shift
    }
}

/// `Ctrl+Alt+<digit>` 的显示器序号（0 起），只认主键盘行、非扩展键。
fn digit_shortcut(event: KeyEvent, modifiers: Modifiers) -> Option<u8> {
    if !modifiers.ctrl || !modifiers.alt || event.extended {
        return None;
    }
    if (DIGIT_1..=DIGIT_9).contains(&event.scancode) {
        Some((event.scancode - DIGIT_1) as u8)
    } else {
        None
    }
}

/// 钩子线程与窗口线程共享的队列与状态。
#[derive(Debug, Default)]
struct HookQueue {
    events: VecDeque<InputEvent>,
    actions: VecDeque<LocalAction>,
}

#[derive(Debug)]
struct HookState {
    router: KeyRouter,
    modifiers: Modifiers,
}

/// 钩子线程与窗口线程之间的共享句柄。
#[derive(Debug)]
pub struct KeyHookShared {
    queue: Mutex<HookQueue>,
    state: Mutex<HookState>,
    mode: AtomicU8,
    wake_hwnd: AtomicIsize,
    foreground_hwnd: AtomicIsize,
}

impl KeyHookShared {
    fn new(foreground: HWND) -> Self {
        Self {
            queue: Mutex::new(HookQueue::default()),
            state: Mutex::new(HookState {
                router: KeyRouter::new(),
                modifiers: Modifiers::default(),
            }),
            mode: AtomicU8::new(KeyboardMode::Remote.to_u8()),
            wake_hwnd: AtomicIsize::new(0),
            foreground_hwnd: AtomicIsize::new(foreground.0 as isize),
        }
    }

    /// Take every queued remote key event, oldest first.
    pub fn take_events(&self) -> Vec<InputEvent> {
        let mut queue = self.lock_queue();
        queue.events.drain(..).collect()
    }

    /// Take every queued local action, oldest first.
    pub fn take_actions(&self) -> Vec<LocalAction> {
        let mut queue = self.lock_queue();
        queue.actions.drain(..).collect()
    }

    /// Queue one `ReleaseAll` after every event already queued.
    ///
    /// Called on focus loss and on every switch to [`KeyboardMode::Local`]: the remote must not
    /// keep a key held because the controller stopped forwarding before the key-up.
    pub fn push_release_all(&self) {
        self.lock_queue().events.push_back(InputEvent::ReleaseAll);
        self.wake();
    }

    /// Current keyboard mode.
    pub fn mode(&self) -> KeyboardMode {
        KeyboardMode::from_u8(self.mode.load(Ordering::Acquire))
    }

    /// Switch the keyboard mode and reset the modifier/armed state.
    pub fn set_mode(&self, mode: KeyboardMode) {
        if self.mode.swap(mode.to_u8(), Ordering::AcqRel) == mode.to_u8() {
            return;
        }
        self.reset_state();
        debug!(?mode, "keyboard mode changed");
    }

    /// Tell the hook which window must be foreground for remote keys to be swallowed.
    pub fn set_foreground_hwnd(&self, hwnd: HWND) {
        self.foreground_hwnd
            .store(hwnd.0 as isize, Ordering::Relaxed);
    }

    /// Tell the hook which window to wake with [`WM_APP_KEY_READY`].
    pub fn set_wake_hwnd(&self, hwnd: HWND) {
        self.wake_hwnd.store(hwnd.0 as isize, Ordering::Relaxed);
    }

    /// Clear router/modifier state; the next event re-learns it.
    pub fn reset_state(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.router.reset();
        state.modifiers = Modifiers::sync_from_async_state();
    }

    fn foreground(&self) -> HWND {
        HWND(self.foreground_hwnd.load(Ordering::Relaxed) as *mut _)
    }

    fn push_event(&self, event: InputEvent) {
        self.lock_queue().events.push_back(event);
        self.wake();
    }

    fn push_action(&self, action: LocalAction) {
        self.lock_queue().actions.push_back(action);
        self.wake();
    }

    /// Post [`WM_APP_KEY_READY`] so the controller's message wait returns immediately.
    fn wake(&self) {
        let raw = self.wake_hwnd.load(Ordering::Relaxed);
        if raw == 0 {
            return;
        }
        // SAFETY: PostMessageW only queues a message; a destroyed window fails harmlessly.
        unsafe {
            let _ = PostMessageW(
                Some(HWND(raw as *mut _)),
                WM_APP_KEY_READY,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }

    fn lock_queue(&self) -> std::sync::MutexGuard<'_, HookQueue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// 进程内唯一的钩子状态（回调无法携带上下文，只能走静态）。
static SHARED: OnceLock<Arc<KeyHookShared>> = OnceLock::new();

/// A running low-level keyboard hook.
///
/// Dropping it stops the hook thread and unhooks; the controller keeps one for the session.
pub struct KeyHook {
    shared: Arc<KeyHookShared>,
    thread: Option<JoinHandle<()>>,
    thread_id: u32,
}

impl KeyHook {
    /// Install the hook on a dedicated thread.
    ///
    /// `foreground` is the session window that must own the foreground for remote keys to be
    /// swallowed. Fails (without changing anything) when the hook cannot be installed or a hook
    /// already owns this process.
    pub fn start(foreground: HWND) -> Result<Self, InputError> {
        let shared = Arc::new(KeyHookShared::new(foreground));
        if SHARED.set(Arc::clone(&shared)).is_err() {
            return Err(InputError::KeyHook { code: 0 });
        }
        let (sender, receiver) = std::sync::mpsc::channel::<Result<u32, u32>>();
        let thread = thread::Builder::new()
            .name("reachly-keyhook".to_owned())
            .spawn(move || hook_thread(sender))
            .map_err(|_| InputError::KeyHook { code: 0 })?;
        match receiver.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(thread_id)) => {
                info!("low-level keyboard hook installed; system shortcuts go to the remote");
                Ok(Self {
                    shared,
                    thread: Some(thread),
                    thread_id,
                })
            }
            Ok(Err(code)) => Err(InputError::KeyHook { code }),
            Err(_) => Err(InputError::KeyHook { code: 0 }),
        }
    }

    /// The queue/state handle the window thread drains.
    pub fn shared(&self) -> Arc<KeyHookShared> {
        Arc::clone(&self.shared)
    }

    /// Stop the hook thread and unhook; idempotent.
    pub fn stop(&mut self) {
        if let Some(handle) = self.thread.take() {
            // SAFETY: the thread id belongs to the hook thread we spawned; a dead thread just
            // fails the post and the join below returns immediately.
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            let _ = handle.join();
        }
    }
}

impl Drop for KeyHook {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Body of the hook thread: install, report the thread id, then pump messages until `WM_QUIT`.
fn hook_thread(sender: std::sync::mpsc::Sender<Result<u32, u32>>) {
    // SAFETY: the hook procedure is a plain `extern "system"` function valid for the process'
    // lifetime; a low-level hook may pass a null module handle because the procedure lives in
    // this process.
    let hook = match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), None, 0) } {
        Ok(hook) => hook,
        Err(error) => {
            let _ = sender.send(Err(error.code().0 as u32));
            return;
        }
    };
    // SAFETY: GetCurrentThreadId only reads the calling thread's id.
    let thread_id = unsafe { GetCurrentThreadId() };
    if sender.send(Ok(thread_id)).is_err() {
        // SAFETY: the hook handle came from SetWindowsHookExW and is closed exactly once here.
        let _ = unsafe { UnhookWindowsHookEx(hook) };
        return;
    }
    let mut message = MSG::default();
    // SAFETY: `message` is a valid out-parameter; the loop exits on WM_QUIT or an error.
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.as_bool() {
        // SAFETY: `message` was filled by GetMessageW; both calls only read it.
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    // SAFETY: the hook handle came from SetWindowsHookExW and is closed exactly once here.
    let _ = unsafe { UnhookWindowsHookEx(hook) };
}

/// The `WH_KEYBOARD_LL` callback. Runs on the hook thread; must return fast.
///
/// Returns `1` (swallow) for every key while the session window is foreground in remote-keyboard
/// mode, so the local system never sees it; returns `CallNextHookEx` when unfocused, in local
/// mode, or for injected input.
unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 || code as u32 != HC_ACTION {
        // SAFETY: passing the arguments straight through is the documented contract.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    let Some(shared) = SHARED.get() else {
        // SAFETY: same as above.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    };
    let message = wparam.0 as u32;
    let down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
    let up = matches!(message, WM_KEYUP | WM_SYSKEYUP);
    if !down && !up {
        // SAFETY: same as above.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    // SAFETY: for HC_ACTION the system passes a live KBDLLHOOKSTRUCT in lparam; we only read it.
    let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
    let flags = info.flags.0;
    let event = KeyEvent {
        scancode: info.scanCode as u16,
        extended: flags & LLKHF_EXTENDED.0 != 0,
        down,
        vk: info.vkCode as u16,
        injected: flags & LLKHF_INJECTED.0 != 0,
    };
    // SAFETY: GetForegroundWindow only reads the foreground window handle.
    let foreground = unsafe { GetForegroundWindow() } == shared.foreground();
    let mode = shared.mode();
    let route = {
        let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
        let modifiers = state.modifiers.update(event);
        state.router.route(event, modifiers, foreground, mode)
    };
    match route {
        Route::Forward => {
            shared.push_event(InputEvent::Key {
                scancode: event.scancode,
                extended: event.extended,
                down,
            });
            LRESULT(1)
        }
        Route::Swallow => LRESULT(1),
        Route::Local(action) => {
            if down {
                shared.push_action(action);
            }
            LRESULT(1)
        }
        // SAFETY: the event is not ours to consume; pass it to the next hook and the system.
        Route::PassThrough => unsafe { CallNextHookEx(None, code, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::{KeyEvent, KeyRouter, KeyboardMode, LocalAction, Modifiers, Route, digit_shortcut};

    fn key(scancode: u16, down: bool) -> KeyEvent {
        KeyEvent {
            scancode,
            extended: false,
            down,
            vk: 0,
            injected: false,
        }
    }

    fn ctrl_alt() -> Modifiers {
        Modifiers {
            ctrl: true,
            alt: true,
            shift: false,
        }
    }

    fn ctrl_alt_shift() -> Modifiers {
        Modifiers {
            ctrl: true,
            alt: true,
            shift: true,
        }
    }

    const VK_1: u16 = 0x02;

    #[test]
    fn digits_are_display_shortcuts_and_their_release_is_swallowed() {
        let mut router = KeyRouter::new();
        assert_eq!(
            router.route(key(VK_1, true), ctrl_alt(), true, KeyboardMode::Remote),
            Route::Local(LocalAction::SelectDisplay(0))
        );
        assert_eq!(router.armed(), Some(VK_1));
        assert_eq!(
            router.route(key(VK_1, false), ctrl_alt(), true, KeyboardMode::Remote),
            Route::Swallow,
            "the release of a consumed digit must not reach the remote"
        );
        assert_eq!(router.armed(), None);
    }

    #[test]
    fn a_digit_without_both_modifiers_is_forwarded() {
        let mut router = KeyRouter::new();
        assert_eq!(
            router.route(
                key(VK_1, true),
                Modifiers::default(),
                true,
                KeyboardMode::Remote
            ),
            Route::Forward
        );
        assert_eq!(
            router.route(
                key(VK_1, true),
                Modifiers {
                    ctrl: true,
                    alt: false,
                    shift: false
                },
                true,
                KeyboardMode::Remote
            ),
            Route::Forward
        );
    }

    #[test]
    fn f11_and_the_mode_toggle_are_local_actions() {
        let mut router = KeyRouter::new();
        assert_eq!(
            router.route(
                key(0x57, true),
                Modifiers::default(),
                true,
                KeyboardMode::Remote
            ),
            Route::Local(LocalAction::ToggleFullscreen)
        );
        assert_eq!(
            router.route(
                key(0x26, true),
                ctrl_alt_shift(),
                true,
                KeyboardMode::Remote
            ),
            Route::Local(LocalAction::ToggleKeyboardMode)
        );
    }

    #[test]
    fn system_keys_are_forwarded_in_remote_mode() {
        let mut router = KeyRouter::new();
        // Win, Alt+Tab, Ctrl+Shift+Esc: all ordinary forwards (the hook swallows them locally).
        for scancode in [0x5B, 0x0F, 0x1B] {
            assert_eq!(
                router.route(
                    key(scancode, true),
                    Modifiers::default(),
                    true,
                    KeyboardMode::Remote
                ),
                Route::Forward
            );
        }
    }

    #[test]
    fn unfocused_input_passes_through_and_clears_the_armed_key() {
        let mut router = KeyRouter::new();
        assert_eq!(
            router.route(key(VK_1, true), ctrl_alt(), true, KeyboardMode::Remote),
            Route::Local(LocalAction::SelectDisplay(0))
        );
        assert_eq!(
            router.route(key(VK_1, false), ctrl_alt(), false, KeyboardMode::Remote),
            Route::PassThrough
        );
        assert_eq!(router.armed(), None);
    }

    #[test]
    fn local_mode_only_consumes_the_toggle_chord() {
        let mut router = KeyRouter::new();
        assert_eq!(
            router.route(
                key(0x1E, true),
                Modifiers::default(),
                true,
                KeyboardMode::Local
            ),
            Route::PassThrough,
            "local mode must leave ordinary keys to the local machine"
        );
        assert_eq!(
            router.route(key(0x26, true), ctrl_alt_shift(), true, KeyboardMode::Local),
            Route::Local(LocalAction::ToggleKeyboardMode)
        );
        assert_eq!(
            router.route(
                key(0x26, false),
                ctrl_alt_shift(),
                true,
                KeyboardMode::Local
            ),
            Route::Swallow
        );
    }

    #[test]
    fn injected_keys_are_never_swallowed() {
        let mut router = KeyRouter::new();
        let mut event = key(0x1E, true);
        event.injected = true;
        assert_eq!(
            router.route(event, Modifiers::default(), true, KeyboardMode::Remote),
            Route::PassThrough
        );
    }

    #[test]
    fn an_extended_digit_or_digit_zero_is_not_a_shortcut() {
        let mut event = key(VK_1, true);
        event.extended = true;
        assert_eq!(digit_shortcut(event, ctrl_alt()), None);
        assert_eq!(digit_shortcut(key(0x0B, true), ctrl_alt()), None);
    }
}

//! The controller's Win32 window and its non-blocking message pump.
//!
//! # Thread model
//!
//! The window is created on, pumped on, and destroyed on the thread that also owns the D3D11
//! device and the decoder (plan ruling R2). [`Window`] is neither `Send` nor `Sync`. There is no
//! hidden message thread: the caller drives the loop, which lets the decode/present pipeline of
//! Task 6 interleave per-frame work with message handling:
//!
//! ```no_run
//! # use reachly_controller::window::Window;
//! # fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let mut window = Window::new("Reachly", 1280, 720)?;
//! loop {
//!     let pump = window.pump();
//!     if pump.quit {
//!         break;
//!     }
//!     if pump.resized {
//!         // renderer.resize(window.client_size())?; then present the latest frame.
//!     }
//!     // ... decode one access unit and present it on this same thread ...
//! }
//! # Ok(())
//! # }
//! ```
//!
//! [`Window::pump`] never blocks: it drains all currently queued messages and returns. Blocking
//! for a frame is the renderer's job (`Present(1, 0)` waits for vsync); waiting for network data
//! must happen on another thread and hand frames over without blocking this one.
//!
//! # Message contract
//!
//! - `WM_SIZE` sets [`Pump::resized`]; the caller recreates the swapchain with
//!   [`Window::client_size`] (which is `(0, 0)` while minimized).
//! - `WM_PAINT` is validated internally (the swapchain paints the client area, GDI must not).
//! - `WM_ERASEBKGND` is suppressed to avoid flicker behind the flip-model swapchain.
//! - `WM_CLOSE` destroys the window; `WM_DESTROY` posts `WM_QUIT` and makes [`Pump::quit`] true.
//!
//! The process is made per-monitor DPI aware before the first window is created, so client sizes
//! are physical pixels and the swapchain matches what the compositor shows.
//!
//! # Input capture
//!
//! After creation, [`Window::enable_input_capture`] registers Raw Input with
//! [`reachly_input_win::RawInputCapture`]. Each `WM_INPUT` is handled exactly once with
//! `handle_wm_input`, drained with `take_pending`, and then falls through to `DefWindowProcW`
//! (which frees the RAWINPUT buffer). Events are collected during [`Window::pump`] and handed to
//! the caller by [`Window::take_input_events`].
//!
//! Only the focused window captures input (the registration deliberately omits
//! `RIDEV_INPUTSINK`): focus is tracked from `WM_SETFOCUS`/`WM_KILLFOCUS`, and a focus loss appends
//! exactly one [`InputEvent::ReleaseAll`] to the buffer at the moment it happens. Until focus
//! returns, [`Window::take_input_events`] returns no new events, so the agent never receives
//! keystrokes typed into another application.
//!
//! Pointer coordinates are mapped through the fitted video rect (letterbox/pillarbox bars
//! excluded), set each frame with [`Window::set_input_viewport`]. Before the first present there is
//! no viewport and no pointer event is forwarded.
//!
//! # Display hotkeys and title
//!
//! While the window is focused, `Ctrl+Alt+1..9` selects the agent's display at that zero-based
//! index. The decision is the pure [`hotkey_for`] / [`HotkeyFilter`] pair: only the physical
//! top-row digit keys count (not the numeric keypad, not `0`), and both modifiers must be held.
//! The digit's press **and** release are swallowed in this module (they never enter the
//! [`InputBuffer`], so they are never forwarded as keystrokes); the caller drains the selected
//! indices with [`Window::take_display_hotkeys`] and sends `SelectDisplay` on the `ctrl` channel.
//! Modifier state comes from `GetAsyncKeyState` because Raw Input is delivered outside the normal
//! key-message state.
//!
//! The agent reports its display list as `DisplayList { active, count }` control records; the
//! controller renders [`display_title`] (`Reachly — 显示器 active+1/count`) through
//! [`Window::set_title`]. Malformed lists (`count == 0`, `active >= count`) are rejected by the
//! formatter, which returns `None` so the title stays unchanged.

use std::ffi::c_void;
use std::marker::PhantomData;

use std::time::{Duration, Instant};

use reachly_input_win::{KeyHookShared, KeyboardMode, LocalAction, RawInputCapture, Viewport};
use reachly_protocol::input::InputEvent;
use tracing::{debug, warn};
use windows::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, ClientToScreen, EndPaint, GetMonitorInfoW, HBRUSH, MONITOR_DEFAULTTONEAREST,
    MONITORINFO, MonitorFromWindow, PAINTSTRUCT, UpdateWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_MENU};
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW,
    DestroyWindow, DispatchMessageW, GWL_STYLE, GWLP_USERDATA, GetClientRect, GetCursorPos,
    GetMessageTime, GetWindowLongPtrW, GetWindowPlacement, HCURSOR, HICON, IDC_ARROW,
    IsWindowVisible, LoadCursorW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE,
    PeekMessageW, PostMessageW, PostQuitMessage, QS_ALLINPUT, RegisterClassW, SW_SHOW,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetWindowLongPtrW,
    SetWindowPlacement, SetWindowPos, SetWindowTextW, ShowWindow, TranslateMessage,
    WINDOW_EX_STYLE, WINDOWPLACEMENT, WM_APP, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_INPUT,
    WM_KILLFOCUS, WM_PAINT, WM_QUIT, WM_SETFOCUS, WM_SIZE, WNDCLASSW, WS_OVERLAPPEDWINDOW,
    WS_POPUP, WS_VISIBLE,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::overlay::Overlay;
use crate::renderer::Rect;

/// Window class name. Registered once per process; later registrations are tolerated.
const CLASS_NAME: PCWSTR = w!("ReachlyControllerWindow");

/// Human-readable form for error messages.
const CLASS_NAME_STR: &str = "ReachlyControllerWindow";

/// Virtual-key code of the top-row `1` key; the digits are contiguous up to `9`.
const VK_DIGIT_1: u16 = 0x31;

/// Virtual-key code of the top-row `9` key.
const VK_DIGIT_9: u16 = 0x39;

/// Set 1 make code of the top-row `1` key; the digits are contiguous up to `9`.
const SCANCODE_DIGIT_1: u16 = 0x02;

/// Set 1 make code of the top-row `9` key.
const SCANCODE_DIGIT_9: u16 = 0x0A;

/// The display a focused `Ctrl+Alt+<digit>` selects, or `None` when the key is not a hotkey.
///
/// The decision is pure so the whole truth table is unit-testable without a window: `focused`
/// gates it (an unfocused window never triggers a hotkey), and **both** Ctrl and Alt must be down.
/// Digits are the physical top-row keys `1`..`9`; `0`, the numeric keypad and modified layouts are
/// not display selectors. The returned index is zero-based, matching
/// [`InputEvent::SelectDisplay`].
///
/// Two consequences are accepted: holding the chord auto-repeats the selection (the agent
/// coalesces rapid switches), and on layouts where AltGr is reported as Ctrl+Alt an AltGr+digit
/// character also switches displays.
pub fn hotkey_for(focused: bool, vk: u16, ctrl_down: bool, alt_down: bool) -> Option<u8> {
    if !focused || !ctrl_down || !alt_down {
        return None;
    }
    if (VK_DIGIT_1..=VK_DIGIT_9).contains(&vk) {
        Some((vk - VK_DIGIT_1) as u8)
    } else {
        None
    }
}

/// Translate a captured keyboard scancode into the virtual-key code [`hotkey_for`] expects.
///
/// Only the physical top row (`1`..`9`) maps: the numeric keypad is a different scancode range and
/// is deliberately not a hotkey, and the extended flag never marks a top-row digit. The mapping is
/// positional, so the hotkey stays on the same physical key across keyboard layouts.
pub fn digit_vk(scancode: u16, extended: bool) -> Option<u16> {
    if extended || !(SCANCODE_DIGIT_1..=SCANCODE_DIGIT_9).contains(&scancode) {
        return None;
    }
    Some(VK_DIGIT_1 + (scancode - SCANCODE_DIGIT_1))
}

/// What the controller does with one captured key event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyRoute {
    /// Forward the event to the agent as keyboard input.
    Forward,
    /// Swallow the event and send `SelectDisplay { index }` on the `ctrl` channel.
    Select(u8),
    /// Swallow the event: it is the release of a digit whose press already selected a display.
    Swallow,
}

/// The focused-window state machine behind [`Window::take_display_hotkeys`].
///
/// Kept pure (no window, no Win32): [`HotkeyFilter::route`] takes the focus state, the digit's
/// virtual-key code (from [`digit_vk`]) and the modifier state explicitly, so the truth table is
/// unit-testable. It remembers the digit it just used so the matching key-up is swallowed too,
/// even when a modifier was released first — the agent must never see a key-up for a key it never
/// saw pressed.
#[derive(Debug, Default)]
pub struct HotkeyFilter {
    /// Virtual-key code of the digit whose key-down selected a display.
    armed: Option<u16>,
}

impl HotkeyFilter {
    /// A filter with no digit pressed yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Route one captured key event.
    ///
    /// `vk` is `None` for keys that are not top-row digits ([`digit_vk`]); those are always
    /// forwarded. Only a key-down with both modifiers held selects a display; the following
    /// key-up is swallowed without selecting again.
    pub fn route(
        &mut self,
        focused: bool,
        vk: Option<u16>,
        down: bool,
        ctrl_down: bool,
        alt_down: bool,
    ) -> KeyRoute {
        if !focused {
            return KeyRoute::Forward;
        }
        if down {
            // A new press of the armed digit means the old release never arrived (e.g. focus was
            // lost while the key was held): the stale state must not swallow the next release.
            if self.armed == vk {
                self.armed = None;
            }
        } else if vk.is_some() && self.armed == vk {
            self.armed = None;
            return KeyRoute::Swallow;
        }
        let Some(vk) = vk else {
            return KeyRoute::Forward;
        };
        if !down {
            return KeyRoute::Forward;
        }
        match hotkey_for(true, vk, ctrl_down, alt_down) {
            Some(index) => {
                self.armed = Some(vk);
                KeyRoute::Select(index)
            }
            None => KeyRoute::Forward,
        }
    }

    /// The digit whose release is still owed a swallow, if any.
    pub fn armed(&self) -> Option<u16> {
        self.armed
    }
}

/// The window title for a display list, or `None` when the list cannot describe a display.
///
/// `active` is zero-based, so the title reads `display 1` for index 0. A count of zero (no
/// displays, or a malformed record) and an `active` outside `0..count` are rejected: the caller
/// must leave the title unchanged rather than show a bogus position.
pub fn display_title(active: u8, count: u8) -> Option<String> {
    if count == 0 || active >= count {
        return None;
    }
    Some(format!(
        "Reachly — 显示器 {}/{}",
        u16::from(active) + 1,
        count
    ))
}

/// Suffix appended to the title while the media path is relayed.
pub const RELAY_TITLE_SUFFIX: &str = "中继模式·画质已降低";

/// The measured values the title reports next to the display and link state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TitleStats {
    /// Presentation rate measured over the last summary interval (`fps`).
    pub fps: f32,
    /// Measured round-trip time in milliseconds; `None` when no measurement is available.
    pub rtt_ms: Option<f32>,
    /// The keyboard is handed back to the local machine (M8b); the title says so.
    pub keyboard_local: bool,
}

/// Posted by the video slot when a new access unit is ready; wakes the pipeline's message wait.
///
/// The handler is intentionally empty: the message exists so `MsgWaitForMultipleObjectsEx`
/// returns immediately instead of waiting out its timeout, not to carry data.
pub const WM_APP_FRAME_READY: u32 = WM_APP + 1;

/// The window title for the current display list, relay mode and measured link stats.
///
/// - A valid display list renders [`display_title`] (`Reachly — 显示器 n/N`).
/// - `relay == Some(true)` appends ` — 中继模式·画质已降低`; `relay == Some(false)` appends
///   ` — 直连` so the user can tell a direct link from an unknown state at a glance. `None`
///   (unknown) appends neither.
/// - `stats` appends ` — {fps}fps[ · {rtt}ms]`; a missing RTT is omitted, never rendered as 0.
/// - `None` (no display list, unknown relay, no stats) means "no title of our own": the caller
///   restores the configured base title.
///
/// An invalid display list is rejected through [`display_title`] and leaves the title unchanged
/// (the caller keeps whatever it had).
pub fn window_title(
    display: Option<(u8, u8)>,
    relay: Option<bool>,
    stats: Option<TitleStats>,
) -> Option<String> {
    let relayed = relay == Some(true);
    let direct = relay == Some(false);
    if display.is_none() && !relayed && !direct && stats.is_none() {
        return None;
    }
    let mut title = match display {
        Some((active, count)) => display_title(active, count)?,
        None => "Reachly".to_owned(),
    };
    if relayed {
        title.push_str(" — ");
        title.push_str(RELAY_TITLE_SUFFIX);
    }
    if direct {
        title.push_str(" — 直连");
    }
    if stats.is_some_and(|stats| stats.keyboard_local) {
        title.push_str(" — 键盘本机");
    }
    if let Some(stats) = stats {
        title.push_str(" — ");
        let fps = stats.fps.max(0.0).round() as u32;
        title.push_str(&format!("{fps}fps"));
        if let Some(rtt) = stats
            .rtt_ms
            .filter(|value| value.is_finite() && *value >= 0.0)
        {
            title.push_str(&format!(" · {}ms", rtt.round() as u32));
        }
    }
    Some(title)
}

/// Whether Ctrl and Alt are physically down right now.
///
/// Raw Input is delivered outside the normal key-message state, so the real-time
/// `GetAsyncKeyState` is the reliable source inside a `WM_INPUT` handler (`GetKeyState` would
/// depend on which key messages the queue happened to have processed).
fn modifier_state() -> (bool, bool) {
    // SAFETY: GetAsyncKeyState only reads the state of the given virtual key.
    let ctrl = unsafe { GetAsyncKeyState(i32::from(VK_CONTROL.0)) } < 0;
    // SAFETY: same as above, for the Alt key.
    let alt = unsafe { GetAsyncKeyState(i32::from(VK_MENU.0)) } < 0;
    (ctrl, alt)
}

/// The controller window: a `WS_OVERLAPPEDWINDOW` plus the state its window procedure updates.
///
/// Not `Send`/`Sync`; see the module docs.
pub struct Window {
    hwnd: HWND,
    state: Box<WindowState>,
    /// The floating fullscreen button; `None` when its window could not be created.
    overlay: Option<Overlay>,
    /// Title passed to [`Window::new`], restored when no dynamic title applies any more.
    base_title: String,
    // A raw pointer makes the type explicitly single-threaded, matching the Win32/WndProc state.
    _not_send: PhantomData<*mut ()>,
}

/// State shared between [`Window`] and the window procedure.
struct WindowState {
    /// `WM_DESTROY` was observed (or `WM_QUIT` was pumped).
    quit: bool,
    /// A `WM_SIZE` arrived since the last [`Window::pump`].
    resized: bool,
    /// Latest client size in physical pixels; `(0, 0)` while minimized.
    client: (u32, u32),
    /// Raw Input capture; `None` until [`Window::enable_input_capture`].
    capture: Option<RawInputCapture>,
    /// Low-level keyboard hook, when it is the keyboard source (M8b). `None` on the Raw Input
    /// keyboard fallback.
    keyhook: Option<std::sync::Arc<KeyHookShared>>,
    /// The video rect of the last presented frame; `None` before the first frame.
    viewport: Option<Viewport>,
    /// Focus-gated event accumulator behind [`Window::take_input_events`].
    inputs: InputBuffer,
    /// Display-select hotkey state for the focused window.
    hotkeys: HotkeyFilter,
    /// Display indices selected by hotkeys, drained by [`Window::take_display_hotkeys`].
    hotkey_pending: Vec<u8>,
    /// Last observed [`RawInputCapture::dropped_events`], so a misuse is logged once.
    capture_dropped: u64,
    /// Borderless fullscreen state.
    fullscreen: Fullscreen,
    /// The cursor is over the floating overlay: pointer events must not reach the agent.
    pointer_over_overlay: bool,
}

impl WindowState {
    /// Translate one `WM_INPUT` into zero or more events.
    ///
    /// The capture contract is "call `handle_wm_input` exactly once per message, then drain with
    /// `take_pending`". The message still has to fall through to `DefWindowProcW`, which frees the
    /// RAWINPUT buffer — the caller of this method does that.
    fn capture_input(&mut self, lparam: LPARAM) {
        if !self.inputs.is_focused() {
            // The capture is not registered with RIDEV_INPUTSINK, so the system does not deliver
            // input to an unfocused window; this guard is defence in depth.
            debug!("ignoring a WM_INPUT delivered to an unfocused window");
            return;
        }
        let viewport = self.viewport;
        // The enqueue timestamp is backdated by how long the message waited in the queue: a
        // `WM_INPUT` dispatched after the render loop spent 16 ms in `Present` must show that
        // wait, otherwise `input_age` would measure only the sub-millisecond gap between dispatch
        // and the pipeline's drain. `GetMessageTime` is the timestamp of the message currently
        // being dispatched (same clock as `GetTickCount64`).
        let now = Instant::now() - message_age();
        let Some(capture) = self.capture.as_mut() else {
            return;
        };
        if let Some(event) = capture.handle_wm_input(lparam, viewport) {
            route_event(
                &mut self.inputs,
                &mut self.hotkeys,
                &mut self.hotkey_pending,
                event,
                now,
            );
        }
        while let Some(event) = capture.take_pending() {
            route_event(
                &mut self.inputs,
                &mut self.hotkeys,
                &mut self.hotkey_pending,
                event,
                now,
            );
        }
    }
}

/// Route one captured event: display hotkeys are swallowed here, everything else is buffered.
///
/// The modifier state is read only for top-row digit keys, so ordinary typing does not pay for a
/// `GetAsyncKeyState` call per event.
fn route_event(
    inputs: &mut InputBuffer,
    hotkeys: &mut HotkeyFilter,
    hotkey_pending: &mut Vec<u8>,
    event: InputEvent,
    now: Instant,
) {
    match event {
        InputEvent::Key {
            scancode,
            extended,
            down,
        } => {
            let vk = digit_vk(scancode, extended);
            let (ctrl_down, alt_down) = match vk {
                Some(_) => modifier_state(),
                None => (false, false),
            };
            match hotkeys.route(inputs.is_focused(), vk, down, ctrl_down, alt_down) {
                KeyRoute::Forward => inputs.push_at(event, now),
                KeyRoute::Select(index) => hotkey_pending.push(index),
                KeyRoute::Swallow => {}
            }
        }
        other => inputs.push_at(other, now),
    }
}

/// Focus-gated input accumulator behind [`Window::take_input_events`].
///
/// Kept out of the window procedure so the focus contract is testable without a desktop or a GPU:
/// events are accepted only while the window has focus, and a focus loss appends exactly one
/// [`InputEvent::ReleaseAll`] to the buffer **at the moment it happens** — so events captured after
/// focus returns are ordered behind it, never before it.
#[derive(Debug, Default)]
pub struct InputBuffer {
    /// Whether the window currently has keyboard focus.
    focused: bool,
    /// Events captured since the last [`InputBuffer::take`].
    events: Vec<InputEvent>,
    /// When the oldest event still in `events` was queued; `None` when the buffer is empty.
    ///
    /// This is what [`InputBuffer::take`] reports as the batch age: the time a captured event
    /// waited for the loop to pick it up. It is measured from the oldest event, because that is
    /// the worst wait in the batch.
    oldest_at: Option<Instant>,
    /// Events captured (defensively) while unfocused and therefore discarded.
    dropped_unfocused: u64,
}

impl InputBuffer {
    /// An empty buffer for an unfocused window (focus arrives with `WM_SETFOCUS`).
    pub fn new() -> Self {
        Self::default()
    }

    /// The window gained focus: accept events again.
    pub fn on_focus_gained(&mut self) {
        self.focused = true;
    }

    /// The window lost focus: accept nothing, and enqueue one `ReleaseAll` immediately.
    ///
    /// The release is queued at focus-loss time (not at [`Self::take`] time): if focus returns
    /// within the same frame, the events that follow must be ordered *after* the release. Only a
    /// real focus loss (focused -> unfocused) counts; repeated `WM_KILLFOCUS` messages are not new
    /// releases.
    pub fn on_focus_lost(&mut self) {
        if self.focused {
            self.focused = false;
            // Enqueue directly: the release must be recorded even though the buffer is now
            // unfocused (that is the whole point of the release).
            self.enqueue(InputEvent::ReleaseAll, Instant::now());
        }
    }

    /// Append one event unconditionally (the focus gate lives in [`Self::push_at`]).
    fn enqueue(&mut self, event: InputEvent, now: Instant) {
        if self.oldest_at.is_none() {
            self.oldest_at = Some(now);
        }
        self.events.push(event);
    }

    /// Queue one captured event; discarded (and counted) while the window is unfocused.
    pub fn push(&mut self, event: InputEvent) {
        self.push_at(event, Instant::now());
    }

    /// Queue one captured event at `now`; discarded (and counted) while the window is unfocused.
    ///
    /// `now` is passed in rather than read here so the age accounting is testable without
    /// sleeping (AGENTS.md §4).
    pub fn push_at(&mut self, event: InputEvent, now: Instant) {
        if self.focused {
            self.enqueue(event, now);
        } else {
            self.dropped_unfocused = self.dropped_unfocused.saturating_add(1);
        }
    }

    /// Take the captured events in order, including any `ReleaseAll` queued by a focus loss.
    pub fn take(&mut self) -> Vec<InputEvent> {
        self.take_at(Instant::now()).0
    }

    /// Like [`Self::take`], and also report how long the oldest pending event waited.
    ///
    /// The age is measured at `now`; `None` for an empty batch.
    pub fn take_at(&mut self, now: Instant) -> (Vec<InputEvent>, Option<Duration>) {
        let age = self
            .oldest_at
            .map(|oldest| now.saturating_duration_since(oldest));
        self.oldest_at = None;
        (std::mem::take(&mut self.events), age)
    }

    /// Whether the window currently has focus.
    pub fn is_focused(&self) -> bool {
        self.focused
    }

    /// Events discarded because they arrived while the window was unfocused.
    ///
    /// The window procedure gates `WM_INPUT` on focus as well, so a non-zero value means a bug in
    /// the caller of [`InputBuffer::push`], not normal operation.
    pub fn dropped_unfocused(&self) -> u64 {
        self.dropped_unfocused
    }
}

/// Queue a [`WM_APP_FRAME_READY`] message to `hwnd`.
///
/// The video receiver task calls this after storing a frame, so the pipeline's message wait
/// returns instead of waiting out its timeout. A destroyed window simply fails the post; that is
/// the session ending, not an error worth surfacing.
pub fn post_frame_ready(hwnd: HWND) {
    // SAFETY: `PostMessageW` only queues a message to the handle; no pointer is retained and an
    // invalid or destroyed handle returns an error that is deliberately ignored.
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_APP_FRAME_READY, WPARAM(0), LPARAM(0));
    }
}

/// How long the currently dispatched message waited before reaching the window procedure.
///
/// `GetMessageTime` returns the timestamp of the last message retrieved by `PeekMessage`, and
/// `GetTickCount64` is the same millisecond clock since boot.
fn message_age() -> Duration {
    // SAFETY: both calls only read system counters and take no pointers.
    let message_ms = unsafe { GetMessageTime() };
    let now_ms = unsafe { GetTickCount64() };
    message_age_from_ticks(now_ms, message_ms)
}

/// An input event older than this is a bogus timestamp (no timestamp, or a counter artifact),
/// not a real wait: five seconds of input delay would be a session-ending symptom, not a metric.
const MAX_INPUT_AGE_MS: u32 = 5_000;

/// Convert the message timestamp and the current tick into an age.
///
/// Both counters are 32-bit milliseconds: `GetMessageTime` is exposed as `i32`, which turns
/// negative after 24.8 days of uptime, and both wrap every 49.7 days. The difference is therefore
/// computed with wrapping arithmetic on the low 32 bits — otherwise a controller left running for
/// weeks would silently report ~0 (or ~49.7 days) for every input. A missing timestamp (0) and any
/// age above [`MAX_INPUT_AGE_MS`] are reported as zero, meaning "unknown".
fn message_age_from_ticks(now_ms: u64, message_ms: i32) -> Duration {
    // 0 means "this message carried no timestamp" (the very first millisecond after boot is not a
    // real case for a session window), not "the input waited since boot".
    if message_ms == 0 {
        return Duration::ZERO;
    }
    let age = (now_ms as u32).wrapping_sub(message_ms as u32);
    if age > MAX_INPUT_AGE_MS {
        return Duration::ZERO;
    }
    Duration::from_millis(u64::from(age))
}

/// What a [`Window::pump`] call observed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pump {
    /// The window is closing; the caller's loop must exit and drop the renderer.
    pub quit: bool,
    /// At least one `WM_SIZE` was handled; resize the swapchain to [`Window::client_size`].
    pub resized: bool,
}

/// The window style and placement saved before entering fullscreen.
struct SavedWindow {
    style: isize,
    placement: WINDOWPLACEMENT,
}

/// Borderless fullscreen: remember the style/placement on the way in, restore them on the way out.
///
/// The window keeps its normal `WM_SIZE` path: `SetWindowPos` produces a resize message and the
/// caller recreates the swapchain through `Pump::resized`, so the renderer never sees a stale size.
#[derive(Default)]
struct Fullscreen {
    saved: Option<SavedWindow>,
    active: bool,
}

impl Fullscreen {
    fn is_active(&self) -> bool {
        self.active
    }

    /// Toggle and return the new state.
    fn toggle(&mut self, hwnd: HWND) -> Result<bool, WindowError> {
        if self.active {
            self.exit(hwnd)?;
        } else {
            self.enter(hwnd)?;
        }
        Ok(self.active)
    }

    fn enter(&mut self, hwnd: HWND) -> Result<(), WindowError> {
        let mut placement = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        // SAFETY: hwnd is the live window owned by this thread; `placement.length` is set to the
        // struct size as the API requires and the struct is a valid out-parameter.
        unsafe { GetWindowPlacement(hwnd, &mut placement) }.map_err(|error| {
            WindowError::Win32 {
                context: "GetWindowPlacement",
                hr: error.code().0,
            }
        })?;
        // SAFETY: GetWindowLongPtrW only reads the window's style slot.
        let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) };
        // SAFETY: the handle is live and the process is per-monitor DPI aware.
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `monitor` came from MonitorFromWindow; `info.cbSize` is set and `info` is a valid
        // out-parameter for the call.
        if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            // SAFETY: GetLastError only reads the calling thread's last error.
            return Err(WindowError::Win32 {
                context: "GetMonitorInfoW",
                hr: unsafe { GetLastError() }.0 as i32,
            });
        }
        let (x, y, width, height) = fullscreen_rect(info.rcMonitor);
        // SAFETY: hwnd is live; the new style is a plain flag value. A failed SetWindowPos rolls
        // the style back before returning, so the window never stays half-switched.
        unsafe { SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_POPUP | WS_VISIBLE).0 as isize) };
        if let Err(error) = unsafe {
            SetWindowPos(
                hwnd,
                None,
                x,
                y,
                width,
                height,
                SWP_NOZORDER | SWP_FRAMECHANGED | SWP_NOACTIVATE,
            )
        } {
            // SAFETY: restore the original style; the handle is still live.
            unsafe { SetWindowLongPtrW(hwnd, GWL_STYLE, style) };
            return Err(WindowError::Win32 {
                context: "SetWindowPos(fullscreen)",
                hr: error.code().0,
            });
        }
        self.saved = Some(SavedWindow { style, placement });
        self.active = true;
        Ok(())
    }

    fn exit(&mut self, hwnd: HWND) -> Result<(), WindowError> {
        let Some(saved) = self.saved.take() else {
            self.active = false;
            return Ok(());
        };
        // SAFETY: hwnd is live; restoring the saved style is the inverse of `enter`.
        unsafe { SetWindowLongPtrW(hwnd, GWL_STYLE, saved.style) };
        // SAFETY: `saved.placement` was captured by GetWindowPlacement for this same window.
        unsafe { SetWindowPlacement(hwnd, &saved.placement) }.map_err(|error| {
            WindowError::Win32 {
                context: "SetWindowPlacement",
                hr: error.code().0,
            }
        })?;
        // Apply the restored frame without changing the just-restored position/size.
        if let Err(error) = unsafe {
            SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED | SWP_NOACTIVATE,
            )
        } {
            return Err(WindowError::Win32 {
                context: "SetWindowPos(restore)",
                hr: error.code().0,
            });
        }
        self.active = false;
        Ok(())
    }
}

/// The fullscreen rectangle for a monitor: its top-left corner and its size.
pub fn fullscreen_rect(monitor: RECT) -> (i32, i32, i32, i32) {
    (
        monitor.left,
        monitor.top,
        monitor.right - monitor.left,
        monitor.bottom - monitor.top,
    )
}

/// Whether a screen point falls inside the overlay rectangle (screen coordinates, i32 because a
/// secondary monitor to the left of the primary has negative coordinates).
pub fn suppresses_pointer(overlay: RECT, point: (i32, i32)) -> bool {
    point.0 >= overlay.left
        && point.0 < overlay.right
        && point.1 >= overlay.top
        && point.1 < overlay.bottom
}

/// Drop pointer events while the cursor is over the overlay; keyboard and `ReleaseAll` stay.
pub fn suppress_pointer_events(events: Vec<InputEvent>, suppress: bool) -> Vec<InputEvent> {
    if !suppress {
        return events;
    }
    events
        .into_iter()
        .filter(|event| {
            !matches!(
                event,
                InputEvent::Move { .. } | InputEvent::Button { .. } | InputEvent::Wheel { .. }
            )
        })
        .collect()
}

impl Window {
    /// Create a visible top-level window with a `width`x`height` client area.
    ///
    /// The size is in physical pixels; `AdjustWindowRectEx` adds the non-client frame so the
    /// resulting client area matches the request. Width/height are clamped to at least 1.
    pub fn new(title: &str, width: u32, height: u32) -> Result<Self, WindowError> {
        enable_dpi_awareness();
        let instance = HINSTANCE::from(module_handle()?);
        register_class(instance)?;

        let style = WS_OVERLAPPEDWINDOW;
        let ex_style = WINDOW_EX_STYLE(0);
        let mut frame = RECT {
            left: 0,
            top: 0,
            right: i32::try_from(width.max(1)).unwrap_or(i32::MAX),
            bottom: i32::try_from(height.max(1)).unwrap_or(i32::MAX),
        };
        // SAFETY: `frame` is a live RECT; `style`/`ex_style` are plain flag values.
        unsafe { AdjustWindowRectEx(&mut frame, style, false, ex_style) }.map_err(|err| {
            WindowError::Win32 {
                context: "AdjustWindowRectEx",
                hr: err.code().0,
            }
        })?;
        let frame_width = frame.right - frame.left;
        let frame_height = frame.bottom - frame.top;
        let base_title = title.to_owned();
        let title = HSTRING::from(title);
        // SAFETY: the class is registered, the title is a live HSTRING, all optional handles are
        // null (top-level window, no menu, no parent) and the instance belongs to this process.
        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                CLASS_NAME,
                &title,
                style,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                frame_width,
                frame_height,
                None,
                None,
                Some(instance),
                None,
            )
        }
        .map_err(|err| WindowError::Win32 {
            context: "CreateWindowExW",
            hr: err.code().0,
        })?;

        let mut window = Self {
            hwnd,
            state: Box::new(WindowState {
                quit: false,
                resized: false,
                client: (width.max(1), height.max(1)),
                capture: None,
                keyhook: None,
                viewport: None,
                inputs: InputBuffer::new(),
                hotkeys: HotkeyFilter::new(),
                hotkey_pending: Vec::new(),
                capture_dropped: 0,
                fullscreen: Fullscreen::default(),
                pointer_over_overlay: false,
            }),
            overlay: None,
            base_title,
            _not_send: PhantomData,
        };
        // SAFETY: the boxed state outlives the window (it is cleared and dropped after
        // DestroyWindow in `Drop`); the window procedure only touches it on this thread.
        unsafe {
            SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                (&raw mut *window.state).cast::<c_void>() as isize,
            );
        }
        // SAFETY: the window handle is live and owned by this thread.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = UpdateWindow(hwnd);
        }
        window.refresh_client_size()?;
        // SAFETY: the handle is live; GetDpiForWindow only reads the window's DPI.
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        match Overlay::new(hwnd, dpi) {
            Ok(mut overlay) => {
                overlay.layout(hwnd, window.state.client, dpi);
                window.overlay = Some(overlay);
            }
            // The video window must keep working without the button: the overlay is a convenience.
            Err(error) => debug!(%error, "the floating overlay is unavailable"),
        }
        debug!(
            width = window.state.client.0,
            height = window.state.client.1,
            "created the controller window"
        );
        Ok(window)
    }

    /// Block until a message arrives or `timeout` elapses, without dispatching it.
    ///
    /// This is the render loop's idle pacing after M8: `WM_INPUT`, the video slot's
    /// [`WM_APP_FRAME_READY`] and window messages all interrupt the wait, so an idle stream does
    /// not spin and input is never held behind a sleeping thread. Call [`Window::pump`] afterwards
    /// to drain the queue.
    pub fn wait_for_messages(&self, timeout: Duration) {
        let milliseconds = timeout.as_millis().min(u128::from(u32::MAX)) as u32;
        // SAFETY: no handles are waited on (`None`), and the message queue belongs to the thread
        // that owns this window. The wake reason is not needed; the caller pumps unconditionally.
        unsafe {
            MsgWaitForMultipleObjectsEx(None, milliseconds, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
        }
    }

    /// The window handle, for [`crate::renderer::RenderTarget::new`].
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// The title passed to [`Window::new`].
    ///
    /// [`window_title`] returns `None` when no dynamic title applies (direct link without a display
    /// list); the pipeline then restores this configured title instead of leaving a stale
    /// `中继模式` suffix behind.
    pub fn base_title(&self) -> &str {
        &self.base_title
    }

    /// Latest client size in physical pixels; `(0, 0)` when the window is minimized.
    pub fn client_size(&self) -> (u32, u32) {
        self.state.client
    }

    /// Register Raw Input for this window (mouse and keyboard).
    ///
    /// Call once after creation, on the thread that owns the window. Registration is
    /// process-wide and idempotent for the same window, so a second call is a no-op. Raw Input is
    /// deliberately not registered with `RIDEV_INPUTSINK`: the window only sees input while it is
    /// focused, so keystrokes meant for other applications never reach the agent.
    pub fn enable_input_capture(&mut self) -> Result<(), WindowError> {
        if self.state.capture.is_some() {
            return Ok(());
        }
        self.state.capture = Some(RawInputCapture::register(self.hwnd)?);
        debug!(hwnd = ?self.hwnd, "enabled raw keyboard and mouse capture");
        Ok(())
    }

    /// Register Raw Input for the mouse only.
    ///
    /// Used when the low-level keyboard hook owns the keyboard ([`Window::attach_keyhook`]): two
    /// keyboard sources would forward every key twice.
    pub fn enable_mouse_input_capture(&mut self) -> Result<(), WindowError> {
        if self.state.capture.is_some() {
            return Ok(());
        }
        self.state.capture = Some(RawInputCapture::register_mouse(self.hwnd)?);
        debug!(hwnd = ?self.hwnd, "enabled raw mouse input (keyboard is on the hook)");
        Ok(())
    }

    /// Hand the window the low-level keyboard hook's shared state.
    ///
    /// The hook checks `GetForegroundWindow` itself, so it only needs this window's handle; the
    /// window drains the hook queue before the Raw Input batch in
    /// [`Window::take_input_events_with_age`].
    pub fn attach_keyhook(&mut self, shared: std::sync::Arc<KeyHookShared>) {
        shared.set_wake_hwnd(self.hwnd);
        shared.set_foreground_hwnd(self.hwnd);
        self.state.keyhook = Some(shared);
    }

    /// The current keyboard mode (`None` when the hook is not installed).
    pub fn keyboard_mode(&self) -> Option<KeyboardMode> {
        self.state.keyhook.as_ref().map(|hook| hook.mode())
    }

    /// Switch the keyboard between the remote and the local machine.
    ///
    /// Switching must release every key on the remote first: the hook stops forwarding at the
    /// switch, so a key-down it already sent would otherwise stay held.
    pub fn toggle_keyboard_mode(&mut self) {
        let Some(hook) = self.state.keyhook.clone() else {
            return;
        };
        let next = match hook.mode() {
            KeyboardMode::Remote => KeyboardMode::Local,
            KeyboardMode::Local => KeyboardMode::Remote,
        };
        hook.set_mode(next);
        hook.push_release_all();
        debug!(?next, "keyboard mode toggled");
    }

    /// Take the pending local actions, handling the window-owned ones (fullscreen, keyboard mode).
    ///
    /// The rest (display selects) go back to the pipeline, which owns the ctrl writer.
    pub fn take_local_actions(&mut self) -> Vec<LocalAction> {
        let Some(hook) = self.state.keyhook.clone() else {
            return Vec::new();
        };
        let mut remaining = Vec::new();
        for action in hook.take_actions() {
            match action {
                LocalAction::ToggleFullscreen => {
                    if let Err(error) = self.toggle_fullscreen() {
                        warn!(%error, "toggling fullscreen from the keyboard failed");
                    }
                }
                LocalAction::ToggleKeyboardMode => self.toggle_keyboard_mode(),
                LocalAction::SelectDisplay(index) => {
                    remaining.push(LocalAction::SelectDisplay(index));
                }
            }
        }
        remaining
    }

    /// Set the video rect of the last presented frame, which input coordinates are mapped through.
    ///
    /// Call it once per frame before [`Window::take_input_events`], with
    /// [`crate::renderer::RenderTarget::last_fit`]. An empty rect (the default before the first
    /// present, or a minimized window) means "no video area": pointer events are then dropped
    /// instead of being mapped across the whole client, including the black bars.
    pub fn set_input_viewport(&mut self, viewport: Rect) {
        self.state.viewport = (!viewport.is_empty())
            .then(|| Viewport::new(viewport.x, viewport.y, viewport.width, viewport.height));
    }

    /// Take the input events captured by the last [`Window::pump`] call.
    ///
    /// Returns an empty vector while the window is unfocused, except for the single
    /// [`InputEvent::ReleaseAll`] produced by a focus loss. Call it once per frame, after `pump`.
    /// While the cursor is over the floating overlay, pointer events are dropped here so a click
    /// on the button can never reach the remote desktop; keyboard events still flow through.
    pub fn take_input_events(&mut self) -> Vec<InputEvent> {
        self.take_input_events_with_age().0
    }

    /// Like [`Window::take_input_events`], and also report how long the oldest pending event
    /// waited before this call.
    ///
    /// The age is the direct measure of "input waits for the next loop iteration": before M8 the
    /// loop blocked in `Present(1, 0)`, so a captured event could wait a full vblank. An empty
    /// batch reports `None`; pointer events suppressed over the overlay still report their age
    /// (they were captured and then dropped, which is still a wait).
    pub fn take_input_events_with_age(&mut self) -> (Vec<InputEvent>, Option<Duration>) {
        let (raw, age) = self.state.inputs.take_at(Instant::now());
        // Merge order is load-bearing: hook events first, then the Raw Input batch, whose last
        // entry may be the `ReleaseAll` queued by a focus loss. A key-down captured just before
        // the focus loss must therefore be forwarded before that release, never after it.
        let mut events = match self.state.keyhook.as_ref() {
            Some(hook) => hook.take_events(),
            None => Vec::new(),
        };
        events.extend(raw);
        (
            suppress_pointer_events(events, self.state.pointer_over_overlay),
            age,
        )
    }

    /// Toggle borderless fullscreen; returns the new state.
    pub fn toggle_fullscreen(&mut self) -> Result<bool, WindowError> {
        let active = self.state.fullscreen.toggle(self.hwnd)?;
        self.state.resized = true;
        Ok(active)
    }

    /// Whether the window is currently borderless fullscreen.
    pub fn is_fullscreen(&self) -> bool {
        self.state.fullscreen.is_active()
    }

    /// Tell the window whether the cursor is currently over the floating overlay.
    ///
    /// The overlay owns the actual hit test; this only carries the result into
    /// [`Window::take_input_events`], which is the single input forwarding seam.
    pub fn set_pointer_over_overlay(&mut self, over: bool) {
        self.state.pointer_over_overlay = over;
    }

    /// Take the zero-based display indices selected by `Ctrl+Alt+1..9` since the last call.
    ///
    /// The digit keys themselves were swallowed by [`route_event`], so the caller only has
    /// to send one `SelectDisplay` record per returned index (directly on the `ctrl` channel, not
    /// through the input forwarder's lossy queue).
    pub fn take_display_hotkeys(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.state.hotkey_pending)
    }

    /// Replace the window title (the display list uses it to show `显示器 active+1/count`).
    pub fn set_title(&self, title: &str) -> Result<(), WindowError> {
        let title = HSTRING::from(title);
        // SAFETY: the window handle is live and owned by this thread, and `title` is a valid
        // HSTRING that outlives the call.
        unsafe { SetWindowTextW(self.hwnd, &title) }.map_err(|err| WindowError::Win32 {
            context: "SetWindowTextW",
            hr: err.code().0,
        })
    }

    /// Drain all currently queued messages without blocking.
    ///
    /// Returns whether the window is closing and whether the client area changed. Call it once
    /// per frame; the caller is responsible for pacing (the renderer's vsynced `Present` is the
    /// natural pacer).
    pub fn pump(&mut self) -> Pump {
        let mut message = MSG::default();
        loop {
            // SAFETY: PeekMessageW fills `message`; PM_REMOVE takes the message out of the queue.
            let available = unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) };
            if !available.as_bool() {
                break;
            }
            if message.message == WM_QUIT {
                self.state.quit = true;
                break;
            }
            // SAFETY: `message` was filled by PeekMessageW and is dispatched exactly once.
            unsafe {
                let _ = TranslateMessage(&message);
                let _ = DispatchMessageW(&message);
            }
        }
        // A non-zero drop count means the window procedure missed events of a WM_INPUT packet
        // (the contract is one `handle_wm_input` plus a `take_pending` drain). Surface it once.
        let dropped = self
            .state
            .capture
            .as_ref()
            .map_or(0, RawInputCapture::dropped_events);
        if dropped != self.state.capture_dropped {
            self.state.capture_dropped = dropped;
            debug!(
                dropped,
                "raw input events were dropped; every WM_INPUT must be drained"
            );
        }
        self.update_overlay();
        Pump {
            quit: self.state.quit,
            resized: std::mem::take(&mut self.state.resized),
        }
    }

    /// Keep the floating overlay in place, decide whether it is visible, and consume its click.
    ///
    /// Runs once per frame after the message pump. In windowed mode the button is always shown; in
    /// fullscreen it hides unless the cursor is over it or near the top edge, so it never becomes a
    /// permanent band across the remote desktop.
    fn update_overlay(&mut self) {
        let Some(overlay) = self.overlay.as_mut() else {
            return;
        };
        // SAFETY: the handle is live; GetDpiForWindow only reads the window's DPI.
        let dpi = unsafe { GetDpiForWindow(self.hwnd) };
        overlay.layout(self.hwnd, self.state.client, dpi);
        let cursor = cursor_position();
        let over = cursor.is_some_and(|point| suppresses_pointer(overlay.screen_rect(), point));
        self.state.pointer_over_overlay = over;
        let visible = if self.state.fullscreen.is_active() {
            over || cursor.is_none_or(|point| point.1 <= top_zone(self.hwnd, dpi))
        } else {
            true
        };
        // An owned window can stay shown when the owner is hidden; tie the button to the owner
        // so a minimized/hidden video window never leaves a stray floating button on the desktop.
        // SAFETY: the handle is live; IsWindowVisible only reads the window's show state.
        let owner_visible = unsafe { IsWindowVisible(self.hwnd) }.as_bool();
        overlay.set_visible(owner_visible && visible);
        let requested = overlay.take_fullscreen_request();
        if requested {
            if let Err(error) = self.toggle_fullscreen() {
                debug!(%error, "could not toggle fullscreen");
            }
            if let Some(overlay) = self.overlay.as_mut() {
                overlay.set_fullscreen(self.state.fullscreen.is_active());
                overlay.layout(self.hwnd, self.state.client, dpi);
            }
        }
    }

    /// Re-read the client size from Win32 (also used right after creation).
    fn refresh_client_size(&mut self) -> Result<(), WindowError> {
        self.state.client = client_rect(self.hwnd)?;
        Ok(())
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        if let Some(overlay) = self.overlay.as_mut() {
            overlay.destroy();
        }
        // SAFETY: clear the user data first so a message dispatched during DestroyWindow cannot
        // reach the state box that is about to be freed; DestroyWindow is called on the owning
        // thread with a live handle.
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// The current cursor position in screen coordinates; `None` if the query fails.
fn cursor_position() -> Option<(i32, i32)> {
    let mut point = POINT::default();
    // SAFETY: `point` is a valid out-parameter; GetCursorPos only reads the global cursor.
    if unsafe { GetCursorPos(&mut point) }.is_ok() {
        Some((point.x, point.y))
    } else {
        None
    }
}

/// The screen y coordinate below which the overlay auto-shows in fullscreen (80 DIP from the top).
fn top_zone(hwnd: HWND, dpi: u32) -> i32 {
    let mut origin = POINT::default();
    // SAFETY: `hwnd` is the live video window; `origin` is a valid in/out point.
    if unsafe { ClientToScreen(hwnd, &mut origin) }.as_bool() {
        origin.y + 80 * dpi as i32 / 96
    } else {
        i32::MIN
    }
}

/// Make the process per-monitor DPI aware so client sizes are physical pixels.
///
/// Best effort: if another component already set a context (tests, a host process), Windows
/// rejects the call and the window still works with the inherited scaling.
fn enable_dpi_awareness() {
    // SAFETY: the call only stores a process-wide scalar context.
    if let Err(err) =
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
    {
        debug!(
            hr = %format!("{:#x}", err.code().0),
            "process dpi awareness was already set or is unavailable"
        );
    }
}

/// `GetModuleHandleW(NULL)` = the module handle of this executable.
fn module_handle() -> Result<windows::Win32::Foundation::HMODULE, WindowError> {
    // SAFETY: a null module name means "this process", which needs no other preconditions.
    unsafe { GetModuleHandleW(None) }.map_err(|err| WindowError::Win32 {
        context: "GetModuleHandleW",
        hr: err.code().0,
    })
}

/// Register the window class (tolerating a class registered by an earlier `Window`).
fn register_class(instance: HINSTANCE) -> Result<(), WindowError> {
    // SAFETY: LoadCursorW only reads the static resource id; failure leaves a null cursor.
    let cursor: HCURSOR = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default();
    let class = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance,
        hIcon: HICON::default(),
        hCursor: cursor,
        hbrBackground: HBRUSH::default(),
        lpszMenuName: PCWSTR::null(),
        lpszClassName: CLASS_NAME,
    };
    // SAFETY: `class` is fully initialized and outlives the call; the class name and cursor
    // resource are static/owned by the system, and `wndproc` is a valid function pointer.
    let atom = unsafe { RegisterClassW(&raw const class) };
    if atom == 0 {
        // SAFETY: GetLastError only reads the calling thread's last error.
        let error = unsafe { GetLastError() };
        if error != ERROR_CLASS_ALREADY_EXISTS {
            return Err(WindowError::RegisterClass {
                class: CLASS_NAME_STR,
                code: error.0,
            });
        }
        debug!("window class was already registered; reusing it");
    }
    Ok(())
}

/// Window procedure: forwards to [`WindowState`] and validates GDI painting.
unsafe extern "system" fn wndproc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_DESTROY => {
            // SAFETY: the user-data pointer is either null (already cleared) or the live state
            // box owned by Window, and this runs on the owning thread.
            if let Some(state) = unsafe { state_pointer(hwnd).as_mut() } {
                state.quit = true;
            }
            // SAFETY: PostQuitMessage only enqueues WM_QUIT for this thread.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        WM_CLOSE => {
            // SAFETY: the handle is live; DestroyWindow runs WM_DESTROY synchronously.
            match unsafe { DestroyWindow(hwnd) } {
                Ok(()) => LRESULT(0),
                // Defensive: if the window could not be destroyed, leave the default handling
                // (which also destroys it) in charge instead of swallowing the message.
                // SAFETY: DefWindowProcW accepts every message and raw argument pair.
                Err(_) => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
            }
        }
        WM_SIZE => {
            // SAFETY: same as WM_DESTROY.
            if let Some(state) = unsafe { state_pointer(hwnd).as_mut() } {
                state.client = client_rect(hwnd).unwrap_or((0, 0));
                state.resized = true;
            }
            LRESULT(0)
        }
        WM_SETFOCUS => {
            // SAFETY: same as WM_DESTROY.
            if let Some(state) = unsafe { state_pointer(hwnd).as_mut() } {
                state.inputs.on_focus_gained();
            }
            LRESULT(0)
        }
        WM_KILLFOCUS => {
            // SAFETY: same as WM_DESTROY.
            if let Some(state) = unsafe { state_pointer(hwnd).as_mut() } {
                state.inputs.on_focus_lost();
                if let Some(hook) = state.keyhook.as_ref() {
                    // The hook stops swallowing once the window is unfocused; release whatever it
                    // already forwarded so no key stays held on the remote.
                    hook.push_release_all();
                    hook.reset_state();
                }
            }
            LRESULT(0)
        }
        WM_INPUT => {
            // SAFETY: same as WM_DESTROY.
            if let Some(state) = unsafe { state_pointer(hwnd).as_mut() } {
                state.capture_input(lparam);
            }
            // SAFETY: DefWindowProcW frees the RAWINPUT buffer that `lparam` points to; a window
            // procedure that handles WM_INPUT must still fall through to it or leak every packet.
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
        // The swapchain clears every pixel; GDI must not erase the client area behind it.
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut paint = PAINTSTRUCT::default();
            // SAFETY: BeginPaint/EndPaint are paired and only called for this window's paint
            // message on the owning thread; `paint` is a correctly typed out-parameter.
            unsafe {
                let _ = BeginPaint(hwnd, &mut paint);
                let _ = EndPaint(hwnd, &paint);
            }
            LRESULT(0)
        }
        // SAFETY: DefWindowProcW is the documented catch-all for messages the app does not handle.
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

/// Read the `WindowState` pointer stored in `GWLP_USERDATA`.
///
/// # Safety
///
/// Must be called on the thread that owns the window. The returned pointer is null after
/// `Window::drop` clears it, and points to a live box otherwise.
unsafe fn state_pointer(hwnd: HWND) -> *mut WindowState {
    // SAFETY: GetWindowLongPtrW only reads the window's user-data slot.
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowState }
}

/// Read the client rectangle in physical pixels; `(0, 0)` if the query fails.
fn client_rect(hwnd: HWND) -> Result<(u32, u32), WindowError> {
    let mut rect = RECT::default();
    // SAFETY: GetClientRect writes the rectangle into the provided out-parameter.
    unsafe { GetClientRect(hwnd, &mut rect) }.map_err(|err| WindowError::Win32 {
        context: "GetClientRect",
        hr: err.code().0,
    })?;
    Ok((
        u32::try_from(rect.right - rect.left).unwrap_or(0),
        u32::try_from(rect.bottom - rect.top).unwrap_or(0),
    ))
}

/// Window creation and message-loop failures.
#[derive(Debug, thiserror::Error)]
pub enum WindowError {
    /// A Win32 call failed.
    #[error("win32 call failed: {context} (hr={hr:#x})")]
    Win32 {
        /// What was being done.
        context: &'static str,
        /// Failing `HRESULT`.
        hr: i32,
    },

    /// `RegisterClassW` failed with a Win32 error other than "already exists".
    #[error("RegisterClassW(\"{class}\") failed (win32 error {code})")]
    RegisterClass {
        /// Window class name.
        class: &'static str,
        /// Win32 error code.
        code: u32,
    },

    /// `RegisterRawInputDevices` failed, so the window cannot capture keyboard and mouse input.
    #[error("raw input registration failed: {0}")]
    RawInput(#[from] reachly_input_win::InputError),
}

#[cfg(test)]
mod tests {
    use super::{
        InputBuffer, WM_CLOSE, Window, fullscreen_rect, suppress_pointer_events, suppresses_pointer,
    };
    use reachly_protocol::input::{Button, InputEvent};
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::{LPARAM, RECT, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{IsWindow, PostMessageW};

    #[test]
    fn message_age_survives_the_32_bit_tick_wrap() {
        use super::message_age_from_ticks;
        assert_eq!(
            message_age_from_ticks(1_000, 990),
            Duration::from_millis(10)
        );
        // A timestamp older than 2^31 ms (24.8 days uptime) is negative as i32 but still 10 ms old.
        assert_eq!(
            message_age_from_ticks(0x8000_0100, (0x8000_0100u32 - 10) as i32),
            Duration::from_millis(10)
        );
        // 49.7-day wrap: now is 100 ms past the boundary, the message 90 ms before it.
        assert_eq!(
            message_age_from_ticks(0x1_0000_0064, 0xFFFF_FFFAu32 as i32),
            Duration::from_millis(106)
        );
        assert_eq!(
            message_age_from_ticks(5_000, 0),
            Duration::ZERO,
            "a missing timestamp must not look like a 5 s wait"
        );
        assert_eq!(
            message_age_from_ticks(1_000_000, 500_000),
            Duration::ZERO,
            "an age over the ceiling is a bogus value, not a real wait"
        );
    }

    #[test]
    fn the_oldest_pending_event_sets_the_batch_age() {
        let start = Instant::now();
        let mut buffer = InputBuffer::new();
        buffer.on_focus_gained();
        buffer.push_at(
            InputEvent::Key {
                scancode: 0x1e,
                extended: false,
                down: true,
            },
            start,
        );
        buffer.push_at(
            InputEvent::Key {
                scancode: 0x1e,
                extended: false,
                down: false,
            },
            start + Duration::from_millis(5),
        );
        let (events, age) = buffer.take_at(start + Duration::from_millis(7));
        assert_eq!(events.len(), 2);
        assert_eq!(
            age,
            Some(Duration::from_millis(7)),
            "the age is measured from the oldest pending event, not the newest"
        );
        let (_, empty) = buffer.take_at(start + Duration::from_millis(9));
        assert_eq!(empty, None, "an empty batch has no age");
    }

    #[test]
    fn fullscreen_covers_the_monitor_exactly() {
        let rect = RECT {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1080,
        };
        assert_eq!(fullscreen_rect(rect), (1920, 0, 1920, 1080));
    }

    #[test]
    fn a_point_inside_the_overlay_is_suppressed() {
        let rect = RECT {
            left: 100,
            top: 10,
            right: 212,
            bottom: 40,
        };
        assert!(suppresses_pointer(rect, (150, 20)));
        assert!(suppresses_pointer(rect, (100, 10)));
        assert!(!suppresses_pointer(rect, (99, 20)));
        assert!(!suppresses_pointer(rect, (150, 40)));
        assert!(!suppresses_pointer(rect, (212, 20)));
    }

    #[test]
    fn pointer_events_are_dropped_while_over_the_overlay() {
        let events = vec![
            InputEvent::Move { x: 100, y: 100 },
            InputEvent::Button {
                button: Button::Left,
                down: true,
            },
            InputEvent::Wheel {
                delta: 120,
                horizontal: false,
            },
            InputEvent::Key {
                scancode: 0x1E,
                extended: false,
                down: true,
            },
            InputEvent::ReleaseAll,
        ];
        let kept = suppress_pointer_events(events.clone(), true);
        assert_eq!(kept.len(), 2);
        assert!(matches!(kept[0], InputEvent::Key { .. }));
        assert!(matches!(kept[1], InputEvent::ReleaseAll));
        assert_eq!(suppress_pointer_events(events, false).len(), 5);
    }

    /// The close contract Task 6 depends on: `WM_CLOSE` destroys the window, `WM_DESTROY` posts
    /// `WM_QUIT`, and `pump` reports `quit` so the pipeline loop can drop the renderer.
    #[test]
    #[ignore = "requires an interactive desktop window"]
    fn wm_close_sets_quit_and_destroys_the_window() {
        let mut window = Window::new("reachly window close smoke", 160, 120).expect("window");
        let hwnd = window.hwnd();
        // SAFETY: `hwnd` is live and owned by this thread; WM_CLOSE carries only scalar params.
        unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) }.expect("post wm_close");
        let pump = window.pump();
        assert!(
            pump.quit,
            "WM_CLOSE -> WM_DESTROY -> WM_QUIT must stop the loop"
        );
        // SAFETY: IsWindow only queries the handle value.
        assert!(
            !unsafe { IsWindow(Some(hwnd)) }.as_bool(),
            "the window procedure must have destroyed the window"
        );
    }
}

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

use reachly_input_win::{RawInputCapture, Viewport};
use reachly_protocol::input::InputEvent;
use tracing::debug;
use windows::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, HBRUSH, PAINTSTRUCT, UpdateWindow};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_MENU};
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW,
    DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetClientRect, GetWindowLongPtrW, HCURSOR,
    HICON, IDC_ARROW, LoadCursorW, MSG, PM_REMOVE, PeekMessageW, PostQuitMessage, RegisterClassW,
    SW_SHOW, SetWindowLongPtrW, SetWindowTextW, ShowWindow, TranslateMessage, WINDOW_EX_STYLE,
    WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_INPUT, WM_KILLFOCUS, WM_PAINT, WM_QUIT, WM_SETFOCUS,
    WM_SIZE, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};
use windows::core::{HSTRING, PCWSTR, w};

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

/// The window title for the current display list and relay mode.
///
/// - A valid display list renders [`display_title`] (`Reachly — 显示器 n/N`), with
///   ` — 中继模式·画质已降低` appended while `relay == Some(true)`.
/// - Without a display list, relay mode still gets a title of its own
///   (`Reachly — 中继模式·画质已降低`): the stream is already degraded before the ctrl channel
///   supplies the list, and hiding that would misrepresent the picture.
/// - `None` (unknown relay, or a direct link without a display list) means "no title of our own":
///   the caller restores the configured base title.
///
/// `relay == Some(false)` and `relay == None` both omit the suffix; the `unknown` state is for the
/// summary line, not the title. An invalid display list is rejected through [`display_title`] and
/// leaves the title unchanged (the caller keeps whatever it had).
pub fn window_title(display: Option<(u8, u8)>, relay: Option<bool>) -> Option<String> {
    let relayed = relay == Some(true);
    match display {
        Some((active, count)) => {
            let mut title = display_title(active, count)?;
            if relayed {
                title.push_str(" — ");
                title.push_str(RELAY_TITLE_SUFFIX);
            }
            Some(title)
        }
        None if relayed => Some(format!("Reachly — {RELAY_TITLE_SUFFIX}")),
        None => None,
    }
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
        let Some(capture) = self.capture.as_mut() else {
            return;
        };
        if let Some(event) = capture.handle_wm_input(lparam, viewport) {
            route_event(
                &mut self.inputs,
                &mut self.hotkeys,
                &mut self.hotkey_pending,
                event,
            );
        }
        while let Some(event) = capture.take_pending() {
            route_event(
                &mut self.inputs,
                &mut self.hotkeys,
                &mut self.hotkey_pending,
                event,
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
                KeyRoute::Forward => inputs.push(event),
                KeyRoute::Select(index) => hotkey_pending.push(index),
                KeyRoute::Swallow => {}
            }
        }
        other => inputs.push(other),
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
            self.events.push(InputEvent::ReleaseAll);
        }
    }

    /// Queue one captured event; discarded (and counted) while the window is unfocused.
    pub fn push(&mut self, event: InputEvent) {
        if self.focused {
            self.events.push(event);
        } else {
            self.dropped_unfocused = self.dropped_unfocused.saturating_add(1);
        }
    }

    /// Take the captured events in order, including any `ReleaseAll` queued by a focus loss.
    pub fn take(&mut self) -> Vec<InputEvent> {
        std::mem::take(&mut self.events)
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

/// What a [`Window::pump`] call observed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pump {
    /// The window is closing; the caller's loop must exit and drop the renderer.
    pub quit: bool,
    /// At least one `WM_SIZE` was handled; resize the swapchain to [`Window::client_size`].
    pub resized: bool,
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
                viewport: None,
                inputs: InputBuffer::new(),
                hotkeys: HotkeyFilter::new(),
                hotkey_pending: Vec::new(),
                capture_dropped: 0,
            }),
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
        debug!(
            width = window.state.client.0,
            height = window.state.client.1,
            "created the controller window"
        );
        Ok(window)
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
    pub fn take_input_events(&mut self) -> Vec<InputEvent> {
        self.state.inputs.take()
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
        Pump {
            quit: self.state.quit,
            resized: std::mem::take(&mut self.state.resized),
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
        // SAFETY: clear the user data first so a message dispatched during DestroyWindow cannot
        // reach the state box that is about to be freed; DestroyWindow is called on the owning
        // thread with a live handle.
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.hwnd);
        }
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
    use super::{WM_CLOSE, Window};
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{IsWindow, PostMessageW};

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

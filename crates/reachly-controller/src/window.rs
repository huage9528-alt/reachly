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
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW,
    DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetClientRect, GetWindowLongPtrW, HCURSOR,
    HICON, IDC_ARROW, LoadCursorW, MSG, PM_REMOVE, PeekMessageW, PostQuitMessage, RegisterClassW,
    SW_SHOW, SetWindowLongPtrW, ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WM_CLOSE,
    WM_DESTROY, WM_ERASEBKGND, WM_INPUT, WM_KILLFOCUS, WM_PAINT, WM_QUIT, WM_SETFOCUS, WM_SIZE,
    WNDCLASSW, WS_OVERLAPPEDWINDOW,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::renderer::Rect;

/// Window class name. Registered once per process; later registrations are tolerated.
const CLASS_NAME: PCWSTR = w!("ReachlyControllerWindow");

/// Human-readable form for error messages.
const CLASS_NAME_STR: &str = "ReachlyControllerWindow";

/// The controller window: a `WS_OVERLAPPEDWINDOW` plus the state its window procedure updates.
///
/// Not `Send`/`Sync`; see the module docs.
pub struct Window {
    hwnd: HWND,
    state: Box<WindowState>,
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
        let Some(capture) = self.capture.as_mut() else {
            return;
        };
        let viewport = self.viewport;
        if let Some(event) = capture.handle_wm_input(lparam, viewport) {
            self.inputs.push(event);
        }
        while let Some(event) = capture.take_pending() {
            self.inputs.push(event);
        }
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
                capture_dropped: 0,
            }),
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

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

use std::ffi::c_void;
use std::marker::PhantomData;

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
    WM_DESTROY, WM_ERASEBKGND, WM_PAINT, WM_QUIT, WM_SIZE, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};
use windows::core::{HSTRING, PCWSTR, w};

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

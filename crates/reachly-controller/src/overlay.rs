//! 控端视频窗口顶部的悬浮条：一个 owned、颜色键透明的 layered popup。
//!
//! 它只做两件事：显示「全屏」/「退出全屏」，点击后设置一个请求位，由
//! [`crate::window::Window::pump`] 消费并切换全屏。它不碰 D3D 的 swapchain，也不参与
//! Raw Input 的转发；指针在它上面时，[`crate::window::Window::take_input_events`] 会丢弃
//! 指针事件，键盘照常。
//!
//! # 为什么用颜色键而不是逐像素 alpha
//!
//! GDI 画不出带 alpha 的抗锯齿圆角；颜色键（`LWA_COLORKEY`）让圆角外的窗口区域透明，
//! 30 px 高的按钮上看不出差别，代码少一层 32 位 DIB 与 alpha 平面处理。文字在 layered
//! 窗口上会退化为灰度抗锯齿，这是可接受的取舍。

use std::ffi::c_void;

use windows::Win32::Foundation::{
    COLORREF, ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT,
    RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    ANTIALIASED_QUALITY, BeginPaint, CLIP_DEFAULT_PRECIS, ClientToScreen, CreateFontW, CreatePen,
    CreateSolidBrush, DEFAULT_CHARSET, DT_LEFT, DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW,
    EndPaint, FillRect, HBRUSH, HDC, HFONT, HGDIOBJ, HPEN, InvalidateRect, LineTo, MoveToEx,
    OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, RoundRect, SelectObject, SetBkMode, SetTextColor,
    TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GWLP_USERDATA, GetClientRect,
    GetWindowLongPtrW, GetWindowRect, HICON, IDC_HAND, LWA_COLORKEY, LoadCursorW, RegisterClassW,
    SW_HIDE, SW_SHOWNA, SWP_NOACTIVATE, SWP_NOZORDER, SetLayeredWindowAttributes,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_NCDESTROY, WM_PAINT, WNDCLASS_STYLES, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::renderer::Rect;

/// 透明区域用的颜色键；按钮/文字都不会用到这个纯品红。
pub const OVERLAY_COLOR_KEY: COLORREF = COLORREF(0x00FF00FF);

/// 按钮背景（`#16202A`，COLORREF 是 0x00BBGGRR）。
const BACKGROUND: COLORREF = COLORREF(0x002A2016);
/// hover 时略亮的背景。
const BACKGROUND_HOVER: COLORREF = COLORREF(0x00362A1D);
/// 1 px 描边。
const BORDER: COLORREF = COLORREF(0x005A5048);
/// 主色（`#0F6B5F`）。
const ACCENT: COLORREF = COLORREF(0x005F6B0F);
/// 图标颜色：主色的浅色版本，在深底上够亮。
const ICON: COLORREF = COLORREF(0x00A8D8CE);
/// 文字。
const TEXT: COLORREF = COLORREF(0x00FFFFFF);

/// 窗口类名。
const CLASS_NAME: PCWSTR = w!("ReachlyOverlay");

/// `WM_MOUSELEAVE` 没有出现在 windows crate 的生成绑定里；值取自 Win32 头文件（0x02A3）。
const WM_MOUSELEAVE: u32 = 0x02A3;

/// `pill_rect` 的基准尺寸（DIP）。
const PILL_HEIGHT: i32 = 30;
const PILL_WIDTH: i32 = 112;
const PILL_WIDTH_FULLSCREEN: i32 = 136;
const PILL_TOP: i32 = 10;

/// 悬浮条的创建失败。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OverlayError {
    /// 窗口类注册失败。
    #[error("the overlay window class is unavailable (Win32 error {0})")]
    Class(u32),
    /// 定位当前进程模块失败。
    #[error("cannot locate the process module: {0}")]
    Module(String),
    /// `CreateWindowExW` 失败。
    #[error("creating the overlay window failed: {0}")]
    Window(String),
    /// `SetLayeredWindowAttributes` 失败。
    #[error("applying the overlay's color key failed: {0}")]
    Layered(String),
}

/// 悬浮条窗口 + 它的 GDI 资源。
pub struct Overlay {
    hwnd: HWND,
    state: Box<OverlayState>,
}

struct OverlayState {
    hwnd: HWND,
    dpi: u32,
    fullscreen: bool,
    hover: bool,
    requested: bool,
    visible: bool,
    /// 上一次 `SetWindowPos` 的屏幕矩形，避免每帧移动窗口。
    last: Option<(i32, i32, i32, i32)>,
    font: HFONT,
    background: HBRUSH,
    hover_background: HBRUSH,
    key_brush: HBRUSH,
    border: HPEN,
    hover_border: HPEN,
    accent: HPEN,
}

impl OverlayState {
    fn new(dpi: u32) -> Self {
        // SAFETY: the GDI constructors only take scalar colors/dimensions and return handles that
        // this state owns and deletes in `Drop`.
        unsafe {
            Self {
                hwnd: HWND::default(),
                dpi,
                fullscreen: false,
                hover: false,
                requested: false,
                visible: true,
                last: None,
                font: create_font(dpi),
                background: CreateSolidBrush(BACKGROUND),
                hover_background: CreateSolidBrush(BACKGROUND_HOVER),
                key_brush: CreateSolidBrush(OVERLAY_COLOR_KEY),
                border: CreatePen(PS_SOLID, 1, BORDER),
                hover_border: CreatePen(PS_SOLID, 1, ACCENT),
                accent: CreatePen(PS_SOLID, 2, ICON),
            }
        }
    }
}

impl Drop for OverlayState {
    fn drop(&mut self) {
        // SAFETY: every handle was created by the GDI constructors in `new` (or replaced in
        // `layout` while the old one was deleted there) and this state is the only owner.
        unsafe {
            let _ = DeleteObject(HGDIOBJ(self.font.0));
            let _ = DeleteObject(HGDIOBJ(self.background.0));
            let _ = DeleteObject(HGDIOBJ(self.hover_background.0));
            let _ = DeleteObject(HGDIOBJ(self.key_brush.0));
            let _ = DeleteObject(HGDIOBJ(self.border.0));
            let _ = DeleteObject(HGDIOBJ(self.hover_border.0));
            let _ = DeleteObject(HGDIOBJ(self.accent.0));
        }
    }
}

impl Overlay {
    /// 在 `owner` 上创建一个 owned 的 layered popup；`owner` 必须是本线程的视频窗口。
    pub fn new(owner: HWND, dpi: u32) -> Result<Self, OverlayError> {
        let module = unsafe { GetModuleHandleW(None) }
            .map_err(|error| OverlayError::Module(format!("GetModuleHandleW failed: {error}")))?;
        let instance = HINSTANCE::from(module);
        register_class(instance)?;

        let mut state = Box::new(OverlayState::new(dpi));
        let state_pointer = &raw mut *state;
        let title = HSTRING::new();
        // SAFETY: the class is registered; the title is a live (empty) HSTRING; the owner is a
        // live window on this thread; the instance belongs to this process; the parameter is the
        // stable heap address of `state`, which lives until `Overlay::drop`.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                CLASS_NAME,
                &title,
                WS_POPUP,
                0,
                0,
                PILL_WIDTH,
                PILL_HEIGHT,
                Some(owner),
                None,
                Some(instance),
                Some(state_pointer.cast()),
            )
        }
        .map_err(|error| OverlayError::Window(error.to_string()))?;
        state.hwnd = hwnd;
        // SAFETY: the handle is live and owned by this thread; the state box outlives the window
        // (it is a field of `Overlay`, and `Overlay::destroy` clears the slot before destroying).
        unsafe {
            SetWindowLongPtrW(
                hwnd,
                GWLP_USERDATA,
                (&raw mut *state).cast::<c_void>() as isize,
            );
        }
        // SAFETY: the handle is live; the color key is a pure color value and the flags are the
        // documented combination for a color-keyed layered window.
        if let Err(error) =
            unsafe { SetLayeredWindowAttributes(hwnd, OVERLAY_COLOR_KEY, 0, LWA_COLORKEY) }
        {
            // SAFETY: the handle is live; the state slot is cleared before the destroy so a
            // synchronous WM_NCDESTROY cannot dereference it.
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(hwnd);
            }
            return Err(OverlayError::Layered(error.to_string()));
        }
        // SAFETY: the handle is live; SW_SHOWNA shows without activating the overlay.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNA);
        }
        Ok(Self { hwnd, state })
    }

    /// 把悬浮条摆到视频窗口客户区顶部居中；尺寸/DPI 变化时重设字体。
    pub fn layout(&mut self, owner: HWND, client: (u32, u32), dpi: u32) {
        if self.state.dpi != dpi {
            self.state.dpi = dpi;
            let old = self.state.font;
            self.state.font = unsafe { create_font(dpi) };
            // SAFETY: the old font was created by create_font and is no longer selected anywhere.
            unsafe {
                let _ = DeleteObject(HGDIOBJ(old.0));
            }
        }
        let rect = pill_rect(client, dpi, pill_label(self.state.fullscreen));
        let mut origin = POINT {
            x: rect.x as i32,
            y: rect.y as i32,
        };
        // SAFETY: owner is a live window on this thread; `origin` is a valid in/out point.
        if !unsafe { ClientToScreen(owner, &mut origin) }.as_bool() {
            return;
        }
        let next = (origin.x, origin.y, rect.width as i32, rect.height as i32);
        if self.state.last == Some(next) {
            return;
        }
        // SAFETY: the handle is live; the position/size are scalars; SWP_NOZORDER keeps the owned
        // window above its owner without touching the activation order.
        let _ = unsafe {
            SetWindowPos(
                self.hwnd,
                None,
                next.0,
                next.1,
                next.2,
                next.3,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
        };
        self.state.last = Some(next);
        // SAFETY: the handle is live; invalidating only schedules the next paint.
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    /// 切换按钮文案（「全屏」/「退出全屏」）。
    pub fn set_fullscreen(&mut self, fullscreen: bool) {
        if self.state.fullscreen == fullscreen {
            return;
        }
        self.state.fullscreen = fullscreen;
        self.state.last = None;
        // SAFETY: the handle is live; invalidating only schedules the next paint.
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    /// 显示/隐藏；`SW_SHOWNA` 不抢焦点。
    pub fn set_visible(&mut self, visible: bool) {
        if self.state.visible == visible {
            return;
        }
        self.state.visible = visible;
        // SAFETY: the handle is live; ShowWindow only changes the show state.
        unsafe {
            let _ = ShowWindow(self.hwnd, if visible { SW_SHOWNA } else { SW_HIDE });
        }
    }

    /// 取走「点了一下全屏」的请求；没有请求返回 `false`。
    pub fn take_fullscreen_request(&mut self) -> bool {
        let requested = self.state.requested;
        self.state.requested = false;
        requested
    }

    /// 当前的屏幕矩形（用于判断指针是否在按钮上）。
    pub fn screen_rect(&self) -> RECT {
        let mut rect = RECT::default();
        // SAFETY: the handle is live; GetWindowRect writes into `rect`.
        if unsafe { GetWindowRect(self.hwnd, &mut rect) }.is_ok() {
            rect
        } else {
            RECT::default()
        }
    }

    /// 销毁窗口并清空 user data；幂等。
    pub fn destroy(&mut self) {
        if self.hwnd.0.is_null() {
            return;
        }
        // SAFETY: clear the user-data slot first so a message dispatched during DestroyWindow
        // cannot reach the state box; the handle is live and owned by this thread.
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.hwnd);
        }
        self.hwnd = HWND::default();
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        self.destroy();
    }
}

/// 悬浮条的文案。
pub fn pill_label(fullscreen: bool) -> &'static str {
    if fullscreen { "退出全屏" } else { "全屏" }
}

/// 客户区里的悬浮条矩形（物理像素；x/y 非负，所以可以直接用 `Rect`）。
pub fn pill_rect(client: (u32, u32), dpi: u32, label: &str) -> Rect {
    let width = scaled(pill_width(label), dpi) as u32;
    let height = scaled(PILL_HEIGHT, dpi) as u32;
    Rect {
        x: client.0.saturating_sub(width) / 2,
        y: scaled(PILL_TOP, dpi) as u32,
        width,
        height,
    }
}

fn pill_width(label: &str) -> i32 {
    if label == pill_label(true) {
        PILL_WIDTH_FULLSCREEN
    } else {
        PILL_WIDTH
    }
}

fn scaled(value: i32, dpi: u32) -> i32 {
    value * dpi as i32 / 96
}

fn register_class(instance: HINSTANCE) -> Result<(), OverlayError> {
    // SAFETY: IDC_HAND is a system cursor resource; LoadCursorW only loads it.
    let cursor = unsafe { LoadCursorW(None, IDC_HAND) }
        .map_err(|error| OverlayError::Class(error.code().0 as u32))?;
    let class = WNDCLASSW {
        style: WNDCLASS_STYLES(0),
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
    // SAFETY: `class` is fully initialized and outlives the call; the class name and cursor are
    // static/owned by the system and `wndproc` is a valid function pointer.
    let atom = unsafe { RegisterClassW(&raw const class) };
    if atom == 0 {
        // SAFETY: GetLastError only reads the calling thread's last error.
        let error = unsafe { GetLastError() };
        if error != ERROR_CLASS_ALREADY_EXISTS {
            return Err(OverlayError::Class(error.0));
        }
    }
    Ok(())
}

/// 创建一个适合悬浮条文字的字号；调用方负责 `DeleteObject`。
unsafe fn create_font(dpi: u32) -> HFONT {
    // SAFETY: CreateFontW only allocates a font from scalar parameters and a static face name.
    unsafe {
        CreateFontW(
            -scaled(13, dpi),
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            0,
            w!("Segoe UI"),
        )
    }
}

unsafe extern "system" fn wndproc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut paint = PAINTSTRUCT::default();
            // SAFETY: BeginPaint/EndPaint are paired for this window's paint message.
            let device = unsafe { BeginPaint(hwnd, &mut paint) };
            if !device.0.is_null()
                // SAFETY: the user-data pointer is the live state box or null.
                && let Some(state) = unsafe { state_pointer(hwnd).as_mut() }
            {
                paint_overlay(device, state);
            }
            // SAFETY: paired with the BeginPaint above.
            unsafe {
                let _ = EndPaint(hwnd, &paint);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            // SAFETY: the user-data pointer is the live state box or null.
            if let Some(state) = unsafe { state_pointer(hwnd).as_mut() } {
                if !state.hover {
                    state.hover = true;
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    // SAFETY: `track` is a fully initialized TRACKMOUSEEVENT for this window.
                    unsafe {
                        let _ = TrackMouseEvent(&mut track);
                    }
                }
                // SAFETY: the handle is live; invalidating only schedules the next paint.
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            // SAFETY: the user-data pointer is the live state box or null.
            if let Some(state) = unsafe { state_pointer(hwnd).as_mut() } {
                state.hover = false;
                // SAFETY: the handle is live; invalidating only schedules the next paint.
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            // SAFETY: the user-data pointer is the live state box or null.
            if let Some(state) = unsafe { state_pointer(hwnd).as_mut() } {
                state.requested = true;
            }
            LRESULT(0)
        }
        // 悬浮条不自己关闭：它的生命周期跟着 owner 的视频窗口。
        WM_CLOSE | WM_DESTROY => LRESULT(0),
        WM_NCDESTROY => {
            // SAFETY: the handle is being destroyed; clearing the slot prevents later messages
            // from dereferencing a freed state box.
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            LRESULT(0)
        }
        // SAFETY: DefWindowProcW is the documented catch-all.
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

/// 画一帧：颜色键底 → 圆角按钮 → 四角图标 → 文字。
fn paint_overlay(hdc: HDC, state: &OverlayState) {
    let mut client = RECT::default();
    // SAFETY: hdc is the paint DC and `client` is a valid out-parameter.
    if unsafe { GetClientRect(state.hwnd, &mut client) }.is_err() {
        return;
    }
    // SAFETY: all handles are owned by `state` and live for the duration of the paint; the
    // selected objects are restored before returning.
    unsafe {
        FillRect(hdc, &client, state.key_brush);
        let background = if state.hover {
            state.hover_background
        } else {
            state.background
        };
        let old_brush = SelectObject(hdc, HGDIOBJ(background.0));
        let border = if state.hover {
            state.hover_border
        } else {
            state.border
        };
        let old_pen = SelectObject(hdc, HGDIOBJ(border.0));
        let radius = scaled(10, state.dpi);
        let _ = RoundRect(hdc, 0, 0, client.right, client.bottom, radius, radius);
        SelectObject(hdc, old_pen);
        SelectObject(hdc, old_brush);

        // 四角展开图标。
        let icon = scaled(14, state.dpi);
        let left = scaled(13, state.dpi);
        let top = (client.bottom - icon) / 2;
        let right = left + icon;
        let bottom = top + icon;
        let arm = scaled(5, state.dpi);
        let old_pen = SelectObject(hdc, HGDIOBJ(state.accent.0));
        for (from, to) in [
            ((left, top), (left + arm, top)),
            ((left, top), (left, top + arm)),
            ((right, top), (right - arm, top)),
            ((right, top), (right, top + arm)),
            ((left, bottom), (left + arm, bottom)),
            ((left, bottom), (left, bottom - arm)),
            ((right, bottom), (right - arm, bottom)),
            ((right, bottom), (right, bottom - arm)),
        ] {
            let _ = MoveToEx(hdc, from.0, from.1, None);
            let _ = LineTo(hdc, to.0, to.1);
        }
        SelectObject(hdc, old_pen);

        // 文字：图标右侧到右边距。
        let mut wide: Vec<u16> = pill_label(state.fullscreen).encode_utf16().collect();
        let mut text = RECT {
            left: right + scaled(8, state.dpi),
            top: 0,
            right: client.right - scaled(10, state.dpi),
            bottom: client.bottom,
        };
        let old_font = SelectObject(hdc, HGDIOBJ(state.font.0));
        let _ = SetBkMode(hdc, TRANSPARENT);
        let _ = SetTextColor(hdc, TEXT);
        let _ = DrawTextW(
            hdc,
            &mut wide,
            &mut text,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
        SelectObject(hdc, old_font);
    }
}

/// 读取 `GWLP_USERDATA` 里的状态指针；窗口销毁前一直有效。
unsafe fn state_pointer(hwnd: HWND) -> *mut OverlayState {
    // SAFETY: GetWindowLongPtrW only reads the user-data slot.
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut OverlayState }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pill_is_centered_on_the_top_edge() {
        let rect = pill_rect((1920, 1080), 96, pill_label(false));
        assert_eq!(
            (rect.x, rect.y, rect.width, rect.height),
            (904, 10, 112, 30)
        );
    }

    #[test]
    fn the_fullscreen_label_is_wider() {
        assert_eq!(pill_label(true), "退出全屏");
        assert_eq!(pill_label(false), "全屏");
        let rect = pill_rect((1920, 1080), 96, pill_label(true));
        assert_eq!(rect.width, 136);
        assert_eq!(rect.x, (1920 - 136) / 2);
    }

    #[test]
    fn dpi_scales_the_pill() {
        let rect = pill_rect((1920, 1080), 144, pill_label(false));
        assert_eq!(rect.height, 45);
        assert_eq!(rect.width, 168);
        assert_eq!(rect.x, (1920 - 168) / 2);
        assert_eq!(rect.y, 15);
    }

    #[test]
    fn a_narrow_client_still_centers_without_underflow() {
        let rect = pill_rect((80, 60), 96, pill_label(false));
        assert_eq!(rect.x, 0);
    }
}

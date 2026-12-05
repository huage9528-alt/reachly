//! 外壳主窗口（M6 spec §9.2/§9.3）：静态界面、单实例与关闭流程。
//!
//! 本模块只做窗口骨架：Win32 窗口类、GDI 双缓冲绘制、原生 `EDIT`/`BUTTON` 子控件、单实例
//! 唤醒与 `WM_CLOSE` 退出。设置窗口（Task 12）与引擎监督（Task 13）不在本模块；界面数据因此
//! 在 [`fake_model`] 里用假身份与假密码填进 [`crate::ui_state::Model`]，绘制层只读状态机，
//! Task 13 替换的是喂给状态机的事件来源，而不是这里任何一行绘制代码。
//!
//! # 线程与所有权
//!
//! 窗口在本线程创建、抽消息、销毁；[`Shell`] 因此不能跨线程（含 `HWND` 裸指针）。Win32 侧
//! 需要的全部状态放在 `Box<ShellState>` 里：指针在 `WM_CREATE` 存进 `GWLP_USERDATA`，`Box`
//! 由 [`Shell`] 持有，地址稳定，窗口销毁后才释放。
//!
//! # 绘制
//!
//! `WM_PAINT` 走内存 DC + `BitBlt` 双缓冲：先填 canvas，再画卡片、文字与状态点，原生控件由
//! 系统自己绘制。布局与字号只写 DIP，绘制时乘 `dpi/96`；`WM_CREATE`/`WM_DPICHANGED` 都重新
//! `GetDpiForWindow`，后者重建字体与画刷并按新 DPI 重排子控件。`WM_ERASEBKGND` 返回 1，避免
//! 系统在双缓冲画面之前先刷一遍底色造成闪烁。
//!
//! # 单实例
//!
//! `Local\ReachlyShell` 互斥体是进程级门闩：已存在时用 `FindWindowW` 找到已有窗口并
//! `PostMessage(WM_APP+1)`，让它 `SW_RESTORE` + 置前，本进程直接成功退出且不创建第二个窗口。
//!
//! # GDI 对象
//!
//! 画刷、画笔与字体由 [`Palette`]/[`Fonts`] 创建并只在它们的 `Drop` 里删除；每帧绘制只在
//! 内存 DC 里选择/还原这些对象，不额外申请句柄，所以窗口关掉后没有 GDI 泄漏。

use std::ffi::c_void;
use std::fmt;
use std::path::PathBuf;

use reachly_engine_events::EngineEvent;
use tracing::debug;
use windows::Win32::Foundation::{
    COLORREF, ERROR_ALREADY_EXISTS, ERROR_CLASS_ALREADY_EXISTS, GetLastError, HANDLE, HINSTANCE,
    HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleBitmap,
    CreateCompatibleDC, CreateFontW, CreatePen, CreateSolidBrush, DEFAULT_CHARSET,
    DRAW_TEXT_FORMAT, DT_LEFT, DT_RIGHT, DT_SINGLELINE, DT_TOP, DT_VCENTER, DeleteDC, DeleteObject,
    DrawTextW, Ellipse, EndPaint, FillRect, GetStockObject, HBITMAP, HBRUSH, HDC, HFONT, HGDIOBJ,
    HPEN, InvalidateRect, NULL_PEN, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, RoundRect, SRCCOPY,
    SelectObject, SetBkMode, SetTextColor, TRANSPARENT, UpdateWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::WindowsAndMessaging::{
    BN_CLICKED, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, CREATESTRUCTW, CW_USEDEFAULT, CreateWindowExW,
    DefWindowProcW, DestroyWindow, DispatchMessageW, ES_AUTOHSCROLL, FindWindowW, GWLP_USERDATA,
    GetClientRect, GetMessageW, GetWindowLongPtrW, HCURSOR, HICON, HMENU, IDC_ARROW, IsChild,
    IsDialogMessageW, IsWindow, LoadCursorW, MINMAXINFO, MSG, MoveWindow, PostMessageW,
    PostQuitMessage, RegisterClassW, SPI_GETWORKAREA, SW_HIDE, SW_RESTORE, SW_SHOW, SWP_NOACTIVATE,
    SWP_NOZORDER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SendMessageW, SetForegroundWindow,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, SystemParametersInfoW, TranslateMessage,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE, WM_COMMAND, WM_CREATE, WM_DESTROY,
    WM_DPICHANGED, WM_ERASEBKGND, WM_GETMINMAXINFO, WM_NCDESTROY, WM_PAINT, WM_SETFONT,
    WNDCLASS_STYLES, WNDCLASSW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN,
    WS_EX_CONTROLPARENT, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::config::Config;
use crate::ui_state::{Dot, Model};

// ---- 窗口与消息 ----

/// 窗口类名：单实例唤醒时 `FindWindowW` 用它找已有窗口。
const CLASS_NAME: PCWSTR = w!("ReachlyShellWindow");

/// 人类可读的类名，只用于错误文案。
const CLASS_NAME_STR: &str = "ReachlyShellWindow";

/// 单实例互斥体；`Local\` 前缀把作用域限制在当前登录会话。
const MUTEX_NAME: PCWSTR = w!("Local\\ReachlyShell");

/// 第二个实例用来唤醒第一个实例的私有消息。
const WAKE_MESSAGE: u32 = WM_APP + 1;

/// 标题栏文字。
const WINDOW_TITLE: &str = "Reachly";

/// 布局 DIP 的基准 DPI。
const BASE_DPI: u32 = 96;

// ---- 控件 ID（Task 13 的 WM_COMMAND 分派按这些值接） ----

const ID_CONNECT: i32 = 1001;
const ID_COPY_ID: i32 = 1002;
const ID_COPY_PASSWORD: i32 = 1003;
const ID_STOP: i32 = 1004;
const ID_START: i32 = 1005;
const ID_SETTINGS: i32 = 1006;
const ID_EDIT_TARGET: i32 = 1010;
const ID_EDIT_PASSWORD: i32 = 1011;

// ---- 假数据（Task 13 接入真实身份与引擎事件后删除） ----

/// 本任务的假设备 ID（9 位，界面按 3 位分组显示）。
const FAKE_DEVICE_ID: &str = "482193776";

/// 本任务的假临时密码（8 位，界面按 4 位分组显示）。
const FAKE_PASSWORD: &str = "73912054";

/// 底部版本号取自 Cargo 包版本。
const VERSION_TEXT: &str = concat!("v", env!("CARGO_PKG_VERSION"));

// ---- 设计 token（spec §9.2） ----

const INK: COLORREF = rgb(0x16, 0x20, 0x2A);
/// 次要文字色；设置窗口的标签共用这一份 token。
pub(crate) const MUTED: COLORREF = rgb(0x5E, 0x6A, 0x75);
/// 页面底色；设置窗口的背景共用这一份 token。
pub(crate) const CANVAS: COLORREF = rgb(0xF3, 0xF5, 0xF7);
const PAPER: COLORREF = rgb(0xFF, 0xFF, 0xFF);
const LINE: COLORREF = rgb(0xE3, 0xE7, 0xEA);
const ACCENT: COLORREF = rgb(0x0F, 0x6B, 0x5F);
const DANGER: COLORREF = rgb(0xB2, 0x3A, 0x2E);

/// `COLORREF` 是 `0x00BBGGRR`（不是 RGB 习惯的 `0xRRGGBB`）。
const fn rgb(red: u32, green: u32, blue: u32) -> COLORREF {
    COLORREF(red | (green << 8) | (blue << 16))
}

// ---- 布局（DIP；spec §9.3 的逐值实现） ----

/// 窗口客户区尺寸（DIP）。
const CLIENT_WIDTH: i32 = 560;
const CLIENT_HEIGHT: i32 = 620;

/// 页面左右边距。
const MARGIN: i32 = 28;

/// 卡片圆角半径。
const CARD_RADIUS: i32 = 10;

/// 卡片内边距。
const CARD_PADDING: i32 = 20;

/// 一个 DIP 矩形；绘制与布局时统一换算成物理像素。
#[derive(Clone, Copy)]
struct Dip {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

/// 卡片 1「这台电脑」。
///
/// 高度 196 让 20 DIP 内边距正好容纳全部六行内容；同时使第二块与第一块保持 240 的纵向节距
/// （标题 28→268、卡片 66→306），第二块标题因此落在两张卡片之间而不是压住卡片底边。
const CARD_ONE: Dip = Dip {
    x: MARGIN,
    y: 66,
    width: CLIENT_WIDTH - 2 * MARGIN,
    height: 196,
};

/// 卡片 2「连到另一台电脑」。
const CARD_TWO: Dip = Dip {
    x: MARGIN,
    y: 306,
    width: CLIENT_WIDTH - 2 * MARGIN,
    height: 176,
};

/// 卡片内容左边界（页面边距 + 卡片内边距）。
const CARD_LEFT: i32 = MARGIN + CARD_PADDING;

/// 卡片内容右边界。
const CARD_RIGHT: i32 = CLIENT_WIDTH - MARGIN - CARD_PADDING;

/// 区块标题「这台电脑」。
const TITLE_ONE: Dip = Dip {
    x: MARGIN,
    y: 28,
    width: CLIENT_WIDTH - 2 * MARGIN,
    height: 30,
};

/// 区块标题「连到另一台电脑」。
const TITLE_TWO: Dip = Dip {
    x: MARGIN,
    y: 268,
    width: CLIENT_WIDTH - 2 * MARGIN,
    height: 30,
};

/// 卡片 1 的「设备 ID」标签。
const LABEL_ID: Dip = Dip {
    x: CARD_LEFT,
    y: 86,
    width: 260,
    height: 16,
};

/// 卡片 1 的设备 ID 号码。
const VALUE_ID: Dip = Dip {
    x: CARD_LEFT,
    y: 102,
    width: 380,
    height: 34,
};

/// 卡片 1 的「临时密码」标签。
const LABEL_PASSWORD: Dip = Dip {
    x: CARD_LEFT,
    y: 144,
    width: 64,
    height: 16,
};

/// 密码行右侧的唯一解释文字。
const HINT_PASSWORD: Dip = Dip {
    x: CARD_LEFT + 64,
    y: 144,
    width: CARD_RIGHT - (CARD_LEFT + 64) - 76,
    height: 16,
};

/// 卡片 1 的临时密码号码。
const VALUE_PASSWORD: Dip = Dip {
    x: CARD_LEFT,
    y: 160,
    width: 380,
    height: 34,
};

/// 卡片 1 内部的分隔线。
const SEPARATOR: Dip = Dip {
    x: CARD_LEFT,
    y: 202,
    width: CARD_RIGHT - CARD_LEFT,
    height: 1,
};

/// 状态点（8×8 DIP）。
const STATUS_DOT: Dip = Dip {
    x: CARD_LEFT,
    y: 223,
    width: 8,
    height: 8,
};

/// 状态文字。
const STATUS_TEXT: Dip = Dip {
    x: CARD_LEFT + 16,
    y: 212,
    width: 300,
    height: 30,
};

/// 卡片 2 的「设备 ID」标签。
const LABEL_TARGET: Dip = Dip {
    x: CARD_LEFT,
    y: 334,
    width: 64,
    height: 16,
};

/// 卡片 2 的「密码」标签。
const LABEL_TARGET_PASSWORD: Dip = Dip {
    x: CARD_LEFT,
    y: 374,
    width: 64,
    height: 16,
};

/// 底部版本号（右对齐，与「设置」同一行）。
const VERSION: Dip = Dip {
    x: MARGIN,
    y: 560,
    width: CLIENT_WIDTH - 2 * MARGIN,
    height: 30,
};

// ---- 原生控件矩形（DIP） ----

const COPY_ID: Dip = Dip {
    x: CARD_RIGHT - 64,
    y: 104,
    width: 64,
    height: 28,
};

const COPY_PASSWORD: Dip = Dip {
    x: CARD_RIGHT - 64,
    y: 162,
    width: 64,
    height: 28,
};

const STOP: Dip = Dip {
    x: CARD_RIGHT - 88,
    y: 212,
    width: 88,
    height: 30,
};

/// `ID_START` 与「停止被控」占同一个位置；本任务它保持隐藏。
const START: Dip = STOP;

const CONNECT: Dip = Dip {
    x: CARD_RIGHT - 88,
    y: 404,
    width: 88,
    height: 32,
};

const SETTINGS: Dip = Dip {
    x: MARGIN,
    y: 560,
    width: 80,
    height: 30,
};

/// 「保存成功，下次连接生效」出现在设置按钮右侧、版本号之前（Task 13 决定它显示多久）。
const NOTICE: Dip = Dip {
    x: SETTINGS.x + SETTINGS.width + 12,
    y: SETTINGS.y,
    width: 260,
    height: SETTINGS.height,
};

const EDIT_TARGET: Dip = Dip {
    x: CARD_LEFT + 64,
    y: 326,
    width: 200,
    height: 32,
};

const EDIT_PASSWORD: Dip = Dip {
    x: CARD_LEFT + 64,
    y: 366,
    width: 200,
    height: 32,
};

/// 字体族：界面文字与数字各一种（spec §9.2）。
const UI_FACE: PCWSTR = w!("Segoe UI");
const DIGITS_FACE: PCWSTR = w!("Consolas");

/// 字重：标题 Semibold，其余 Regular。
const WEIGHT_REGULAR: i32 = 400;
const WEIGHT_SEMIBOLD: i32 = 600;

/// 本模块的 `Result` 别名；内部辅助函数统一返回带上下文的 [`ShellError`]。
type ShellResult<T> = Result<T, ShellError>;

/// 外壳启动时需要的输入；由 `main` 从数据目录组装。
#[derive(Debug, Clone)]
pub struct Startup {
    /// 已加载并校验过的持久化设置。
    pub config: Config,
    /// `config.ini` 的完整路径（Task 12 的设置窗口保存时用）。
    pub config_path: PathBuf,
    /// `identity.key` 的完整路径（Task 13 加载设备身份时用）。
    pub identity_path: PathBuf,
}

/// 窗口创建、绘制与消息循环的失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellError(String);

impl ShellError {
    /// 直接给出可读文案。
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }

    /// 把一次失败的 Win32 调用折算成带上下文与 HRESULT 的错误。
    fn win32(context: &'static str, error: windows::core::Error) -> Self {
        Self::new(format!(
            "win32 call failed: {context} (hr={:#x})",
            error.code().0
        ))
    }
}

impl fmt::Display for ShellError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ShellError {}

/// 打开外壳窗口并阻塞到它关闭；已有实例时只唤醒它并返回。
pub fn run(startup: Startup) -> Result<(), ShellError> {
    let instance = create_instance_mutex()?;
    if instance.already_running {
        wake_existing_window();
        // 互斥体句柄随 `instance` 的 Drop 关闭；本进程不创建第二个窗口。
        return Ok(());
    }
    let shell = Shell::new(startup)?;
    shell.message_loop()
}

/// 单实例互斥体；Drop 关闭句柄，保证进程退出前后不留句柄。
struct InstanceMutex {
    handle: HANDLE,
    /// 创建时发现同名互斥体已存在：本进程是第二个实例。
    already_running: bool,
}

impl Drop for InstanceMutex {
    fn drop(&mut self) {
        // SAFETY: handle 来自成功的 CreateMutexW，且只在这里关闭一次；关闭失败没有补救办法。
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

/// 创建（或打开）单实例互斥体，并读出「是否已有实例」。
fn create_instance_mutex() -> ShellResult<InstanceMutex> {
    // SAFETY: 互斥体名是静态 UTF-16 字符串，安全属性与初始属主都是标量参数。
    let handle = unsafe { CreateMutexW(None, true, MUTEX_NAME) }
        .map_err(|error| ShellError::win32("CreateMutexW", error))?;
    // SAFETY: GetLastError 只读本线程的上一次错误码；CreateMutexW 的成功路径不会清掉它。
    let already_running = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    Ok(InstanceMutex {
        handle,
        already_running,
    })
}

/// 第二个实例唤醒第一个：恢复并置前已有窗口。
///
/// 找不到窗口（第一个实例还在创建、或正在退出）同样以成功退出处理：绝不创建第二个窗口。
fn wake_existing_window() {
    // SAFETY: FindWindowW 只读类名；窗口名为 NULL 表示「该类的任意标题」。
    match unsafe { FindWindowW(CLASS_NAME, PCWSTR::null()) } {
        Ok(existing) => {
            // SAFETY: existing 是按类名找到的顶层窗口；PostMessageW 异步投递，不要求窗口响应。
            if let Err(error) =
                unsafe { PostMessageW(Some(existing), WAKE_MESSAGE, WPARAM(0), LPARAM(0)) }
            {
                debug!(%error, "could not wake the existing shell window");
            }
        }
        Err(_) => debug!("the existing shell instance has no window yet"),
    }
}

/// 主窗口及其拥有的 Win32 状态。
struct Shell {
    hwnd: HWND,
    /// 地址稳定：`GWLP_USERDATA` 保存的就是它的裸指针，直到窗口销毁后才释放。
    state: Box<ShellState>,
}

impl Shell {
    /// 注册窗口类并在屏幕工作区中央创建固定大小的窗口。
    fn new(startup: Startup) -> ShellResult<Self> {
        let instance = module_handle()?;
        register_class(instance)?;

        let mut state = Box::new(ShellState::new(startup));
        let state_pointer = &raw mut *state;
        // 先用基准 DPI 估一个外框尺寸；窗口还没显示，`center_on_work_area` 会按真实 DPI 重算。
        let (width, height) = frame_size(BASE_DPI)?;
        let title = HSTRING::from(WINDOW_TITLE);
        // SAFETY: 类已注册；标题是存活的 HSTRING；父窗口/菜单为空；实例属于本进程；
        // lpParam 是 Box<ShellState> 的裸指针，WM_CREATE 会把它存进 GWLP_USERDATA，且 Box 由
        // 下面的 Shell 持有，地址在窗口销毁前保持有效。
        let hwnd = unsafe {
            CreateWindowExW(
                shell_ex_style(),
                CLASS_NAME,
                &title,
                shell_style(),
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                width,
                height,
                None,
                None,
                Some(instance),
                Some(state_pointer.cast()),
            )
        }
        .map_err(|error| ShellError::win32("CreateWindowExW", error))?;

        let mut shell = Self { hwnd, state };
        shell.state.create_controls()?;
        shell.state.layout()?;
        shell.center_on_work_area()?;
        // SAFETY: 句柄是本线程刚创建的主窗口；ShowWindow/UpdateWindow 都只作用于它。
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = UpdateWindow(hwnd);
        }
        Ok(shell)
    }

    /// 把窗口外框摆到主显示器工作区中央（首次显示前调用）。
    fn center_on_work_area(&self) -> ShellResult<()> {
        let mut work = RECT::default();
        // SAFETY: SPI_GETWORKAREA 把工作区矩形写进 `work`，指针在整个调用期间有效。
        unsafe {
            SystemParametersInfoW(
                SPI_GETWORKAREA,
                0,
                Some((&raw mut work).cast::<c_void>()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
        }
        .map_err(|error| ShellError::win32("SystemParametersInfoW(SPI_GETWORKAREA)", error))?;
        let (width, height) = frame_size(self.state.dpi)?;
        let x = work.left + ((work.right - work.left) - width) / 2;
        let y = work.top + ((work.bottom - work.top) - height) / 2;
        // SAFETY: 句柄是本线程的主窗口；只改位置与尺寸，不改 Z 序也不激活窗口。
        unsafe {
            SetWindowPos(
                self.hwnd,
                None,
                x,
                y,
                width,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
        }
        .map_err(|error| ShellError::win32("SetWindowPos", error))
    }

    /// 阻塞式消息循环：`WM_QUIT` 或 `GetMessageW` 失败时返回。
    ///
    /// `IsDialogMessageW` 让 `Tab` 在原生控件之间移动焦点（`WS_EX_CONTROLPARENT` 就是为它准备
    /// 的）；它只处理属于本窗口及其子控件的消息，其余消息照常 `TranslateMessage`/`DispatchMessage`。
    fn message_loop(&self) -> ShellResult<()> {
        let mut message = MSG::default();
        loop {
            // SAFETY: GetMessageW 填充 `message`；空窗口过滤器接收本线程的全部消息。
            let result = unsafe { GetMessageW(&mut message, None, 0, 0) };
            match result.0 {
                0 => return Ok(()),
                -1 => {
                    return Err(ShellError::new(format!(
                        "GetMessageW failed: {}",
                        std::io::Error::last_os_error()
                    )));
                }
                _ => {}
            }
            // SAFETY: IsChild 只读句柄；对非子窗口返回 false。
            let belongs_to_shell =
                message.hwnd == self.hwnd || unsafe { IsChild(self.hwnd, message.hwnd) }.as_bool();
            // SAFETY: `message` 由 GetMessageW 填充；IsDialogMessageW 只读取它并可能改写按键消息。
            let consumed =
                belongs_to_shell && unsafe { IsDialogMessageW(self.hwnd, &message) }.as_bool();
            if consumed {
                continue;
            }
            // SAFETY: `message` 是刚取出的一条消息，只翻译并分派一次。
            unsafe {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        // SAFETY: 先清空 GWLP_USERDATA，保证 DestroyWindow 期间及之后的任何消息都不会解引用
        // 即将释放的 ShellState；句柄属于本线程，IsWindow 只读句柄。
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            if IsWindow(Some(self.hwnd)).as_bool() {
                let _ = DestroyWindow(self.hwnd);
            }
        }
        // 随后 Box<ShellState> 释放，Fonts/Palette 的 Drop 删除全部 GDI 对象。
    }
}

/// 窗口过程需要的全部可变状态。
struct ShellState {
    hwnd: HWND,
    /// 当前 DPI（`WM_CREATE` 与 `WM_DPICHANGED` 更新）。
    dpi: u32,
    fonts: Fonts,
    palette: Palette,
    controls: Controls,
    /// 界面状态机的唯一事实来源；Task 13 开始由引擎事件驱动。
    model: Model,
    /// 底部一次性提示（设置保存成功）；Task 13 决定何时清掉它。
    notice: Option<String>,
    /// 本次启动的配置与路径，Task 12/13 从这里读。
    startup: Startup,
}

impl ShellState {
    /// 用假数据构造；真正的身份与引擎事件在 Task 13 接入。
    fn new(startup: Startup) -> Self {
        Self {
            hwnd: HWND::default(),
            dpi: BASE_DPI,
            fonts: Fonts::default(),
            palette: Palette::default(),
            controls: Controls::default(),
            model: fake_model(),
            notice: None,
            startup,
        }
    }

    /// 创建全部原生子控件；`ID_START` 创建后立即隐藏。
    ///
    /// 创建顺序就是 `IsDialogMessageW` 的 Tab 顺序，所以按视觉顺序排：卡片 1 的按钮 → 卡片 2
    /// 的两个输入框 → 卡片 2 的「连接」→ 底部「设置」。
    fn create_controls(&mut self) -> ShellResult<()> {
        let instance = module_handle()?;
        self.controls.copy_id =
            create_button(self.hwnd, instance, "复制", ID_COPY_ID, BS_PUSHBUTTON)?;
        self.controls.copy_password =
            create_button(self.hwnd, instance, "复制", ID_COPY_PASSWORD, BS_PUSHBUTTON)?;
        self.controls.stop =
            create_button(self.hwnd, instance, "停止被控", ID_STOP, BS_PUSHBUTTON)?;
        self.controls.start =
            create_button(self.hwnd, instance, "开启被控", ID_START, BS_PUSHBUTTON)?;
        self.controls.edit_target = create_edit(self.hwnd, instance, ID_EDIT_TARGET)?;
        self.controls.edit_password = create_edit(self.hwnd, instance, ID_EDIT_PASSWORD)?;
        self.controls.connect =
            create_button(self.hwnd, instance, "连接", ID_CONNECT, BS_DEFPUSHBUTTON)?;
        self.controls.settings =
            create_button(self.hwnd, instance, "设置", ID_SETTINGS, BS_PUSHBUTTON)?;
        // 本任务卡片 1 只显示「停止被控」；「开启被控」先隐藏，Task 13 按状态切换。
        // SAFETY: start 是本线程刚创建的按钮；SW_HIDE 只改显示状态。
        unsafe {
            let _ = ShowWindow(self.controls.start, SW_HIDE);
        }
        Ok(())
    }

    /// 按当前 DPI 摆放子控件，并让它们使用正文字体。
    fn layout(&self) -> ShellResult<()> {
        let dpi = self.dpi;
        for (window, area) in [
            (self.controls.copy_id, COPY_ID),
            (self.controls.copy_password, COPY_PASSWORD),
            (self.controls.stop, STOP),
            (self.controls.start, START),
            (self.controls.settings, SETTINGS),
            (self.controls.connect, CONNECT),
            (self.controls.edit_target, EDIT_TARGET),
            (self.controls.edit_password, EDIT_PASSWORD),
        ] {
            let rect = scaled(area, dpi);
            // SAFETY: window 是本线程创建的子控件；MoveWindow 只改它的位置与尺寸。
            unsafe {
                MoveWindow(
                    window,
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    true,
                )
            }
            .map_err(|error| ShellError::win32("MoveWindow", error))?;
        }
        self.set_control_font(self.fonts.body);
        Ok(())
    }

    /// 把正文字体交给每个原生控件（`WM_SETFONT` 的 `lParam=1` 让控件立即重绘）。
    fn set_control_font(&self, font: HFONT) {
        for control in [
            self.controls.copy_id,
            self.controls.copy_password,
            self.controls.stop,
            self.controls.start,
            self.controls.settings,
            self.controls.connect,
            self.controls.edit_target,
            self.controls.edit_password,
        ] {
            if control.0.is_null() {
                continue;
            }
            // SAFETY: control 是本线程创建的子控件，font 是当前存活的字体句柄；SendMessageW 同步
            // 交给控件的窗口过程处理，不需要额外生命周期。
            unsafe {
                SendMessageW(
                    control,
                    WM_SETFONT,
                    Some(WPARAM(font.0 as usize)),
                    Some(LPARAM(1)),
                );
            }
        }
    }

    /// DPI 变化：重建字体与画刷，并按新 DPI 重排。
    ///
    /// 顺序很重要：先把新字体交给全部控件，再替换 `self.fonts`。反过来会让控件在一段时间里
    /// 持有已被 `Fonts::drop` 删除的 `HFONT`（重绘时会退回系统字体或出现未定义行为）。
    fn apply_dpi(&mut self, dpi: u32) -> ShellResult<()> {
        let dpi = dpi.max(1);
        let fonts = Fonts::new(dpi);
        let palette = Palette::new(dpi);
        self.dpi = dpi;
        self.set_control_font(fonts.body);
        self.fonts = fonts;
        self.palette = palette;
        self.layout()
    }

    /// 让本窗口整幅失效；`WM_ERASEBKGND` 返回 1，所以不需要擦背景。
    fn invalidate(&self) {
        // SAFETY: hwnd 是本线程的主窗口；InvalidateRect 只标记更新区域，下一次 WM_PAINT 重画。
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }
}

/// 原生子控件句柄；全为空表示还没创建。
#[derive(Default, Clone, Copy)]
struct Controls {
    connect: HWND,
    copy_id: HWND,
    copy_password: HWND,
    stop: HWND,
    start: HWND,
    settings: HWND,
    edit_target: HWND,
    edit_password: HWND,
}

/// 四档字体：12/14/20 的界面文字与 28 的数字。
#[derive(Default)]
struct Fonts {
    label: HFONT,
    body: HFONT,
    title: HFONT,
    digits: HFONT,
}

impl Fonts {
    /// 按 DPI 创建全部字体；`CreateFontW` 失败时返回空句柄，GDI 会退回系统字体而不是崩溃。
    fn new(dpi: u32) -> Self {
        Self {
            label: create_font(12, WEIGHT_REGULAR, UI_FACE, dpi),
            body: create_font(14, WEIGHT_REGULAR, UI_FACE, dpi),
            title: create_font(20, WEIGHT_SEMIBOLD, UI_FACE, dpi),
            digits: create_font(28, WEIGHT_REGULAR, DIGITS_FACE, dpi),
        }
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        for font in [self.label, self.body, self.title, self.digits] {
            delete_object(font.0);
        }
    }
}

/// 绘制用的画刷与画笔，颜色取自 spec §9.2 的 token。
#[derive(Default)]
struct Palette {
    canvas: HBRUSH,
    paper: HBRUSH,
    line: HBRUSH,
    muted: HBRUSH,
    accent: HBRUSH,
    danger: HBRUSH,
    line_pen: HPEN,
}

impl Palette {
    /// 按 DPI 创建画刷与 1 DIP 宽的描边笔。
    fn new(dpi: u32) -> Self {
        // SAFETY: 三个创建函数只接受纯标量，返回新建的 GDI 句柄（失败时为空句柄）。
        unsafe {
            Self {
                canvas: CreateSolidBrush(CANVAS),
                paper: CreateSolidBrush(PAPER),
                line: CreateSolidBrush(LINE),
                muted: CreateSolidBrush(MUTED),
                accent: CreateSolidBrush(ACCENT),
                danger: CreateSolidBrush(DANGER),
                line_pen: CreatePen(PS_SOLID, scale(1, dpi), LINE),
            }
        }
    }
}

impl Drop for Palette {
    fn drop(&mut self) {
        for brush in [
            self.canvas,
            self.paper,
            self.line,
            self.muted,
            self.accent,
            self.danger,
        ] {
            delete_object(brush.0);
        }
        delete_object(self.line_pen.0);
    }
}

/// `DeleteObject` 只对非空句柄调用，避免把 0 当对象删。
///
/// 设置窗口（[`crate::settings`]）也复用它删除背景画刷与字体。
pub(crate) fn delete_object(handle: *mut c_void) {
    if handle.is_null() {
        return;
    }
    // SAFETY: 调用方保证 handle 是本模块创建、尚未删除的 GDI 对象；这里删除后不再使用它。
    unsafe {
        let _ = DeleteObject(HGDIOBJ(handle));
    }
}

/// 假界面状态：等待对方连接的被控端（Task 13 换成真实身份与引擎事件）。
fn fake_model() -> Model {
    let mut model = Model::new(FAKE_DEVICE_ID.to_owned());
    model.on_agent_event(EngineEvent::Ready {
        id: FAKE_DEVICE_ID.to_owned(),
        password: FAKE_PASSWORD.to_owned(),
    });
    model
}

/// DIP → 物理像素。等价于 `MulDiv(value, dpi, 96)` 的最近取整；本界面只用非负值。
///
/// 设置窗口（[`crate::settings`]）也用它换算自己那份 DIP 布局。
pub(crate) fn scale(value: i32, dpi: u32) -> i32 {
    let dpi = i32::try_from(dpi).unwrap_or(i32::from(u16::MAX));
    let scaled = i64::from(value) * i64::from(dpi);
    i32::try_from((scaled + 48) / 96).unwrap_or(i32::MAX)
}

/// 把 DIP 矩形换算成物理像素矩形（左右/上下边分别换算，避免宽度取整出缝）。
fn scaled(area: Dip, dpi: u32) -> RECT {
    RECT {
        left: scale(area.x, dpi),
        top: scale(area.y, dpi),
        right: scale(area.x + area.width, dpi),
        bottom: scale(area.y + area.height, dpi),
    }
}

/// 主窗口样式；`frame_size` 与真正创建的窗口共用这一份列表，保证外框尺寸一致。
fn shell_style() -> WINDOW_STYLE {
    // `WS_CLIPCHILDREN`：`InvalidateRect` 触发的重绘不会盖到原生子控件上。
    WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN
}

/// 主窗口扩展样式：`WS_EX_CONTROLPARENT` 让 `IsDialogMessageW` 处理 Tab。
fn shell_ex_style() -> WINDOW_EX_STYLE {
    WS_EX_CONTROLPARENT
}

/// 主窗口外框尺寸：客户区固定为 560×620 DIP，标题栏与边框由 `AdjustWindowRectExForDpi` 补齐。
fn frame_size(dpi: u32) -> ShellResult<(i32, i32)> {
    let mut frame = RECT {
        left: 0,
        top: 0,
        right: scale(CLIENT_WIDTH, dpi),
        bottom: scale(CLIENT_HEIGHT, dpi),
    };
    // SAFETY: frame 是存活的 RECT；样式与真正创建的窗口完全一致。
    unsafe { AdjustWindowRectExForDpi(&mut frame, shell_style(), false, shell_ex_style(), dpi) }
        .map_err(|error| ShellError::win32("AdjustWindowRectExForDpi", error))?;
    Ok((frame.right - frame.left, frame.bottom - frame.top))
}

/// 当前窗口 DPI；查询失败时退回 96。
fn window_dpi(hwnd: HWND) -> u32 {
    // SAFETY: GetDpiForWindow 只读窗口 DPI，失败返回 0。
    match unsafe { GetDpiForWindow(hwnd) } {
        0 => BASE_DPI,
        dpi => dpi,
    }
}

/// 本进程模块句柄（窗口类与子控件都挂在它下面）。
fn module_handle() -> ShellResult<HINSTANCE> {
    // SAFETY: 空模块名表示当前进程，没有任何前置条件。
    let module = unsafe { GetModuleHandleW(None) }
        .map_err(|error| ShellError::win32("GetModuleHandleW", error))?;
    Ok(HINSTANCE::from(module))
}

/// 注册窗口类；类已存在（重复调用）时复用而不是报错。
fn register_class(instance: HINSTANCE) -> ShellResult<()> {
    // SAFETY: LoadCursorW 只读静态资源 id；失败返回空光标，仍可创建窗口。
    let cursor: HCURSOR = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default();
    let class = WNDCLASSW {
        // 固定大小窗口不需要 CS_HREDRAW/CS_VREDRAW：重绘总是整幅重画。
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
    // SAFETY: class 已完整初始化且在调用期间存活；类名/光标是静态资源，wndproc 是有效函数指针。
    let atom = unsafe { RegisterClassW(&raw const class) };
    if atom == 0 {
        // SAFETY: GetLastError 只读本线程的上一次错误码。
        let error = unsafe { GetLastError() };
        if error != ERROR_CLASS_ALREADY_EXISTS {
            return Err(ShellError::new(format!(
                "RegisterClassW(\"{CLASS_NAME_STR}\") failed (Win32 error {})",
                error.0
            )));
        }
        debug!("window class already registered; reusing it");
    }
    Ok(())
}

/// 创建一个原生按钮。
fn create_button(
    parent: HWND,
    instance: HINSTANCE,
    text: &str,
    id: i32,
    base_style: i32,
) -> ShellResult<HWND> {
    let text = HSTRING::from(text);
    let style = WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(base_style.unsigned_abs());
    // SAFETY: 父窗口是本线程的主窗口；标题是存活的 HSTRING；菜单句柄按 Win32 约定携带控件 ID；
    // 实例属于本进程，lpParam 为空。
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            &text,
            style,
            0,
            0,
            0,
            0,
            Some(parent),
            Some(HMENU(id as *mut c_void)),
            Some(instance),
            None,
        )
    }
    .map_err(|error| ShellError::win32("CreateWindowExW(BUTTON)", error))
}

/// 创建一个单行 `EDIT`（原生输入框，输入法/粘贴/焦点由系统负责）。
fn create_edit(parent: HWND, instance: HINSTANCE, id: i32) -> ShellResult<HWND> {
    let style = WS_CHILD
        | WS_VISIBLE
        | WS_TABSTOP
        | WS_BORDER
        | WINDOW_STYLE(ES_AUTOHSCROLL.unsigned_abs());
    // SAFETY: 同 create_button；空窗口标题用空宽字符串表示。
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            w!(""),
            style,
            0,
            0,
            0,
            0,
            Some(parent),
            Some(HMENU(id as *mut c_void)),
            Some(instance),
            None,
        )
    }
    .map_err(|error| ShellError::win32("CreateWindowExW(EDIT)", error))
}

/// 按 DPI 创建一种字体；`height` 传负值表示字符高度（不是单元格高度）。
///
/// 设置窗口（[`crate::settings`]）的标签/正文也用它，保证两个窗口的字号与 ClearType 观感一致。
pub(crate) fn create_font(size: i32, weight: i32, face: PCWSTR, dpi: u32) -> HFONT {
    // SAFETY: 所有参数都是标量或静态宽字符串，CreateFontW 只据此新建一个字体对象。
    unsafe {
        CreateFontW(
            -scale(size, dpi),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            face,
        )
    }
}

/// 窗口过程：把消息分给 `ShellState` 的辅助函数，其余交给 `DefWindowProcW`。
///
/// # Safety
///
/// 由系统在拥有窗口的线程上调用；`lparam` 的可见性/生命周期由每条消息的契约决定。
unsafe extern "system" fn wndproc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_CREATE => {
            // SAFETY: WM_CREATE 的 lparam 指向系统拥有的 CREATESTRUCTW，仅在本次处理期间有效。
            let create = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
            let pointer = create.lpCreateParams.cast::<ShellState>();
            if !pointer.is_null() {
                // SAFETY: pointer 来自 Shell::new 的 Box<ShellState>，对齐、已初始化，且由 Shell
                // 持有到窗口销毁之后；本线程独占访问。
                let state = unsafe { &mut *pointer };
                state.hwnd = hwnd;
                state.dpi = window_dpi(hwnd);
                state.fonts = Fonts::new(state.dpi);
                state.palette = Palette::new(state.dpi);
                // SAFETY: 同一个 Box 指针存进窗口的 user-data 槽，后续消息据此取回状态。
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, pointer as isize);
                }
                debug!(
                    config = %state.startup.config_path.display(),
                    identity = %state.startup.identity_path.display(),
                    quality = state.startup.config.quality.key(),
                    display = state.startup.config.display,
                    "created the Reachly shell window",
                );
            }
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            // SAFETY: WM_GETMINMAXINFO 的 lparam 指向系统拥有的 MINMAXINFO，只在本消息内可写。
            let info = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
            // 固定大小：可拖动范围的最小值与最大值都钉成同一个外框尺寸。
            if let Ok((width, height)) = frame_size(window_dpi(hwnd)) {
                info.ptMinTrackSize = POINT {
                    x: width,
                    y: height,
                };
                info.ptMaxTrackSize = POINT {
                    x: width,
                    y: height,
                };
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let new_dpi = u32::from((wparam.0 & 0xFFFF) as u16);
            // SAFETY: WM_DPICHANGED 的 lparam 指向系统建议的新窗口矩形，只在本消息内有效。
            let suggested = unsafe { *(lparam.0 as *const RECT) };
            // 用建议的位置（处理跨屏）+ 新 DPI 下精确的外框尺寸，保证客户区仍是 560×620 DIP。
            if let Ok((width, height)) = frame_size(new_dpi) {
                // SAFETY: 句柄是本线程的主窗口；只改位置与尺寸。
                unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        suggested.left,
                        suggested.top,
                        width,
                        height,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
            // SAFETY: user data 在 WM_CREATE 写入，窗口销毁前一直有效。
            if let Some(state) = unsafe { state_pointer(hwnd).as_mut() }
                && let Err(error) = state.apply_dpi(new_dpi)
            {
                debug!(%error, "failed to re-layout after a DPI change");
            }
            // SAFETY: InvalidateRect 只标记区域，下一次 WM_PAINT 重画整幅界面。
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, true);
            }
            LRESULT(0)
        }
        WM_PAINT => {
            // SAFETY: user data 在 WM_CREATE 写入；窗口销毁前一直有效。
            if let Some(state) = unsafe { state_pointer(hwnd).as_ref() } {
                paint(hwnd, state);
            } else {
                // 状态还没就绪（理论上不会发生）：仍然成对 Begin/EndPaint 验证更新区域。
                let mut paint = PAINTSTRUCT::default();
                // SAFETY: BeginPaint/EndPaint 成对调用，只作用于本窗口的 WM_PAINT。
                unsafe {
                    let _ = BeginPaint(hwnd, &mut paint);
                    let _ = EndPaint(hwnd, &paint);
                }
            }
            LRESULT(0)
        }
        // 双缓冲自己填满整个客户区，不需要系统先刷底色。
        WM_ERASEBKGND => LRESULT(1),
        // 本任务只接通「设置」；其余按钮仍是 inert（Task 13 接 Action）。
        WM_COMMAND => {
            let id = (wparam.0 & 0xFFFF) as i32;
            let notification = ((wparam.0 >> 16) & 0xFFFF) as u32;
            if id == ID_SETTINGS && notification == BN_CLICKED {
                // 先把 DPI 与配置副本取出来再打开模态窗口：设置窗口的嵌套消息循环会把消息发回
                // 本窗口，若这里一直持有 &mut ShellState，重入的窗口过程就会与它形成别名。
                let inputs = unsafe { state_pointer(hwnd).as_ref() }
                    .map(|state| (state.dpi, state.startup.config.clone()));
                if let Some((dpi, current)) = inputs
                    && let Some(config) = crate::settings::show(hwnd, dpi, &current)
                {
                    // SAFETY: user data 在 WM_CREATE 写入；窗口销毁前一直有效。
                    if let Some(state) = unsafe { state_pointer(hwnd).as_mut() } {
                        state.startup.config = config;
                        state.notice = Some("保存成功，下次连接生效".to_owned());
                        state.invalidate();
                    }
                }
            }
            LRESULT(0)
        }
        WAKE_MESSAGE => {
            // 第二个实例请求把窗口带到前台。
            // SAFETY: 句柄是本线程的主窗口；两个调用都只改窗口状态。
            unsafe {
                let _ = ShowWindow(hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // 本任务没有引擎，关闭即销毁窗口（Task 13 在这里加确认框）。
            // SAFETY: 句柄属于本线程；DestroyWindow 同步发送 WM_DESTROY。
            match unsafe { DestroyWindow(hwnd) } {
                Ok(()) => LRESULT(0),
                // 销毁失败时交回默认处理，而不是吞掉关闭请求。
                // SAFETY: DefWindowProcW 接受任意消息与参数。
                Err(_) => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
            }
        }
        WM_DESTROY => {
            // SAFETY: PostQuitMessage 只向本线程投递 WM_QUIT。
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // 窗口句柄即将失效：清空 user data，任何后续消息都不会解引用旧指针。
        WM_NCDESTROY => {
            // SAFETY: SetWindowLongPtrW 只写本窗口的 user-data 槽。
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            // SAFETY: DefWindowProcW 是未处理消息的兜底。
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
        // SAFETY: DefWindowProcW 是未处理消息的兜底。
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

/// 从 `GWLP_USERDATA` 取回 [`ShellState`]；窗口销毁后为空。
///
/// # Safety
///
/// 必须在拥有窗口的线程调用；返回指针只在窗口存活期间有效（`WM_NCDESTROY` 会清空它）。
unsafe fn state_pointer(hwnd: HWND) -> *mut ShellState {
    // SAFETY: GetWindowLongPtrW 只读窗口的 user-data 槽。
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut ShellState }
}

/// 绘制一帧：`BeginPaint` → 内存 DC 双缓冲 → `BitBlt` → `EndPaint`。
fn paint(hwnd: HWND, state: &ShellState) {
    let mut ps = PAINTSTRUCT::default();
    // SAFETY: BeginPaint/EndPaint 成对调用，只针对本窗口的 WM_PAINT；ps 是正确类型的出参。
    let target = unsafe { BeginPaint(hwnd, &mut ps) };
    if !target.0.is_null() {
        let mut client = RECT::default();
        // SAFETY: GetClientRect 把客户区写进等价的 RECT 出参。
        if unsafe { GetClientRect(hwnd, &mut client) }.is_ok() {
            let width = client.right - client.left;
            let height = client.bottom - client.top;
            if width > 0 && height > 0 {
                paint_double_buffered(target, state, width, height);
            }
        }
    }
    // SAFETY: 与上面的 BeginPaint 配对。
    unsafe {
        let _ = EndPaint(hwnd, &ps);
    }
}

/// 在内存 DC 里画完整界面再一次性拷到窗口 DC；内存位图创建失败时退化为直接画窗口 DC。
fn paint_double_buffered(target: HDC, state: &ShellState, width: i32, height: i32) {
    // SAFETY: target 是本窗口的有效 DC；两个创建函数只返回新建对象或空句柄。
    let memory = unsafe { CreateCompatibleDC(Some(target)) };
    let bitmap = if memory.0.is_null() {
        HBITMAP::default()
    } else {
        // SAFETY: target 是有效 DC，width/height 为正。
        unsafe { CreateCompatibleBitmap(target, width, height) }
    };
    if memory.0.is_null() || bitmap.0.is_null() {
        delete_object(bitmap.0);
        if !memory.0.is_null() {
            // SAFETY: memory 由上面的 CreateCompatibleDC 创建且未删除。
            unsafe {
                let _ = DeleteDC(memory);
            }
        }
        draw(target, state, width, height);
        return;
    }

    // SAFETY: memory 是有效内存 DC；bitmap 是有效位图，选中后由 previous 记录原对象。
    let previous = unsafe { SelectObject(memory, HGDIOBJ(bitmap.0)) };
    draw(memory, state, width, height);
    // SAFETY: 两个 DC 都有效；SRCCOPY 直接拷贝像素。
    unsafe {
        let _ = BitBlt(target, 0, 0, width, height, Some(memory), 0, 0, SRCCOPY);
    }
    // SAFETY: 先还原内存 DC 的原位图，再删除位图与 DC；顺序保证不删除仍在 DC 里的对象。
    unsafe {
        let _ = SelectObject(memory, previous);
        let _ = DeleteObject(HGDIOBJ(bitmap.0));
        let _ = DeleteDC(memory);
    }
}

/// 一个 DPI 下的完整静态画面。
fn draw(hdc: HDC, state: &ShellState, width: i32, height: i32) {
    let dpi = state.dpi;
    let full = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    };
    // SAFETY: hdc 是有效 DC；full 是栈上的 RECT；画刷来自 Palette（存活）。
    unsafe {
        FillRect(hdc, &full, state.palette.canvas);
    }

    draw_card(hdc, state, CARD_ONE);
    draw_card(hdc, state, CARD_TWO);

    // 区块标题。
    draw_text(
        hdc,
        state.fonts.title,
        INK,
        TITLE_ONE,
        dpi,
        DT_LEFT | DT_TOP | DT_SINGLELINE,
        "这台电脑",
    );
    draw_text(
        hdc,
        state.fonts.title,
        INK,
        TITLE_TWO,
        dpi,
        DT_LEFT | DT_TOP | DT_SINGLELINE,
        "连到另一台电脑",
    );

    // 卡片 1：设备 ID。
    draw_text(
        hdc,
        state.fonts.label,
        MUTED,
        LABEL_ID,
        dpi,
        DT_LEFT | DT_TOP | DT_SINGLELINE,
        "设备 ID",
    );
    draw_text(
        hdc,
        state.fonts.digits,
        INK,
        VALUE_ID,
        dpi,
        DT_LEFT | DT_TOP | DT_SINGLELINE,
        &state.model.id_display(),
    );

    // 卡片 1：临时密码 + 唯一必要的解释文字。
    draw_text(
        hdc,
        state.fonts.label,
        MUTED,
        LABEL_PASSWORD,
        dpi,
        DT_LEFT | DT_TOP | DT_SINGLELINE,
        "临时密码",
    );
    draw_text(
        hdc,
        state.fonts.label,
        MUTED,
        HINT_PASSWORD,
        dpi,
        DT_LEFT | DT_TOP | DT_SINGLELINE,
        "本次开启有效，停止即失效",
    );
    let password = state
        .model
        .password_display()
        .unwrap_or_else(|| "—".to_owned());
    draw_text(
        hdc,
        state.fonts.digits,
        INK,
        VALUE_PASSWORD,
        dpi,
        DT_LEFT | DT_TOP | DT_SINGLELINE,
        &password,
    );

    // 卡片 1：分隔线与状态行。
    let separator = scaled(SEPARATOR, dpi);
    // SAFETY: hdc 有效；separator 是栈上的 RECT；画刷来自 Palette。
    unsafe {
        FillRect(hdc, &separator, state.palette.line);
    }
    let (status, dot) = state.model.status();
    draw_dot(hdc, state, STATUS_DOT, dot);
    draw_text(
        hdc,
        state.fonts.body,
        INK,
        STATUS_TEXT,
        dpi,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        &status,
    );

    // 卡片 2：两个输入行（原生 EDIT 自己画），错误行留白给 Task 13。
    draw_text(
        hdc,
        state.fonts.label,
        MUTED,
        LABEL_TARGET,
        dpi,
        DT_LEFT | DT_TOP | DT_SINGLELINE,
        "设备 ID",
    );
    draw_text(
        hdc,
        state.fonts.label,
        MUTED,
        LABEL_TARGET_PASSWORD,
        dpi,
        DT_LEFT | DT_TOP | DT_SINGLELINE,
        "密码",
    );

    // 底部版本号（与「设置」按钮同一行，右对齐）。
    draw_text(
        hdc,
        state.fonts.label,
        MUTED,
        VERSION,
        dpi,
        DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
        VERSION_TEXT,
    );

    // 设置保存成功的一次性提示（Task 13 决定显示多久）。
    if let Some(notice) = state.notice.as_deref() {
        draw_text(
            hdc,
            state.fonts.label,
            ACCENT,
            NOTICE,
            dpi,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            notice,
        );
    }
}

/// 画一张 `paper` 底、圆角 10、1px `line` 描边的卡片。
fn draw_card(hdc: HDC, state: &ShellState, card: Dip) {
    let rect = scaled(card, state.dpi);
    let radius = 2 * scale(CARD_RADIUS, state.dpi);
    // SAFETY: hdc 有效；笔/刷来自 Palette；RoundRect 只读矩形参数。
    unsafe {
        let previous_pen = SelectObject(hdc, HGDIOBJ(state.palette.line_pen.0));
        let previous_brush = SelectObject(hdc, HGDIOBJ(state.palette.paper.0));
        let _ = RoundRect(
            hdc,
            rect.left,
            rect.top,
            rect.right,
            rect.bottom,
            radius,
            radius,
        );
        let _ = SelectObject(hdc, previous_pen);
        let _ = SelectObject(hdc, previous_brush);
    }
}

/// 画 8×8 的状态点；只填色不描边。
fn draw_dot(hdc: HDC, state: &ShellState, dot: Dip, color: Dot) {
    let rect = scaled(dot, state.dpi);
    let brush = match color {
        Dot::Gray => state.palette.muted,
        Dot::Accent => state.palette.accent,
        Dot::Danger => state.palette.danger,
    };
    // SAFETY: hdc 有效；画刷来自 Palette；NULL_PEN 是系统库存对象，选中后照原样还原。
    unsafe {
        let previous_brush = SelectObject(hdc, HGDIOBJ(brush.0));
        let previous_pen = SelectObject(hdc, GetStockObject(NULL_PEN));
        let _ = Ellipse(hdc, rect.left, rect.top, rect.right, rect.bottom);
        let _ = SelectObject(hdc, previous_brush);
        let _ = SelectObject(hdc, previous_pen);
    }
}

/// 用指定字体/颜色在 DIP 矩形里画一行文字。
fn draw_text(
    hdc: HDC,
    font: HFONT,
    color: COLORREF,
    area: Dip,
    dpi: u32,
    format: DRAW_TEXT_FORMAT,
    text: &str,
) {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    let mut rect = scaled(area, dpi);
    // SAFETY: hdc 有效；font 是 Palette 之外的存活字体；wide 与 rect 是栈上/堆上存活的缓冲区，
    // DrawTextW 只读取它们并按 format 写回矩形（这里没有 DT_CALCRECT）。
    unsafe {
        let previous_font = SelectObject(hdc, HGDIOBJ(font.0));
        let _ = SetBkMode(hdc, TRANSPARENT);
        let _ = SetTextColor(hdc, color);
        let _ = DrawTextW(hdc, &mut wide, &mut rect, format);
        let _ = SelectObject(hdc, previous_font);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dip_scaling_rounds_to_the_nearest_pixel() {
        assert_eq!(scale(560, 96), 560);
        assert_eq!(scale(560, 120), 700);
        assert_eq!(scale(28, 144), 42);
        assert_eq!(scale(0, 192), 0);
        // 1 DIP 在 144 DPI 是 1.5 px，MulDiv 的最近取整是 2。
        assert_eq!(scale(1, 144), 2);
    }

    #[test]
    fn the_fake_model_shows_the_spec_digits_and_status() {
        let model = fake_model();
        assert_eq!(model.id_display(), "482 193 776");
        assert_eq!(model.password_display().as_deref(), Some("7391 2054"));
        assert_eq!(model.status().0, "等待对方连接");
    }

    #[test]
    fn the_window_style_keeps_a_fixed_client_area() {
        // 96 DPI 下外框一定要比客户区大（标题栏 + 边框），且不小于 560×620。
        let (width, height) = frame_size(96).expect("frame size");
        assert!(width > CLIENT_WIDTH, "width = {width}");
        assert!(height > CLIENT_HEIGHT, "height = {height}");
    }

    #[test]
    fn the_window_style_clips_native_controls() {
        // Task 13 会 InvalidateRect 整幅重绘；没有 WS_CLIPCHILDREN 就会画到原生控件上。
        assert_ne!(shell_style().0 & WS_CLIPCHILDREN.0, 0);
        // frame_size 与真正创建的窗口必须用同一份样式列表，否则外框尺寸会算错。
        assert_eq!(shell_style().0 & WS_CAPTION.0, WS_CAPTION.0);
    }
}

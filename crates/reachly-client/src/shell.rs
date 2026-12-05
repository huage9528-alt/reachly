//! 外壳主窗口（M6 spec §9.2/§9.3）：界面、引擎监督与关闭流程。
//!
//! 本模块把四层接在一起：Win32 窗口类与 GDI 双缓冲绘制、原生 `EDIT`/`BUTTON` 子控件、
//! [`crate::ui_state::Model`] 状态机、以及 [`crate::engine::Supervisor`] 子进程监督器。
//!
//! # 一次 tick（每 50 ms 与每次按钮动作后）
//!
//! 1. `supervisor.drain()` 取走积压的 `Event`/`Exited`，按 `supervisor.role()` 路由给
//!    `Model::on_agent_*` / `Model::on_controller_*`；死引擎迟到的 `Event` 会被丢弃
//!    （`engine_live`），避免把界面拉回一个不存在的会话；
//! 2. 收集状态机返回的 [`Effect`] 并执行（起停引擎、隐藏/显示自己、写剪贴板、2 秒提示）；
//! 3. 从 `Model` 推导控件启用/可见状态与「连接」按钮文案；
//! 4. 只有状态真的变了才 `InvalidateRect`，避免每 50 ms 全窗口重绘。
//!
//! 起停引擎是同步的：`Supervisor::stop` 至多等 5 s，这是唯一会让消息循环卡住的地方（spec
//! §6.3 的超时上限）。其余动作都不阻塞。
//!
//! # 身份与启动
//!
//! 窗口创建前先 `load_or_create` 身份文件：只有公开设备 ID 进界面，seed 留在
//! `reachly-agent::identity`。身份损坏时弹「是 = 重置身份 / 否 = 退出」，绝不静默换 ID。
//! 成功后 `Model::new(device_id)` 并立即执行一次 `Effect::SpawnAgent`（默认自动开启被控）。
//!
//! # 线程与所有权
//!
//! 窗口在本线程创建、抽消息、销毁；[`Shell`] 因此不能跨线程（含 `HWND` 裸指针）。Win32 侧
//! 需要的全部状态放在 `Box<ShellState>` 里：指针在 `WM_CREATE` 存进 `GWLP_USERDATA`，`Box`
//! 由 [`Shell`] 持有，地址稳定，窗口销毁后才释放。设置窗口是嵌套模态循环，打开它之前会把
//! 需要的输入复制出来，绝不让 `&mut ShellState` 跨过嵌套消息循环（避免别名 UB）。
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
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use reachly_agent::identity::{DpapiStore, IdentityError, load_or_create};
use reachly_agent::password::{DpapiPasswordStore, PasswordStore};
use reachly_engine_events::EngineEvent;
use tracing::{debug, warn};
use windows::Win32::Foundation::{
    COLORREF, ERROR_ALREADY_EXISTS, ERROR_CLASS_ALREADY_EXISTS, GetLastError, HANDLE, HINSTANCE,
    HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleBitmap,
    CreateCompatibleDC, CreateFontW, CreatePen, CreateSolidBrush, DEFAULT_CHARSET,
    DRAW_TEXT_FORMAT, DT_END_ELLIPSIS, DT_LEFT, DT_RIGHT, DT_SINGLELINE, DT_TOP, DT_VCENTER,
    DT_WORDBREAK, DeleteDC, DeleteObject, DrawTextW, Ellipse, EndPaint, FillRect, GetStockObject,
    HBITMAP, HBRUSH, HDC, HFONT, HGDIOBJ, HPEN, InvalidateRect, NULL_PEN, OUT_DEFAULT_PRECIS,
    PAINTSTRUCT, PS_SOLID, RoundRect, SRCCOPY, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
    UpdateWindow,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Controls::{BST_CHECKED, BST_UNCHECKED};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled};
use windows::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BM_SETCHECK, BN_CLICKED, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_PUSHBUTTON,
    CREATESTRUCTW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    ES_AUTOHSCROLL, FindWindowW, GWLP_USERDATA, GetClientRect, GetMessageW, GetWindowLongPtrW,
    GetWindowTextLengthW, GetWindowTextW, HCURSOR, HICON, HMENU, IDC_ARROW, IDYES, IsChild,
    IsDialogMessageW, IsWindow, IsWindowVisible, KillTimer, LoadCursorW, MB_ICONWARNING, MB_OK,
    MB_YESNO, MINMAXINFO, MSG, MessageBoxW, MoveWindow, PostMessageW, PostQuitMessage,
    RegisterClassW, SPI_GETWORKAREA, SW_HIDE, SW_RESTORE, SW_SHOW, SWP_NOACTIVATE, SWP_NOZORDER,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SendMessageW, SetForegroundWindow, SetTimer,
    SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow, SystemParametersInfoW,
    TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE, WM_COMMAND, WM_CREATE,
    WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_GETMINMAXINFO, WM_HOTKEY, WM_NCDESTROY, WM_PAINT,
    WM_SETFONT, WM_TIMER, WNDCLASS_STYLES, WNDCLASSW, WS_BORDER, WS_CAPTION, WS_CHILD,
    WS_CLIPCHILDREN, WS_EX_CONTROLPARENT, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::config::{Config, logs_dir};
use crate::engine::{EngineSignal, RealHost, Role, StopOutcome, Supervisor};
use crate::screen::{
    ESCAPE_HOTKEY_ID, ScreenEvent, ScreenGuard, WindowsDisplayPower, WindowsHotkey,
    ensure_display_on, last_input_tick, should_turn_off,
};
use crate::ui_state::{
    Action, AgentCard, ControllerCard, Dot, Effect, ErrorCodeMessage, Model, password_labels,
};

// ---- 窗口与消息 ----

/// 窗口类名：单实例唤醒时 `FindWindowW` 用它找已有窗口。
const CLASS_NAME: PCWSTR = w!("ReachlyShellWindow");

/// 人类可读的类名，只用于错误文案。
const CLASS_NAME_STR: &str = "ReachlyShellWindow";

/// 单实例互斥体；`Local\` 前缀把作用域限制在当前登录会话。
const MUTEX_NAME: PCWSTR = w!("Local\\ReachlyShell");

/// 第二个实例用来唤醒第一个实例的私有消息。
const WAKE_MESSAGE: u32 = WM_APP + 1;

/// 主窗口标题栏文字；身份/退出对话框也用它当标题。
const WINDOW_TITLE: &str = "Reachly";

/// 布局 DIP 的基准 DPI。
const BASE_DPI: u32 = 96;

/// 引擎事件轮询周期（spec §6：外壳每 50 ms 检查一次 stdout 与本机状态）。
const TICK_MS: u32 = 50;

/// `SetTimer` 的定时器 ID；窗口销毁时按同一个 ID `KillTimer`。
const TIMER_TICK: usize = 1;

/// 停止引擎的最长等待；超时后监督器强杀（spec §6.3/§9.7）。
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// 一次性提示的显示时长（spec §9.4「2 秒」）；到期由 tick 清掉。
const NOTICE_DURATION: Duration = Duration::from_secs(2);

/// 强制结束警告的停留时间：比普通 2 秒提示长，够读完一整句。
const WARNING_NOTICE_DURATION: Duration = Duration::from_secs(15);

/// 引擎进程起不来时的提示（exe 缺失、权限不足等）；卡片同时进入 `Failed(Internal)`。
const SPAWN_FAILED_NOTICE: &str = "无法启动引擎";

/// 设置保存成功的一次性提示（保留 Task 12 的文案）。
const SETTINGS_SAVED_NOTICE: &str = "保存成功，下次连接生效";

/// 复制成功后的卡片提示（spec §9.4：复制后 2 秒「已复制」）。
const COPIED_NOTICE: &str = "已复制";

/// 控端会话正常结束后的提示（spec §9.5）。
const SESSION_ENDED_NOTICE: &str = "会话已结束";

/// 配置文件读不了、外壳改用默认值启动后的提示（spec §13）。
const CONFIG_RESET_NOTICE: &str = "配置文件已重置";

/// 配置文件读不了时的启动对话框；按 spec §7 的文案规则**不显示 INI 键名**。
const CONFIG_RESET_PROMPT: &str =
    "配置文件无法读取，已恢复默认设置。请在设置里重新填写服务器地址。";

/// 强制结束引擎后的警告（spec §6.3/§13）：这是唯一一句用户必须知道的「强杀副作用」。
const FORCED_STOP_WARNING: &str = "引擎未响应，已强制结束。对方电脑上的按键可能没有释放；如有异常，请让对方按一下 Ctrl 或 Shift。";

/// 身份损坏时 `MessageBoxW` 的问题；与 spec §8 的措辞一致。
const IDENTITY_CORRUPT_PROMPT: &str =
    "设备身份无法读取。是 = 重置身份（设备 ID 会变），否 = 退出。";

/// 有活动会话时关闭窗口的确认句（spec §9.7）。
const EXIT_PROMPT: &str = "正在被控 / 正在控制另一台电脑，确定退出？";

/// 逃生热键注册失败时的本地提示；此时**不会**关屏。
const SCREEN_HOTKEY_BUSY: &str = "无法关闭屏幕：逃生热键被占用";

/// 关屏/恢复调用失败时的本地提示；此时已降级为不关屏。
const SCREEN_POWER_FAILED: &str = "无法关闭屏幕：系统调用失败";

/// `WM_COMMAND` 里 `IsDialogMessageW` 为默认按钮（「连接」）发的 `IDOK`。
const ID_OK: i32 = 1;

// ---- 控件 ID（WM_COMMAND 分派按这些值接） ----

const ID_CONNECT: i32 = 1001;
const ID_COPY_ID: i32 = 1002;
const ID_COPY_PASSWORD: i32 = 1003;
const ID_STOP: i32 = 1004;
const ID_START: i32 = 1005;
const ID_SETTINGS: i32 = 1006;
const ID_AUTOSTART: i32 = 1007;
const ID_EDIT_TARGET: i32 = 1010;
const ID_EDIT_PASSWORD: i32 = 1011;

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

/// 状态文字；右边界到卡片内边距，让 §9.5 的长错误句尽量完整显示。
const STATUS_TEXT: Dip = Dip {
    x: CARD_LEFT + 16,
    y: 212,
    width: CARD_RIGHT - (CARD_LEFT + 16),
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

/// `ID_START` 与「停止被控」占同一个位置；两者按 `Model` 状态切换可见性。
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

/// 页脚的「登录 Windows 时自动启动」复选框；与设置里的同名开关共用 `config.autostart`。
const AUTOSTART: Dip = Dip {
    x: MARGIN + 96,
    y: 560,
    width: 200,
    height: 30,
};

/// 页脚上方的一次性提示行（设置保存成功、引擎启动失败、引擎异常退出），显示 2 秒。
const NOTICE: Dip = Dip {
    x: MARGIN,
    y: 512,
    width: CLIENT_WIDTH - 2 * MARGIN,
    height: 20,
};

/// 强制结束的警告：整行宽度 + 自动换行 + 更长停留（内容比普通提示长，且必须读完）。
const WARNING_NOTICE: Dip = Dip {
    x: MARGIN,
    y: 488,
    width: CLIENT_WIDTH - 2 * MARGIN,
    height: 56,
};

/// 「连接」按钮下方的红色错误行（spec §9.3/§9.5）；文字来自输入校验或引擎错误码。
const CONNECT_ERROR: Dip = Dip {
    x: CARD_LEFT,
    y: 440,
    width: CARD_RIGHT - CARD_LEFT,
    height: 16,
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
    /// `config.ini` 的完整路径（设置窗口保存时用）。
    pub config_path: PathBuf,
    /// `identity.key` 的完整路径（外壳加载设备身份、引擎 argv 都用它）。
    pub identity_path: PathBuf,
    /// `password.key` 的完整路径（固定密码文件；引擎 argv 与设置窗口都用它）。
    pub password_path: PathBuf,
    /// `config.ini` 读不了、本次用的是默认值：窗口显示「配置文件已重置」（spec §13）。
    pub config_reset: bool,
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
///
/// 身份在窗口创建前解析：`Model` 从第一帧起就必须有真实设备 ID。用户选择「否」或身份无法
/// 读取时返回 `Ok(())`（不创建窗口、不留引擎）或带中文上下文的错误，由 `main` 决定退出码。
pub fn run(startup: Startup) -> Result<(), ShellError> {
    let instance = create_instance_mutex()?;
    if instance.already_running {
        wake_existing_window();
        // 互斥体句柄随 `instance` 的 Drop 关闭；本进程不创建第二个窗口。
        return Ok(());
    }
    // 修复上一次外壳被强杀时留下的黑屏；失败只记日志，不阻塞启动。
    if let Err(error) = ensure_display_on() {
        debug!(%error, "could not restore the display power state on startup");
    }
    // 对账开机自启：config.ini 说开就必须有 Run 值（卸载/重装、手动删除后自愈）。
    if let Err(error) = crate::startup::apply(startup.config.autostart) {
        warn!(%error, "could not reconcile the autostart Run value");
    }
    let Some(device_id) = load_device_id(&startup.identity_path)? else {
        // 用户在「重置身份 / 退出」对话框里选了退出。
        return Ok(());
    };
    let mut shell = Shell::new(startup, Model::new(device_id))?;
    // spec §9.5：重新打开客户端默认自动开启被控，所以第一帧就是 Starting，立刻拉引擎。
    shell.start_engine();
    shell.message_loop()
}

/// 读取（首次则生成）设备身份，只把公开设备 ID 交给界面。
///
/// - 成功：`Ok(Some(id))`；
/// - 文件损坏：问「是 = 重置身份 / 否 = 退出」；选「是」删掉文件后**只重试一次**，
///   仍失败就弹中文错误并退出（不静默换 ID，spec §8）；
/// - 其它错误：弹中文错误并退出。
///
/// 返回 `Ok(None)` 表示用户主动退出，调用方不创建窗口。
fn load_device_id(identity_path: &Path) -> ShellResult<Option<String>> {
    match load_or_create(&DpapiStore::new(identity_path)) {
        Ok(loaded) => Ok(Some(loaded.device_id.as_str().to_owned())),
        Err(IdentityError::Corrupt(error)) => {
            debug!(%error, "the stored device identity is corrupt; asking the operator");
            if !confirm_identity_reset() {
                return Ok(None);
            }
            if let Err(error) = remove_identity_file(identity_path) {
                debug!(%error, "cannot delete the corrupt identity file");
                show_error_box("无法重置设备身份，程序将退出。");
                return Err(ShellError::new(format!(
                    "cannot delete {}: {error}",
                    identity_path.display()
                )));
            }
            match load_or_create(&DpapiStore::new(identity_path)) {
                Ok(loaded) => Ok(Some(loaded.device_id.as_str().to_owned())),
                Err(error) => {
                    debug!(%error, "creating a fresh identity failed after the reset");
                    show_error_box("重置设备身份失败，程序将退出。");
                    Err(ShellError::new(format!(
                        "cannot create a fresh identity: {error}"
                    )))
                }
            }
        }
        Err(error) => {
            debug!(%error, "the device identity could not be loaded");
            show_error_box("设备身份文件无法读取，程序将退出。");
            Err(ShellError::new(format!(
                "cannot load {}: {error}",
                identity_path.display()
            )))
        }
    }
}

/// 删除需要重置的身份文件；文件已经不在也算成功（重试会重新生成）。
fn remove_identity_file(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// 「设备身份无法读取」的模态问题框：是 = 重置，否 = 退出。
fn confirm_identity_reset() -> bool {
    let text = HSTRING::from(IDENTITY_CORRUPT_PROMPT);
    let caption = HSTRING::from(WINDOW_TITLE);
    // SAFETY: 两个 HSTRING 在同步调用期间存活；没有父窗口时 `None` 是合法的 owner。
    let result = unsafe { MessageBoxW(None, &text, &caption, MB_YESNO | MB_ICONWARNING) };
    result == IDYES
}

/// 一个只有「确定」的中文错误框（启动期身份失败路径）。
fn show_error_box(message: &str) {
    let text = HSTRING::from(message);
    let caption = HSTRING::from(WINDOW_TITLE);
    // SAFETY: 两个 HSTRING 在同步调用期间存活；没有父窗口时 `None` 是合法的 owner。
    unsafe {
        MessageBoxW(None, &text, &caption, MB_OK | MB_ICONWARNING);
    }
}

/// 配置文件读不了、外壳改用默认值启动时的中文提示框（`main` 在创建窗口前调用）。
///
/// 提示框放在本模块，是为了让 `unsafe` 仍集中在允许的边界内（`main.rs` 不含 `unsafe`，
/// 见 AGENTS.md §3 的 M6 例外）。文案不带 INI 键名（spec §7 的文案规则）。
pub fn report_config_reset() {
    show_error_box(CONFIG_RESET_PROMPT);
}

/// 退出流程里强制结束引擎后的中文警告框。
///
/// 退出时窗口马上销毁，页脚提示来不及被看见，所以用模态框；调用方必须在**不持有**
/// `&mut ShellState` 的作用域里调用（模态框会抽消息，重入的窗口过程需要再次借用状态）。
fn show_forced_stop_box(owner: HWND) {
    let text = HSTRING::from(FORCED_STOP_WARNING);
    let caption = HSTRING::from(WINDOW_TITLE);
    // SAFETY: owner 是本线程主窗口（WM_CLOSE 期间仍存活）；两个 HSTRING 在同步调用期间存活。
    unsafe {
        MessageBoxW(Some(owner), &text, &caption, MB_OK | MB_ICONWARNING);
    }
}

/// 有活动会话时关闭窗口的确认框：是 = 退出，否 = 回到界面。
fn confirm_exit(owner: HWND) -> bool {
    let text = HSTRING::from(EXIT_PROMPT);
    let caption = HSTRING::from(WINDOW_TITLE);
    // SAFETY: owner 是本线程主窗口；两个 HSTRING 在同步调用期间存活。
    let result = unsafe { MessageBoxW(Some(owner), &text, &caption, MB_YESNO | MB_ICONWARNING) };
    result == IDYES
}

/// 关闭窗口是否需要确认：只有**真的有会话**时才提示。
///
/// 被控端只有在对方已连上（`Connected`）或出站会话进行中（`Paused`）才算活动；仅
/// `Starting`/`Waiting`/`Stopping` 时关窗口直接停引擎退出（spec §9.7 的「无活动会话直接退出」）。
/// 控端只有 `Connecting`/`Active` 算活动；`Idle`/`Finished`/`Failed` 都直接退出。
fn has_active_session(model: &Model) -> bool {
    let agent_active = matches!(model.agent, AgentCard::Connected { .. } | AgentCard::Paused);
    let controller_active = matches!(
        model.controller,
        ControllerCard::Connecting { .. } | ControllerCard::Active
    );
    agent_active || controller_active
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
    fn new(startup: Startup, model: Model) -> ShellResult<Self> {
        let instance = module_handle()?;
        register_class(instance)?;

        let mut state = Box::new(ShellState::new(startup, model)?);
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
        // SAFETY: hwnd 是本线程的主窗口；TIMER_TICK 是本模块唯一的定时器 ID，回调交给窗口过程
        // （lptimerfunc = None 表示用 WM_TIMER 投递）。
        let timer = unsafe { SetTimer(Some(hwnd), TIMER_TICK, TICK_MS, None) };
        if timer == 0 {
            // 没有定时器界面仍可操作，只是不再自动跟随引擎事件；记为警告而不是启动失败。
            warn!("could not install the 50 ms engine tick timer");
        }
        Ok(shell)
    }

    /// 窗口显示后立即执行一次 `Effect::SpawnAgent`（spec §9.5：默认自动开启被控）。
    fn start_engine(&mut self) {
        self.state.start_engine();
        if self.state.startup.config_reset {
            // spec §13：配置读不了时用默认值启动，并在界面里说一声（启动前的对话框已讲过原因）。
            self.state.show_notice(CONFIG_RESET_NOTICE);
            self.state.invalidate();
        }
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
        // 消息循环若因错误退出，窗口还没有走过 WM_CLOSE；先按 5 s 上限停掉引擎，避免留孤儿
        // （进程退出时 stdin 关闭也能兜底，但显式停能保证按键释放走完）。
        self.state.shutdown_engines();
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
    /// 界面状态机的唯一事实来源，只由引擎事件与按钮动作驱动。
    model: Model,
    /// 引擎子进程监督器；一次只有一个角色在跑（spec §9.6 单活动会话）。
    supervisor: Supervisor,
    /// 当前这一代引擎是否仍然活着：成功 `start` 置真，收到任何 `Exited`、强杀或
    /// `NotRunning` 停止后置假。死引擎迟到的 `Event` 一律丢弃，避免把界面拉回一个不存在的会话。
    engine_live: bool,
    /// 页脚上方的一次性提示（设置保存成功、启动失败、异常退出）。
    notice: Option<String>,
    /// 提示的到期时间；`None` 表示当前没有提示在计时。
    notice_deadline: Option<Instant>,
    /// 当前提示是不是「长警告」：用整行宽度自动换行并停留更久（强制结束引擎）。
    notice_wrapped: bool,
    /// 「连接」按钮下方的红色错误行：输入校验失败的文案；引擎失败文案从 `model.controller` 推导。
    connect_error: Option<String>,
    /// 「连接」按钮当前是否写着「连接中…」，避免每 50 ms 都发一次 `WM_SETTEXT`。
    connect_busy: bool,
    /// 「开启被控」当前是否可见；控制可见性只在变化时 `ShowWindow`。
    start_shown: bool,
    /// 「停止被控」当前是否可见。
    stop_shown: bool,
    /// 本次启动的配置与路径，设置窗口与引擎 argv 都从这里读。
    startup: Startup,
    /// 关屏状态机；第一次 tick 时按窗口句柄创建。
    screen: Option<ScreenGuard>,
    /// 当前引擎启动时的固定密码配置；主界面密码提示按它显示，避免设置保存后文案先变。
    agent_fixed_password: bool,
    /// 外壳启动的单调时间，用于关屏的 1 秒兜底与输入后重关。
    started: Instant,
}

impl ShellState {
    /// 用已解析的设备 ID 与配置构造；引擎监督器在窗口创建前就位，但还不启动任何进程。
    fn new(startup: Startup, model: Model) -> ShellResult<Self> {
        // 引擎与外壳是同一个 exe：子进程用当前可执行文件的路径拉起。
        let exe = std::env::current_exe().map_err(|error| {
            ShellError::new(format!("cannot locate the Reachly executable: {error}"))
        })?;
        let supervisor = Supervisor::new(Box::new(RealHost::new(exe, logs_dir())));
        Ok(Self {
            hwnd: HWND::default(),
            dpi: BASE_DPI,
            fonts: Fonts::default(),
            palette: Palette::default(),
            controls: Controls::default(),
            model,
            supervisor,
            engine_live: false,
            notice: None,
            notice_deadline: None,
            notice_wrapped: false,
            connect_error: None,
            connect_busy: false,
            // create_controls 创建全部控件后立刻隐藏 start；stop 保持可见（初始 Starting）。
            start_shown: false,
            stop_shown: true,
            startup,
            screen: None,
            agent_fixed_password: false,
            started: Instant::now(),
        })
    }

    /// 窗口显示后立即执行 `Effect::SpawnAgent`；失败时合成一次退出让卡片离开 Starting。
    fn start_engine(&mut self) {
        self.apply_effects(vec![Effect::SpawnAgent]);
        self.sync_controls();
        self.invalidate();
    }

    /// 一次 tick：取引擎信号 → 喂状态机 → 执行 effect → 同步控件 → 需要时重绘。
    ///
    /// 顺序固定（先 drain 再执行 effect），因为 `StopAgent` 会把 `StopOutcome` 立刻折算成
    /// `on_agent_exit`；同一 tick 内排队的 `SpawnController` 必须在下一帧之前发出去。
    fn tick(&mut self) {
        let signals = self.supervisor.drain();
        let mut repaint = !signals.is_empty();
        let role = self.supervisor.role();
        let mut effects = Vec::new();
        let mut died_this_tick = false;
        for signal in signals {
            match signal {
                // 死引擎迟到的 Event 会把 `Idle` 拉回 `Waiting`（带着已作废的密码），绝不能喂。
                EngineSignal::Event(event) => {
                    if !Self::accepts_event(self.engine_live, died_this_tick, &event) {
                        debug!(?event, "dropping an engine event after the engine exited");
                        continue;
                    }
                    match role {
                        Some(Role::Agent) => effects.extend(self.model.on_agent_event(event)),
                        Some(Role::Controller) => {
                            // spec §9.5：控端会话正常结束后卡片提示「会话已结束」。
                            let ended = matches!(event, EngineEvent::Ended { .. });
                            effects.extend(self.model.on_controller_event(event));
                            if ended {
                                self.show_notice(SESSION_ENDED_NOTICE);
                                repaint = true;
                            }
                        }
                        None => {}
                    }
                }
                // 退出信号永远处理，并立刻把这一代引擎标记为死：同一批里后续事件的被丢弃。
                EngineSignal::Exited(code) => {
                    self.engine_live = false;
                    died_this_tick = true;
                    match role {
                        Some(Role::Agent) => effects.extend(self.model.on_agent_exit(code)),
                        Some(Role::Controller) => {
                            effects.extend(self.model.on_controller_exit(code))
                        }
                        None => {}
                    }
                }
            }
        }
        if self.apply_effects(effects) {
            repaint = true;
        }
        if self.expire_notice() {
            repaint = true;
        }
        self.sync_controls();
        if self.update_screen() {
            repaint = true;
        }
        if repaint {
            self.invalidate();
        }
    }

    /// 驱动关屏状态机；返回是否显示了需要重绘的提示。
    ///
    /// 只在 `AgentCard::Connected` 且配置打开时激活；离开 Connected、停止、崩溃与外壳退出都会
    /// 恢复显示器。热键注册失败时 [`ScreenGuard`] **不会**关屏，这里给一条本地提示。
    fn update_screen(&mut self) -> bool {
        let should_off = should_turn_off(self.startup.config.screen_off, &self.model.agent);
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
            Some(ScreenEvent::HotkeyUnavailable) => {
                self.show_notice(SCREEN_HOTKEY_BUSY);
                true
            }
            Some(ScreenEvent::PowerFailed) => {
                self.show_notice(SCREEN_POWER_FAILED);
                true
            }
            _ => false,
        }
    }

    /// 一条引擎事件是否允许喂给状态机。
    ///
    /// 正常情况只喂活引擎的事件：死引擎迟到的事件会把 `Idle` 拉回 `Waiting`（带着已作废的密码）。
    /// 唯一例外是**同一批**里 `Exited` 先到、解释这次退出的 `Fatal` 后到——stdout 读线程与等待
    /// 线程是两根线程，通道里两条信号的先后不保证与进程里的先后一致。`Fatal` 只会把卡片变成
    /// `Failed(code)`，不会复活会话；丢掉它却会让具体错误码退化成 `internal`（M6 spec §16 第 9 条）。
    fn accepts_event(engine_live: bool, died_this_tick: bool, event: &EngineEvent) -> bool {
        engine_live || (died_this_tick && matches!(event, EngineEvent::Fatal { .. }))
    }

    /// 执行状态机给出的 effect；effect 自己产生的后续 effect（停止→退出→起控端）在本函数里
    /// 按队列顺序继续执行，直到收敛。返回窗口画面是否可能需要重绘。
    fn apply_effects(&mut self, effects: Vec<Effect>) -> bool {
        let mut queue: std::collections::VecDeque<Effect> = effects.into();
        let mut repaint = false;
        while let Some(effect) = queue.pop_front() {
            match effect {
                Effect::SpawnAgent => {
                    // 密码提示按「这一代引擎启动时」的配置显示，而不是按随时会变的 config。
                    self.agent_fixed_password = self.startup.config.fixed_password;
                    let args = self
                        .startup
                        .config
                        .agent_args(&self.startup.identity_path, &self.startup.password_path);
                    if let Err(error) = self.supervisor.start(Role::Agent, &args) {
                        warn!(%error, "failed to start the agent engine");
                        self.report_spawn_failure();
                        repaint = true;
                        // 合成一次非 0 退出，让卡片离开 Starting。模型自带的「引擎异常退出」
                        // 提示不如「无法启动引擎」具体，因此不执行它的 Notice effect。
                        let feedback = self.model.on_agent_exit(-1);
                        self.model.notice = None;
                        queue.extend(
                            feedback
                                .into_iter()
                                .filter(|effect| !matches!(effect, Effect::Notice(_))),
                        );
                    } else {
                        self.engine_live = true;
                    }
                }
                Effect::StopAgent => {
                    repaint = true;
                    match self.supervisor.stop(STOP_TIMEOUT) {
                        StopOutcome::Exited(code) => {
                            // `stop` 可能先把 Exited 消费掉；同一批里排队的 Ready 等事件在
                            // 下一轮 drain 会因 engine_live=false 被丢弃。
                            self.engine_live = false;
                            for effect in self.model.on_agent_exit(code) {
                                queue.push_back(effect);
                            }
                        }
                        StopOutcome::Killed => {
                            warn!(
                                "the agent engine did not stop within the timeout and was killed; \
                                 keys it was holding may not have been released"
                            );
                            self.engine_live = false;
                            // 状态机对非 0 退出只给泛化的「引擎异常退出」；强杀有更具体的后果
                            // 要讲（对方电脑上可能残留按住的键，spec §6.3/§13），用长警告替换它。
                            for effect in self.model.on_agent_exit(-1) {
                                if !matches!(effect, Effect::Notice(_)) {
                                    queue.push_back(effect);
                                }
                            }
                            self.model.notice = None;
                            self.show_warning(FORCED_STOP_WARNING);
                        }
                        StopOutcome::NotRunning => {
                            // 没有存活进程：先把这一代标记为死，再抽一次把可能排队的 Exited 收掉。
                            // 若确实没有任何退出信号，就按正常停止收尾，绝不让界面停在 Stopping。
                            self.engine_live = false;
                            let mut saw_exit = false;
                            for signal in self.supervisor.drain() {
                                match signal {
                                    EngineSignal::Exited(code) => {
                                        saw_exit = true;
                                        for effect in self.model.on_agent_exit(code) {
                                            queue.push_back(effect);
                                        }
                                    }
                                    EngineSignal::Event(event) => {
                                        debug!(
                                            ?event,
                                            "dropping an agent event after a NotRunning stop"
                                        );
                                    }
                                }
                            }
                            if !saw_exit {
                                for effect in self.model.on_agent_exit(0) {
                                    queue.push_back(effect);
                                }
                            }
                        }
                    }
                }
                Effect::SpawnController { target, password } => {
                    let args = self.startup.config.controller_args(&target);
                    match self.supervisor.start(Role::Controller, &args) {
                        Ok(()) => {
                            self.engine_live = true;
                            // 密码只走 stdin（spec §6.1），不进进程命令行。
                            if let Err(error) =
                                self.supervisor.write(&format!("password {password}\n"))
                            {
                                // 写失败不合成退出：引擎的 Exited 会经下一轮 drain 到达，
                                // 由 on_controller_exit 负责把界面拉回可操作状态。
                                warn!(%error, "failed to send the controller password");
                            }
                        }
                        Err(error) => {
                            warn!(%error, "failed to start the controller engine");
                            self.report_spawn_failure();
                            repaint = true;
                            // 控端起不来：合成一次失败退出，让外壳重新显示并离开 Connecting。
                            queue.extend(self.model.on_controller_exit(-1));
                        }
                    }
                }
                Effect::HideSelf => self.show_self(false),
                Effect::ShowSelf => {
                    self.show_self(true);
                    repaint = true;
                }
                Effect::Copy(text) => {
                    if copy_text_to_clipboard(self.hwnd, &text) {
                        self.show_notice(COPIED_NOTICE);
                        repaint = true;
                    }
                }
                Effect::Notice(text) => {
                    self.show_notice(text);
                    repaint = true;
                }
            }
        }
        repaint
    }

    /// 引擎起不来时统一显示「无法启动引擎」；卡片状态由调用方喂一次合成的退出。
    fn report_spawn_failure(&mut self) {
        self.show_notice(SPAWN_FAILED_NOTICE);
    }

    /// 设置一条 2 秒后自动消失的提示。
    fn show_notice(&mut self, text: &str) {
        self.notice = Some(text.to_owned());
        self.notice_deadline = Some(Instant::now() + NOTICE_DURATION);
        self.notice_wrapped = false;
    }

    /// 设置一条需要读完的警告：整行宽度自动换行，停留 [`WARNING_NOTICE_DURATION`]。
    fn show_warning(&mut self, text: &str) {
        self.notice = Some(text.to_owned());
        self.notice_deadline = Some(Instant::now() + WARNING_NOTICE_DURATION);
        self.notice_wrapped = true;
    }

    /// 到期清掉提示；返回是否真的清掉了（用于决定是否重绘）。
    fn expire_notice(&mut self) -> bool {
        let expired = self
            .notice_deadline
            .is_some_and(|deadline| Instant::now() >= deadline);
        if expired {
            self.notice = None;
            self.notice_deadline = None;
            self.notice_wrapped = false;
        }
        expired
    }

    /// 显示/隐藏外壳（控端视频窗口接管前台时隐藏）。
    fn show_self(&self, visible: bool) {
        // SAFETY: hwnd 是本线程的主窗口；ShowWindow 只改显示状态。
        unsafe {
            let _ = ShowWindow(self.hwnd, if visible { SW_SHOW } else { SW_HIDE });
        }
    }

    /// 按 `Model` 推导控件启用/可见状态与「连接」按钮文案。
    ///
    /// 只在实际变化时调用 Win32，避免 50 ms 周期里反复 `ShowWindow`/`WM_SETTEXT`。
    fn sync_controls(&mut self) {
        let plan = control_plan(&self.model);

        if self.start_shown != plan.start_visible {
            self.start_shown = plan.start_visible;
            set_visible(self.controls.start, plan.start_visible);
        }
        if self.stop_shown != plan.stop_visible {
            self.stop_shown = plan.stop_visible;
            set_visible(self.controls.stop, plan.stop_visible);
        }
        set_enabled(self.controls.start, plan.start_visible);
        set_enabled(self.controls.stop, plan.stop_enabled);
        set_enabled(self.controls.connect, plan.connect_enabled);
        set_enabled(self.controls.edit_target, plan.edits_enabled);
        set_enabled(self.controls.edit_password, plan.edits_enabled);
        set_enabled(self.controls.copy_id, true);
        set_enabled(self.controls.copy_password, plan.copy_password_enabled);
        set_checkbox(self.controls.autostart, self.startup.config.autostart);
        if self.connect_busy != plan.connect_busy {
            self.connect_busy = plan.connect_busy;
            set_text(
                self.controls.connect,
                if plan.connect_busy {
                    "连接中…"
                } else {
                    "连接"
                },
            );
        }
    }

    /// 按钮点击：把控件 ID 折成 `Action`，把 `UiError` 写进错误行，然后执行 effect。
    ///
    /// 错误只出现在控件行，不弹框：用户改一下输入就能重试（spec §9.5）。
    fn handle_click(&mut self, id: i32) {
        let Some(action) = self.action_for(id) else {
            return;
        };
        let is_connect = id == ID_CONNECT || id == ID_OK;
        match self.model.request(action) {
            Ok(effects) => {
                if is_connect {
                    self.connect_error = None;
                }
                self.apply_effects(effects);
            }
            Err(error) => {
                self.connect_error = Some(error.message_zh().to_owned());
            }
        }
        self.sync_controls();
        self.invalidate();
        // 动作可能已经拉起/停止了引擎；立刻再收一次信号，不等下一次 50 ms 定时器。
        self.tick();
    }

    /// 主界面页脚的自启复选框：先写 config，再对账 Run 值。
    ///
    /// 写盘失败回退复选框；Run 值写入失败只提示、保留 config（下次启动会对账）。
    fn toggle_autostart(&mut self) {
        let enabled = checkbox_checked(self.controls.autostart);
        let mut config = self.startup.config.clone();
        config.autostart = enabled;
        if let Err(error) = config.save(&self.startup.config_path) {
            debug!(%error, "could not save the autostart setting");
            show_error_box("无法保存设置，请重试。");
            self.sync_controls();
            return;
        }
        self.startup.config = config;
        if let Err(error) = crate::startup::apply(enabled) {
            debug!(%error, "could not update the autostart Run value");
            show_error_box("无法设置登录时自动启动，请稍后重试。");
        }
        self.sync_controls();
        self.invalidate();
    }

    /// 控件 ID → [`Action`]；`IDOK` 与「连接」等价（`IsDialogMessageW` 的默认按钮）。
    fn action_for(&self, id: i32) -> Option<Action> {
        match id {
            ID_CONNECT | ID_OK => Some(Action::Connect {
                id: self.edit_text(self.controls.edit_target),
                password: self.edit_text(self.controls.edit_password),
            }),
            ID_COPY_ID => Some(Action::CopyId),
            ID_COPY_PASSWORD => Some(Action::CopyPassword),
            ID_STOP => Some(Action::StopAgent),
            ID_START => Some(Action::StartAgent),
            _ => None,
        }
    }

    /// 读原生 `EDIT` 的当前文本；读失败按空串处理，让状态机给出对应的校验文案。
    fn edit_text(&self, edit: HWND) -> String {
        window_text(edit)
    }

    /// 关闭流程：把仍在运行的引擎按 5 s 上限优雅停掉。
    ///
    /// 返回是否发生了强杀——强杀是唯一可能留下「对方按住的键没释放」的路径（spec §6.3/§13），
    /// 调用方据此决定要不要给用户一个看得见的警告。
    fn shutdown_engines(&mut self) -> bool {
        if !self.supervisor.running() {
            return false;
        }
        match self.supervisor.stop(STOP_TIMEOUT) {
            StopOutcome::Killed => {
                warn!(
                    "the engine did not stop within the timeout and was killed; \
                     keys it was holding may not have been released"
                );
                true
            }
            StopOutcome::Exited(code) => {
                debug!(code, "engine stopped before the shell exited");
                false
            }
            StopOutcome::NotRunning => false,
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
        self.controls.autostart = create_button(
            self.hwnd,
            instance,
            "登录 Windows 时自动启动",
            ID_AUTOSTART,
            BS_AUTOCHECKBOX,
        )?;
        // 卡片 1 同一位置放「停止被控」与「开启被控」：初始 Starting 只显示停止，状态切换由
        // `sync_controls` 负责（创建顺序仍是固定的 Tab 顺序）。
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
            (self.controls.autostart, AUTOSTART),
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
    autostart: HWND,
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

/// 从 `Model` 推导出的控件状态；纯函数便于单测（不需要 Win32）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct ControlPlan {
    /// 「开启被控」可见（同时可点）：只有 Idle/Failed 才允许重开。
    start_visible: bool,
    /// 「停止被控」可见：引擎还在或正在起停。
    stop_visible: bool,
    /// 「停止被控」可点：Starting/Waiting/Connected（Stopping 时只显示不响应）。
    stop_enabled: bool,
    /// 「连接」可点：控端没有活动会话，且本机不是「对方正在控制」。
    connect_enabled: bool,
    /// 两个输入框可编辑：控端没有活动会话。
    edits_enabled: bool,
    /// 密码「复制」可点：当前确实有临时密码。
    copy_password_enabled: bool,
    /// 「连接」按钮显示「连接中…」（控端在拨号）。
    connect_busy: bool,
}

/// 状态机 → 控件状态（spec §9.5 的状态表逐行翻译）。
fn control_plan(model: &Model) -> ControlPlan {
    let agent = &model.agent;
    let start_visible = matches!(agent, AgentCard::Idle | AgentCard::Failed(_));
    let stop_visible = matches!(
        agent,
        AgentCard::Starting
            | AgentCard::Stopping
            | AgentCard::Waiting { .. }
            | AgentCard::Connected { .. }
    );
    let stop_enabled = matches!(
        agent,
        AgentCard::Starting | AgentCard::Waiting { .. } | AgentCard::Connected { .. }
    );
    // 有控端会话在拨号或已建立时，两个输入框与「连接」都不可用；会话结束（Finished）或失败后
    // 必须能再次连接，所以只把 Connecting/Active 算作活动。
    //
    // 本机正在被控（agent `Connected`）时「连接」保持**可点**：Model 会返回
    // `UiError::AgentBusy`，外壳在红色错误行显示「对方正在控制这台电脑…」，这比灰掉按钮更
    // 能让用户知道原因（spec §9.6 / 验收清单第 4 条）。
    let controller_active = matches!(
        model.controller,
        ControllerCard::Connecting { .. } | ControllerCard::Active
    );
    let connect_enabled = !controller_active;
    ControlPlan {
        start_visible,
        stop_visible,
        stop_enabled,
        connect_enabled,
        edits_enabled: !controller_active,
        copy_password_enabled: model.password_display().is_some(),
        connect_busy: matches!(model.controller, ControllerCard::Connecting { .. }),
    }
}

/// 只在启用状态变化时调用 `EnableWindow`。
fn set_enabled(window: HWND, enabled: bool) {
    if window.0.is_null() {
        return;
    }
    // SAFETY: window 是本线程创建的子控件；IsWindowEnabled 只读它的启用标志。
    let current = unsafe { IsWindowEnabled(window).as_bool() };
    if current != enabled {
        // SAFETY: 同上；EnableWindow 只改窗口的启用标志，不影响其它状态。
        unsafe {
            let _ = EnableWindow(window, enabled);
        }
    }
}

/// 只在可见性变化时调用 `ShowWindow`（`ShowWindow(SW_SHOW)` 本身幂等，但这里避免每 tick 调用）。
fn set_visible(window: HWND, visible: bool) {
    if window.0.is_null() {
        return;
    }
    // SAFETY: window 是本线程创建的子控件；IsWindowVisible 只读它的可见状态。
    let current = unsafe { IsWindowVisible(window).as_bool() };
    if current != visible {
        // SAFETY: 同上；ShowWindow 只改显示状态。
        unsafe {
            let _ = ShowWindow(window, if visible { SW_SHOW } else { SW_HIDE });
        }
    }
}

/// 改按钮文字；调用方保证只在文案真的变化时调用。
fn set_text(window: HWND, text: &str) {
    if window.0.is_null() {
        return;
    }
    let text = HSTRING::from(text);
    // SAFETY: window 是本线程创建的按钮；HSTRING 在同步调用期间存活。
    unsafe {
        let _ = SetWindowTextW(window, &text);
    }
}

/// 设置复选框状态；只在 UI 线程、控件存在时调用。
fn set_checkbox(checkbox: HWND, checked: bool) {
    if checkbox.0.is_null() {
        return;
    }
    let state = if checked {
        BST_CHECKED.0
    } else {
        BST_UNCHECKED.0
    };
    // SAFETY: checkbox 是本线程创建的复选框；BM_SETCHECK 只改它的勾选状态。
    unsafe {
        let _ = SendMessageW(checkbox, BM_SETCHECK, Some(WPARAM(state as usize)), None);
    }
}

/// 读复选框状态；控件不存在按未勾选处理。
fn checkbox_checked(checkbox: HWND) -> bool {
    if checkbox.0.is_null() {
        return false;
    }
    // SAFETY: checkbox 是本线程创建的复选框；BM_GETCHECK 只读它的勾选状态。
    let state = unsafe { SendMessageW(checkbox, BM_GETCHECK, None, None) };
    state.0 as u32 == BST_CHECKED.0
}

/// 读一个原生控件的文本；长度查询失败按空串处理（状态机会给出对应的校验文案）。
fn window_text(window: HWND) -> String {
    if window.0.is_null() {
        return String::new();
    }
    // SAFETY: GetWindowTextLengthW 只读控件文本长度。
    let length = unsafe { GetWindowTextLengthW(window) };
    let Ok(length) = usize::try_from(length) else {
        return String::new();
    };
    let mut buffer = vec![0u16; length + 1];
    // SAFETY: buffer 至少有 length+1 个 u16，GetWindowTextW 最多写入缓冲区容量。
    let copied = unsafe { GetWindowTextW(window, &mut buffer) };
    let copied = usize::try_from(copied).unwrap_or(0).min(buffer.len());
    String::from_utf16_lossy(&buffer[..copied])
}

/// `OpenClipboard` 成功后构造；Drop 保证每条返回路径都恰好 `CloseClipboard` 一次。
struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        // SAFETY: 只有 OpenClipboard 成功后才构造本守卫，所以每次打开都与之配对关闭一次。
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

/// 把纯数字文本放进剪贴板（`CF_UNICODETEXT`）；任何一步失败都只记日志、不弹框。
///
/// 返回是否真的写入成功——只有成功才显示「已复制」。
/// 内存所有权：`GlobalAlloc` 成功后先由本函数持有；`SetClipboardData` 成功表示系统接管，
/// 绝不能释放；失败则由本函数 `GlobalFree`。
fn copy_text_to_clipboard(owner: HWND, text: &str) -> bool {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    let bytes = wide.len() * std::mem::size_of::<u16>();

    // SAFETY: owner 是本线程主窗口；OpenClipboard 只登记剪贴板所有者。
    if let Err(error) = unsafe { OpenClipboard(Some(owner)) } {
        debug!(%error, "the clipboard is busy; the copy request was dropped");
        return false;
    }
    let _guard = ClipboardGuard;
    // SAFETY: 剪贴板已由本线程打开；EmptyClipboard 清空当前内容并释放旧数据。
    if let Err(error) = unsafe { EmptyClipboard() } {
        debug!(%error, "EmptyClipboard failed; the copy request was dropped");
        return false;
    }
    // SAFETY: GMEM_MOVEABLE 申请 bytes 字节的全局内存；参数都是标量。
    let memory = match unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) } {
        Ok(memory) => memory,
        Err(error) => {
            debug!(%error, "GlobalAlloc failed; the copy request was dropped");
            return false;
        }
    };
    // SAFETY: memory 是刚分配、尚未交给剪贴板的全局块。
    let pointer = unsafe { GlobalLock(memory) };
    if pointer.is_null() {
        debug!("GlobalLock failed; releasing the clipboard buffer");
        // SAFETY: memory 仍归本函数所有，锁失败后直接释放。
        unsafe {
            let _ = windows::Win32::Foundation::GlobalFree(Some(memory));
        }
        return false;
    }
    // SAFETY: pointer 指向至少 bytes 字节的可写内存，wide 是存活的 UTF-16 缓冲区；拷贝后解锁。
    unsafe {
        std::ptr::copy_nonoverlapping(wide.as_ptr(), pointer.cast::<u16>(), wide.len());
        let _ = GlobalUnlock(memory);
    }
    // SAFETY: memory 已解锁、内容就绪；HANDLE 与 HGLOBAL 都是同一个指针的包装。
    match unsafe { SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(memory.0))) } {
        // 系统接管了 memory，不能再释放。
        Ok(_) => true,
        Err(error) => {
            debug!(%error, "SetClipboardData failed; releasing the clipboard buffer");
            // SAFETY: 失败表示系统没有接管 memory，仍由本函数释放。
            unsafe {
                let _ = windows::Win32::Foundation::GlobalFree(Some(memory));
            }
            false
        }
    }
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
        // 50 ms 引擎轮询：drain → 状态机 → effect → 控件同步 → 重绘。
        WM_TIMER => {
            if wparam.0 == TIMER_TICK
                // SAFETY: user data 在 WM_CREATE 写入；窗口销毁前一直有效。
                && let Some(state) = unsafe { state_pointer(hwnd).as_mut() }
            {
                state.tick();
            }
            LRESULT(0)
        }
        // 逃生出热键：停止被控；下一次 tick 会随状态离开 Connected 恢复显示器。
        WM_HOTKEY => {
            // SAFETY: user data 在 WM_CREATE 写入；窗口销毁前一直有效。
            if let Some(state) = unsafe { state_pointer(hwnd).as_mut() }
                && wparam.0 as i32 == ESCAPE_HOTKEY_ID
            {
                if matches!(state.model.agent, AgentCard::Connected { .. }) {
                    state.handle_click(ID_STOP);
                } else if let Some(screen) = state.screen.as_mut() {
                    // 状态已经离开 Connected（例如用户刚点了停止）：只确保恢复。
                    screen.deactivate();
                }
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = (wparam.0 & 0xFFFF) as i32;
            let notification = ((wparam.0 >> 16) & 0xFFFF) as u32;
            // `IsDialogMessageW` 的默认按钮通知不一定带 BN_CLICKED；IDOK（= 1）没有同名控件，
            // 所以先按「回车 = 连接」处理，其余控件只认 BN_CLICKED。
            if id != ID_OK && notification != BN_CLICKED {
                return LRESULT(0);
            }
            if id == ID_SETTINGS {
                // 先把 DPI 与配置副本取出来再打开模态窗口：设置窗口的嵌套消息循环会把消息发回
                // 本窗口，若这里一直持有 &mut ShellState，重入的窗口过程就会与它形成别名。
                // SAFETY: user data 在 WM_CREATE 写入；窗口销毁前一直有效，且这里只做一个短借用。
                let inputs = unsafe { state_pointer(hwnd).as_ref() }.map(|state| {
                    let password = if state.startup.config.fixed_password {
                        DpapiPasswordStore::new(&state.startup.password_path)
                            .load()
                            .ok()
                            .flatten()
                    } else {
                        None
                    };
                    (state.dpi, state.startup.config.clone(), password)
                });
                if let Some((dpi, current, password)) = inputs
                    && let Some(config) =
                        crate::settings::show(hwnd, dpi, &current, password.as_deref())
                {
                    // SAFETY: user data 在 WM_CREATE 写入；窗口销毁前一直有效。
                    if let Some(state) = unsafe { state_pointer(hwnd).as_mut() } {
                        state.startup.config = config;
                        state.show_notice(SETTINGS_SAVED_NOTICE);
                        state.sync_controls();
                        state.invalidate();
                    }
                }
            } else if id == ID_AUTOSTART {
                // SAFETY: user data 在 WM_CREATE 写入；窗口销毁前一直有效。复选框点击只写配置/
                // 注册表，不进入嵌套消息循环，所以持有 &mut 是安全的。
                if let Some(state) = unsafe { state_pointer(hwnd).as_mut() } {
                    state.toggle_autostart();
                }
            } else {
                // SAFETY: user data 在 WM_CREATE 写入；窗口销毁前一直有效。按钮处理不再进入
                // 嵌套消息循环（起停引擎只阻塞、不抽消息），所以这里持有 &mut 是安全的。
                if let Some(state) = unsafe { state_pointer(hwnd).as_mut() } {
                    state.handle_click(id);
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
            // SAFETY: user data 在 WM_CREATE 写入；窗口销毁前一直有效。这里只借一次引用判断，
            // 确认框会抽消息，不能把 &mut ShellState 跨过去。
            let active = unsafe { state_pointer(hwnd).as_ref() }
                .is_some_and(|state| has_active_session(&state.model));
            if active && !confirm_exit(hwnd) {
                return LRESULT(0);
            }
            // SAFETY: 同上；确认后才会走到这里。这个 &mut 借用必须在模态警告框之前结束——框会抽
            // 消息，重入的窗口过程会再次借用 ShellState。
            let killed = unsafe { state_pointer(hwnd).as_mut() }
                .is_some_and(|state| state.shutdown_engines());
            if killed {
                show_forced_stop_box(hwnd);
            }
            // SAFETY: 句柄属于本线程；DestroyWindow 同步发送 WM_DESTROY。
            match unsafe { DestroyWindow(hwnd) } {
                Ok(()) => LRESULT(0),
                // 销毁失败时交回默认处理，而不是吞掉关闭请求。
                // SAFETY: DefWindowProcW 接受任意消息与参数。
                Err(_) => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
            }
        }
        WM_DESTROY => {
            // SAFETY: hwnd 是正在销毁的主窗口；KillTimer 只取消 TIMER_TICK。
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_TICK);
            }
            // 兜底：窗口若没走 WM_CLOSE（例如消息循环出错后 Drop），也不能留下引擎孤儿；
            // 正常关闭时上一段已经把引擎停掉，这里 `running()` 为 false。
            // SAFETY: user data 在 WM_CREATE 写入；窗口销毁前一直有效。
            if let Some(state) = unsafe { state_pointer(hwnd).as_mut() } {
                state.shutdown_engines();
            }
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

    // 卡片 1：密码标签 + 唯一必要的解释文字。没有密码时（Starting/Idle/Stopping/Failed/Paused）
    // 号码显示 `—`，解释文字换成「开启被控后生成」（spec §9.5）。固定/临时两种提示按当前引擎
    // 启动时的配置选择。
    let (password_label, password_hint) = password_labels(state.agent_fixed_password);
    draw_text(
        hdc,
        state.fonts.label,
        MUTED,
        LABEL_PASSWORD,
        dpi,
        DT_LEFT | DT_TOP | DT_SINGLELINE,
        password_label,
    );
    let (password, hint) = match state.model.password_display() {
        Some(password) => (password, password_hint),
        None => ("—".to_owned(), "开启被控后生成"),
    };
    draw_text(
        hdc,
        state.fonts.label,
        MUTED,
        HINT_PASSWORD,
        dpi,
        DT_LEFT | DT_TOP | DT_SINGLELINE,
        hint,
    );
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
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        &status,
    );

    // 卡片 2：两个输入行（原生 EDIT 自己画）+「连接」下方的红色错误行。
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
    if let Some(error) = state.error_line() {
        draw_text(
            hdc,
            state.fonts.label,
            DANGER,
            CONNECT_ERROR,
            dpi,
            DT_LEFT | DT_TOP | DT_SINGLELINE,
            error,
        );
    }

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

    // 页脚上方的一次性提示（2 秒后由 tick 清掉）；强制结束的警告换行并停留更久。
    if let Some(notice) = state.notice.as_deref() {
        let (area, color, format) = if state.notice_wrapped {
            (WARNING_NOTICE, DANGER, DT_LEFT | DT_TOP | DT_WORDBREAK)
        } else {
            (NOTICE, ACCENT, DT_LEFT | DT_VCENTER | DT_SINGLELINE)
        };
        draw_text(hdc, state.fonts.label, color, area, dpi, format, notice);
    }
}

impl ShellState {
    /// 「连接」按钮下方的错误行：先显示本次输入校验错误，否则从控端卡片状态推导错误码文案。
    ///
    /// `ControllerCard::Failed` 的文案会一直显示到下一次成功发起连接（模型随即进入
    /// `Connecting`），因此用户能看清失败原因并直接重试。
    fn error_line(&self) -> Option<&str> {
        if let Some(error) = self.connect_error.as_deref() {
            return Some(error);
        }
        match &self.model.controller {
            ControllerCard::Failed(code) => Some(code.message_zh()),
            _ => None,
        }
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
    use reachly_engine_events::{EngineEvent, ErrorCode};

    use crate::ui_state::UiError;

    use super::*;

    #[test]
    fn the_screen_setting_is_only_effective_when_the_agent_is_connected() {
        let connected = AgentCard::Connected {
            password: "12345678".to_owned(),
        };
        assert!(crate::screen::should_turn_off(true, &connected));
        assert!(!crate::screen::should_turn_off(false, &connected));
        assert!(!crate::screen::should_turn_off(
            true,
            &AgentCard::Waiting {
                password: "12345678".to_owned()
            }
        ));
    }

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
    fn control_plan_follows_the_agent_card_states() {
        let model = Model::new("482193776".to_owned());
        // Starting：只有「停止被控」可见且可点，还没有密码可复制。
        let plan = control_plan(&model);
        assert!(!plan.start_visible, "Starting has no start button");
        assert!(plan.stop_visible && plan.stop_enabled);
        assert!(plan.connect_enabled, "a queued outbound connect is allowed");
        assert!(plan.edits_enabled);
        assert!(!plan.copy_password_enabled);

        let mut model = waiting_model();
        let plan = control_plan(&model);
        assert!(plan.stop_visible && plan.stop_enabled);
        assert!(plan.copy_password_enabled, "Waiting has a password");
        assert!(plan.connect_enabled);
        assert!(!plan.start_visible);

        model.on_agent_event(EngineEvent::Connected {
            session: "1".to_owned(),
        });
        let plan = control_plan(&model);
        assert!(
            plan.connect_enabled,
            "the connect button stays enabled while the peer controls this PC so the \
             model's AgentBusy refusal can be shown"
        );
        assert!(plan.stop_visible && plan.stop_enabled);
        let busy = model
            .request(Action::Connect {
                id: "111111111".to_owned(),
                password: "22222222".to_owned(),
            })
            .expect_err("the model refuses a second live session");
        assert_eq!(busy, UiError::AgentBusy);

        model.request(Action::StopAgent).expect("stop");
        let plan = control_plan(&model);
        assert!(
            plan.stop_visible,
            "Stopping keeps the stop button on screen"
        );
        assert!(!plan.stop_enabled, "Stopping must not queue a second stop");
        assert!(!plan.copy_password_enabled);
        assert!(plan.connect_enabled);

        model.on_agent_exit(0);
        let plan = control_plan(&model);
        assert!(plan.start_visible);
        assert!(!plan.stop_visible);
        assert!(!plan.copy_password_enabled);
        assert!(plan.connect_enabled);

        model.on_agent_event(EngineEvent::Fatal {
            code: ErrorCode::Internal,
        });
        assert!(
            control_plan(&model).start_visible,
            "Failed offers the retry button"
        );
    }

    #[test]
    fn control_plan_hides_both_agent_buttons_while_paused() {
        let mut model = Model::new("482193776".to_owned());
        model.request(Action::StopAgent).expect("stop");
        model.on_agent_exit(0);
        model
            .request(Action::Connect {
                id: "111111111".to_owned(),
                password: "22222222".to_owned(),
            })
            .expect("direct outbound");
        assert!(matches!(model.agent, AgentCard::Paused));
        let plan = control_plan(&model);
        assert!(!plan.start_visible && !plan.stop_visible);
        assert!(!plan.connect_enabled && !plan.edits_enabled);
        assert!(plan.connect_busy, "Connecting shows 连接中…");
        assert!(!plan.copy_password_enabled);
    }

    #[test]
    fn control_plan_re_enables_connect_after_a_finished_or_failed_controller() {
        let mut finished = Model::new("482193776".to_owned());
        finished.request(Action::StopAgent).expect("stop");
        finished.on_agent_exit(0);
        finished
            .request(Action::Connect {
                id: "111111111".to_owned(),
                password: "22222222".to_owned(),
            })
            .expect("direct outbound");
        finished.on_controller_exit(0);
        let plan = control_plan(&finished);
        assert!(plan.connect_enabled, "Finished must allow a retry");
        assert!(plan.edits_enabled);
        assert!(!plan.connect_busy);

        finished.on_controller_event(EngineEvent::Fatal {
            code: ErrorCode::Offline,
        });
        let plan = control_plan(&finished);
        assert!(
            plan.connect_enabled,
            "Failed must allow a retry even though the error line is shown"
        );
    }

    #[test]
    fn exit_prompt_only_covers_a_genuinely_active_session() {
        // 仅启动/等待/停止不算「有会话」：关窗口应直接停引擎退出，不弹「正在被控」。
        let mut model = Model::new("482193776".to_owned());
        assert!(
            !has_active_session(&model),
            "Starting alone must not prompt"
        );

        model = waiting_model();
        assert!(!has_active_session(&model), "Waiting alone must not prompt");

        model.request(Action::StopAgent).expect("stop");
        assert!(
            !has_active_session(&model),
            "Stopping alone must not prompt"
        );
        model.on_agent_exit(0);
        assert!(!has_active_session(&model), "Idle must not prompt");

        // 对方真的连上：要提示。
        let mut connected = waiting_model();
        connected.on_agent_event(EngineEvent::Connected {
            session: "1".to_owned(),
        });
        assert!(has_active_session(&connected), "Connected must prompt");

        // 出站会话（Paused + Connecting / Active）：要提示。
        model
            .request(Action::Connect {
                id: "111111111".to_owned(),
                password: "22222222".to_owned(),
            })
            .expect("direct outbound");
        assert!(
            has_active_session(&model),
            "Paused/Connecting is an outbound session"
        );
        model.on_controller_event(EngineEvent::MediaReady);
        assert!(has_active_session(&model), "Active must prompt");

        model.on_controller_exit(0);
        assert!(
            !has_active_session(&model),
            "Finished controller with an Idle agent has nothing to protect"
        );
        model.on_controller_event(EngineEvent::Fatal {
            code: ErrorCode::Offline,
        });
        assert!(
            !has_active_session(&model),
            "a dead controller engine must not prompt"
        );

        // 等待中点连接：控端已在 Connecting，属于正在建立的会话。
        let mut queued = waiting_model();
        queued
            .request(Action::Connect {
                id: "111111111".to_owned(),
                password: "22222222".to_owned(),
            })
            .expect("queued outbound");
        assert!(
            has_active_session(&queued),
            "an in-flight outbound connect must prompt"
        );
    }

    #[test]
    fn a_late_fatal_still_explains_the_exit() {
        // 同一批里 Exited 先到（两根线程竞争通道）时，Fatal 仍要喂给状态机，否则具体错误码
        // 会退化成 internal；其它迟到事件继续丢弃，避免死引擎复活界面状态。
        let fatal = EngineEvent::Fatal {
            code: ErrorCode::Signaling,
        };
        let ready = EngineEvent::Ready {
            id: "482193776".to_owned(),
            password: "73912054".to_owned(),
        };
        assert!(
            ShellState::accepts_event(true, false, &fatal),
            "a live engine is fed"
        );
        assert!(ShellState::accepts_event(true, false, &ready));
        assert!(
            ShellState::accepts_event(false, true, &fatal),
            "a same-batch fatal explains the exit"
        );
        assert!(
            !ShellState::accepts_event(false, true, &ready),
            "other late events stay dropped"
        );
        assert!(
            !ShellState::accepts_event(false, false, &fatal),
            "a later tick's fatal is dead-engine noise"
        );
    }

    #[test]
    fn the_status_line_uses_the_card_inner_width() {
        // §9.5 的错误句很长：状态文字必须铺到卡片内边距（472 DIP，而不是原来的 300），
        // 并靠 DT_END_ELLIPSIS 收尾。
        assert_eq!(STATUS_TEXT.x, CARD_LEFT + 16);
        assert_eq!(STATUS_TEXT.x + STATUS_TEXT.width, CARD_RIGHT);
    }

    fn waiting_model() -> Model {
        let mut model = Model::new("482193776".to_owned());
        model.on_agent_event(EngineEvent::Ready {
            id: "482193776".to_owned(),
            password: "73912054".to_owned(),
        });
        model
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

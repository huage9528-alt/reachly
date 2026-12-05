//! 设置窗口（M6 spec §9.8）：模态小窗口，编辑信令/中继地址、画质、被控屏幕与自启动。
//!
//! # 结构
//!
//! [`SettingsForm`] 是纯数据 + 校验，不碰 Win32，因此「读配置 → 编辑 → 校验 → 生成新配置」这条
//! 路径可以完整单测；本模块其余部分只负责把表单填进原生控件、把控件读回表单。
//!
//! # 模态循环
//!
//! [`show`] 先 `EnableWindow(parent, false)`，再创建自己的窗口并跑自己的 `GetMessageW` /
//! `IsDialogMessageW` 循环（`Tab`、回车、`Esc` 都由系统对话框管理器处理）。`WM_CLOSE`、取消、
//! `Esc` 返回 `None`；保存成功返回 `Some(new)`。父窗口的重新启用放在 [`ParentGuard`] 的 `Drop`
//! 里，创建失败、消息循环出错、父窗口在模态期间被销毁等任何早退路径都会恢复它。
//!
//! 循环里收到 `WM_QUIT`（例如父窗口在模态期间被销毁）会重新投递给外层外壳循环，不吞掉进程退出。
//! 关闭动作只设置 [`DialogState::finished`] 与结果，真正 `DestroyWindow` 放在当前消息处理返回之后，
//! 避免在 `IsDialogMessageW` 的同步 `SendMessage` 里销毁对话框。
//!
//! # 保存顺序
//!
//! 先 [`SettingsForm::build`]（内部复用 `Config::validate`），再 `Config::save`，最后写
//! `HKCU\...\Run`。校验或写盘失败只弹 `MessageBoxW` 并保持窗口打开；自启失败只警告，仍关闭窗口
//! （配置已经落盘，用户下次启动能拿到）。保存**不重启任何引擎**：外壳收到 `Some` 只更新内存配置。
//!
//! # GDI
//!
//! 两个字体由 [`Fonts`] 创建、`Drop` 删除；背景画刷由 [`DialogState`] 的 `Drop` 删除。每次
//! `WM_PAINT` 只 `FillRect` + `DrawTextW`，不额外申请句柄。

use std::ffi::c_void;
use std::fmt;

use reachly_agent::app::random_one_time_password;
use reachly_agent::password::{DpapiPasswordStore, PasswordStore};
use reachly_capture_win::display::enumerate_displays;
use tracing::debug;
use windows::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DT_LEFT, DT_SINGLELINE, DT_TOP, DrawTextW, EndPaint, FillRect,
    HBRUSH, HDC, HFONT, HGDIOBJ, PAINTSTRUCT, SelectObject, SetBkColor, SetBkMode, SetTextColor,
    TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{BST_CHECKED, BST_UNCHECKED};
use windows::Win32::UI::HiDpi::AdjustWindowRectExForDpi;
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetActiveWindow, SetFocus};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BM_SETCHECK, BN_CLICKED, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_PUSHBUTTON,
    CB_ADDSTRING, CB_GETCURSEL, CB_SETCURSEL, CBS_DROPDOWNLIST, CREATESTRUCTW, CreateWindowExW,
    DefWindowProcW, DestroyWindow, DispatchMessageW, ES_AUTOHSCROLL, GWLP_USERDATA, GetClientRect,
    GetMessageW, GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW, HCURSOR,
    HICON, HMENU, IDC_ARROW, IsChild, IsDialogMessageW, IsWindow, LoadCursorW, MB_ICONWARNING, MSG,
    MessageBoxW, PostQuitMessage, RegisterClassW, SW_SHOW, SW_SHOWNORMAL, SendMessageW,
    SetWindowLongPtrW, SetWindowTextW, ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_CLOSE, WM_COMMAND, WM_CREATE, WM_CTLCOLORBTN, WM_DESTROY, WM_ERASEBKGND, WM_NCDESTROY,
    WM_PAINT, WM_SETFONT, WNDCLASS_STYLES, WNDCLASSW, WS_BORDER, WS_CAPTION, WS_CHILD,
    WS_CLIPCHILDREN, WS_EX_CONTROLPARENT, WS_POPUP, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::config::{Config, ConfigError, Quality, data_dir, logs_dir};
use crate::shell::{CANVAS, MUTED, create_font, delete_object, scale};
use crate::startup;

// ---- 窗口、控件与消息 ----

/// 设置窗口的类名；单例不需要它，只用 `FindWindow`/窗口标题区分窗口。
const CLASS_NAME: PCWSTR = w!("ReachlySettingsWindow");

/// 人类可读的类名，只用于错误文案。
const CLASS_NAME_STR: &str = "ReachlySettingsWindow";

/// 标题栏文字。
const WINDOW_TITLE: &str = "设置";

/// 保存按钮的 ID：Win32 `IDOK`。`IsDialogMessageW` 在按回车时按默认按钮的 ID 发 `WM_COMMAND`，
/// `Esc` 则发 [`ID_CANCEL`]，所以这两个值不能换成自定义数字。
const ID_SAVE: i32 = 1;

/// 取消按钮的 ID：Win32 `IDCANCEL`。
const ID_CANCEL: i32 = 2;

/// 「打开日志目录」是普通按钮，用自定义 ID。
const ID_OPEN_LOGS: i32 = 2001;

const ID_SIGNALING: i32 = 2101;
const ID_TURN: i32 = 2102;
const ID_QUALITY: i32 = 2103;
const ID_DISPLAY: i32 = 2104;
const ID_AUTOSTART: i32 = 2105;
const ID_SCREEN_OFF: i32 = 2106;
const ID_FIXED_PASSWORD_CHECK: i32 = 2107;
const ID_FIXED_PASSWORD_EDIT: i32 = 2108;
const ID_GENERATE_PASSWORD: i32 = 2109;

// ---- 布局（DIP；客户区 420 × 500） ----

const CLIENT_WIDTH: i32 = 420;
const CLIENT_HEIGHT: i32 = 500;
const MARGIN: i32 = 16;
const FIELD_WIDTH: i32 = CLIENT_WIDTH - 2 * MARGIN;
const LABEL_HEIGHT: i32 = 16;
const FIELD_HEIGHT: i32 = 24;

/// 下拉框高度包含展开列表：`CBS_DROPDOWNLIST` 的窗口矩形必须比一行高，列表才有空间显示。
const COMBO_HEIGHT: i32 = 64;

const BUTTON_WIDTH: i32 = 72;
const OPEN_LOGS_WIDTH: i32 = 112;
const BUTTON_HEIGHT: i32 = 30;

const LABEL_SIGNALING: &str = "服务器地址";
const LABEL_TURN: &str = "中继服务器";
const LABEL_QUALITY: &str = "画质";
const LABEL_DISPLAY: &str = "被控屏幕";
const LABEL_AUTOSTART: &str = "登录时自动启动";
const LABEL_SCREEN_OFF: &str = "被控时关闭屏幕";
const LABEL_FIXED_PASSWORD: &str = "使用固定密码";
const LABEL_GENERATE: &str = "生成一个";
const NOTE_FIXED_PASSWORD: &str = "固定密码更省事，但安全性低于每次随机的临时密码";

const SIGNALING_LABEL: Dip = Dip {
    x: MARGIN,
    y: 16,
    width: FIELD_WIDTH,
    height: LABEL_HEIGHT,
};

const SIGNALING_EDIT: Dip = Dip {
    x: MARGIN,
    y: 36,
    width: FIELD_WIDTH,
    height: FIELD_HEIGHT,
};

const TURN_LABEL: Dip = Dip {
    x: MARGIN,
    y: 68,
    width: FIELD_WIDTH,
    height: LABEL_HEIGHT,
};

const TURN_EDIT: Dip = Dip {
    x: MARGIN,
    y: 88,
    width: FIELD_WIDTH,
    height: FIELD_HEIGHT,
};

const QUALITY_LABEL: Dip = Dip {
    x: MARGIN,
    y: 120,
    width: FIELD_WIDTH,
    height: LABEL_HEIGHT,
};

const QUALITY_COMBO: Dip = Dip {
    x: MARGIN,
    y: 140,
    width: FIELD_WIDTH,
    height: COMBO_HEIGHT,
};

const DISPLAY_LABEL: Dip = Dip {
    x: MARGIN,
    y: 212,
    width: FIELD_WIDTH,
    height: LABEL_HEIGHT,
};

const DISPLAY_COMBO: Dip = Dip {
    x: MARGIN,
    y: 232,
    width: FIELD_WIDTH,
    height: COMBO_HEIGHT,
};

const AUTOSTART_CHECKBOX: Dip = Dip {
    x: MARGIN,
    y: 304,
    width: FIELD_WIDTH,
    height: 24,
};

const SCREEN_OFF_CHECKBOX: Dip = Dip {
    x: MARGIN,
    y: 332,
    width: FIELD_WIDTH,
    height: 24,
};

const FIXED_PASSWORD_CHECKBOX: Dip = Dip {
    x: MARGIN,
    y: 360,
    width: 136,
    height: 24,
};

const FIXED_PASSWORD_EDIT: Dip = Dip {
    x: MARGIN + 140,
    y: 360,
    width: 152,
    height: 24,
};

const GENERATE_PASSWORD: Dip = Dip {
    x: MARGIN + 300,
    y: 360,
    width: 88,
    height: 24,
};

const FIXED_PASSWORD_NOTE: Dip = Dip {
    x: MARGIN,
    y: 392,
    width: FIELD_WIDTH,
    height: 16,
};

const OPEN_LOGS_BUTTON: Dip = Dip {
    x: MARGIN,
    y: 456,
    width: OPEN_LOGS_WIDTH,
    height: BUTTON_HEIGHT,
};

const CANCEL_BUTTON: Dip = Dip {
    x: MARGIN + FIELD_WIDTH - 2 * BUTTON_WIDTH - 8,
    y: 456,
    width: BUTTON_WIDTH,
    height: BUTTON_HEIGHT,
};

const SAVE_BUTTON: Dip = Dip {
    x: MARGIN + FIELD_WIDTH - BUTTON_WIDTH,
    y: 456,
    width: BUTTON_WIDTH,
    height: BUTTON_HEIGHT,
};

/// 一个 DIP 矩形；创建控件与绘制文字时统一换算成物理像素。
#[derive(Clone, Copy)]
struct Dip {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

/// 界面字体：标签 12 DIP，控件正文 14 DIP，都用 Segoe UI Regular（spec §9.2）。
const UI_FACE: PCWSTR = w!("Segoe UI");
const WEIGHT_REGULAR: i32 = 400;
const FONT_LABEL: i32 = 12;
const FONT_BODY: i32 = 14;

/// 画质下拉的显示顺序：流畅 / 均衡 / 清晰（spec §9.8），索引即 `Config::quality`。
const QUALITY_CHOICES: [Quality; 3] = [Quality::Smooth, Quality::Balanced, Quality::Sharp];

/// 显示器枚举失败时的唯一选项。
const FALLBACK_DISPLAY_LABEL: &str = "显示器 1";

// ---- 纯表单模型 ----

/// 设置表单的校验失败。
///
/// 文案逐字取自 spec §9.8 的「校验失败时」列（服务器地址/中继服务器/被控屏幕），并且不包含
/// 任何 INI 键名或英文错误文本——`ConfigError` 的英文 `Display` 只留给日志。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsError {
    /// 服务器地址不是 `ws://` / `wss://` 开头。
    Signaling,
    /// 中继服务器不是逗号分隔的 `turn:` URL 列表。
    Turn,
    /// 选中的屏幕已经不在当前枚举结果里。
    Display,
    /// 勾选了固定密码，但输入不是 8 位数字。
    Password,
    /// `Config::validate` 报了本表单不可能产生的键（防御性兜底，正常不可达）。
    Other,
}

impl SettingsError {
    /// 界面上显示的一句话；说明哪里不对、要怎么改。
    pub fn message(self) -> &'static str {
        match self {
            Self::Signaling => "服务器地址要以 wss:// 或 ws:// 开头",
            Self::Turn => "中继服务器每项以 turn: 开头，多个用逗号分隔",
            Self::Display => "这台电脑找不到这块屏幕",
            Self::Password => "固定密码需要 8 位数字",
            Self::Other => "有一项设置无效，请检查后重试",
        }
    }
}

impl fmt::Display for SettingsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for SettingsError {}

/// 设置窗口的表单值；没有 Win32、没有 IO，保存时一次性转成 [`Config`] 并校验。
///
/// `display` 是下拉框索引（0-based），与 `Config::display` / 引擎的 `--display` 一致。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsForm {
    signaling: String,
    turn: String,
    quality: Quality,
    display: usize,
    screen_off: bool,
    fixed_password: bool,
    fixed_password_value: String,
    autostart: bool,
}

impl SettingsForm {
    /// 从当前配置与已保存的固定密码填表。
    pub fn new(config: &Config, current_password: Option<&str>) -> Self {
        Self {
            signaling: config.signaling.clone(),
            turn: config.turn.clone(),
            quality: config.quality,
            display: config.display,
            screen_off: config.screen_off,
            fixed_password: config.fixed_password,
            fixed_password_value: current_password.unwrap_or_default().to_owned(),
            autostart: config.autostart,
        }
    }

    /// 当前表单里的信令地址。
    pub fn signaling(&self) -> &str {
        &self.signaling
    }

    /// 当前表单里的中继地址（可为空）。
    pub fn turn(&self) -> &str {
        &self.turn
    }

    /// 当前选中的画质档。
    pub fn quality(&self) -> Quality {
        self.quality
    }

    /// 当前选中的屏幕索引。
    pub fn display(&self) -> usize {
        self.display
    }

    /// 当前是否勾选「登录时自动启动」。
    pub fn autostart(&self) -> bool {
        self.autostart
    }

    /// 当前是否勾选「被控时关闭屏幕」。
    pub fn screen_off(&self) -> bool {
        self.screen_off
    }

    /// 当前是否勾选「使用固定密码」。
    pub fn fixed_password(&self) -> bool {
        self.fixed_password
    }

    /// 固定密码输入框的文本。
    pub fn fixed_password_value(&self) -> &str {
        &self.fixed_password_value
    }

    /// 服务器地址输入框的文本。
    pub fn set_signaling(&mut self, value: impl Into<String>) {
        self.signaling = value.into();
    }

    /// 中继服务器输入框的文本；空串表示纯直连。
    pub fn set_turn(&mut self, value: impl Into<String>) {
        self.turn = value.into();
    }

    /// 画质下拉的新值。
    pub fn set_quality(&mut self, quality: Quality) {
        self.quality = quality;
    }

    /// 画质下拉的索引（越界时退回「均衡」）。
    pub fn set_quality_index(&mut self, index: usize) {
        self.quality = quality_at(index);
    }

    /// 被控屏幕下拉的索引。
    pub fn set_display(&mut self, index: usize) {
        self.display = index;
    }

    /// 勾选框状态。
    pub fn set_autostart(&mut self, enabled: bool) {
        self.autostart = enabled;
    }

    /// 勾选框状态。
    pub fn set_screen_off(&mut self, enabled: bool) {
        self.screen_off = enabled;
    }

    /// 勾选框状态。
    pub fn set_fixed_password(&mut self, enabled: bool) {
        self.fixed_password = enabled;
    }

    /// 固定密码输入框的新值。
    pub fn set_fixed_password_value(&mut self, value: impl Into<String>) {
        self.fixed_password_value = value.into();
    }

    /// 校验并组装配置：先复用 [`Config::validate`] 的语义，再确认选中的屏幕仍在
    /// `display_count` 个候选里。错误文案是给用户看的中文（见 [`SettingsError`]）。
    pub fn build(&self, display_count: usize) -> Result<Config, SettingsError> {
        if self.fixed_password && !reachly_agent::password::validate(&self.fixed_password_value) {
            return Err(SettingsError::Password);
        }
        let config = Config {
            signaling: self.signaling.clone(),
            turn: self.turn.clone(),
            quality: self.quality,
            display: self.display,
            screen_off: self.screen_off,
            fixed_password: self.fixed_password,
            autostart: self.autostart,
        };
        config.validate().map_err(|error| match error {
            ConfigError::Invalid {
                key: "signaling", ..
            } => SettingsError::Signaling,
            ConfigError::Invalid { key: "turn", .. } => SettingsError::Turn,
            // quality/display/autostart 是类型化字段，正常不会走到这里。
            _ => SettingsError::Other,
        })?;
        if self.display >= display_count {
            return Err(SettingsError::Display);
        }
        Ok(config)
    }
}

/// 画质在 `流畅 / 均衡 / 清晰` 里的下标；未知值退回「均衡」（默认档）。
fn quality_index(quality: Quality) -> usize {
    QUALITY_CHOICES
        .iter()
        .position(|candidate| *candidate == quality)
        .unwrap_or(1)
}

/// 下拉索引对应的画质；越界退回「均衡」。
fn quality_at(index: usize) -> Quality {
    QUALITY_CHOICES.get(index).copied().unwrap_or_default()
}

/// 屏幕下拉的一项：`显示器 1（1920×1080）`，序号从 1 开始。
fn display_label(index: usize, width: u32, height: u32) -> String {
    format!("显示器 {}（{}×{}）", index + 1, width, height)
}

// ---- 公开入口 ----

/// 打开模态设置窗口，阻塞到关闭。
///
/// 返回 `Some(new_config)` 表示用户点了「保存」且配置已经落盘；返回 `None` 表示取消、
/// `Esc`、标题栏关闭或任何早退。保存成功后**不重启引擎**：调用方只更新内存配置。
pub fn show(
    parent: HWND,
    dpi: u32,
    current: &Config,
    current_password: Option<&str>,
) -> Option<Config> {
    let dpi = dpi.max(1);
    let instance = match module_handle() {
        Ok(instance) => instance,
        Err(error) => {
            debug!(%error, "settings window: cannot query the module handle");
            return None;
        }
    };
    if let Err(error) = register_class(instance) {
        debug!(%error, "settings window: cannot register the window class");
        return None;
    }
    let (width, height) = match dialog_frame_size(dpi) {
        Ok(size) => size,
        Err(error) => {
            debug!(%error, "settings window: cannot size the window frame");
            return None;
        }
    };
    let (x, y) = match centered_over(parent, width, height) {
        Ok(position) => position,
        Err(error) => {
            debug!(%error, "settings window: cannot center the window over the parent");
            return None;
        }
    };

    let mut state = Box::new(DialogState::new(current, current_password, dpi, instance));
    let state_pointer = &raw mut *state;
    let title = HSTRING::from(WINDOW_TITLE);

    // 父窗口从创建本窗口前就是禁用的；`_guard` 的 Drop 负责重新启用，后面每条早退都受益。
    let _guard = ParentGuard::disable(parent);

    // SAFETY: 类已注册；标题是存活的 HSTRING；父窗口是本线程的主窗口（WS_POPUP 的 owner）；
    // 实例属于本进程；lpParam 是 Box<DialogState> 的裸指针，WM_CREATE 把它存进 GWLP_USERDATA，
    // Box 由本函数持有到模态循环结束，地址在窗口销毁前保持有效。
    let hwnd = match unsafe {
        CreateWindowExW(
            dialog_ex_style(),
            CLASS_NAME,
            &title,
            dialog_style(),
            x,
            y,
            width,
            height,
            Some(parent),
            None,
            Some(instance),
            Some(state_pointer.cast()),
        )
    } {
        Ok(hwnd) => hwnd,
        Err(error) => {
            let error = WindowError::win32("CreateWindowExW", error);
            debug!(%error, "settings window: creation failed");
            return None;
        }
    };

    if let Err(error) = state.create_controls() {
        debug!(%error, "settings window: control creation failed");
        destroy_if_alive(hwnd);
        return None;
    }
    state.set_control_font();

    // SAFETY: 窗口与全部控件都已创建；这里只改显示、激活与焦点状态。
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetActiveWindow(hwnd);
        let _ = SetFocus(Some(state.controls.signaling));
    }

    run_modal_loop(state)
}

// ---- 窗口状态 ----

/// 窗口过程需要的可变状态；地址由 `show` 的 `Box` 固定，销毁前一直有效。
struct DialogState {
    hwnd: HWND,
    instance: HINSTANCE,
    dpi: u32,
    fonts: Fonts,
    canvas: HBRUSH,
    form: SettingsForm,
    controls: Controls,
    /// 打开窗口时枚举到的屏幕数量；保存时用它拒绝「屏幕已经不在」的索引。
    display_count: usize,
    /// 已决定关闭（保存或取消）；模态循环在本次消息处理返回后销毁窗口。
    finished: bool,
    /// 保存成功的新配置；取消时为 `None`。
    result: Option<Config>,
}

impl DialogState {
    fn new(
        current: &Config,
        current_password: Option<&str>,
        dpi: u32,
        instance: HINSTANCE,
    ) -> Self {
        // SAFETY: CreateSolidBrush 只接受一个标量颜色，返回新建的 GDI 画刷（失败时为空句柄）。
        let canvas = unsafe { CreateSolidBrush(CANVAS) };
        Self {
            hwnd: HWND::default(),
            instance,
            dpi,
            fonts: Fonts::new(dpi),
            canvas,
            form: SettingsForm::new(current, current_password),
            controls: Controls::default(),
            display_count: 1,
            finished: false,
            result: None,
        }
    }

    /// 按视觉顺序创建控件（也是 `Tab` 的顺序），填好初始值并下发字体。
    fn create_controls(&mut self) -> Result<(), WindowError> {
        let empty = HSTRING::new();
        let signaling = HSTRING::from(self.form.signaling());
        let turn = HSTRING::from(self.form.turn());
        self.controls.signaling = create_control(
            self.hwnd,
            self.instance,
            w!("EDIT"),
            &signaling,
            edit_style(),
            scaled(SIGNALING_EDIT, self.dpi),
            ID_SIGNALING,
        )?;
        self.controls.turn = create_control(
            self.hwnd,
            self.instance,
            w!("EDIT"),
            &turn,
            edit_style(),
            scaled(TURN_EDIT, self.dpi),
            ID_TURN,
        )?;
        self.controls.quality = create_control(
            self.hwnd,
            self.instance,
            w!("COMBOBOX"),
            &empty,
            combo_style(),
            scaled(QUALITY_COMBO, self.dpi),
            ID_QUALITY,
        )?;
        self.controls.display = create_control(
            self.hwnd,
            self.instance,
            w!("COMBOBOX"),
            &empty,
            combo_style(),
            scaled(DISPLAY_COMBO, self.dpi),
            ID_DISPLAY,
        )?;
        let autostart = HSTRING::from(LABEL_AUTOSTART);
        self.controls.autostart = create_control(
            self.hwnd,
            self.instance,
            w!("BUTTON"),
            &autostart,
            checkbox_style(),
            scaled(AUTOSTART_CHECKBOX, self.dpi),
            ID_AUTOSTART,
        )?;
        let screen_off = HSTRING::from(LABEL_SCREEN_OFF);
        self.controls.screen_off = create_control(
            self.hwnd,
            self.instance,
            w!("BUTTON"),
            &screen_off,
            checkbox_style(),
            scaled(SCREEN_OFF_CHECKBOX, self.dpi),
            ID_SCREEN_OFF,
        )?;
        let fixed_check = HSTRING::from(LABEL_FIXED_PASSWORD);
        self.controls.fixed_password_check = create_control(
            self.hwnd,
            self.instance,
            w!("BUTTON"),
            &fixed_check,
            checkbox_style(),
            scaled(FIXED_PASSWORD_CHECKBOX, self.dpi),
            ID_FIXED_PASSWORD_CHECK,
        )?;
        let fixed_value = HSTRING::from(self.form.fixed_password_value());
        self.controls.fixed_password_edit = create_control(
            self.hwnd,
            self.instance,
            w!("EDIT"),
            &fixed_value,
            edit_style(),
            scaled(FIXED_PASSWORD_EDIT, self.dpi),
            ID_FIXED_PASSWORD_EDIT,
        )?;
        let generate = HSTRING::from(LABEL_GENERATE);
        self.controls.generate_password = create_control(
            self.hwnd,
            self.instance,
            w!("BUTTON"),
            &generate,
            push_button_style(),
            scaled(GENERATE_PASSWORD, self.dpi),
            ID_GENERATE_PASSWORD,
        )?;
        let open_logs = HSTRING::from("打开日志目录");
        self.controls.open_logs = create_control(
            self.hwnd,
            self.instance,
            w!("BUTTON"),
            &open_logs,
            push_button_style(),
            scaled(OPEN_LOGS_BUTTON, self.dpi),
            ID_OPEN_LOGS,
        )?;
        let cancel = HSTRING::from("取消");
        self.controls.cancel = create_control(
            self.hwnd,
            self.instance,
            w!("BUTTON"),
            &cancel,
            push_button_style(),
            scaled(CANCEL_BUTTON, self.dpi),
            ID_CANCEL,
        )?;
        let save = HSTRING::from("保存");
        self.controls.save = create_control(
            self.hwnd,
            self.instance,
            w!("BUTTON"),
            &save,
            default_button_style(),
            scaled(SAVE_BUTTON, self.dpi),
            ID_SAVE,
        )?;

        for quality in QUALITY_CHOICES {
            add_combo_string(self.controls.quality, quality.label());
        }
        select_combo_index(self.controls.quality, quality_index(self.form.quality()));
        self.populate_displays();
        set_checkbox(self.controls.autostart, self.form.autostart());
        set_checkbox(self.controls.screen_off, self.form.screen_off());
        set_checkbox(
            self.controls.fixed_password_check,
            self.form.fixed_password(),
        );
        set_enabled(
            self.controls.fixed_password_edit,
            self.form.fixed_password(),
        );
        set_enabled(self.controls.generate_password, self.form.fixed_password());
        Ok(())
    }

    /// 填被控屏幕下拉：优先枚举真实显示器，枚举失败或为空时只放「显示器 1」。
    fn populate_displays(&mut self) {
        let combo = self.controls.display;
        match enumerate_displays() {
            Ok(displays) if !displays.is_empty() => {
                for (index, display) in displays.iter().enumerate() {
                    add_combo_string(combo, &display_label(index, display.width, display.height));
                }
                self.display_count = displays.len();
                let selected = self.form.display().min(displays.len().saturating_sub(1));
                self.form.set_display(selected);
                select_combo_index(combo, selected);
            }
            Ok(_) => {
                debug!(
                    "settings window: display enumeration returned no monitors; offering one display"
                );
                self.offer_single_display(combo);
            }
            Err(error) => {
                debug!(%error, "settings window: display enumeration failed; offering one display");
                self.offer_single_display(combo);
            }
        }
    }

    /// 枚举不可用时的兜底：一个「显示器 1」，索引 0。
    fn offer_single_display(&mut self, combo: HWND) {
        add_combo_string(combo, FALLBACK_DISPLAY_LABEL);
        self.display_count = 1;
        self.form.set_display(0);
        select_combo_index(combo, 0);
    }

    /// 把控件里的当前值读回表单。只读控件、不弹模态框，不会在窗口过程重入时留下借用。
    fn read_form(&mut self) {
        self.form.set_signaling(read_text(self.controls.signaling));
        self.form.set_turn(read_text(self.controls.turn));
        self.form
            .set_quality_index(combo_index(self.controls.quality));
        self.form.set_display(combo_index(self.controls.display));
        self.form
            .set_autostart(checkbox_checked(self.controls.autostart));
        self.form
            .set_screen_off(checkbox_checked(self.controls.screen_off));
        self.form
            .set_fixed_password(checkbox_checked(self.controls.fixed_password_check));
        self.form
            .set_fixed_password_value(read_text(self.controls.fixed_password_edit));
    }

    /// 正文字体交给全部原生控件（`WM_SETFONT` 的 `lParam=1` 让控件立即重绘）。
    fn set_control_font(&self) {
        for control in [
            self.controls.signaling,
            self.controls.turn,
            self.controls.quality,
            self.controls.display,
            self.controls.autostart,
            self.controls.screen_off,
            self.controls.fixed_password_check,
            self.controls.fixed_password_edit,
            self.controls.generate_password,
            self.controls.open_logs,
            self.controls.cancel,
            self.controls.save,
        ] {
            if control.0.is_null() {
                continue;
            }
            // SAFETY: control 是本线程创建的子控件，字体由 DialogState 持有；SendMessageW 同步
            // 交给控件的窗口过程处理，不需要额外生命周期。
            unsafe {
                SendMessageW(
                    control,
                    WM_SETFONT,
                    Some(WPARAM(self.fonts.body.0 as usize)),
                    Some(LPARAM(1)),
                );
            }
        }
    }
}

impl Drop for DialogState {
    fn drop(&mut self) {
        delete_object(self.canvas.0);
    }
}

/// 原生控件句柄；全为空表示还没创建。
#[derive(Default, Clone, Copy)]
struct Controls {
    signaling: HWND,
    turn: HWND,
    quality: HWND,
    display: HWND,
    autostart: HWND,
    screen_off: HWND,
    fixed_password_check: HWND,
    fixed_password_edit: HWND,
    generate_password: HWND,
    open_logs: HWND,
    cancel: HWND,
    save: HWND,
}

/// 标签与控件正文两种字体；`Drop` 删除句柄。
#[derive(Default)]
struct Fonts {
    label: HFONT,
    body: HFONT,
}

impl Fonts {
    fn new(dpi: u32) -> Self {
        Self {
            label: create_font(FONT_LABEL, WEIGHT_REGULAR, UI_FACE, dpi),
            body: create_font(FONT_BODY, WEIGHT_REGULAR, UI_FACE, dpi),
        }
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        delete_object(self.label.0);
        delete_object(self.body.0);
    }
}

/// 模态期间禁用父窗口的守卫：Drop 时重新启用并激活父窗口，早退/失败都不会把主窗口锁死。
struct ParentGuard {
    parent: HWND,
}

impl ParentGuard {
    fn disable(parent: HWND) -> Self {
        // SAFETY: EnableWindow 只改窗口的启用状态；句柄是本线程的主窗口。
        unsafe {
            let _ = EnableWindow(parent, false);
        }
        Self { parent }
    }
}

impl Drop for ParentGuard {
    fn drop(&mut self) {
        // SAFETY: 重新启用是幂等的；父窗口若已销毁，EnableWindow 返回 FALSE 而不是访问悬垂内存。
        unsafe {
            let _ = EnableWindow(self.parent, true);
        }
        // SAFETY: 同线程窗口的激活切换；父窗口失效时同样只返回错误。
        unsafe {
            let _ = SetActiveWindow(self.parent);
        }
    }
}

// ---- 保存与关闭 ----

/// 「保存」：读控件 → 校验 → 写盘 → 写自启 → 标记关闭。任何一步失败都在这里弹框并保持打开。
fn handle_save(hwnd: HWND) {
    // 第一段只读控件并做纯校验；不弹模态框，所以拿着的 &mut 不会与窗口过程重入重叠。
    let outcome = {
        // SAFETY: user data 在 WM_CREATE 写入，窗口销毁前一直有效；本线程独占访问。
        match unsafe { state_pointer(hwnd).as_mut() } {
            Some(state) => {
                state.read_form();
                state.form.build(state.display_count)
            }
            None => return,
        }
    };

    let config = match outcome {
        Ok(config) => config,
        Err(error) => {
            // `SettingsError` 的 Display 是给用户看的中文；英文键名不会出现在这里。
            message_box(hwnd, "配置有误", error.message());
            return;
        }
    };

    let fixed_password_value = unsafe { state_pointer(hwnd).as_ref() }
        .map(|state| state.form.fixed_password_value().to_owned())
        .unwrap_or_default();
    let password_path = data_dir().join("password.key");
    if config.fixed_password {
        if let Err(error) = DpapiPasswordStore::new(&password_path).save(&fixed_password_value) {
            // 密码文件写不进去时不要落 config：否则下次启动会被当成「配置有固定密码但文件缺失」
            // 的致命错误，而且用户以为已经保存成功。
            debug!(%error, "settings window: could not save the fixed password");
            message_box(hwnd, "无法保存固定密码", "无法保存固定密码，请稍后重试。");
            return;
        }
    }

    let config_path = data_dir().join("config.ini");
    if let Err(error) = config.save(&config_path) {
        // 底层 io::Error 只进日志；界面只给中文、可操作的说明。
        debug!(
            %error,
            path = %config_path.display(),
            "settings window: could not write the config file"
        );
        message_box(hwnd, "保存失败", "保存失败：无法写入配置文件。");
        return;
    }

    if !config.fixed_password {
        // config 已经是 false，文件删不掉也不会再被使用；失败只记日志。
        if let Err(error) = DpapiPasswordStore::new(&password_path).delete() {
            debug!(%error, "settings window: could not delete the fixed password file");
        }
    }

    if let Err(error) = startup::apply(config.autostart) {
        // 配置已经落盘；自启失败只警告，不能让它看起来像「设置没保存」。
        // 注册表/current_exe 的英文细节只进日志。
        debug!(%error, "settings window: could not update the autostart Run value");
        message_box(
            hwnd,
            "无法设置自动启动",
            "无法设置登录时自动启动，请稍后重试。",
        );
    }

    mark_closed(hwnd, Some(config));
}

/// 固定密码复选框切换时启用/禁用输入框与「生成一个」。
fn sync_password_controls(hwnd: HWND) {
    // SAFETY: user data 在 WM_CREATE 写入；窗口销毁前一直有效。
    if let Some(state) = unsafe { state_pointer(hwnd).as_ref() } {
        let enabled = checkbox_checked(state.controls.fixed_password_check);
        set_enabled(state.controls.fixed_password_edit, enabled);
        set_enabled(state.controls.generate_password, enabled);
    }
}

/// 「生成一个」：生成 8 位数字填进输入框并勾选固定密码。
fn generate_fixed_password(hwnd: HWND) {
    let password = match random_one_time_password() {
        Ok(password) => password,
        Err(error) => {
            debug!(%error, "settings window: could not generate a fixed password");
            message_box(hwnd, "无法生成密码", "无法生成固定密码，请重试。");
            return;
        }
    };
    // SAFETY: user data 在 WM_CREATE 写入；窗口销毁前一直有效。
    if let Some(state) = unsafe { state_pointer(hwnd).as_mut() } {
        state.form.set_fixed_password_value(&password);
        state.form.set_fixed_password(true);
        set_text(state.controls.fixed_password_edit, &password);
        set_checkbox(state.controls.fixed_password_check, true);
    }
    sync_password_controls(hwnd);
}

/// 请求关闭对话框：只记结果与标志，真正销毁由模态循环在本次消息处理返回后做。
///
/// 这样 `IsDialogMessageW` 因回车/`Esc` 同步发送的 `WM_COMMAND` 里不会销毁窗口。
fn mark_closed(hwnd: HWND, result: Option<Config>) {
    // SAFETY: user data 在 WM_CREATE 写入，窗口销毁前一直有效；本线程独占访问。
    if let Some(state) = unsafe { state_pointer(hwnd).as_mut() } {
        state.result = result;
        state.finished = true;
    }
}

/// 打开 `%LOCALAPPDATA%\Reachly\logs`：先建目录，再用资源管理器打开它。
///
/// 只把目录路径交给 `ShellExecuteW` 的 `open` 动词，不经过 `explorer.exe` 的命令行：
/// 路径里的空格不再需要引号，也不会被 cmd/explorer 的参数解析拆开。
fn open_logs_directory(owner: HWND) {
    let logs = logs_dir();
    if let Err(error) = std::fs::create_dir_all(&logs) {
        debug!(
            %error,
            path = %logs.display(),
            "settings window: could not create the logs directory"
        );
        message_box(
            owner,
            "无法打开日志目录",
            "无法创建日志文件夹，请检查权限后重试。",
        );
        return;
    }
    let operation = HSTRING::from("open");
    let path = HSTRING::from(logs.as_path());
    // SAFETY: owner 是本对话框；operation/path 在同步调用期间存活且以 NUL 结尾；lpFile 是目录
    // 路径（不是命令），lpParameters/lpDirectory 为 NULL；SW_SHOWNORMAL 是资源管理器默认显示。
    let result =
        unsafe { ShellExecuteW(Some(owner), &operation, &path, None, None, SW_SHOWNORMAL) };
    // ShellExecuteW 的返回值大于 32 才表示成功（旧 API 的约定）。
    if result.0 as isize <= 32 {
        debug!(
            code = result.0 as isize,
            "settings window: ShellExecuteW could not open the logs directory"
        );
        message_box(
            owner,
            "无法打开日志目录",
            "无法打开日志文件夹，请稍后重试。",
        );
    }
}

/// 模态提示框；`owner` 用对话框而不是被禁用的主窗口，否则提示框自己也可能不可交互。
fn message_box(owner: HWND, caption: &str, text: &str) {
    let caption = HSTRING::from(caption);
    let text = HSTRING::from(text);
    // SAFETY: owner 是本线程窗口；两个 HSTRING 在同步调用期间存活；MB_ICONWARNING 只选图标。
    unsafe {
        MessageBoxW(Some(owner), &text, &caption, MB_ICONWARNING);
    }
}

// ---- 模态循环 ----

/// 跑到窗口销毁为止；返回保存的新配置（取消为 `None`）。
///
/// 循环拥有 `Box<DialogState>` 的所有权而不是 `&mut`：窗口过程会在 `DispatchMessageW` 里重入并
/// 重新取回同一块状态，长借用在 Rust 的别名规则下不成立。
fn run_modal_loop(mut state: Box<DialogState>) -> Option<Config> {
    let mut message = MSG::default();
    loop {
        // SAFETY: GetMessageW 填充 message；空窗口过滤器接收本线程的全部消息。
        let result = unsafe { GetMessageW(&mut message, None, 0, 0) };
        match result.0 {
            0 => {
                // 父窗口在模态期间被销毁会投递 WM_QUIT；交还外层外壳循环，别吞掉进程退出。
                // SAFETY: PostQuitMessage 只向本线程投递 WM_QUIT，参数是 GetMessageW 的退出码。
                unsafe {
                    PostQuitMessage(message.wParam.0 as i32);
                }
                break;
            }
            -1 => {
                debug!(
                    "settings window: GetMessageW failed with {}",
                    std::io::Error::last_os_error()
                );
                break;
            }
            _ => {}
        }

        // SAFETY: IsChild 只读句柄；对非子窗口返回 false。
        let belongs =
            message.hwnd == state.hwnd || unsafe { IsChild(state.hwnd, message.hwnd) }.as_bool();
        // SAFETY: message 由 GetMessageW 填充；IsDialogMessageW 只读它并可能改写成焦点移动或
        // WM_COMMAND，由本窗口过程同步处理。
        let consumed = belongs && unsafe { IsDialogMessageW(state.hwnd, &message) }.as_bool();
        if consumed {
            if state.finished {
                break;
            }
            continue;
        }
        // SAFETY: message 是刚取出的一条消息，只翻译并分派一次。
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        if state.finished {
            break;
        }
    }

    destroy_if_alive(state.hwnd);
    state.result.take()
}

/// 销毁仍在的窗口；失败时至少清空 user data，保证窗口过程不会解引用即将释放的状态。
fn destroy_if_alive(hwnd: HWND) {
    // SAFETY: IsWindow/DestroyWindow/SetWindowLongPtrW 都只操作本线程窗口；DestroyWindow 同步
    // 发送 WM_DESTROY/WM_NCDESTROY。
    unsafe {
        if IsWindow(Some(hwnd)).as_bool() && DestroyWindow(hwnd).is_err() {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        }
    }
}

// ---- 控件小工具 ----

/// 创建一个原生子控件；矩形已经是物理像素。
fn create_control(
    parent: HWND,
    instance: HINSTANCE,
    class: PCWSTR,
    text: &HSTRING,
    style: WINDOW_STYLE,
    rect: RECT,
    id: i32,
) -> Result<HWND, WindowError> {
    // SAFETY: parent 是本线程的对话框；class 是系统控件类名，text 是存活的 HSTRING；菜单句柄按
    // Win32 约定携带控件 ID；实例属于本进程；lpParam 为空。
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            text,
            style,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            Some(parent),
            Some(HMENU(id as *mut c_void)),
            Some(instance),
            None,
        )
    }
    .map_err(|error| WindowError::win32("CreateWindowExW(control)", error))
}

fn edit_style() -> WINDOW_STYLE {
    WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL.unsigned_abs())
}

fn combo_style() -> WINDOW_STYLE {
    WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST.unsigned_abs())
}

fn checkbox_style() -> WINDOW_STYLE {
    WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX.unsigned_abs())
}

fn push_button_style() -> WINDOW_STYLE {
    WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON.unsigned_abs())
}

fn default_button_style() -> WINDOW_STYLE {
    WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON.unsigned_abs())
}

/// 读单行控件的文本；控件不存在或长度为 0 时返回空串。
fn read_text(control: HWND) -> String {
    // SAFETY: GetWindowTextLengthW 只读控件文本长度。
    let length = unsafe { GetWindowTextLengthW(control) };
    let capacity = usize::try_from(length).unwrap_or(0).saturating_add(1);
    let mut buffer = vec![0u16; capacity];
    // SAFETY: buffer 有 capacity 个 u16；GetWindowTextW 最多写入 capacity-1 个字符并补 NUL。
    let copied = unsafe { GetWindowTextW(control, &mut buffer) };
    let copied = usize::try_from(copied).unwrap_or(0).min(buffer.len());
    String::from_utf16_lossy(&buffer[..copied])
}

/// 下拉框当前索引；`CB_ERR`（未选中）按 0 处理。
fn combo_index(combo: HWND) -> usize {
    // SAFETY: combo 是本对话框的 COMBOBOX；CB_GETCURSEL 只读选中项。
    let index = unsafe { SendMessageW(combo, CB_GETCURSEL, None, None) }.0;
    usize::try_from(index).unwrap_or(0)
}

fn select_combo_index(combo: HWND, index: usize) {
    // SAFETY: combo 是本对话框的 COMBOBOX；索引是标量。
    unsafe {
        SendMessageW(combo, CB_SETCURSEL, Some(WPARAM(index)), None);
    }
}

fn add_combo_string(combo: HWND, text: &str) {
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    // SAFETY: combo 是本对话框的 COMBOBOX；wide 在同步的 SendMessageW 期间存活且以 NUL 结尾。
    unsafe {
        SendMessageW(
            combo,
            CB_ADDSTRING,
            None,
            Some(LPARAM(wide.as_ptr() as isize)),
        );
    }
}

fn checkbox_checked(checkbox: HWND) -> bool {
    // SAFETY: checkbox 是本对话框的 CHECKBOX；BM_GETCHECK 只读勾选状态。
    let state = unsafe { SendMessageW(checkbox, BM_GETCHECK, None, None) };
    state.0 as u32 == BST_CHECKED.0
}

fn set_checkbox(checkbox: HWND, checked: bool) {
    let state = if checked {
        BST_CHECKED.0
    } else {
        BST_UNCHECKED.0
    };
    // SAFETY: checkbox 是本对话框的 CHECKBOX；值来自 UI_Controls 的勾选状态常量。
    unsafe {
        SendMessageW(checkbox, BM_SETCHECK, Some(WPARAM(state as usize)), None);
    }
}

/// 启用/禁用控件；`EnableWindow` 幂等。
fn set_enabled(control: HWND, enabled: bool) {
    // SAFETY: control 是本对话框的控件；EnableWindow 只改它的启用标志。
    unsafe {
        let _ = EnableWindow(control, enabled);
    }
}

/// 改控件文本（固定密码的「生成一个」用）。
fn set_text(control: HWND, text: &str) {
    let text = HSTRING::from(text);
    // SAFETY: control 是本对话框的 EDIT；HSTRING 在同步调用期间存活。
    unsafe {
        let _ = SetWindowTextW(control, &text);
    }
}

// ---- 窗口类、尺寸与绘制 ----

/// 窗口样式；`frame_size` 与真正创建的窗口共用这一份列表，避免外框尺寸算错。
fn dialog_style() -> WINDOW_STYLE {
    // `WS_CLIPCHILDREN`：WM_PAINT 只画标签区，不会盖到原生控件上。
    WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN
}

fn dialog_ex_style() -> WINDOW_EX_STYLE {
    // `WS_EX_CONTROLPARENT` 让 IsDialogMessageW 把子控件纳入 Tab 顺序。
    WS_EX_CONTROLPARENT
}

/// 外框尺寸：客户区固定 420×380 DIP，标题栏/边框由 `AdjustWindowRectExForDpi` 补齐。
fn dialog_frame_size(dpi: u32) -> Result<(i32, i32), WindowError> {
    let mut frame = RECT {
        left: 0,
        top: 0,
        right: scale(CLIENT_WIDTH, dpi),
        bottom: scale(CLIENT_HEIGHT, dpi),
    };
    // SAFETY: frame 是存活的 RECT；样式与真正创建的窗口完全一致。
    unsafe { AdjustWindowRectExForDpi(&mut frame, dialog_style(), false, dialog_ex_style(), dpi) }
        .map_err(|error| WindowError::win32("AdjustWindowRectExForDpi", error))?;
    Ok((frame.right - frame.left, frame.bottom - frame.top))
}

/// 把窗口摆到父窗口中央；父窗口的矩形是物理像素，返回的坐标也是。
fn centered_over(parent: HWND, width: i32, height: i32) -> Result<(i32, i32), WindowError> {
    let mut parent_rect = RECT::default();
    // SAFETY: GetWindowRect 把父窗口的屏幕矩形写进 parent_rect。
    unsafe { GetWindowRect(parent, &mut parent_rect) }
        .map_err(|error| WindowError::win32("GetWindowRect", error))?;
    let x = parent_rect.left + ((parent_rect.right - parent_rect.left) - width) / 2;
    let y = parent_rect.top + ((parent_rect.bottom - parent_rect.top) - height) / 2;
    Ok((x, y))
}

fn paint(hwnd: HWND, state: &DialogState) {
    let mut paint = PAINTSTRUCT::default();
    // SAFETY: BeginPaint/EndPaint 成对调用，只针对本窗口的 WM_PAINT；paint 是正确类型的出参。
    let target = unsafe { BeginPaint(hwnd, &mut paint) };
    if !target.0.is_null() {
        let mut client = RECT::default();
        // SAFETY: GetClientRect 把客户区写进 client。
        if unsafe { GetClientRect(hwnd, &mut client) }.is_ok() {
            // SAFETY: target 是本次 WM_PAINT 的 DC；client 是栈上的 RECT；画刷由状态持有且存活。
            unsafe {
                FillRect(target, &client, state.canvas);
            }
            for (area, text) in [
                (SIGNALING_LABEL, LABEL_SIGNALING),
                (TURN_LABEL, LABEL_TURN),
                (QUALITY_LABEL, LABEL_QUALITY),
                (DISPLAY_LABEL, LABEL_DISPLAY),
                (FIXED_PASSWORD_NOTE, NOTE_FIXED_PASSWORD),
            ] {
                draw_label(target, state, area, text);
            }
        }
    }
    // SAFETY: 与上面的 BeginPaint 配对。
    unsafe {
        let _ = EndPaint(hwnd, &paint);
    }
}

/// 用标签字体与 muted 色在 DIP 矩形里画一行说明文字。
fn draw_label(hdc: HDC, state: &DialogState, area: Dip, text: &str) {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    let mut rect = scaled(area, state.dpi);
    // SAFETY: hdc 是本次 WM_PAINT 的 DC；字体由状态持有；wide/rect 在同步调用期间存活。
    unsafe {
        let previous = SelectObject(hdc, HGDIOBJ(state.fonts.label.0));
        let _ = SetBkMode(hdc, TRANSPARENT);
        let _ = SetTextColor(hdc, MUTED);
        let _ = DrawTextW(hdc, &mut wide, &mut rect, DT_LEFT | DT_TOP | DT_SINGLELINE);
        let _ = SelectObject(hdc, previous);
    }
}

/// DIP 矩形 → 物理像素矩形（左右/上下边分别换算，避免宽度取整出缝）。
fn scaled(area: Dip, dpi: u32) -> RECT {
    RECT {
        left: scale(area.x, dpi),
        top: scale(area.y, dpi),
        right: scale(area.x + area.width, dpi),
        bottom: scale(area.y + area.height, dpi),
    }
}

/// 本进程模块句柄（窗口类与子控件都挂在它下面）。
fn module_handle() -> Result<HINSTANCE, WindowError> {
    // SAFETY: 空模块名表示当前进程，没有任何前置条件。
    let module = unsafe { GetModuleHandleW(None) }
        .map_err(|error| WindowError::win32("GetModuleHandleW", error))?;
    Ok(HINSTANCE::from(module))
}

/// 注册设置窗口类；重复打开设置时复用已注册的类。
fn register_class(instance: HINSTANCE) -> Result<(), WindowError> {
    // SAFETY: LoadCursorW 只读静态资源 id；失败返回空光标，仍可创建窗口。
    let cursor: HCURSOR = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default();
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
    // SAFETY: class 已完整初始化且在调用期间存活；类名/光标是静态资源，wndproc 是有效函数指针。
    let atom = unsafe { RegisterClassW(&raw const class) };
    if atom == 0 {
        // SAFETY: GetLastError 只读本线程的上一次错误码。
        let error = unsafe { GetLastError() };
        if error != ERROR_CLASS_ALREADY_EXISTS {
            return Err(WindowError::new(format!(
                "RegisterClassW(\"{CLASS_NAME_STR}\") failed (Win32 error {})",
                error.0
            )));
        }
        debug!("settings window class already registered; reusing it");
    }
    Ok(())
}

/// 从 `GWLP_USERDATA` 取回 [`DialogState`]；窗口销毁后为空。
///
/// # Safety
///
/// 必须在拥有窗口的线程调用；返回指针只在窗口存活期间有效（`WM_NCDESTROY` 会清空它）。
unsafe fn state_pointer(hwnd: HWND) -> *mut DialogState {
    // SAFETY: GetWindowLongPtrW 只读窗口的 user-data 槽。
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut DialogState }
}

/// 窗口过程：设置/读控件、模态关闭与绘制；其余消息交给 `DefWindowProcW`。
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
            let pointer = create.lpCreateParams.cast::<DialogState>();
            if pointer.is_null() {
                // 没有状态就无法创建控件；让 CreateWindowExW 失败，调用方会恢复父窗口。
                return LRESULT(-1);
            }
            // SAFETY: pointer 来自 show 的 Box<DialogState>，对齐、已初始化，且由 show 持有到
            // 窗口销毁之后；本线程独占访问。
            unsafe {
                (*pointer).hwnd = hwnd;
            }
            // SAFETY: 同一个 Box 指针存进窗口的 user-data 槽，后续消息据此取回状态。
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, pointer as isize);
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
                // SAFETY: BeginPaint/EndPaint 成对，只作用于本窗口的 WM_PAINT。
                unsafe {
                    let _ = BeginPaint(hwnd, &mut paint);
                    let _ = EndPaint(hwnd, &paint);
                }
            }
            LRESULT(0)
        }
        // 背景由 WM_PAINT 一次填满，不需要系统先刷底色。
        WM_ERASEBKGND => LRESULT(1),
        // 复选框默认用系统按钮灰底；把背景刷成对话框的 canvas，避免出现一块灰色方块。
        WM_CTLCOLORBTN => {
            // SAFETY: user data 在 WM_CREATE 写入；窗口销毁前一直有效。
            if let Some(state) = unsafe { state_pointer(hwnd).as_ref() } {
                // SAFETY: wparam 是系统为本次 WM_CTLCOLORBTN 传入的 DC；SetBkColor 只改它的底色。
                let device = HDC(wparam.0 as *mut c_void);
                unsafe {
                    let _ = SetBkColor(device, CANVAS);
                }
                return LRESULT(state.canvas.0 as isize);
            }
            // SAFETY: DefWindowProcW 是未处理消息的兜底。
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
        WM_COMMAND => {
            let id = (wparam.0 & 0xFFFF) as i32;
            let notification = ((wparam.0 >> 16) & 0xFFFF) as u16;
            if notification == BN_CLICKED as u16 {
                match id {
                    ID_SAVE => handle_save(hwnd),
                    ID_CANCEL => mark_closed(hwnd, None),
                    ID_OPEN_LOGS => open_logs_directory(hwnd),
                    ID_FIXED_PASSWORD_CHECK => sync_password_controls(hwnd),
                    ID_GENERATE_PASSWORD => generate_fixed_password(hwnd),
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            mark_closed(hwnd, None);
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: user data 在 WM_CREATE 写入；窗口销毁前一直有效。
            if let Some(state) = unsafe { state_pointer(hwnd).as_mut() } {
                // 窗口被外部销毁（例如 owner 关闭）也要让模态循环退出。
                state.finished = true;
            }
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

// ---- 错误 ----

/// 设置窗口创建/布局失败；`show` 只能返回 `None`，所以错误只用于日志。
#[derive(Debug, Clone, PartialEq, Eq)]
struct WindowError(String);

impl WindowError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }

    fn win32(context: &'static str, error: windows::core::Error) -> Self {
        Self(format!(
            "win32 call failed: {context} (hr={:#x})",
            error.code().0
        ))
    }
}

impl fmt::Display for WindowError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for WindowError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, Quality};

    fn sample() -> Config {
        Config {
            signaling: "ws://127.0.0.1:8080/ws".to_owned(),
            turn: "turn:relay.example.com:3479?transport=udp".to_owned(),
            quality: Quality::Sharp,
            display: 2,
            screen_off: false,
            fixed_password: false,
            autostart: true,
        }
    }

    #[test]
    fn a_form_round_trips_a_config() {
        let config = sample();
        let form = SettingsForm::new(&config, None);
        assert_eq!(form.build(3).expect("valid"), config);
    }

    #[test]
    fn an_invalid_signaling_is_rejected_with_chinese_copy() {
        let mut form = SettingsForm::new(&Config::default(), None);
        form.set_signaling("http://x");
        let error = form.build(1).expect_err("must be rejected");
        assert_eq!(error, SettingsError::Signaling);
        assert_eq!(error.to_string(), "服务器地址要以 wss:// 或 ws:// 开头");
        // 英文键名/ConfigError 的 Display 绝不能出现在用户文案里。
        assert!(!error.to_string().contains("invalid value"));
        assert!(!error.to_string().contains("signaling"));
    }

    #[test]
    fn an_invalid_turn_entry_is_rejected_with_chinese_copy() {
        let mut form = SettingsForm::new(&Config::default(), None);
        form.set_turn("stun:relay.example.com:3478");
        let error = form.build(1).expect_err("must be rejected");
        assert_eq!(error, SettingsError::Turn);
        assert_eq!(
            error.to_string(),
            "中继服务器每项以 turn: 开头，多个用逗号分隔"
        );
        assert!(!error.to_string().contains("invalid value"));
    }

    #[test]
    fn an_empty_turn_value_is_accepted() {
        let mut form = SettingsForm::new(&Config::default(), None);
        form.set_turn("");
        let config = form.build(1).expect("empty turn means direct only");
        assert_eq!(config.turn, "");
    }

    #[test]
    fn the_display_comes_from_the_combo_index() {
        let mut form = SettingsForm::new(&Config::default(), None);
        form.set_display(3);
        assert_eq!(form.build(4).expect("valid").display, 3);
    }

    #[test]
    fn an_out_of_range_display_is_rejected_in_chinese() {
        let mut form = SettingsForm::new(&Config::default(), None);
        form.set_display(3);
        let error = form.build(3).expect_err("index == count is out of range");
        assert_eq!(error, SettingsError::Display);
        assert_eq!(error.to_string(), "这台电脑找不到这块屏幕");
        // 一个候选都没有时同样拒绝。
        assert_eq!(form.build(0), Err(SettingsError::Display));
    }

    #[test]
    fn the_quality_comes_from_the_combo_index() {
        let mut form = SettingsForm::new(&Config::default(), None);
        form.set_quality_index(2);
        assert_eq!(form.build(1).expect("valid").quality, Quality::Sharp);
        form.set_quality_index(0);
        assert_eq!(form.build(1).expect("valid").quality, Quality::Smooth);
    }

    #[test]
    fn autostart_tracks_the_checkbox() {
        let mut form = SettingsForm::new(&Config::default(), None);
        assert!(!form.autostart());
        form.set_autostart(true);
        assert!(form.build(1).expect("valid").autostart);
        form.set_autostart(false);
        assert!(!form.build(1).expect("valid").autostart);
    }

    #[test]
    fn screen_off_tracks_the_checkbox() {
        let mut form = SettingsForm::new(&Config::default(), None);
        assert!(!form.screen_off());
        form.set_screen_off(true);
        assert!(form.build(1).expect("valid").screen_off);
        form.set_screen_off(false);
        assert!(!form.build(1).expect("valid").screen_off);
    }

    #[test]
    fn fixed_password_requires_eight_digits_when_enabled() {
        let mut form = SettingsForm::new(&Config::default(), None);
        form.set_fixed_password(true);
        form.set_fixed_password_value("1234567");
        assert_eq!(
            form.build(1).expect_err("short password"),
            SettingsError::Password
        );
        assert_eq!(SettingsError::Password.to_string(), "固定密码需要 8 位数字");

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
    fn the_current_fixed_password_is_prefilled() {
        let mut config = Config::default();
        config.fixed_password = true;
        let form = SettingsForm::new(&config, Some("73912054"));
        assert_eq!(form.fixed_password_value(), "73912054");
        assert!(form.fixed_password());
        assert!(form.build(1).expect("valid").fixed_password);
    }

    #[test]
    fn quality_choices_are_ordered_smooth_balanced_sharp() {
        assert_eq!(
            QUALITY_CHOICES.map(Quality::label),
            ["流畅", "均衡", "清晰"]
        );
        assert_eq!(quality_index(Quality::Balanced), 1);
        assert_eq!(quality_at(0), Quality::Smooth);
    }

    #[test]
    fn display_labels_are_one_based_with_their_size() {
        assert_eq!(display_label(0, 1920, 1080), "显示器 1（1920×1080）");
        assert_eq!(display_label(2, 1280, 720), "显示器 3（1280×720）");
    }
}

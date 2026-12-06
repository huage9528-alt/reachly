//! 控端 Raw Input 捕获：`WM_INPUT` → [`InputEvent`]。
//!
//! # 只捕获有焦点的窗口
//!
//! 注册时**刻意不带 `RIDEV_INPUTSINK`**：系统只把键鼠投递给前台窗口，窗口失去
//! 焦点后就不再产生 `WM_INPUT`。焦点判定本身仍由调用方负责——它决定是否调用
//! [`RawInputCapture::handle_wm_input`]，以及失焦时是否发 `InputEvent::ReleaseAll`
//! （spec R3）。若带 `INPUTSINK`，后台窗口也会收到用户在本机敲的键，等于把
//! 本机操作悄悄发到远端，这是不可接受的越权。
//!
//! # 相对位移如何变成坐标
//!
//! Raw Input 鼠标报文的 `lLastX`/`lLastY` 是**设备相对位移**，不是屏幕坐标；
//! 直接把增量加到上一次坐标上，误差会随丢帧累积，分辨率变化后还会漂移。
//! 因此报文到达时读一次 `GetCursorPos` + `ScreenToClient`，拿到「现在光标在
//! 客户区的哪个像素」，再用 [`client_to_normalized`] 按**实际显示视频的矩形**
//! （[`Viewport`]，即渲染器居中留黑边后的画面区域）压成 `0..=65535`。相对
//! 位移只用来判断这一包到底动没动——没动的报文（纯按键）不发多余的 Move。
//!
//! 落在黑边上的指针事件不转发：Move 没有可映射的目标；按键/滚轮若沿用上一次
//! 落在画面外（或还没收到第一帧、没有 viewport）的位置，也会被丢弃，避免点击
//! 落到受控端画面边缘。
//!
//! # 一条 `WM_INPUT` 可能产生多个事件
//!
//! 一包鼠标报文可以同时带移动、滚轮与按键。`handle_wm_input` 一次只返回一个
//! [`InputEvent`]，**每条消息只调用它一次**，其余事件必须立刻用
//! [`RawInputCapture::take_pending`] 取完：
//!
//! ```text
//! WM_INPUT => {
//!     if let Some(event) = capture.handle_wm_input(lparam, Some(viewport)) {
//!         events.push(event);
//!     }
//!     while let Some(event) = capture.take_pending() {
//!         events.push(event);
//!     }
//!     // 必须继续落到 DefWindowProcW，由系统释放 RAWINPUT 缓冲区。
//! }
//! ```
//!
//! 不要对同一条消息重复调用 `handle_wm_input`：它每次都重新解析，会重复入队。
//! **队列排空是调用方的责任**：不取会让事件排队，直到 [`MAX_PENDING_EVENTS`]
//! 后开始丢弃（[`RawInputCapture::dropped_events`] 记账），不会无界增长。
//!
//! 每条 `WM_INPUT` 处理完还必须继续落到 `DefWindowProcW`：系统在那里释放
//! RAWINPUT 缓冲区，窗口过程只返回 0 而不调用它，每包都会泄漏。
//!
//! # 未实现 / 已知边界
//!
//! - **绝对模式鼠标**（`MOUSE_MOVE_ABSOLUTE`，触摸、远程桌面等设备）：`lLastX`/
//!   `lLastY` 是 `0..=65535` 的设备坐标而不是相对位移。这类报文的移动被忽略
//!   （按键与滚轮仍然生效）；控端是带鼠标的桌面窗口，不处理该模式。
//! - **`RIM_TYPEHID`**：不注册、不解析（手柄、触摸板原始数据都不在本任务范围）。
//! - **`RIM_INPUTSINK` 报文**：只接受 `header.wParam == RIM_INPUT`（前台）的报文，
//!   其余直接丢弃，作为「不该收到」的防御。
//! - **旧式鼠标消息**（`WM_MOUSEMOVE`/`WM_XBUTTONDOWN` 等）：不使用。X1/X2 从
//!   Raw Input 的 `RI_MOUSE_BUTTON_4/5` 位得到，而不是 `WM_XBUTTONDOWN` 的
//!   `GET_XBUTTON_WPARAM` 高字——Raw Input 与旧式消息是同一份硬件数据的两种
//!   投递方式，只取一种就不会把同一次点击发两遍。
//! - **Pause/Break 的 E1 前缀**：不展开 E1 序列，`MakeCode` 原样当扫描码。
//! - **`VKey == VK__none_` 的假按键**（键盘布局切换时系统补发的 Shift 状态）：
//!   丢弃，避免受控端凭空按下 Shift。
//! - **注册的反向清理**：`register` 没有对应的 `Drop` 反注册。Raw Input 的目标
//!   窗口销毁时注册随之失效，而窗口生命周期由控端持有，捕获器不会比窗口活得久。

use std::collections::VecDeque;
use std::mem::size_of;

use reachly_protocol::input::{Button, InputEvent};
use tracing::debug;
use windows::Win32::Foundation::{GetLastError, HWND, LPARAM, POINT};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTDEVICE,
    RAWINPUTDEVICE_FLAGS, RAWINPUTHEADER, RAWKEYBOARD, RAWMOUSE, RID_INPUT, RIM_TYPEKEYBOARD,
    RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, RI_KEY_BREAK, RI_KEY_E0, RI_MOUSE_BUTTON_4_DOWN, RI_MOUSE_BUTTON_5_DOWN,
    RI_MOUSE_HWHEEL, RI_MOUSE_LEFT_BUTTON_DOWN, RI_MOUSE_MIDDLE_BUTTON_DOWN,
    RI_MOUSE_RIGHT_BUTTON_DOWN, RI_MOUSE_WHEEL, RIM_INPUT,
};

use crate::error::InputError;
use crate::geometry::{Viewport, client_to_normalized};

/// `pending` 队列的固定容量。
///
/// 正常调用（每条 `WM_INPUT` 都排空）时队列最多装一包事件，远小于此值；上限只
/// 用来保证「调用方忘了排空」时内存有界。到达上限后新事件被丢弃并计数。
pub const MAX_PENDING_EVENTS: usize = 64;

/// HID usage page 1 = Generic Desktop；鼠标与键盘是该 page 下的 usage 2 与 6。
const HID_USAGE_PAGE_GENERIC_DESKTOP: u16 = 0x01;
const HID_USAGE_MOUSE: u16 = 0x02;
const HID_USAGE_KEYBOARD: u16 = 0x06;

/// `WM_INPUT` 的 `RAWINPUTHEADER.wParam`：报文投递给前台窗口。
const RIM_INPUT_WPARAM: usize = RIM_INPUT as usize;

/// `RAWKEYBOARD.Flags` 里的扩展键位（`RI_KEY_E0`），按 `Flags` 的 `u16` 宽度取值。
const RI_KEY_E0_FLAG: u16 = RI_KEY_E0 as u16;
/// `RAWKEYBOARD.Flags` 里的抬起位（`RI_KEY_BREAK`）。
const RI_KEY_BREAK_FLAG: u16 = RI_KEY_BREAK as u16;

/// `RAWKEYBOARD.VKey` 的 `VK__none_`：没有对应虚拟键的假按键。
const VK_NONE: u16 = 0xFF;

/// `RAWMOUSE.usButtonFlags` 到协议按键的映射。
///
/// 顺序固定，保证同一包报文里的多个按键转换有确定顺序。每个 down 位的 up 位
/// 恒为 down 位左移一位（Win32 的 `RI_MOUSE_*` 约定）。
const BUTTON_FLAGS: [(u32, Button); 5] = [
    (RI_MOUSE_LEFT_BUTTON_DOWN, Button::Left),
    (RI_MOUSE_RIGHT_BUTTON_DOWN, Button::Right),
    (RI_MOUSE_MIDDLE_BUTTON_DOWN, Button::Middle),
    (RI_MOUSE_BUTTON_4_DOWN, Button::X1),
    (RI_MOUSE_BUTTON_5_DOWN, Button::X2),
];

/// down 位与 up 位的位移差。
const BUTTON_UP_SHIFT: u32 = 1;

/// 当前光标在虚拟桌面坐标系里的位置（验收诊断用）。
///
/// M3 验收要在受控端记录注入前后的光标位置，证明归一化绝对坐标确实移动了光标；这条读数不在
/// 输入热路径上（每次带移动的 `WM_INPUT` 内部已经读过同一 API），失败时返回 `None`，调用方按
/// 「不可用」记录，不改变会话行为。
pub fn cursor_position() -> Option<(i32, i32)> {
    let mut point = POINT::default();
    // SAFETY: GetCursorPos 只写调用方提供的 POINT 输出参数，不保留指针。
    if unsafe { GetCursorPos(&mut point) }.is_err() {
        debug!("GetCursorPos failed; cursor position unavailable");
        return None;
    }
    Some((point.x, point.y))
}

/// 注册了 Raw Input 的窗口捕获器。
///
/// 见[模块文档](self)：每条 `WM_INPUT` 调用一次 `handle_wm_input`，再用
/// [`take_pending`](Self::take_pending) 把同一条消息剩下的键鼠事件取完。
#[derive(Debug)]
pub struct RawInputCapture {
    /// 注册时绑定的窗口；`ScreenToClient` 需要它。
    hwnd: HWND,
    /// 已经解析、还没交给调用方的事件。容量上限见 [`MAX_PENDING_EVENTS`]。
    pending: VecDeque<InputEvent>,
    /// 因为队列满而没能入队的事件数。正常调用恒为 0。
    dropped_events: u64,
    /// 因为没有视频矩形或没有已知光标位置而被抑制的指针事件数（Move/按键/滚轮）。
    dropped_pointer: u64,
    /// 上一次成功读到的光标客户区位置；不带移动的按键/滚轮包用它判断是否在画面内。
    last_client: Option<(i32, i32)>,
    /// 「指针在画面外，丢弃按键/滚轮」只记录一次。
    outside_logged: bool,
}

impl RawInputCapture {
    /// 为 `hwnd` 注册鼠标与键盘的 Raw Input。
    ///
    /// 注册是进程级、按目标窗口生效的：同一窗口重复注册是幂等的。`hwnd` 必须
    /// 在捕获器存活期间一直有效（捕获器不持有窗口所有权）。
    pub fn register(hwnd: HWND) -> Result<Self, InputError> {
        Self::register_devices(hwnd, true)
    }

    /// 只为 `hwnd` 注册鼠标的 Raw Input。
    ///
    /// M8b 起键盘由低级钩子独占（[`crate::keyhook`]），两条路径不能同时收键：同一个键会被
    /// 转发两次。只用钩子、或钩子安装失败时都该走这里加 [`register`](Self::register) 的互斥选择。
    pub fn register_mouse(hwnd: HWND) -> Result<Self, InputError> {
        Self::register_devices(hwnd, false)
    }

    fn register_devices(hwnd: HWND, keyboard: bool) -> Result<Self, InputError> {
        let mut devices = vec![RAWINPUTDEVICE {
            usUsagePage: HID_USAGE_PAGE_GENERIC_DESKTOP,
            usUsage: HID_USAGE_MOUSE,
            // 不带 RIDEV_INPUTSINK：只在前台（有焦点）时投递，见模块文档。
            dwFlags: RAWINPUTDEVICE_FLAGS(0),
            hwndTarget: hwnd,
        }];
        if keyboard {
            devices.push(RAWINPUTDEVICE {
                usUsagePage: HID_USAGE_PAGE_GENERIC_DESKTOP,
                usUsage: HID_USAGE_KEYBOARD,
                dwFlags: RAWINPUTDEVICE_FLAGS(0),
                hwndTarget: hwnd,
            });
        }

        // SAFETY: `devices` 是一块有效可读的 RAWINPUTDEVICE，`size_of::<RAWINPUTDEVICE>()`
        // 正是 API 要求的 cbSize；RegisterRawInputDevices 只复制数组内容并记录目标窗口，
        // 不保留指针，也不写回数组。
        unsafe { RegisterRawInputDevices(&devices, size_of::<RAWINPUTDEVICE>() as u32) }.map_err(
            |error| InputError::RegisterRawInput {
                hresult: error.code().0,
            },
        )?;

        debug!(?hwnd, keyboard, "registered raw input");
        Ok(Self {
            hwnd,
            pending: VecDeque::new(),
            dropped_events: 0,
            dropped_pointer: 0,
            last_client: None,
            outside_logged: false,
        })
    }

    /// 处理一条 `WM_INPUT`：解析报文并返回其中第一条 [`InputEvent`]。
    ///
    /// `lparam` 是窗口过程收到的 `WM_INPUT` 的 `lParam`；`viewport` 是渲染器最近一帧
    /// 实际显示视频的矩形（`None` 表示第一帧呈现之前或窗口最小化：没有可映射的画面）。
    /// 没有 viewport 时只转发键盘，指针事件（Move/Button/Wheel）全部丢弃。
    ///
    /// 调用方只在外层窗口有焦点时调用它；捕获器不再检查焦点——`RIDEV_INPUTSINK`
    /// 已清空，系统本身就不会给失焦窗口投递键鼠。
    ///
    /// **每条消息只调用本方法一次**，随后用 [`take_pending`](Self::take_pending)
    /// 把同一包剩下的键鼠事件取完。重复调用会重新解析同一包并把事件重复入队。
    /// 处理完这条消息的窗口过程仍须落到 `DefWindowProcW`，由系统释放报文缓冲区。
    pub fn handle_wm_input(
        &mut self,
        lparam: LPARAM,
        viewport: Option<Viewport>,
    ) -> Option<InputEvent> {
        if let Some(raw) = self.read_packet(lparam) {
            self.enqueue_packet(&raw, viewport);
        }
        self.pending.pop_front()
    }

    /// 取出一条已经排队、还没交出的事件；不读取 `WM_INPUT`。
    ///
    /// 与 [`handle_wm_input`](Self::handle_wm_input) 配合把一包报文的事件当场取完，
    /// 排空后返回 `None`。从空队列里连续取是幂等的。
    pub fn take_pending(&mut self) -> Option<InputEvent> {
        self.pending.pop_front()
    }

    /// 因为内部队列达到 [`MAX_PENDING_EVENTS`] 而被丢弃的事件数。
    ///
    /// 只要调用方按约定排空每条 `WM_INPUT`，这里恒为 0；非 0 说明调用方漏掉了
    /// 事件，应当修调用方而不是调大队列。
    pub fn dropped_events(&self) -> u64 {
        self.dropped_events
    }

    /// 因为还不确定视频矩形或光标位置而被抑制的指针事件数。
    ///
    /// 第一帧呈现之前、窗口最小化时，或还没读到过光标位置时，Move/按键/滚轮都没有
    /// 可映射、可校验的目标；这些事件按「事件」计数（一包里的按下、抬起、滚轮各算
    /// 一条），与窗口失焦丢弃（`InputBuffer::dropped_unfocused`）的计数口径一致。
    pub fn dropped_pointer_events(&self) -> u64 {
        self.dropped_pointer
    }

    /// 取出一条 `WM_INPUT` 的原始数据。
    fn read_packet(&self, lparam: LPARAM) -> Option<RAWINPUT> {
        let mut raw = RAWINPUT::default();
        let mut size = size_of::<RAWINPUT>() as u32;

        // SAFETY: `lparam` 是本窗口 WM_INPUT 消息携带的 RAWINPUT 句柄，在消息处理
        // 期间有效；`raw` 是一块至少 `size` 字节的可写缓冲区，`size` 入参正是它的
        // 字节数；GetRawInputData 只写 `raw` 与 `size`，不保留指针。
        let copied = unsafe {
            GetRawInputData(
                HRAWINPUT(lparam.0 as *mut core::ffi::c_void),
                RID_INPUT,
                Some(std::ptr::from_mut(&mut raw).cast::<core::ffi::c_void>()),
                &mut size,
                size_of::<RAWINPUTHEADER>() as u32,
            )
        };

        if copied == u32::MAX || copied == 0 {
            // SAFETY: GetLastError 没有参数，只读取当前线程的错误码，不访问调用方内存。
            let code = unsafe { GetLastError() }.0;
            debug!(code, "GetRawInputData failed; dropping the WM_INPUT packet");
            return None;
        }
        Some(raw)
    }

    /// 把一包原始数据翻译成协议事件，追加到内部队列。
    fn enqueue_packet(&mut self, raw: &RAWINPUT, viewport: Option<Viewport>) {
        if raw.header.wParam.0 != RIM_INPUT_WPARAM {
            // INPUTSINK 报文（本程序不注册 INPUTSINK，理论上收不到）不属于前台输入。
            debug!(
                wparam = raw.header.wParam.0,
                "ignoring raw input not delivered to the foreground window"
            );
            return;
        }

        if raw.header.dwType == RIM_TYPEMOUSE.0 {
            // SAFETY: header.dwType 标明 union 的有效成员是 `mouse`；RAWMOUSE 是
            // Copy，复制出来之后不再持有 union 的借用。
            let mouse = unsafe { raw.data.mouse };
            // 第一帧呈现之前（或窗口最小化）没有画面矩形：既不能映射 Move，也不能
            // 判断按键/滚轮落在哪里，指针事件一律不转发。键盘不受影响。
            let Some(viewport) = viewport.filter(|viewport| !viewport.is_empty()) else {
                self.suppress_pointer(
                    &mouse,
                    counts_as_motion(&mouse),
                    "before the video rect is known",
                );
                return;
            };
            let cursor_client = if counts_as_motion(&mouse) {
                self.cursor_client_position()
            } else {
                None
            };
            if let Some(position) = cursor_client {
                self.last_client = Some(position);
            }
            self.enqueue_mouse(&mouse, cursor_client, Some(viewport));
        } else if raw.header.dwType == RIM_TYPEKEYBOARD.0 {
            // SAFETY: header.dwType 标明 union 的有效成员是 `keyboard`；RAWKEYBOARD
            // 是 Copy，复制出来之后不再持有 union 的借用。
            let keyboard = unsafe { raw.data.keyboard };
            if let Some(event) = keyboard_event(&keyboard) {
                self.push_pending(event);
            }
        }
        // 其他类型（HID）没有注册也不解析。
    }

    /// 读一次光标位置并换算成客户区坐标。
    ///
    /// 失败（例如桌面正在切换）时只跳过这次 Move：按键与滚轮仍然要送达。
    fn cursor_client_position(&self) -> Option<(i32, i32)> {
        let mut point = POINT::default();
        // SAFETY: GetCursorPos 只写调用方提供的 POINT 输出参数，不保留指针。
        if unsafe { GetCursorPos(&mut point) }.is_err() {
            debug!("GetCursorPos failed; skipping the mouse move");
            return None;
        }
        // SAFETY: `self.hwnd` 是 register 时由调用方传入、捕获器存活期间保持有效的
        // 窗口句柄；`point` 是有效的 POINT 输入输出参数；ScreenToClient 只读窗口
        // 位置并原地更新 `point`。
        if !unsafe { ScreenToClient(self.hwnd, &mut point) }.as_bool() {
            debug!("ScreenToClient failed; skipping the mouse move");
            return None;
        }
        Some((point.x, point.y))
    }

    /// 把一包鼠标报文翻译成事件：先移动，再滚轮，最后按键。
    ///
    /// 移动必须排在按键前面：受控端要在按下之前就收到点击位置，否则第一次点击
    /// 会落在旧光标处。`cursor_client` 为 `None` 表示这次不产生 Move（光标读取
    /// 失败或报文没有移动）。
    ///
    /// 所有指针事件都需要一个可映射的视频矩形和已知的光标位置：没有 viewport
    /// （第一帧之前、最小化）或 [`RawInputCapture::last_client`] 还是 `None` 时，整包
    /// 事件被抑制并计入 [`RawInputCapture::dropped_pointer_events`]——不能凭空把点击
    /// 送到受控端。按键/滚轮再用 `last_client` 判断是否落在 viewport（实际视频矩形）
    /// 内；黑边上的点击不属于画面。
    fn enqueue_mouse(
        &mut self,
        mouse: &RAWMOUSE,
        cursor_client: Option<(i32, i32)>,
        viewport: Option<Viewport>,
    ) {
        // No viewport (first frame not presented yet, minimized) or an empty one means there is
        // no video area to target: no pointer event can be mapped or validated.
        let Some(viewport) = viewport.filter(|viewport| !viewport.is_empty()) else {
            self.suppress_pointer(mouse, cursor_client.is_some(), "without a video rect");
            return;
        };

        // Buttons and wheel are only meaningful at a position we have actually seen. A packet
        // with motion updates `last_client` in `enqueue_packet` before calling this, so `None`
        // here means no pointer position has ever been read: a click would land wherever the
        // agent's own cursor happens to be, possibly on a black bar or the screen edge.
        let Some((px, py)) = self.last_client else {
            self.suppress_pointer(
                mouse,
                cursor_client.is_some(),
                "before the pointer position is known",
            );
            return;
        };

        if !viewport.contains(px, py) {
            if !self.outside_logged {
                self.outside_logged = true;
                debug!(
                    x = px,
                    y = py,
                    "pointer is outside the fitted video rect; dropping its buttons and wheel"
                );
            }
            return;
        }

        if let Some((cx, cy)) = cursor_client
            && let Some((x, y)) = client_to_normalized(cx, cy, viewport)
        {
            self.push_pending(InputEvent::Move { x, y });
        }

        // SAFETY: `RAWMOUSE.Anonymous` 是与 `ulButtons` 重叠的 union；按
        // usButtonFlags/usButtonData 读取是 Win32 文档定义的布局。
        let buttons = unsafe { mouse.Anonymous.Anonymous };
        let flags = u32::from(buttons.usButtonFlags);

        if flags & RI_MOUSE_WHEEL != 0 {
            // usButtonData 是**有符号**的滚动量（i16 的位模式），按位解释。
            self.push_pending(InputEvent::Wheel {
                delta: buttons.usButtonData as i16,
                horizontal: false,
            });
        }
        if flags & RI_MOUSE_HWHEEL != 0 {
            self.push_pending(InputEvent::Wheel {
                delta: buttons.usButtonData as i16,
                horizontal: true,
            });
        }

        for (down_flag, button) in BUTTON_FLAGS {
            if flags & down_flag != 0 {
                self.push_pending(InputEvent::Button { button, down: true });
            }
            if flags & (down_flag << BUTTON_UP_SHIFT) != 0 {
                self.push_pending(InputEvent::Button {
                    button,
                    down: false,
                });
            }
        }
    }

    /// 记录一包被抑制的指针事件：按事件数计数，并写一条 debug 日志。
    ///
    /// `moved` 表示这包按相对位移本应尝试产生一条 Move。计数口径是「事件」：
    /// 每个滚轮、每个按下/抬起位、一条 Move 各算一条，与输入队列满时的事件计数
    /// 口径一致。
    fn suppress_pointer(&mut self, mouse: &RAWMOUSE, moved: bool, reason: &'static str) {
        // SAFETY: `RAWMOUSE.Anonymous` 是与 `ulButtons` 重叠的 union；按
        // usButtonFlags/usButtonData 读取是 Win32 文档定义的布局。
        let buttons = unsafe { mouse.Anonymous.Anonymous };
        let flags = u32::from(buttons.usButtonFlags);
        let mut suppressed = u64::from(moved);
        if flags & RI_MOUSE_WHEEL != 0 {
            suppressed += 1;
        }
        if flags & RI_MOUSE_HWHEEL != 0 {
            suppressed += 1;
        }
        for (down_flag, _) in BUTTON_FLAGS {
            if flags & down_flag != 0 {
                suppressed += 1;
            }
            if flags & (down_flag << BUTTON_UP_SHIFT) != 0 {
                suppressed += 1;
            }
        }
        self.dropped_pointer = self.dropped_pointer.saturating_add(suppressed);
        debug!(
            dropped = suppressed,
            total = self.dropped_pointer,
            reason,
            "ignoring pointer input that cannot be mapped to the video rect"
        );
    }

    /// 入队，超过固定容量则丢弃并计数。
    fn push_pending(&mut self, event: InputEvent) {
        if self.pending.len() >= MAX_PENDING_EVENTS {
            self.dropped_events += 1;
            if self.dropped_events == 1 {
                debug!(
                    limit = MAX_PENDING_EVENTS,
                    "raw input queue is full; dropping events (drain every WM_INPUT)"
                );
            }
            return;
        }
        self.pending.push_back(event);
    }
}

/// 这一包鼠标报文是否值得换算一次光标位置。
///
/// 只认**相对**且非零的位移：绝对模式报文的 `lLastX`/`lLastY` 是设备坐标（不是
/// 位移），纯按键报文的位移为 0，二者都不该产生 Move。
fn counts_as_motion(mouse: &RAWMOUSE) -> bool {
    let relative = mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0 == 0;
    relative && (mouse.lLastX != 0 || mouse.lLastY != 0)
}

/// 把一包键盘报文翻译成 `Key` 事件。
///
/// 扫描码原样转发（spec §3.7：不发虚拟键码），`RI_KEY_E0` 是扩展键标志，
/// `RI_KEY_BREAK` 表示抬起。
fn keyboard_event(keyboard: &RAWKEYBOARD) -> Option<InputEvent> {
    if keyboard.VKey == VK_NONE {
        // 布局切换时系统补发的假 Shift 状态，不是用户按下的键。
        return None;
    }
    Some(InputEvent::Key {
        scancode: keyboard.MakeCode,
        extended: keyboard.Flags & RI_KEY_E0_FLAG != 0,
        down: keyboard.Flags & RI_KEY_BREAK_FLAG == 0,
    })
}

#[cfg(test)]
mod tests {
    //! 只测纯映射（不读真实 `WM_INPUT`、不碰桌面）：
    //! 按键/滚轮/移动的翻译、假按键过滤，以及队列上限。
    //!
    //! `handle_wm_input` 的报文读取与焦点门控需要真实窗口与输入设备，留给
    //! Task 8 的手动冒烟清单（spec §8：与 OS 强耦合的捕获不做自动化覆盖）。

    use super::*;
    use windows::Win32::Foundation::{HANDLE, WPARAM};
    use windows::Win32::UI::Input::{
        MOUSE_MOVE_RELATIVE, MOUSE_STATE, RAWINPUT_0, RAWMOUSE_0, RAWMOUSE_0_0, RIM_TYPEHID,
    };
    use windows::Win32::UI::WindowsAndMessaging::RIM_INPUTSINK;

    fn raw_mouse(
        state: MOUSE_STATE,
        button_flags: u16,
        button_data: u16,
        last_x: i32,
        last_y: i32,
    ) -> RAWMOUSE {
        RAWMOUSE {
            usFlags: state,
            Anonymous: RAWMOUSE_0 {
                Anonymous: RAWMOUSE_0_0 {
                    usButtonFlags: button_flags,
                    usButtonData: button_data,
                },
            },
            ulRawButtons: 0,
            lLastX: last_x,
            lLastY: last_y,
            ulExtraInformation: 0,
        }
    }

    /// 构造一条投递给前台窗口的鼠标 `WM_INPUT` 报文（安全代码：union 初始化无需 unsafe）。
    fn mouse_packet(mouse: RAWMOUSE) -> RAWINPUT {
        RAWINPUT {
            header: RAWINPUTHEADER {
                dwType: RIM_TYPEMOUSE.0,
                dwSize: size_of::<RAWINPUT>() as u32,
                hDevice: HANDLE::default(),
                wParam: WPARAM(RIM_INPUT_WPARAM),
            },
            data: RAWINPUT_0 { mouse },
        }
    }

    /// 构造一条键盘 `WM_INPUT` 报文。
    fn keyboard_packet(keyboard: RAWKEYBOARD) -> RAWINPUT {
        RAWINPUT {
            header: RAWINPUTHEADER {
                dwType: RIM_TYPEKEYBOARD.0,
                dwSize: size_of::<RAWINPUT>() as u32,
                hDevice: HANDLE::default(),
                wParam: WPARAM(RIM_INPUT_WPARAM),
            },
            data: RAWINPUT_0 { keyboard },
        }
    }

    fn keyboard(make_code: u16, flags: u16, vkey: u16) -> RAWKEYBOARD {
        RAWKEYBOARD {
            MakeCode: make_code,
            Flags: flags,
            Reserved: 0,
            VKey: vkey,
            Message: 0,
            ExtraInformation: 0,
        }
    }

    fn capture() -> RawInputCapture {
        RawInputCapture {
            hwnd: HWND::default(),
            pending: VecDeque::new(),
            dropped_events: 0,
            dropped_pointer: 0,
            last_client: None,
            outside_logged: false,
        }
    }

    /// The full 100x100 client is showing video in most mapping tests.
    fn viewport() -> Viewport {
        Viewport::new(0, 0, 100, 100)
    }

    fn take_all(capture: &mut RawInputCapture) -> Vec<InputEvent> {
        capture.pending.drain(..).collect()
    }

    fn button(button: Button, down: bool) -> InputEvent {
        InputEvent::Button { button, down }
    }

    #[test]
    fn relative_motion_emits_the_cursor_position_as_a_move() {
        let mut capture = capture();
        // A real motion packet records its position before the mapping runs.
        capture.last_client = Some((50, 25));
        capture.enqueue_mouse(
            &raw_mouse(MOUSE_MOVE_RELATIVE, 0, 0, 7, -3),
            Some((50, 25)),
            Some(viewport()),
        );

        let expected = client_to_normalized(50, 25, viewport()).expect("inside the client rect");
        assert_eq!(
            take_all(&mut capture),
            vec![InputEvent::Move {
                x: expected.0,
                y: expected.1,
            }]
        );
    }

    #[test]
    fn movement_is_emitted_before_the_buttons_of_the_same_packet() {
        let mut capture = capture();
        capture.last_client = Some((10, 10));
        capture.enqueue_mouse(
            &raw_mouse(
                MOUSE_MOVE_RELATIVE,
                (RI_MOUSE_LEFT_BUTTON_DOWN | RI_MOUSE_WHEEL)
                    .try_into()
                    .expect("flags fit in u16"),
                120,
                2,
                2,
            ),
            Some((10, 10)),
            Some(viewport()),
        );

        let expected = client_to_normalized(10, 10, viewport()).expect("inside the client rect");
        assert_eq!(
            take_all(&mut capture),
            vec![
                InputEvent::Move {
                    x: expected.0,
                    y: expected.1,
                },
                InputEvent::Wheel {
                    delta: 120,
                    horizontal: false,
                },
                button(Button::Left, true),
            ]
        );
    }

    #[test]
    fn every_button_flag_maps_in_both_directions() {
        // 表里必须覆盖协议的五个按键；每个 down 位的 up 位是 down << 1。
        for expected in [
            Button::Left,
            Button::Right,
            Button::Middle,
            Button::X1,
            Button::X2,
        ] {
            assert!(
                BUTTON_FLAGS.iter().any(|&(_, button)| button == expected),
                "{expected:?} 不在 BUTTON_FLAGS 里"
            );
        }

        for (down_flag, expected) in BUTTON_FLAGS {
            let mut capture = capture();
            capture.last_client = Some((50, 50));
            capture.enqueue_packet(
                &mouse_packet(raw_mouse(MOUSE_MOVE_RELATIVE, down_flag as u16, 0, 0, 0)),
                Some(viewport()),
            );
            assert_eq!(
                take_all(&mut capture),
                vec![button(expected, true)],
                "down flag {down_flag:#x} 应映射为 {expected:?} 按下"
            );

            let up_flag = down_flag << BUTTON_UP_SHIFT;
            capture.enqueue_packet(
                &mouse_packet(raw_mouse(MOUSE_MOVE_RELATIVE, up_flag as u16, 0, 0, 0)),
                Some(viewport()),
            );
            assert_eq!(
                take_all(&mut capture),
                vec![button(expected, false)],
                "up flag {up_flag:#x} 应映射为 {expected:?} 抬起"
            );
        }
    }

    #[test]
    fn enqueue_packet_dispatches_mouse_packets() {
        let mut capture = capture();
        capture.last_client = Some((50, 50));
        capture.enqueue_packet(
            &mouse_packet(raw_mouse(
                MOUSE_MOVE_RELATIVE,
                RI_MOUSE_LEFT_BUTTON_DOWN as u16,
                0,
                0,
                0,
            )),
            Some(viewport()),
        );

        assert_eq!(take_all(&mut capture), vec![button(Button::Left, true)]);
    }

    #[test]
    fn enqueue_packet_forwards_both_wheel_axes() {
        let mut capture = capture();
        capture.last_client = Some((50, 50));
        capture.enqueue_packet(
            &mouse_packet(raw_mouse(
                MOUSE_MOVE_RELATIVE,
                RI_MOUSE_WHEEL as u16,
                120,
                0,
                0,
            )),
            Some(viewport()),
        );
        capture.enqueue_packet(
            &mouse_packet(raw_mouse(
                MOUSE_MOVE_RELATIVE,
                RI_MOUSE_HWHEEL as u16,
                (-120i16) as u16,
                0,
                0,
            )),
            Some(viewport()),
        );

        assert_eq!(
            take_all(&mut capture),
            vec![
                InputEvent::Wheel {
                    delta: 120,
                    horizontal: false,
                },
                InputEvent::Wheel {
                    delta: -120,
                    horizontal: true,
                },
            ]
        );
    }

    #[test]
    fn enqueue_packet_dispatches_keyboard_packets() {
        let mut capture = capture();
        capture.enqueue_packet(&keyboard_packet(keyboard(0x1E, 0, 0x41)), Some(viewport()));
        capture.enqueue_packet(
            &keyboard_packet(keyboard(0x48, (RI_KEY_E0 | RI_KEY_BREAK) as u16, 0x26)),
            Some(viewport()),
        );

        assert_eq!(
            take_all(&mut capture),
            vec![
                InputEvent::Key {
                    scancode: 0x1E,
                    extended: false,
                    down: true,
                },
                InputEvent::Key {
                    scancode: 0x48,
                    extended: true,
                    down: false,
                },
            ]
        );
    }

    #[test]
    fn non_foreground_and_non_input_packets_are_ignored() {
        let mut capture = capture();

        // RIM_INPUTSINK 报文：本程序不注册 INPUTSINK，收到就丢。
        let mut sink = mouse_packet(raw_mouse(
            MOUSE_MOVE_RELATIVE,
            RI_MOUSE_LEFT_BUTTON_DOWN as u16,
            0,
            0,
            0,
        ));
        sink.header.wParam = WPARAM(RIM_INPUTSINK as usize);
        capture.enqueue_packet(&sink, Some(viewport()));
        assert!(capture.pending.is_empty(), "非前台报文必须被忽略");

        // HID 类型：没有注册也不解析。
        let mut hid = mouse_packet(raw_mouse(
            MOUSE_MOVE_RELATIVE,
            RI_MOUSE_LEFT_BUTTON_DOWN as u16,
            0,
            0,
            0,
        ));
        hid.header.dwType = RIM_TYPEHID.0;
        capture.enqueue_packet(&hid, Some(viewport()));
        assert!(capture.pending.is_empty(), "HID 报文必须被忽略");
    }

    #[test]
    fn packets_are_queued_in_order_without_hidden_dedup() {
        // 两条内容相同的报文代表两次真实的硬件事件，都必须保留（不按内容去重）。
        let packet = mouse_packet(raw_mouse(
            MOUSE_MOVE_RELATIVE,
            RI_MOUSE_LEFT_BUTTON_DOWN as u16,
            0,
            0,
            0,
        ));
        let mut capture = capture();
        capture.last_client = Some((50, 50));
        capture.enqueue_packet(&packet, Some(viewport()));
        capture.enqueue_packet(&packet, Some(viewport()));

        assert_eq!(
            take_all(&mut capture),
            vec![button(Button::Left, true), button(Button::Left, true)]
        );
    }

    #[test]
    fn wheel_deltas_are_signed_and_keep_their_axis() {
        let mut capture = capture();
        capture.last_client = Some((50, 50));
        capture.enqueue_mouse(
            &raw_mouse(
                MOUSE_MOVE_RELATIVE,
                RI_MOUSE_WHEEL as u16,
                (-120i16) as u16,
                0,
                0,
            ),
            None,
            Some(viewport()),
        );
        capture.enqueue_mouse(
            &raw_mouse(MOUSE_MOVE_RELATIVE, RI_MOUSE_HWHEEL as u16, 120, 0, 0),
            None,
            Some(viewport()),
        );

        assert_eq!(
            take_all(&mut capture),
            vec![
                InputEvent::Wheel {
                    delta: -120,
                    horizontal: false,
                },
                InputEvent::Wheel {
                    delta: 120,
                    horizontal: true,
                },
            ]
        );
    }

    #[test]
    fn a_packet_without_motion_emits_no_move() {
        let mut capture = capture();
        capture.last_client = Some((50, 50));
        capture.enqueue_mouse(
            &raw_mouse(
                MOUSE_MOVE_RELATIVE,
                RI_MOUSE_LEFT_BUTTON_DOWN as u16,
                0,
                0,
                0,
            ),
            None,
            Some(viewport()),
        );

        assert_eq!(take_all(&mut capture), vec![button(Button::Left, true)]);
    }

    #[test]
    fn only_relative_non_zero_motion_counts_as_movement() {
        assert!(counts_as_motion(&raw_mouse(
            MOUSE_MOVE_RELATIVE,
            0,
            0,
            1,
            0
        )));
        assert!(counts_as_motion(&raw_mouse(
            MOUSE_MOVE_RELATIVE,
            0,
            0,
            0,
            -1
        )));
        assert!(!counts_as_motion(&raw_mouse(
            MOUSE_MOVE_RELATIVE,
            0,
            0,
            0,
            0
        )));
        assert!(
            !counts_as_motion(&raw_mouse(MOUSE_MOVE_ABSOLUTE, 0, 0, 100, 100)),
            "绝对模式的 lLastX/lLastY 是设备坐标，不是位移"
        );
    }

    #[test]
    fn a_failed_cursor_lookup_still_delivers_buttons() {
        let mut capture = capture();
        // The position was read by an earlier packet; this packet's read failed.
        capture.last_client = Some((5, 5));
        capture.enqueue_mouse(
            &raw_mouse(
                MOUSE_MOVE_RELATIVE,
                RI_MOUSE_LEFT_BUTTON_DOWN as u16,
                0,
                5,
                5,
            ),
            None,
            Some(viewport()),
        );

        assert_eq!(
            take_all(&mut capture),
            vec![button(Button::Left, true)],
            "光标位置未知时不能凭空构造坐标"
        );
    }

    #[test]
    fn an_empty_viewport_suppresses_every_pointer_event() {
        let mut capture = capture();
        capture.enqueue_mouse(
            &raw_mouse(
                MOUSE_MOVE_RELATIVE,
                RI_MOUSE_LEFT_BUTTON_DOWN as u16,
                0,
                5,
                5,
            ),
            Some((10, 10)),
            Some(Viewport::default()),
        );

        assert!(
            take_all(&mut capture).is_empty(),
            "without a video rect there is nothing to click or move to"
        );
    }

    #[test]
    fn pointer_events_are_dropped_when_the_pointer_position_is_unknown() {
        let mut capture = capture();
        // No motion was ever seen, so `last_client` is still `None`: a click cannot be proven
        // to target the video (the agent would click wherever its own cursor happens to be).
        capture.enqueue_mouse(
            &raw_mouse(
                MOUSE_MOVE_RELATIVE,
                (RI_MOUSE_LEFT_BUTTON_DOWN | RI_MOUSE_WHEEL)
                    .try_into()
                    .expect("flags fit in u16"),
                120,
                0,
                0,
            ),
            None,
            Some(viewport()),
        );

        assert!(
            take_all(&mut capture).is_empty(),
            "without a known position there is nothing to validate the click against"
        );
        assert_eq!(
            capture.dropped_pointer_events(),
            2,
            "the click and the wheel are counted as suppressed"
        );
    }

    #[test]
    fn a_missing_viewport_drops_pointer_events_but_keeps_keys() {
        let mut capture = capture();
        capture.last_client = Some((50, 50));
        capture.enqueue_packet(
            &mouse_packet(raw_mouse(
                MOUSE_MOVE_RELATIVE,
                (RI_MOUSE_LEFT_BUTTON_DOWN | RI_MOUSE_WHEEL)
                    .try_into()
                    .expect("flags fit in u16"),
                120,
                1,
                1,
            )),
            None,
        );
        assert!(
            take_all(&mut capture).is_empty(),
            "no video rect means there is no pointer target"
        );
        assert_eq!(
            capture.dropped_pointer_events(),
            3,
            "the move, the click and the wheel are counted as suppressed"
        );

        capture.enqueue_packet(&keyboard_packet(keyboard(0x1E, 0, 0x41)), None);
        assert_eq!(
            take_all(&mut capture),
            vec![InputEvent::Key {
                scancode: 0x1E,
                extended: false,
                down: true,
            }],
            "keyboard input does not need a video rect"
        );
    }

    #[test]
    fn buttons_and_wheel_are_dropped_when_the_pointer_is_outside_the_video_rect() {
        let mut inside = capture();
        inside.last_client = Some((50, 50));
        // The pointer was last seen inside the video rect, so the move is forwarded.
        inside.enqueue_mouse(
            &raw_mouse(
                MOUSE_MOVE_RELATIVE,
                RI_MOUSE_LEFT_BUTTON_DOWN as u16,
                0,
                1,
                1,
            ),
            Some((50, 50)),
            Some(Viewport::new(10, 10, 80, 80)),
        );
        let events = take_all(&mut inside);
        assert_eq!(
            events.len(),
            2,
            "the move and the click are both in the video"
        );
        assert!(matches!(events[0], InputEvent::Move { .. }));
        assert_eq!(events[1], button(Button::Left, true));

        // The next packet has no motion; the last known position (5, 5) is outside the
        // 10..89 video rect, so the click/wheel must not be forwarded.
        let mut outside = capture();
        outside.last_client = Some((5, 5));
        outside.enqueue_mouse(
            &raw_mouse(MOUSE_MOVE_RELATIVE, RI_MOUSE_WHEEL as u16, 120, 0, 0),
            None,
            Some(Viewport::new(10, 10, 80, 80)),
        );
        assert!(
            take_all(&mut outside).is_empty(),
            "a click or wheel in the letterbox must not reach the agent"
        );
    }

    #[test]
    fn keyboard_events_carry_scan_code_extended_flag_and_direction() {
        assert_eq!(
            keyboard_event(&keyboard(0x1E, 0, 0x41)),
            Some(InputEvent::Key {
                scancode: 0x1E,
                extended: false,
                down: true,
            })
        );
        assert_eq!(
            keyboard_event(&keyboard(0x1E, RI_KEY_BREAK as u16, 0x41)),
            Some(InputEvent::Key {
                scancode: 0x1E,
                extended: false,
                down: false,
            })
        );
        assert_eq!(
            keyboard_event(&keyboard(0x48, RI_KEY_E0 as u16, 0x26)),
            Some(InputEvent::Key {
                scancode: 0x48,
                extended: true,
                down: true,
            })
        );
        assert_eq!(
            keyboard_event(&keyboard(0x48, (RI_KEY_E0 | RI_KEY_BREAK) as u16, 0x26)),
            Some(InputEvent::Key {
                scancode: 0x48,
                extended: true,
                down: false,
            })
        );
    }

    #[test]
    fn layout_fake_keys_are_not_forwarded() {
        let fake = keyboard(0x2A, 0, VK_NONE);
        assert_eq!(keyboard_event(&fake), None);
    }

    #[test]
    fn the_pending_queue_is_bounded() {
        let mut capture = capture();
        for x in 0..(MAX_PENDING_EVENTS as u16 + 5) {
            capture.push_pending(InputEvent::Move { x, y: 0 });
        }

        assert_eq!(capture.pending.len(), MAX_PENDING_EVENTS);
        assert_eq!(capture.dropped_events(), 5);
    }

    #[test]
    fn draining_the_queue_returns_events_in_order() {
        let mut capture = capture();
        capture.push_pending(button(Button::Left, true));
        capture.push_pending(InputEvent::Wheel {
            delta: 1,
            horizontal: false,
        });
        capture.push_pending(button(Button::Left, false));

        assert_eq!(
            take_all(&mut capture),
            vec![
                button(Button::Left, true),
                InputEvent::Wheel {
                    delta: 1,
                    horizontal: false,
                },
                button(Button::Left, false),
            ]
        );
    }

    #[test]
    fn take_pending_drains_in_order_and_is_idempotent_when_empty() {
        let mut capture = capture();
        capture.push_pending(button(Button::Left, true));
        capture.push_pending(button(Button::Left, false));

        assert_eq!(capture.take_pending(), Some(button(Button::Left, true)));
        assert_eq!(capture.take_pending(), Some(button(Button::Left, false)));
        assert_eq!(capture.take_pending(), None);
        assert_eq!(capture.take_pending(), None);
    }
}

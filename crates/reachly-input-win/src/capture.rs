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
//! 客户区的哪个像素」，再用 [`client_to_normalized`] 压成 `0..=65535`。相对
//! 位移只用来判断这一包到底动没动——没动的报文（纯按键）不发多余的 Move。
//!
//! # 一条 `WM_INPUT` 可能产生多个事件
//!
//! 一包鼠标报文可以同时带移动、滚轮与按键。`handle_wm_input` 一次只返回一个
//! [`InputEvent`]，其余事件留在内部队列，必须当场取完（不取会排队直到上限）。
//! 两种写法都支持、且都不丢不乱序：
//!
//! ```text
//! // 推荐：每条消息解析一次，剩下的用 take_pending 立刻取完。
//! WM_INPUT => {
//!     if let Some(event) = capture.handle_wm_input(lparam, client_size) {
//!         events.push(event);
//!     }
//!     while let Some(event) = capture.take_pending() {
//!         events.push(event);
//!     }
//! }
//!
//! // 等价写法：对同一条消息反复调用 handle_wm_input 直到 None。
//! WM_INPUT => {
//!     while let Some(event) = capture.handle_wm_input(lparam, client_size) {
//!         events.push(event);
//!     }
//! }
//! ```
//!
//! 两种写法不要对同一条消息混用（会重复解析）。队列有固定上限
//! [`MAX_PENDING_EVENTS`]；不排空的调用方会让队列停在 64 条并开始丢弃
//! （[`RawInputCapture::dropped_events`] 记账），不会无界增长。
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
use crate::geometry::client_to_normalized;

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

/// 注册了 Raw Input 的窗口捕获器。
///
/// 见[模块文档](self)：每条 `WM_INPUT` 的事件都要取完——要么 `handle_wm_input`
/// 之后用 [`take_pending`](Self::take_pending) 排空，要么用同一个 `lparam` 反复
/// 调用 `handle_wm_input` 直到 `None`。
#[derive(Debug)]
pub struct RawInputCapture {
    /// 注册时绑定的窗口；`ScreenToClient` 需要它。
    hwnd: HWND,
    /// 已经解析、还没交给调用方的事件。
    pending: VecDeque<InputEvent>,
    /// 最近一条已解析消息的 `lParam`：让同一条消息的重复调用只解析一次。
    last_parsed: Option<isize>,
    /// 因为队列满而没能入队的事件数。正常调用恒为 0。
    dropped_events: u64,
}

impl RawInputCapture {
    /// 为 `hwnd` 注册鼠标与键盘的 Raw Input。
    ///
    /// 注册是进程级、按目标窗口生效的：同一窗口重复注册是幂等的。`hwnd` 必须
    /// 在捕获器存活期间一直有效（捕获器不持有窗口所有权）。
    pub fn register(hwnd: HWND) -> Result<Self, InputError> {
        let devices = [
            RAWINPUTDEVICE {
                usUsagePage: HID_USAGE_PAGE_GENERIC_DESKTOP,
                usUsage: HID_USAGE_MOUSE,
                // 不带 RIDEV_INPUTSINK：只在前台（有焦点）时投递，见模块文档。
                dwFlags: RAWINPUTDEVICE_FLAGS(0),
                hwndTarget: hwnd,
            },
            RAWINPUTDEVICE {
                usUsagePage: HID_USAGE_PAGE_GENERIC_DESKTOP,
                usUsage: HID_USAGE_KEYBOARD,
                dwFlags: RAWINPUTDEVICE_FLAGS(0),
                hwndTarget: hwnd,
            },
        ];

        // SAFETY: `devices` 是两块有效可读的 RAWINPUTDEVICE，`size_of::<RAWINPUTDEVICE>()`
        // 正是 API 要求的 cbSize；RegisterRawInputDevices 只复制数组内容并记录目标窗口，
        // 不保留指针，也不写回数组。
        unsafe { RegisterRawInputDevices(&devices, size_of::<RAWINPUTDEVICE>() as u32) }.map_err(
            |error| InputError::RegisterRawInput {
                hresult: error.code().0,
            },
        )?;

        debug!(?hwnd, "registered raw keyboard and mouse input");
        Ok(Self {
            hwnd,
            pending: VecDeque::new(),
            last_parsed: None,
            dropped_events: 0,
        })
    }

    /// 处理一条 `WM_INPUT`：解析报文并返回其中第一条 [`InputEvent`]。
    ///
    /// `lparam` 是窗口过程收到的 `WM_INPUT` 的 `lParam`；`client_size` 是当前
    /// 客户区像素尺寸（`(0, 0)` 表示最小化，此时坐标返回 `None`，事件被跳过）。
    ///
    /// 调用方只在外层窗口有焦点时调用它；捕获器不再检查焦点——`RIDEV_INPUTSINK`
    /// 已清空，系统本身就不会给失焦窗口投递键鼠。
    ///
    /// 同一包报文可能有多条事件。推荐对每条消息只调用一次本方法，然后
    /// [`take_pending`](Self::take_pending) 直到 `None`；也支持用同一个 `lparam`
    /// 反复调用本方法直到 `None`（重复调用不会重复解析同一包）。两种写法不要
    /// 混用。**不取完**会让剩余事件排队，直到 [`MAX_PENDING_EVENTS`] 后开始丢弃。
    pub fn handle_wm_input(
        &mut self,
        lparam: LPARAM,
        client_size: (u32, u32),
    ) -> Option<InputEvent> {
        if self.last_parsed == Some(lparam.0) {
            if let Some(event) = self.pending.pop_front() {
                return Some(event);
            }
            // 这一包已经排空：清掉标记，下一条消息（即使句柄值复用）重新解析。
            self.last_parsed = None;
            return None;
        }

        if let Some(raw) = self.read_packet(lparam) {
            self.enqueue_packet(&raw, client_size);
        }
        // 只有确实留下了事件才记标记；被忽略的报文（失焦、HID、错误）不缓存。
        self.last_parsed = (!self.pending.is_empty()).then_some(lparam.0);
        self.pending.pop_front()
    }

    /// 取出一条已经排队、还没交出的事件；不读取 `WM_INPUT`。
    ///
    /// 与 [`handle_wm_input`](Self::handle_wm_input) 配合把一包报文的事件当场取完，
    /// 排空后返回 `None`。从空队列里连续取是幂等的。
    pub fn take_pending(&mut self) -> Option<InputEvent> {
        let event = self.pending.pop_front();
        if self.pending.is_empty() {
            // 队列已排空：下一条消息（即使句柄值复用）必须重新解析。
            self.last_parsed = None;
        }
        event
    }

    /// 因为内部队列达到 [`MAX_PENDING_EVENTS`] 而被丢弃的事件数。
    ///
    /// 只要调用方按约定排空每条 `WM_INPUT`，这里恒为 0；非 0 说明调用方漏掉了
    /// 事件，应当修调用方而不是调大队列。
    pub fn dropped_events(&self) -> u64 {
        self.dropped_events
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
    fn enqueue_packet(&mut self, raw: &RAWINPUT, client_size: (u32, u32)) {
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
            let cursor_client = if counts_as_motion(&mouse) {
                self.cursor_client_position()
            } else {
                None
            };
            self.enqueue_mouse(&mouse, cursor_client, client_size);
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
    fn enqueue_mouse(
        &mut self,
        mouse: &RAWMOUSE,
        cursor_client: Option<(i32, i32)>,
        client_size: (u32, u32),
    ) {
        if let Some((px, py)) = cursor_client
            && let Some((x, y)) = client_to_normalized(px, py, client_size.0, client_size.1)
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
    use windows::Win32::UI::Input::{MOUSE_MOVE_RELATIVE, MOUSE_STATE, RAWMOUSE_0, RAWMOUSE_0_0};
    use windows::Win32::UI::WindowsAndMessaging::{RI_MOUSE_BUTTON_4_UP, RI_MOUSE_LEFT_BUTTON_UP};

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

    fn capture() -> RawInputCapture {
        RawInputCapture {
            hwnd: HWND::default(),
            pending: VecDeque::new(),
            last_parsed: None,
            dropped_events: 0,
        }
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
        capture.enqueue_mouse(
            &raw_mouse(MOUSE_MOVE_RELATIVE, 0, 0, 7, -3),
            Some((50, 25)),
            (100, 100),
        );

        let expected = client_to_normalized(50, 25, 100, 100).expect("inside the client rect");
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
            (100, 100),
        );

        let expected = client_to_normalized(10, 10, 100, 100).expect("inside the client rect");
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
    fn button_flags_map_to_every_protocol_button() {
        let mut capture = capture();
        let flags = RI_MOUSE_LEFT_BUTTON_DOWN | RI_MOUSE_LEFT_BUTTON_UP | RI_MOUSE_BUTTON_4_UP;
        capture.enqueue_mouse(
            &raw_mouse(MOUSE_MOVE_RELATIVE, flags as u16, 0, 0, 0),
            None,
            (100, 100),
        );

        assert_eq!(
            take_all(&mut capture),
            vec![
                button(Button::Left, true),
                button(Button::Left, false),
                button(Button::X1, false),
            ]
        );
    }

    #[test]
    fn wheel_deltas_are_signed_and_keep_their_axis() {
        let mut capture = capture();
        capture.enqueue_mouse(
            &raw_mouse(
                MOUSE_MOVE_RELATIVE,
                RI_MOUSE_WHEEL as u16,
                (-120i16) as u16,
                0,
                0,
            ),
            None,
            (100, 100),
        );
        capture.enqueue_mouse(
            &raw_mouse(MOUSE_MOVE_RELATIVE, RI_MOUSE_HWHEEL as u16, 120, 0, 0),
            None,
            (100, 100),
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
        capture.enqueue_mouse(
            &raw_mouse(
                MOUSE_MOVE_RELATIVE,
                RI_MOUSE_LEFT_BUTTON_DOWN as u16,
                0,
                0,
                0,
            ),
            None,
            (100, 100),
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
        capture.enqueue_mouse(
            &raw_mouse(
                MOUSE_MOVE_RELATIVE,
                RI_MOUSE_LEFT_BUTTON_DOWN as u16,
                0,
                5,
                5,
            ),
            None,
            (100, 100),
        );

        assert_eq!(
            take_all(&mut capture),
            vec![button(Button::Left, true)],
            "光标位置未知时不能凭空构造坐标"
        );
    }

    #[test]
    fn a_zero_sized_client_skips_the_move() {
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
            (0, 0),
        );

        assert_eq!(take_all(&mut capture), vec![button(Button::Left, true)]);
    }

    #[test]
    fn keyboard_events_carry_scan_code_extended_flag_and_direction() {
        let key = |make_code: u16, flags: u16, vkey: u16| RAWKEYBOARD {
            MakeCode: make_code,
            Flags: flags,
            Reserved: 0,
            VKey: vkey,
            Message: 0,
            ExtraInformation: 0,
        };

        assert_eq!(
            keyboard_event(&key(0x1E, 0, 0x41)),
            Some(InputEvent::Key {
                scancode: 0x1E,
                extended: false,
                down: true,
            })
        );
        assert_eq!(
            keyboard_event(&key(0x1E, RI_KEY_BREAK as u16, 0x41)),
            Some(InputEvent::Key {
                scancode: 0x1E,
                extended: false,
                down: false,
            })
        );
        assert_eq!(
            keyboard_event(&key(0x48, RI_KEY_E0 as u16, 0x26)),
            Some(InputEvent::Key {
                scancode: 0x48,
                extended: true,
                down: true,
            })
        );
        assert_eq!(
            keyboard_event(&key(0x48, (RI_KEY_E0 | RI_KEY_BREAK) as u16, 0x26)),
            Some(InputEvent::Key {
                scancode: 0x48,
                extended: true,
                down: false,
            })
        );
    }

    #[test]
    fn layout_fake_keys_are_not_forwarded() {
        let fake = RAWKEYBOARD {
            MakeCode: 0x2A,
            Flags: 0,
            Reserved: 0,
            VKey: VK_NONE,
            Message: 0,
            ExtraInformation: 0,
        };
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
    fn take_pending_drains_in_order_and_clears_the_message_marker() {
        let mut capture = capture();
        capture.push_pending(button(Button::Left, true));
        capture.push_pending(button(Button::Left, false));
        capture.last_parsed = Some(42);

        assert_eq!(capture.take_pending(), Some(button(Button::Left, true)));
        assert_eq!(
            capture.last_parsed,
            Some(42),
            "还没取完时保留标记，重复调用不会重新解析同一包"
        );
        assert_eq!(capture.take_pending(), Some(button(Button::Left, false)));
        assert_eq!(
            capture.last_parsed, None,
            "排空后清标记，句柄值被下一条消息复用时不会被误判成重复调用"
        );
        assert_eq!(capture.take_pending(), None);
    }
}

//! 基于 `SendInput` 的键鼠注入。
//!
//! 事件按 ctrl 通道的线格式（[`InputEvent`]）进来，这里把它翻译成 Win32 的
//! `INPUT` 再交给 `SendInput`：鼠标坐标走虚拟桌面绝对坐标
//! （`MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`），键盘只发扫描码
//! （`KEYEVENTF_SCANCODE`），因此不受受控端键盘布局影响（spec §3.7）。
//!
//! [`SendInputInjector`] 自己记账：`release_all` 只松开**它**按下过的键和鼠标键，
//! 不会把用户在本机按住的键一起弹起来。

use std::collections::{BTreeSet, HashSet};
use std::mem::size_of;

use reachly_protocol::input::{Button, InputEvent};
use tracing::debug;
use windows::Win32::Foundation::GetLastError;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSE_EVENT_FLAGS,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{XBUTTON1, XBUTTON2};

use crate::error::InputError;
use crate::geometry::to_absolute;

/// `INPUT` 的大小，即 `SendInput` 的 `cbSize` 参数。
const INPUT_SIZE: i32 = size_of::<INPUT>() as i32;

/// 向系统注入输入事件的接口。
pub trait Injector: Send {
    /// 注入一条事件。
    fn inject(&mut self, event: InputEvent) -> Result<(), InputError>;

    /// 松开本注入器按下、但还没松开的全部键盘键与鼠标键。
    ///
    /// 没有按住任何东西时什么也不做。重复调用是幂等的。
    fn release_all(&mut self) -> Result<(), InputError>;
}

/// 键盘事件对应的 `(wScan, dwFlags)`。
///
/// 始终带 `KEYEVENTF_SCANCODE`（不发虚拟键码），`extended` 决定
/// `KEYEVENTF_EXTENDEDKEY`，`down == false` 追加 `KEYEVENTF_KEYUP`。
pub fn scancode_flags(scancode: u16, extended: bool, down: bool) -> (u16, u32) {
    let mut flags = KEYEVENTF_SCANCODE;
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    (scancode, flags.0)
}

/// 鼠标键对应的 `(dwFlags, mouseData)`。
///
/// X1/X2 共用 `MOUSEEVENTF_XDOWN`/`MOUSEEVENTF_XUP`，靠 `mouseData` 里的
/// `XBUTTON1`/`XBUTTON2` 区分具体是哪一个。
pub fn button_mouse_flags(button: Button, down: bool) -> (u32, u32) {
    let (down_flag, up_flag, mouse_data) = match button {
        Button::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
        Button::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
        Button::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
        Button::X1 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, u32::from(XBUTTON1)),
        Button::X2 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, u32::from(XBUTTON2)),
    };
    ((if down { down_flag } else { up_flag }).0, mouse_data)
}

/// `release_all` 释放鼠标键的固定顺序，保证同一状态下的序列可复现。
const BUTTON_ORDER: [Button; 5] = [
    Button::Left,
    Button::Right,
    Button::Middle,
    Button::X1,
    Button::X2,
];

/// 鼠标键在 [`SendInputInjector`] 位图里的位。
const fn button_bit(button: Button) -> u8 {
    match button {
        Button::Left => 1 << 0,
        Button::Right => 1 << 1,
        Button::Middle => 1 << 2,
        Button::X1 => 1 << 3,
        Button::X2 => 1 << 4,
    }
}

fn mouse_input(dx: i32, dy: i32, mouse_data: u32, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: MOUSE_EVENT_FLAGS(flags),
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn key_input(scancode: u16, extended: bool, down: bool) -> INPUT {
    let (w_scan, flags) = scancode_flags(scancode, extended, down);
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                // 扫描码注入时虚拟键码留 0：系统按当前布局把扫描码翻成字符，
                // 这正是跨键盘布局可靠的原因。
                wVk: VIRTUAL_KEY(0),
                wScan: w_scan,
                dwFlags: KEYBD_EVENT_FLAGS(flags),
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// 一次 `SendInput` 调用，要求整批事件都被系统接受。
fn send_inputs(inputs: &[INPUT]) -> Result<(), InputError> {
    let expected = inputs.len() as u32;
    // SAFETY: `inputs` 是有效可读切片，`INPUT_SIZE` 就是 `size_of::<INPUT>()`；
    // SendInput 按值复制数组内容、不保留指针，返回后切片即可回收。
    let inserted = unsafe { SendInput(inputs, INPUT_SIZE) };
    if inserted == expected {
        return Ok(());
    }
    // SAFETY: GetLastError 不带参数，只读取当前线程的错误码，不访问调用方内存。
    let code = unsafe { GetLastError() }.0;
    Err(InputError::SendInput {
        expected,
        inserted,
        code,
    })
}

/// 真实注入器：把事件交给 `SendInput`。
///
/// 内部只记录「本注入器按下、尚未松开」的键与鼠标键。键盘键按
/// `(scancode, extended)` 记账——扩展位是键身份的一部分，同一个扫描码的扩展
/// 形式与非扩展形式是两个不同的键；不能用有损的位打包把两者塞进一个 `u16`。
#[derive(Debug, Default)]
pub struct SendInputInjector {
    held_keys: HashSet<(u16, bool)>,
    /// 按 [`BUTTON_ORDER`] 的位图记录按下的鼠标键。
    held_buttons: u8,
}

impl SendInputInjector {
    /// 创建一个没有按下任何键的注入器。
    pub fn new() -> Self {
        Self::default()
    }
}

impl Injector for SendInputInjector {
    fn inject(&mut self, event: InputEvent) -> Result<(), InputError> {
        match event {
            InputEvent::Move { x, y } => {
                let (dx, dy) = to_absolute(x, y);
                let flags = MOUSEEVENTF_ABSOLUTE.0 | MOUSEEVENTF_VIRTUALDESK.0 | MOUSEEVENTF_MOVE.0;
                send_inputs(&[mouse_input(dx, dy, 0, flags)])
            }
            InputEvent::Button { button, down } => {
                let (flags, mouse_data) = button_mouse_flags(button, down);
                send_inputs(&[mouse_input(0, 0, mouse_data, flags)])?;
                if down {
                    self.held_buttons |= button_bit(button);
                } else {
                    self.held_buttons &= !button_bit(button);
                }
                Ok(())
            }
            InputEvent::Wheel { delta, horizontal } => {
                let flags = if horizontal {
                    MOUSEEVENTF_HWHEEL
                } else {
                    MOUSEEVENTF_WHEEL
                };
                // 滚轮量是**有符号**的：先扩成 i32 再按位放进 mouseData，
                // 负数的高位因此全为 1，与 Win32 的有符号解释一致。
                let mouse_data = u32::from_ne_bytes(i32::from(delta).to_ne_bytes());
                send_inputs(&[mouse_input(0, 0, mouse_data, flags.0)])
            }
            InputEvent::Key {
                scancode,
                extended,
                down,
            } => {
                send_inputs(&[key_input(scancode, extended, down)])?;
                if down {
                    self.held_keys.insert((scancode, extended));
                } else {
                    self.held_keys.remove(&(scancode, extended));
                }
                Ok(())
            }
            InputEvent::ReleaseAll => self.release_all(),
            // 控制记录（kind 6..=8）与输入共用 ctrl 通道，但由 agent 侧的
            // 分发器在到达注入器之前分流；注入器没有可执行的动作，收到即说明
            // 路由错了。记一条 debug、不产生任何输入，而不是 panic。
            InputEvent::SelectDisplay { .. }
            | InputEvent::RequestKeyframe
            | InputEvent::DisplayList { .. } => {
                debug!("ignoring a control record in the input injector");
                Ok(())
            }
        }
    }

    fn release_all(&mut self) -> Result<(), InputError> {
        if self.held_keys.is_empty() && self.held_buttons == 0 {
            return Ok(());
        }

        // HashSet 的迭代顺序不稳定；排序后再发，让释放序列可复现。
        let mut held_keys: Vec<(u16, bool)> = self.held_keys.iter().copied().collect();
        held_keys.sort_unstable();

        let mut inputs = Vec::with_capacity(held_keys.len() + BUTTON_ORDER.len());
        inputs.extend(
            held_keys
                .iter()
                .map(|&(scancode, extended)| key_input(scancode, extended, false)),
        );
        for button in BUTTON_ORDER {
            if self.held_buttons & button_bit(button) != 0 {
                let (flags, mouse_data) = button_mouse_flags(button, false);
                inputs.push(mouse_input(0, 0, mouse_data, flags));
            }
        }

        // 失败时保留跟踪状态：调用方重试会重新释放整批，重复的 key-up 本身幂等；
        // 若提前清空，没被系统接受的键就会永远卡在按下状态。
        send_inputs(&inputs)?;
        self.held_keys.clear();
        self.held_buttons = 0;

        debug!(
            keys = held_keys.len(),
            buttons = inputs.len() - held_keys.len(),
            "released held input"
        );
        Ok(())
    }
}

/// 测试用 fake：记录收到的每条事件，`release_all` 时按真实注入器的语义生成
/// 对应的 key-up / button-up。
///
/// 它不调用任何 Win32 API，所以注入桥接的测试（Task 7）可以用它断言
/// 「注入了哪些事件」「`release_all` 被调了几次」，而不需要真实桌面。
#[derive(Debug, Default)]
pub struct CountingInjector {
    events: Vec<InputEvent>,
    held_keys: BTreeSet<(u16, bool)>,
    held_buttons: u8,
    release_all_calls: usize,
}

impl CountingInjector {
    /// 创建一个没有收到任何事件的 fake。
    pub fn new() -> Self {
        Self::default()
    }

    /// 到目前为止记录到的事件（包含 `release_all` 生成的 key-up / button-up）。
    pub fn events(&self) -> &[InputEvent] {
        &self.events
    }

    /// 取走记录的事件。
    pub fn into_events(self) -> Vec<InputEvent> {
        self.events
    }

    /// `release_all` 被调用的次数（包括没有可释放状态时的空调用）。
    pub fn release_all_calls(&self) -> usize {
        self.release_all_calls
    }
}

impl Injector for CountingInjector {
    fn inject(&mut self, event: InputEvent) -> Result<(), InputError> {
        match event {
            InputEvent::Key {
                scancode,
                extended,
                down,
            } => {
                self.events.push(event);
                if down {
                    self.held_keys.insert((scancode, extended));
                } else {
                    self.held_keys.remove(&(scancode, extended));
                }
            }
            InputEvent::Button { button, down } => {
                self.events.push(event);
                if down {
                    self.held_buttons |= button_bit(button);
                } else {
                    self.held_buttons &= !button_bit(button);
                }
            }
            InputEvent::ReleaseAll => return self.release_all(),
            InputEvent::Move { .. } | InputEvent::Wheel { .. } => self.events.push(event),
            // 与真实注入器一致：控制记录不可注入，也不计入记录的事件流，
            // 这样测试断言「注入了哪些输入」时不会被控制记录污染。
            InputEvent::SelectDisplay { .. }
            | InputEvent::RequestKeyframe
            | InputEvent::DisplayList { .. } => {}
        }
        Ok(())
    }

    fn release_all(&mut self) -> Result<(), InputError> {
        self.release_all_calls += 1;

        // BTreeSet 已按 (scancode, extended) 有序，测试可断言确定顺序。
        let held_keys: Vec<(u16, bool)> = self.held_keys.iter().copied().collect();
        for (scancode, extended) in held_keys {
            self.events.push(InputEvent::Key {
                scancode,
                extended,
                down: false,
            });
        }
        self.held_keys.clear();

        for button in BUTTON_ORDER {
            if self.held_buttons & button_bit(button) != 0 {
                self.events.push(InputEvent::Button {
                    button,
                    down: false,
                });
            }
        }
        self.held_buttons = 0;

        Ok(())
    }
}

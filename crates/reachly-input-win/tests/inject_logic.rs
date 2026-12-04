//! 键盘/鼠标事件到 Win32 标志的映射，以及 `release_all` 的状态机。
//!
//! 这些测试不接触真实桌面：要么只调用纯函数，要么用 [`CountingInjector`] 这个 fake。
//! 测试**不会**调用真实的 `SendInput`，因此跑在无人值守的构建机上也不会敲进按键。

use reachly_input_win::{
    CountingInjector, Injector, SendInputInjector, button_mouse_flags, scancode_flags,
};
use reachly_protocol::input::{Button, InputEvent};

// 下面这些字面量是 Win32 的 ABI 值。测试里写死而不是从 windows crate 引用，
// 这样映射表一旦被改动，断言会直接指出与系统约定不符。
const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
const KEYEVENTF_KEYUP: u32 = 0x0002;
const KEYEVENTF_SCANCODE: u32 = 0x0008;

const MOUSEEVENTF_LEFTDOWN: u32 = 0x0002;
const MOUSEEVENTF_LEFTUP: u32 = 0x0004;
const MOUSEEVENTF_RIGHTDOWN: u32 = 0x0008;
const MOUSEEVENTF_RIGHTUP: u32 = 0x0010;
const MOUSEEVENTF_MIDDLEDOWN: u32 = 0x0020;
const MOUSEEVENTF_MIDDLEUP: u32 = 0x0040;
const MOUSEEVENTF_XDOWN: u32 = 0x0080;
const MOUSEEVENTF_XUP: u32 = 0x0100;

const XBUTTON1: u32 = 0x0001;
const XBUTTON2: u32 = 0x0002;

fn key(scancode: u16, extended: bool, down: bool) -> InputEvent {
    InputEvent::Key {
        scancode,
        extended,
        down,
    }
}

fn button(button: Button, down: bool) -> InputEvent {
    InputEvent::Button { button, down }
}

/// 记录 `release_all` 实际发出的 key-up：只看 `from` 之后的事件，
/// 避免把测试自己显式注入的 key-up 也算进来。顺序由 fake 的确定性顺序保证。
fn released_keys(fake: &CountingInjector, from: usize) -> Vec<(u16, bool)> {
    fake.events()[from..]
        .iter()
        .filter_map(|event| match *event {
            InputEvent::Key {
                scancode,
                extended,
                down: false,
            } => Some((scancode, extended)),
            _ => None,
        })
        .collect()
}

/// 记录 `release_all` 实际发出的 button-up（只看 `from` 之后的事件）。
fn released_buttons(fake: &CountingInjector, from: usize) -> Vec<Button> {
    fake.events()[from..]
        .iter()
        .filter_map(|event| match *event {
            InputEvent::Button {
                button,
                down: false,
            } => Some(button),
            _ => None,
        })
        .collect()
}

#[test]
fn scancode_mapping_sets_scancode_and_direction_flags() {
    assert_eq!(
        scancode_flags(0x1E, false, true),
        (0x1E, KEYEVENTF_SCANCODE)
    );
    assert_eq!(
        scancode_flags(0x1E, false, false),
        (0x1E, KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP)
    );
    assert_eq!(
        scancode_flags(0x48, true, true),
        (0x48, KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY)
    );
    assert_eq!(
        scancode_flags(0x48, true, false),
        (
            0x48,
            KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP
        )
    );
}

#[test]
fn extended_keys_set_the_extended_flag() {
    let (scan, flags) = scancode_flags(0x48, true, true);
    assert_eq!(scan, 0x48);
    assert_ne!(flags & KEYEVENTF_EXTENDEDKEY, 0);
}

#[test]
fn key_up_sets_keyup() {
    let (_, flags) = scancode_flags(0x1E, false, false);
    assert_ne!(flags & KEYEVENTF_KEYUP, 0);
}

#[test]
fn non_extended_key_down_is_scancode_only() {
    let (_, flags) = scancode_flags(0x1E, false, true);
    assert_eq!(flags, KEYEVENTF_SCANCODE);
}

#[test]
fn button_mapping_matches_win32_flags() {
    assert_eq!(
        button_mouse_flags(Button::Left, true),
        (MOUSEEVENTF_LEFTDOWN, 0)
    );
    assert_eq!(
        button_mouse_flags(Button::Left, false),
        (MOUSEEVENTF_LEFTUP, 0)
    );
    assert_eq!(
        button_mouse_flags(Button::Right, true),
        (MOUSEEVENTF_RIGHTDOWN, 0)
    );
    assert_eq!(
        button_mouse_flags(Button::Right, false),
        (MOUSEEVENTF_RIGHTUP, 0)
    );
    assert_eq!(
        button_mouse_flags(Button::Middle, true),
        (MOUSEEVENTF_MIDDLEDOWN, 0)
    );
    assert_eq!(
        button_mouse_flags(Button::Middle, false),
        (MOUSEEVENTF_MIDDLEUP, 0)
    );
}

#[test]
fn x_buttons_carry_their_index_in_mouse_data() {
    assert_eq!(
        button_mouse_flags(Button::X1, true),
        (MOUSEEVENTF_XDOWN, XBUTTON1)
    );
    assert_eq!(
        button_mouse_flags(Button::X1, false),
        (MOUSEEVENTF_XUP, XBUTTON1)
    );
    assert_eq!(
        button_mouse_flags(Button::X2, true),
        (MOUSEEVENTF_XDOWN, XBUTTON2)
    );
    assert_eq!(
        button_mouse_flags(Button::X2, false),
        (MOUSEEVENTF_XUP, XBUTTON2)
    );
}

#[test]
fn release_all_emits_only_pressed_keys() {
    let mut fake = CountingInjector::new();

    fake.inject(key(0x1E, false, true)).unwrap(); // A down
    fake.inject(key(0x30, false, true)).unwrap(); // B down
    fake.inject(key(0x2E, false, true)).unwrap(); // C down
    fake.inject(key(0x2E, false, false)).unwrap(); // C up —— 已释放，不该再发

    let from = fake.events().len();
    fake.release_all().unwrap();

    assert_eq!(
        released_keys(&fake, from),
        vec![(0x1E, false), (0x30, false)]
    );
}

#[test]
fn release_all_keeps_the_extended_flag_of_held_keys() {
    let mut fake = CountingInjector::new();

    fake.inject(key(0x48, true, true)).unwrap(); // 扩展的 Up 方向键

    let from = fake.events().len();
    fake.release_all().unwrap();

    assert_eq!(released_keys(&fake, from), vec![(0x48, true)]);
}

#[test]
fn release_all_is_idempotent() {
    let mut fake = CountingInjector::new();
    fake.inject(key(0x1E, false, true)).unwrap();

    fake.release_all().unwrap();
    let after_first = fake.events().len();

    fake.release_all().unwrap();

    assert_eq!(fake.events().len(), after_first);
}

#[test]
fn release_all_releases_held_mouse_buttons() {
    let mut fake = CountingInjector::new();

    fake.inject(button(Button::Left, true)).unwrap();
    fake.inject(button(Button::X2, true)).unwrap();
    fake.inject(button(Button::Right, true)).unwrap();
    fake.inject(button(Button::Right, false)).unwrap(); // 已松开

    let from = fake.events().len();
    fake.release_all().unwrap();

    assert_eq!(
        released_buttons(&fake, from),
        vec![Button::Left, Button::X2],
        "只释放仍按住的键，且顺序确定"
    );
}

#[test]
fn release_all_event_releases_held_state() {
    let mut fake = CountingInjector::new();

    fake.inject(key(0x1E, false, true)).unwrap();
    fake.inject(button(Button::Middle, true)).unwrap();

    let from = fake.events().len();
    fake.inject(InputEvent::ReleaseAll).unwrap();

    assert_eq!(released_keys(&fake, from), vec![(0x1E, false)]);
    assert_eq!(released_buttons(&fake, from), vec![Button::Middle]);

    // 第二次 ReleaseAll 没有可释放的状态，不应再产生事件。
    let after_first = fake.events().len();
    fake.inject(InputEvent::ReleaseAll).unwrap();
    assert_eq!(fake.events().len(), after_first);
    assert_eq!(released_keys(&fake, after_first), vec![]);
    assert_eq!(released_buttons(&fake, after_first), vec![]);
}

#[test]
fn counting_injector_records_events_in_order() {
    let mut fake = CountingInjector::new();

    let move_event = InputEvent::Move { x: 1, y: 2 };
    let wheel_event = InputEvent::Wheel {
        delta: -120,
        horizontal: true,
    };

    fake.inject(move_event).unwrap();
    fake.inject(wheel_event).unwrap();
    fake.inject(key(0x1E, false, true)).unwrap();

    assert_eq!(
        fake.events(),
        &[move_event, wheel_event, key(0x1E, false, true)]
    );
    assert_eq!(fake.release_all_calls(), 0);
}

#[test]
fn real_injector_release_all_is_a_no_op_when_nothing_is_held() {
    // 没有按住任何键时 `release_all` 提前返回，不会调用 SendInput：
    // 这个测试在无桌面的构建机上也是安全的。
    let mut injector = SendInputInjector::new();

    assert!(injector.release_all().is_ok());
    assert!(injector.release_all().is_ok());
}

#[test]
fn real_injector_handles_release_all_event_without_held_state() {
    let mut injector = SendInputInjector::new();

    assert!(injector.inject(InputEvent::ReleaseAll).is_ok());
}

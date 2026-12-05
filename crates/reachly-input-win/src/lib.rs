//! Windows 输入：控端 Raw Input 捕获与受控端 `SendInput` 注入。
//!
//! 本 crate 是 M3 输入链路的 Win32 半边，两块互不依赖：
//!
//! - **控端**（[`RawInputCapture`]）：窗口有焦点时从 `WM_INPUT` 读键鼠，把相对
//!   鼠标位移换成客户区坐标、再压成协议要求的归一化 `0..=65535`；[`Coalescer`]
//!   把高频 Move 合并到最新，其余事件保序不丢。
//! - **受控端**（[`SendInputInjector`]）：把 ctrl 通道收到的
//!   [`reachly_protocol::input::InputEvent`] 翻译成 `SendInput`，键盘只发扫描码。
//!
//! 与 OS 强耦合的部分集中在 [`RawInputCapture`] 与 [`SendInputInjector`]；纯映射
//! 函数（[`client_to_normalized`]、[`to_absolute`]、[`scancode_flags`]、
//! [`button_mouse_flags`]）可脱离桌面单测，注入桥接则用 [`CountingInjector`] 这个
//! fake 验证。

pub mod capture;
pub mod coalesce;
pub mod error;
pub mod geometry;
pub mod inject;

pub use capture::{MAX_PENDING_EVENTS, RawInputCapture, cursor_position};
pub use coalesce::Coalescer;
pub use error::InputError;
pub use geometry::{ABSOLUTE_MAX, Viewport, client_to_normalized, to_absolute};
pub use inject::{
    CountingInjector, Injector, SendInputInjector, button_mouse_flags, scancode_flags,
};

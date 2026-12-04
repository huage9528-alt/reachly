//! Windows 输入注入（受控端）。
//!
//! 本 crate 是 `reachly-input-win` 的注入半边：把 ctrl 通道收到的
//! [`reachly_protocol::input::InputEvent`] 翻译成 Win32 `SendInput`。控端侧的
//! Raw Input 捕获会加进同一个 crate 的另一个模块（后续任务）。
//!
//! 与 OS 强耦合的部分集中在 [`SendInputInjector`]；纯映射函数
//! （[`to_absolute`]、[`scancode_flags`]、[`button_mouse_flags`]）可脱离桌面
//! 单测，注入桥接则用 [`CountingInjector`] 这个 fake 验证。

pub mod error;
pub mod geometry;
pub mod inject;

pub use error::InputError;
pub use geometry::{ABSOLUTE_MAX, to_absolute};
pub use inject::{
    CountingInjector, Injector, SendInputInjector, button_mouse_flags, scancode_flags,
};

//! 输入错误：注入失败、捕获注册失败与剪贴板读写失败。

use std::fmt;

/// 剪贴板操作失败的 Win32 调用。
///
/// 错误信息里带上是哪一步失败，现场日志才能区分「剪贴板被占用」和「内存不够」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardStage {
    /// `EmptyClipboard`：清空剪贴板的旧内容。
    Empty,
    /// `GlobalAlloc`：为 UTF-16 文本分配可移动全局内存。
    Allocate,
    /// `GlobalLock`：锁定全局内存以读写。
    Lock,
    /// `GetClipboardData`：取出 `CF_UNICODETEXT`。
    GetData,
    /// `SetClipboardData`：把文本交给剪贴板。
    SetData,
}

impl fmt::Display for ClipboardStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "EmptyClipboard",
            Self::Allocate => "GlobalAlloc",
            Self::Lock => "GlobalLock",
            Self::GetData => "GetClipboardData",
            Self::SetData => "SetClipboardData",
        })
    }
}

/// 输入层失败。
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum InputError {
    /// `SendInput` 没有把整批事件交给系统。
    ///
    /// `inserted == 0` 表示整批被拒绝，常见原因是 UIPI / 锁屏：注入线程不在
    /// 目标进程所在的完整性级别或不是当前输入桌面。`code` 是 `GetLastError()`。
    #[error("SendInput inserted {inserted} of {expected} events (win32 error {code})")]
    SendInput {
        /// 请求插入的事件条数。
        expected: u32,
        /// 系统实际接受的条数。
        inserted: u32,
        /// `GetLastError()` 的错误码；`SendInput` 部分接受时它没有意义。
        code: u32,
    },

    /// `RegisterRawInputDevices` 拒绝了鼠标/键盘的注册。
    ///
    /// 捕获器拿不到 `WM_INPUT` 时控端无法发送任何输入；调用方应当把它当致命
    /// 错误。`hresult` 是 Win32 错误经 `HRESULT_FROM_WIN32` 转换后的值（例如
    /// `0x80070005` 即 `ERROR_ACCESS_DENIED`），便于日志里直接对照系统文档。
    #[error("RegisterRawInputDevices failed (hresult {hresult:#010x})")]
    RegisterRawInput {
        /// `RegisterRawInputDevices` 返回的 HRESULT。
        hresult: i32,
    },

    /// `OpenClipboard` 连续两次失败：剪贴板被另一个进程长期占用。
    ///
    /// 打开剪贴板是全局独占的，编辑器、输入法等在粘贴瞬间也会打开它。调用方
    /// 可以把它当瞬时错误：换一个轮询周期再试。
    #[error("OpenClipboard failed after {attempts} attempts (win32 error {code})")]
    ClipboardOpen {
        /// 实际尝试次数（当前实现最多两次）。
        attempts: u32,
        /// 最后一次 `GetLastError()`。
        code: u32,
    },

    /// 读剪贴板失败：格式查到了但系统拒绝交出数据，或全局内存无法锁定。
    #[error("clipboard read failed at {stage} (win32 error {code})")]
    ClipboardRead {
        /// 失败的 Win32 调用。
        stage: ClipboardStage,
        /// `GetLastError()`。
        code: u32,
    },

    /// 写剪贴板失败；剪贴板可能已经被 `EmptyClipboard` 清空。
    #[error("clipboard write failed at {stage} (win32 error {code})")]
    ClipboardWrite {
        /// 失败的 Win32 调用。
        stage: ClipboardStage,
        /// `GetLastError()`。
        code: u32,
    },

    /// 文本超过单条同步上限（UTF-8 字节）。
    ///
    /// 写入路径在打开剪贴板之前就拒绝；读取路径在解码时检查，不会为超限内容
    /// 分配 `String`。上限由 [`crate::MAX_CLIP_BYTES`] 定义。
    #[error("clipboard text is {len} bytes, over the {max}-byte limit")]
    ClipboardTooLarge {
        /// 实际（读）或请求写入（写）的 UTF-8 字节数。
        len: usize,
        /// 允许的上限，见 [`crate::MAX_CLIP_BYTES`]。
        max: usize,
    },
}

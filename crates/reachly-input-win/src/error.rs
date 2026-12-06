//! 输入错误：注入失败、捕获注册失败与剪贴板读写失败。

use std::fmt;

/// 剪贴板操作失败的 Win32 调用。
///
/// 错误信息里带上是哪一步失败，现场日志才能区分「剪贴板被占用」和「内存不够」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardStage {
    /// `GetClipboardData`：格式存在，但拿不到数据句柄（延迟渲染/所有者未响应）。
    GetData,
    /// `EmptyClipboard`：清空剪贴板的旧内容。
    Empty,
    /// `GlobalAlloc`：为 UTF-16 文本分配可移动全局内存。
    Allocate,
    /// `GlobalLock`：锁定全局内存以读写。
    Lock,
    /// `SetClipboardData`：把文本交给剪贴板。
    SetData,
}

impl fmt::Display for ClipboardStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::GetData => "GetClipboardData",
            Self::Empty => "EmptyClipboard",
            Self::Allocate => "GlobalAlloc",
            Self::Lock => "GlobalLock",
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

    /// `OpenClipboard` 失败：剪贴板被另一个进程占用。
    ///
    /// 打开剪贴板是全局独占的，编辑器、输入法等在粘贴瞬间也会打开它。本模块
    /// **不**在内部等待重试，调用方应把它当瞬时错误，按自己的轮询节奏稍后再试。
    #[error("OpenClipboard failed (win32 error {code})")]
    ClipboardOpen {
        /// `GetLastError()`。
        code: u32,
    },

    /// 读剪贴板失败：`GetClipboardData` 拿到了句柄，但全局内存无法锁定。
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

    /// 文本里含内嵌 NUL，写入已拒绝。
    ///
    /// `CF_UNICODETEXT` 以 NUL 结尾，接收方读到第一个 NUL 就停；允许写出内嵌 NUL
    /// 会让往返读写静默截断，所以在打开剪贴板之前拒绝。
    #[error("clipboard text contains an interior NUL at byte {offset}")]
    ClipboardInteriorNul {
        /// 第一个内嵌 NUL 的字节偏移。
        offset: usize,
    },

    /// 文本超过单条同步上限（UTF-8 字节）。
    ///
    /// 写入路径在打开剪贴板之前就拒绝；读取路径在解码时检查，不会为超限内容
    /// 分配 `String`。读到的缓冲大到可以在解码前就判定超限时，`len` 是可证明的
    /// 下界（UTF-16 码元数，每个码元至少产生 1 个 UTF-8 字节），不是精确字节数。
    /// 上限由 [`crate::MAX_CLIP_BYTES`] 定义。
    #[error("clipboard text is {len} bytes, over the {max}-byte limit")]
    ClipboardTooLarge {
        /// 实际（写）或解码得到的（读）UTF-8 字节数；读路径提前拒绝时是下界。
        len: usize,
        /// 允许的上限，见 [`crate::MAX_CLIP_BYTES`]。
        max: usize,
    },

    /// `SetWindowsHookExW(WH_KEYBOARD_LL)` 失败，或本进程已经装过一个钩子。
    ///
    /// 调用方必须回退到 Raw Input 键盘路径（系统快捷键发不出去，但普通输入不受影响）。
    /// `code == 0` 表示「本进程已有一个钩子」，否则是 `GetLastError()`。
    #[error("low-level keyboard hook unavailable (win32 error {code})")]
    KeyHook {
        /// `GetLastError()`；`0` 表示钩子已被占用。
        code: u32,
    },
}

//! 输入错误：注入失败与捕获注册失败。

/// 输入层失败。
#[derive(Debug, thiserror::Error)]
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
}

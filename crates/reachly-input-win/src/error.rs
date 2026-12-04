//! 注入错误。

/// 注入失败。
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
}

//! 显示器电源：向桌面广播 `WM_SYSCOMMAND / SC_MONITORPOWER`，让显示器进入睡眠或恢复。
//!
//! 这是**尽力而为**的用户态请求，不是虚拟显示器：显示器/驱动可以忽略它；本地键鼠（以及远端
//! 注入的输入）会把它重新点亮。调用方（`reachly-client::screen`）负责在输入后再次关闭，并在
//! 无法投递时降级。这里只做一次同步投递，成功与否由返回值区分。

use windows::Win32::Foundation::{GetLastError, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    HWND_BROADCAST, SC_MONITORPOWER, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SYSCOMMAND,
};

/// 显示器电源请求的失败。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PowerError {
    /// `SendMessageTimeoutW` 没有把消息投递出去（通常是被 UIPI/会话隔离拒绝）。
    #[error("the display power request could not be delivered (Win32 error {0})")]
    Send(u32),
}

/// 请求显示器进入睡眠（`on = false`）或恢复（`on = true`）。
pub fn set_display(on: bool) -> Result<(), PowerError> {
    let mut result = 0usize;
    // SAFETY: HWND_BROADCAST 是 Win32 预定义句柄；wparam/lparam 是标量；`result` 是本地 out
    // 参数，在同步调用期间有效。`SMTO_ABORTIFHUNG` + 200 ms 只限制投递等待，不改变消息内容；
    // 200 ms 是 UI tick 能承受的上限，正常投递在微秒级完成。
    let delivered = unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SYSCOMMAND,
            WPARAM(SC_MONITORPOWER as usize),
            LPARAM(power_lparam(on)),
            SMTO_ABORTIFHUNG,
            200,
            Some(&mut result),
        )
    };
    if delivered.0 == 0 {
        // SAFETY: GetLastError 只读当前线程的最后错误码。
        return Err(PowerError::Send(unsafe { GetLastError().0 }));
    }
    Ok(())
}

/// `SC_MONITORPOWER` 的 `lParam`：`2` 关闭，`-1` 打开（Win32 文档的取值）。
fn power_lparam(on: bool) -> isize {
    if on { -1 } else { 2 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_maps_to_two_and_on_maps_to_minus_one() {
        assert_eq!(power_lparam(false), 2);
        assert_eq!(power_lparam(true), -1);
    }

    #[test]
    fn the_error_mentions_the_display_request() {
        let message = PowerError::Send(5).to_string();
        assert!(message.contains("display"), "{message}");
    }
}

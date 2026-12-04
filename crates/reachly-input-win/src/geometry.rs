//! 归一化坐标 → `SendInput` 绝对坐标。
//!
//! 协议里的鼠标坐标是 `0..=65535` 的归一化 `u16`；`MOUSEEVENTF_ABSOLUTE`
//! （配合 `MOUSEEVENTF_VIRTUALDESK`）要求的正是同一标度的绝对坐标，所以这里
//! 不做缩放，只把类型换成 Win32 需要的 `i32`，并把范围钳在协议约定的两端。

/// `MOUSEEVENTF_ABSOLUTE` 坐标轴的最大值，也是归一化 `u16` 的上界。
pub const ABSOLUTE_MAX: i32 = 65535;

/// 把归一化坐标映射成虚拟桌面绝对坐标。
///
/// `u16` 本身已经限定了范围；钳制让「输出必在 `0..=ABSOLUTE_MAX`」这条不变量
/// 在签名被放宽时仍然成立，也挡住把越界值当 `i32` 用的误用。
pub fn to_absolute(x: u16, y: u16) -> (i32, i32) {
    (
        i32::from(x).clamp(0, ABSOLUTE_MAX),
        i32::from(y).clamp(0, ABSOLUTE_MAX),
    )
}

//! 坐标映射：控端客户区像素 → 协议归一化坐标，归一化坐标 → `SendInput` 绝对坐标。
//!
//! 协议里的鼠标坐标是 `0..=65535` 的归一化 `u16`；`MOUSEEVENTF_ABSOLUTE`
//! （配合 `MOUSEEVENTF_VIRTUALDESK`）要求的正是同一标度的绝对坐标。
//!
//! 两端方向相反但标度相同：控端用 [`client_to_normalized`] 把窗口客户区里的
//! 像素坐标压进 `0..=65535`，受控端用 [`to_absolute`] 原样交给 Win32——中间
//! 不做缩放，分辨率与 DPI 变化因此不影响正确性（spec §3.7）。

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

/// 把客户区像素坐标映射成协议要求的归一化坐标 `0..=65535`。
///
/// 精确规则（调用方依赖这些边界行为，改动即破坏协议兼容性）：
///
/// 客户区的像素矩形是 `[0, w-1] × [0, h-1]`，**四个方向对称**：
///
/// - `w == 0` 或 `h == 0`：客户区没有面积（最小化、初始化前），返回 `None`。
/// - `px` 不在 `0..=w-1` 内，或 `py` 不在 `0..=h-1` 内：返回 `None`。
///   负值是窗口边框/标题栏/别的窗口，`>= w`/`>= h` 是右/下边框，二者都在客户区
///   之外，同样不钳制。
/// - 矩形内的像素按 `round(px * 65535 / (w - 1))` 映射（四舍五入到最近）。
///   像素 `0` 精确映射到 `0`，像素 `w-1` 精确映射到 `65535`；宽或高为 `1` 的轴
///   只有一个像素，该轴恒为 `0`。
///
/// 越界一律拒绝而不是钳制：钳制会把落在标题栏/边框上的点击「钉」到画面边缘
/// （受控端在边缘点一下），这与「光标不在客户区」的真实语义不符。调用方在
/// 报文越界时跳过这次 Move 即可——受控端光标的最后一次有效位置才是正确的。
///
/// 返回值始终在 `0..=65535` 内，下游 [`to_absolute`] 不需要再钳制。
pub fn client_to_normalized(px: i32, py: i32, w: u32, h: u32) -> Option<(u16, u16)> {
    if w == 0 || h == 0 || px < 0 || py < 0 {
        return None;
    }
    // 上面已排除负值，`i32` 的正半边完全落在 `u32` 内，转换不截断。
    let px = px as u32;
    let py = py as u32;
    if px >= w || py >= h {
        return None;
    }
    Some((normalize_axis(px, w), normalize_axis(py, h)))
}

/// 单轴映射：把 `0..=len-1` 的像素下标线性映射到 `0..=65535`，四舍五入。
///
/// 调用方必须保证 `pixel < len`；`len == 1` 时唯一像素映射到 0。
fn normalize_axis(pixel: u32, len: u32) -> u16 {
    if len <= 1 {
        return 0;
    }
    debug_assert!(pixel < len);
    let span = u64::from(len - 1);
    let max = u64::from(u16::MAX);
    // `pixel <= len - 1`，乘积 ≤ (2^32 - 2) * 65535 < 2^48，u64 不会溢出。
    let scaled = (u64::from(pixel) * max + span / 2) / span;
    // 不变量：`scaled <= 65535`（端点精确、四舍五入不可能越过端点），转换无损。
    debug_assert!(scaled <= max);
    scaled as u16
}

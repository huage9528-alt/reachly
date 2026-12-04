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
/// - `w == 0` 或 `h == 0`：客户区没有面积（最小化、初始化前），返回 `None`。
/// - `px < 0` 或 `py < 0`：光标在客户区左侧/上方之外（窗口边框或别的窗口），
///   返回 `None`，不钳成 0——把窗口外的位置当成窗口左上角会让受控端光标乱跳。
/// - 其余情况（**包括** `px >= w`、`py >= h`）先把坐标钳到 `0..=w-1`、
///   `0..=h-1`，再按 `round(px * 65535 / (w - 1))` 映射（四舍五入到最近）。
///   于是像素 `0` 精确映射到 `0`，像素 `w-1` 精确映射到 `65535`；宽或高为
///   `1` 的轴只有一个像素，该轴恒为 `0`。
///
/// 右/下越界钳制而不是拒绝，是因为 `WM_INPUT` 到达时窗口仍有焦点，鼠标贴着
/// 右/下边缘移动时客户区坐标可能因 DPI 取整短暂等于宽/高；这是边界误差，
/// 不是「光标在窗口外」。左侧/上方没有对应的取整误差，出现负值就是真的在
/// 客户区外。
///
/// 返回值始终在 `0..=65535` 内，下游 [`to_absolute`] 不需要再钳制。
pub fn client_to_normalized(px: i32, py: i32, w: u32, h: u32) -> Option<(u16, u16)> {
    if w == 0 || h == 0 || px < 0 || py < 0 {
        return None;
    }
    // 两个轴独立映射；`px as u32` 不会截断，因为上面已排除负值（i32 的正半
    // 边完全落在 u32 内）。
    Some((normalize_axis(px as u32, w), normalize_axis(py as u32, h)))
}

/// 单轴映射：把 `0..=len-1` 的像素下标线性映射到 `0..=65535`，四舍五入。
fn normalize_axis(pixel: u32, len: u32) -> u16 {
    if len <= 1 {
        return 0;
    }
    let span = u64::from(len - 1);
    let max = u64::from(u16::MAX);
    // `pixel` 最多 `len - 1`，所以乘积 ≤ (2^32 - 2) * 65535 < 2^48，u64 不会溢出。
    let scaled = (u64::from(pixel.min(len - 1)) * max + span / 2) / span;
    // 不变量：`scaled <= 65535`（端点精确、四舍五入不可能越过端点），转换无损。
    debug_assert!(scaled <= max);
    scaled as u16
}

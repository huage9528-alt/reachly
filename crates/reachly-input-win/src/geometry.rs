//! 坐标映射：控端客户区像素 → 协议归一化坐标，归一化坐标 → `SendInput` 绝对坐标。
//!
//! 协议里的鼠标坐标是 `0..=65535` 的归一化 `u16`；`MOUSEEVENTF_ABSOLUTE`
//! （配合 `MOUSEEVENTF_VIRTUALDESK`）要求的正是同一标度的绝对坐标。
//!
//! 两端方向相反但标度相同：控端用 [`client_to_normalized`] 把窗口里**实际显示视频**
//! 的那个矩形（渲染器居中留黑边后的 [`Viewport`]）压进 `0..=65535`，受控端用
//! [`to_absolute`] 原样交给 Win32——中间不做缩放，分辨率与 DPI 变化因此不影响正确性
//! （spec §3.7）。

/// `MOUSEEVENTF_ABSOLUTE` 坐标轴的最大值，也是归一化 `u16` 的上界。
pub const ABSOLUTE_MAX: i32 = 65535;

/// 视频在客户区里实际占据的矩形（像素），即渲染器 letterbox / pillarbox 后的画面区域。
///
/// 控端渲染按视频宽高比把画面居中放入客户区，剩余部分是黑边。输入必须按这个矩形
/// 映射而不是整个客户区：否则窗口比例与视频比例不一致时（用户拉伸窗口、受控端不是
/// 16:9），移动与点击都会等比错位，点在黑边上还会被钉到画面边缘。
///
/// 坐标是客户区像素；`width`/`height` 为 0 表示「还没有画面」（第一帧呈现之前）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Viewport {
    /// 左边缘（客户区像素）。
    pub x: u32,
    /// 上边缘（客户区像素）。
    pub y: u32,
    /// 画面宽度（像素）。
    pub width: u32,
    /// 画面高度（像素）。
    pub height: u32,
}

impl Viewport {
    /// 构造一个视频矩形。
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// 矩形没有面积：没有可映射的视频区域。
    pub fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// 客户区像素 `(px, py)` 是否落在视频矩形内（含边缘像素）。
    ///
    /// 用 `i64` 做减法，避免 `i32` 坐标与 `u32` 偏移在极端尺寸下溢出。
    pub fn contains(self, px: i32, py: i32) -> bool {
        if self.is_empty() {
            return false;
        }
        let dx = i64::from(px) - i64::from(self.x);
        let dy = i64::from(py) - i64::from(self.y);
        dx >= 0 && dy >= 0 && dx < i64::from(self.width) && dy < i64::from(self.height)
    }
}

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

/// 把窗口客户区里的像素坐标映射成协议要求的归一化坐标 `0..=65535`。
///
/// `viewport` 是渲染器实际绘制视频的矩形（[`Viewport`]），不是整个客户区。精确规则
/// （调用方依赖这些边界行为，改动即破坏协议兼容性）：
///
/// 视频矩形的像素是 `[x, x+w-1] × [y, y+h-1]`，**四个方向对称**：
///
/// - `width == 0` 或 `height == 0`：还没有画面（第一帧呈现之前、窗口最小化），返回 `None`。
/// - `px` 不在 `x..=x+w-1` 内，或 `py` 不在 `y..=y+h-1` 内：返回 `None`。落在黑边上的
///   点不是画面里的点，不能钳到边缘。
/// - 矩形内的像素按 `round((px - x) * 65535 / (w - 1))` 映射（四舍五入到最近）。
///   矩形左/上边缘精确映射到 `0`，右/下边缘精确映射到 `65535`；宽或高为 `1` 的轴
///   只有一个像素，该轴恒为 `0`。
///
/// 越界一律拒绝而不是钳制：钳制会把黑边上的点击「钉」到画面边缘（受控端在边缘点
/// 一下），这与「光标不在画面上」的真实语义不符。调用方在报文越界时跳过这次 Move
/// 即可——受控端光标的最后一次有效位置才是正确的。
///
/// 返回值始终在 `0..=65535` 内，下游 [`to_absolute`] 不需要再钳制。
pub fn client_to_normalized(px: i32, py: i32, viewport: Viewport) -> Option<(u16, u16)> {
    if !viewport.contains(px, py) {
        return None;
    }
    // `contains` 已保证两个差值都在 `0..width` / `0..height` 内，转换不截断。
    let dx = (i64::from(px) - i64::from(viewport.x)) as u32;
    let dy = (i64::from(py) - i64::from(viewport.y)) as u32;
    Some((
        normalize_axis(dx, viewport.width),
        normalize_axis(dy, viewport.height),
    ))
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

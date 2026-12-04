//! Reachly 控端（controller）：Win32 窗口 + D3D11 NV12 渲染。
//!
//! # 范围
//!
//! 本 crate 负责控端的**画面通路**：创建一个 `WS_OVERLAPPEDWINDOW`、一个 flip-model DXGI
//! swapchain，把解码器给出的 NV12 纹理用 D3D11 shader 转成 RGB 画到窗口上（保持比例、黑边、
//! VSync），并在 [`pipeline`] 里把传输层的最新 access unit 接到解码与呈现：
//!
//! ```text
//! VideoReceiver::recv -> LatestSlot -> H264Decoder -> DecodedFrame{texture,width,height}
//!                                              -> RenderTarget::present_nv12_visible
//! ```
//!
//! 输入捕获与转发在同一线程上发生：窗口把 `WM_INPUT` 收集成 [`reachly_protocol::input::InputEvent`]，
//! [`input::InputForwarder`] 合并移动、每条事件编码成一条记录后丢进有界队列，由 tokio 任务
//! 写入 `ctrl` DataChannel。失焦、关窗与会话结束都会发 `ReleaseAll`，避免受控端残留按住的键。
//! 光标叠加属于后续里程碑；网络/会话装配由 Task 8 的 bin 完成。
//!
//! # 线程模型（计划裁定 R2）
//!
//! 窗口、D3D11 立即上下文、解码与呈现全部在**同一个线程**上：
//!
//! - [`Window`] 与 [`RenderTarget`] 都不是 `Send`/`Sync`；
//! - 消息循环由调用方驱动，[`Window::pump`] 只排空当前消息、绝不阻塞；
//! - 每帧的顺序是 `pump` → 需要时 `resize` → 解码 → `present_nv12_visible`（`Present(1, 0)`
//!   等 VSync，天然就是帧节奏）；
//! - 网络收流留在 tokio 线程，通过容量 1 的「最新帧槽」交接，不阻塞窗口线程。
//!
//! 没有隐藏的渲染线程。解码器（`reachly-decode-win`）要求该线程先初始化 COM（MTA），
//! 并在创建解码器时使用 [`RenderTarget::device`] 返回的同一块 D3D11 设备（设备已按
//! `D3D11_CREATE_DEVICE_VIDEO_SUPPORT` 创建）。[`ControllerPipeline`] 把这套约束、
//! 「最新帧生效」的槽与统计封装成一个阻塞式 `run` 循环。
//!
//! # 可读的启动错误
//!
//! shader 在启动期用 `D3DCompile` 运行时编译（计划裁定 R4）。缺少 `d3dcompiler_47.dll` 或
//! HLSL 编译失败都会变成 [`RenderError`] 的明确变体，而不是 panic 或黑窗口。

pub mod input;
pub mod pipeline;
pub mod renderer;
pub mod stats;
pub mod window;

pub use input::{ForwardStats, InputForwarder, TEST_INPUT_SCRIPT, feed_test_input};
pub use pipeline::{ControllerPipeline, ControllerStats, ExitReason, LatestSlot, PipelineError};
pub use renderer::{
    AdapterInfo, AspectFit, LumaStats, NV12_SHADER_HLSL, Rect, RenderError, RenderTarget,
    nv12_uv_scale,
};
pub use stats::RollingStats;
pub use window::{InputBuffer, Pump, Window, WindowError};

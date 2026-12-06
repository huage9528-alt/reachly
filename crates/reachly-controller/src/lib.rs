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
//!
//! M4 在此之上加了体验层：[`window::hotkey_for`] 识别 `Ctrl+Alt+1..9`（吞掉按键、单独直接发
//! `SelectDisplay`），[`window::display_title`] 把受控端下发的显示器列表变成
//! `Reachly — 显示器 active+1/count` 标题，[`clipboard`] 用 `clip` DataChannel 双向同步本机剪贴板
//! 文本（序列号防回环），[`stats::SessionSummary`] 把 RTT/丢包/码率档位与热键、剪贴板计数供
//! 1 Hz 统计行使用（缺失测量显示 `unknown`）。M5 起 [`window::window_title`] 在 selected candidate
//! pair 走 TURN 时追加 `— 中继模式·画质已降低`，1 Hz 行同时输出 `relay=true|false|unknown`；离开
//! 中继后标题恢复。光标叠加属于后续里程碑；网络/会话装配在 [`app`]（bin 只做进程级装配）。
//!
//! # 线程模型（计划裁定 R2）
//!
//! 窗口、D3D11 立即上下文、解码与呈现全部在**同一个线程**上：
//!
//! - [`Window`] 与 [`RenderTarget`] 都不是 `Send`/`Sync`；
//! - 消息循环由调用方驱动，[`Window::pump`] 只排空当前消息、绝不阻塞；
//! - 每帧的顺序是 `pump` → 需要时 `resize` → 解码 → `present_nv12_visible`（M8 起默认
//!   `Present(0, 0)` + 有界帧延迟等待，不再阻塞一整个垂直同步周期）；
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

pub mod app;
pub mod clipboard;
pub mod input;
pub mod overlay;
pub mod pipeline;
pub mod renderer;
pub mod stats;
pub mod window;

pub use app::{
    AppError, ControllerOptions, ControllerOutput, EventOutput, StdoutOutput, init_logging,
    parse_auth_line, parse_options, print_usage, run, spawn_control_watcher,
};
pub use clipboard::{
    CLIPBOARD_POLL_INTERVAL, ClipboardOps, ClipboardPoll, ClipboardSync, ClipboardWorker,
};
pub use input::{ForwardStats, InputForwarder, TEST_INPUT_SCRIPT, feed_test_input};
pub use overlay::{OVERLAY_COLOR_KEY, Overlay, OverlayError, pill_label, pill_rect};
pub use pipeline::{
    ControllerPipeline, ControllerStats, ExitReason, LatestSlot, PipelineError, PipelineHooks,
};
pub use renderer::{
    AdapterInfo, AspectFit, LumaStats, NV12_SHADER_HLSL, Rect, RenderError, RenderTarget,
    nv12_uv_scale,
};
pub use stats::{
    BITRATE_TIERS_BPS, ControllerCounters, ControllerCounts, LinkSample, LinkSampler, RollingStats,
    SessionSummary, bitrate_tier, format_bitrate_tier, format_loss, format_mbps, format_relay,
    format_rtt,
};
pub use window::{
    HotkeyFilter, InputBuffer, KeyRoute, Pump, RELAY_TITLE_SUFFIX, TitleStats, Window, WindowError,
    digit_vk, display_title, fullscreen_rect, hotkey_for, suppress_pointer_events,
    suppresses_pointer, window_title,
};

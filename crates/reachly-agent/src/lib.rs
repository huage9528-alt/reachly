//! Reachly 受控端（agent）：采集 → GPU 色彩转换 → H.264 编码 → WebRTC 发送，外加 ctrl 通道的
//! 键鼠注入。
//!
//! 本 crate 包含画面发送管线、输入注入桥接与受控端 bin；信令与会话装配由 bin 通过
//! `reachly-session` 完成（Task 8）。边界与依赖方向见 AGENTS.md §2：
//! `reachly-agent → capture-win, encode-win, input-win, transport, session, protocol`。bin 通过
//! `reachly-session` 使用信令，不直接依赖 `reachly-signaling`。
//!
//! # 线程模型
//!
//! 采集在 [`reachly_capture_win::CaptureSource`] 自己的线程上完成（WGC 回调 → 最新帧槽）；
//! 色彩转换与编码在专用的编码线程上串行执行（MFT 与 D3D11 立即上下文都有线程亲和性）；只有
//! Annex-B access unit 的发送是 tokio 任务。编码线程与发送任务之间是容量 1 的通道 +
//! `try_send`：网络跟不上就丢帧并计数，绝不排队、绝不阻塞编码线程（AGENTS.md 红线 4/6）。
//!
//! [`input::InputBridge`] 是另一个 tokio 任务：它把 ctrl 通道的记录解码、限速后交给
//! [`reachly_input_win::Injector`]（生产实现是 `SendInput`），因此注入不会阻塞画面路径；
//! 会话结束时它保证调用一次 `release_all`，不会留下按住的键。
//!
//! [`pipeline::run_pipeline`] 把这条循环以 [`pipeline::FrameSource`] / [`pipeline::FrameEncoder`]
//! / [`pipeline::FrameSink`] 三个 trait 抽象出来，测试可以用 fake 覆盖丢帧语义，不需要 GPU。
//!
//! # 状态读取
//!
//! [`AgentCounters`] 可以 `Arc` 共享：管线运行时（包括编码线程阻塞在编码器事件上时）也能随时
//! 读 [`AgentStats`]，不会重复 Task 6 的「run() 阻塞时读不到统计」问题。输入桥接把计数写进
//! 同一份计数器，所以 1 Hz 汇总行只需要一次快照就能同时报告画面与输入。

pub mod input;
pub mod pipeline;
pub mod stats;

pub use input::{Clock, DEFAULT_MAX_EVENTS_PER_SEC, InputBridge, STOP_POLL_INTERVAL, SystemClock};
pub use pipeline::{
    AgentConfig, AgentPipeline, ChannelSink, EncodePipeline, ExitReason, FrameEncoder, FrameSink,
    FrameSource, PipelineError, SAMPLE_CHANNEL_CAPACITY, run_pipeline,
};
pub use stats::{AgentCounters, AgentStats, ENCODE_SAMPLE_WINDOW, RollingStats, StageStatus};

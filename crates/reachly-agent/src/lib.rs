//! Reachly 受控端（agent）：采集 → GPU 色彩转换 → H.264 编码 → WebRTC 发送，外加 ctrl 通道的
//! 键鼠注入、会话控制（切屏）与 `clip` 通道的剪贴板文本同步。
//!
//! 本 crate 包含画面发送管线、输入注入桥接、控制记录分发、剪贴板同步、受控端会话装配
//! （[`app`]）与受控端 bin；信令与会话装配在 [`app`] 模块内通过 `reachly-session` 完成，
//! bin 只做进程级装配（DPI 感知、日志、参数解析、tokio 运行时与退出码映射）。边界与依赖方向
//! 见 AGENTS.md §2：`reachly-agent → capture-win, encode-win, input-win, transport, session,
//! protocol, engine-events`。bin 通过 `reachly-session` 使用信令，不直接依赖
//! `reachly-signaling`。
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
//! 会话结束时它保证调用一次 `release_all`，不会留下按住的键。[`control::CtrlRouter`] 在同一
//! 条记录流上把 M4 的会话控制记录（切屏、关键帧请求、对端误发的 `DisplayList`）分流出来，
//! 交给会话循环，绝不会进入 `SendInput`。
//!
//! [`clipboard::ClipboardSync`] 是第三个 tokio 任务：每 200 ms 轮询本机剪贴板序列号，把非自写
//! 的文本发到 `clip` 通道，并把收到的远端文本写回本机（用写入返回的序列号防止回环）。它通过
//! [`clipboard::ClipboardOps`] 接缝访问系统剪贴板，所以记账逻辑可以在没有真实剪贴板的测试里
//! 验证。
//!
//! [`pipeline::run_pipeline`] 把这条循环以 [`pipeline::FrameSource`] / [`pipeline::FrameEncoder`]
//! / [`pipeline::FrameSink`] 三个 trait 抽象出来，测试可以用 fake 覆盖丢帧语义，不需要 GPU。
//!
//! [`static_scene::StaticScenePolicy`] 是纯状态机（spec §5）：画面连续十次同 hash 时把编码器降到
//! 5 fps / ≤500 kbit/s，输入事件、画面变化或切屏立刻恢复配置帧率。hash 由 `reachly-encode-win`
//! 的 16×16 GPU 降采样读回（每 4 帧一次、1 KiB，属于控制路径回读，不参与画面路径）。
//!
//! [`adaptive::AdaptivePolicy`] 是另一个纯状态机（spec §5）：会话循环每秒把 `TransportStats`
//! 喂给它，弱网（丢包 >5% 或 RTT >150ms 持续 2s）降一档、连续正常 10s 升一档，档位 8/4/2 Mbps，
//! 每档停留 ≥5s。动作经 `AgentPipeline::set_adaptive_bitrate` 交给编码线程，与静态降档共用同一条
//! `EncodeState` 重建路径；两者同时生效时，静态档位决定帧率（5 fps）并给码率封顶（500 kbit/s）。
//!
//! [`relay::RelayPolicy`] 复用同一个 1 Hz 采样：选中 candidate pair 的任一端是 TURN relay 时进入
//! 中继模式，经 `AgentPipeline::set_relay_mode` 把有效设置封顶到 30 fps / 可配置码率上限（默认
//! 8 Mbit/s，受 `--max-bitrate` 约束）；该上限在 `pipeline::StreamRateState::desired` 里**最后**
//! 应用，静态档与自适应档都不能突破。离开中继后恢复配置档位，进入/退出各计数一次并各记一行日志。
//!
//! # 状态读取
//!
//! [`AgentCounters`] 可以 `Arc` 共享：管线运行时（包括编码线程阻塞在编码器事件上时）也能随时
//! 读 [`AgentStats`]，不会重复 Task 6 的「run() 阻塞时读不到统计」问题。输入桥接把计数写进
//! 同一份计数器，所以 1 Hz 汇总行只需要一次快照就能同时报告画面与输入。

mod dpapi;

pub mod adaptive;
pub mod app;
pub mod clipboard;
pub mod control;
pub mod identity;
pub mod input;
pub mod password;
pub mod pipeline;
pub mod relay;
pub mod static_scene;
pub mod stats;

pub use adaptive::{Action, AdaptivePolicy};
pub use app::{
    AgentOptions, AgentOutput, AppError, EventOutput, StdoutOutput, init_logging, parse_options,
    print_usage, run, spawn_stop_watcher,
};
pub use clipboard::{
    CLIPBOARD_POLL_INTERVAL, ClipboardOps, ClipboardPoll, ClipboardSync, ClipboardWorker,
};
pub use control::{
    ControlAction, ControlOffer, ControlSlot, CtrlRoute, CtrlRouter, DisplaySwitchQueue,
    MAX_CONTROL_PER_SEC, display_list_record, select_display,
};
pub use identity::{
    DpapiStore, IdentityError, IdentityStore, LoadedIdentity, MemoryStore, load_or_create,
};
pub use input::{Clock, DEFAULT_MAX_EVENTS_PER_SEC, InputBridge, STOP_POLL_INTERVAL, SystemClock};
pub use password::{
    DpapiPasswordStore, MemoryPasswordStore, PasswordError, PasswordStore,
    validate as validate_password,
};
pub use pipeline::{
    AdaptiveBitrate, AgentConfig, AgentPipeline, ChannelSink, DisplaySwitch, EncodePipeline,
    ExitReason, FrameEncoder, FrameSink, FrameSource, PipelineError, RelayMode,
    SAMPLE_CHANNEL_CAPACITY, SIGNATURE_SAMPLE_EVERY, SourceDevice, SwitchError,
    THROTTLED_FRAME_INTERVAL, run_pipeline, run_pipeline_with, run_pipeline_with_adaptive,
};
pub use relay::{
    RELAY_MAX_BITRATE_BPS, RELAY_MAX_FPS, RelayPolicy, RelayTransition, relay_bitrate_cap,
    relay_cap, relay_label,
};
pub use static_scene::{
    Decision, STATIC_FRAMES_BEFORE_THROTTLE, StaticScenePolicy, StreamSettings, THROTTLE_FPS,
    THROTTLE_MAX_BITRATE_BPS,
};
pub use stats::{
    AgentCounters, AgentStats, ENCODE_SAMPLE_WINDOW, RollingStats, StageStatus, StreamMode,
};

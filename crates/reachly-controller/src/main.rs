//! `reachly-controller`：控端可执行文件，把会话协商、收流、解码与窗口呈现装配起来。
//!
//! # 线程模型
//!
//! 窗口、D3D11 渲染器、解码器与消息循环都在**主线程**上创建和使用（`Window`/`RenderTarget`/
//! `ControllerPipeline` 都不是 `Send`）；网络收流是后台 tokio 任务，通过容量 1 的
//! [`LatestSlot`] 交接最新 access unit，绝不把窗口线程阻塞在网络或解码队列上。
//!
//! ```text
//! tokio worker: VideoReceiver::recv -> LatestSlot::store
//! main thread : Window::pump -> take -> H264Decoder::decode -> present (vsync)
//! main thread : Window::take_input_events -> InputForwarder -> bounded queue (32)
//! tokio task  : bounded queue -> CtrlSender::send (ctrl DataChannel)
//! ```
//!
//! # 退出
//!
//! 用户关闭窗口（`WM_CLOSE`）是正常退出：`ControllerPipeline::run` 返回
//! [`reachly_controller::ExitReason::WindowClosed`]，进程退出码 0。远端流结束（agent 退出、
//! 传输断开）返回 `StreamEnded`，同样以 0 退出并打印最终统计；解码器 surface 错误会以
//! `DecodeFatal` 结束并打印原因，退出码非 0。渲染器/设备错误通过 `?` 上报。
//!
//! 退出前（含上述每条路径）都会**尝试**在 ctrl 通道上补发一条 `ReleaseAll`：失焦时窗口已经发过
//! 一次，关窗与会话结束时这里再发一次。它是 best-effort 的（等待上限见 [`SHUTDOWN_TIMEOUT`]），
//! 不保证一定写到线上——真正兜底的是受控端在 ctrl 通道关闭/会话结束时自己 `release_all()`。
//!
//! `--test-input` 是**仅用于验收**的钩子：ctrl 通道打开后，不经过 Raw Input，直接把
//! [`TEST_INPUT_SCRIPT`] 逐条喂给真实的 [`InputForwarder`]，让单机回环也能证明
//! 「捕获之后」的整条链路（合并 → 编码 → ctrl DataChannel → 受控端注入）。产品路径不读这个
//! 开关；它存在的唯一理由是让验收证据可复现，见 `docs/m3-acceptance.md`。
//!
//! 本文件不含 `unsafe`；控端的 Win32 代码集中在 `reachly-controller` 的库模块（窗口、
//! 渲染器）中，是 AGENTS.md §3 记录的唯一豁免。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use reachly_controller::{
    ControllerPipeline, ControllerStats, ExitReason, ForwardStats, InputForwarder, LatestSlot,
    RenderTarget, TEST_INPUT_SCRIPT, Window, feed_test_input,
};
use reachly_decode_win::DecoderBackend;
use reachly_session::{ControllerSession, SessionError};
use reachly_transport::{AccessUnit, TransportEvent, VideoReceiver};
use tokio::sync::broadcast;
use tracing::{debug, info, warn};

/// Default signaling endpoint (matches the M0 probe and the signaling server default).
const DEFAULT_URL: &str = "ws://127.0.0.1:8080/ws";
/// Window title used when `--title` is omitted.
const DEFAULT_TITLE: &str = "Reachly Controller";
/// Initial client area; the renderer preserves the video aspect ratio inside it.
const WINDOW_WIDTH: u32 = 1280;
const WINDOW_HEIGHT: u32 = 720;
/// How long to wait for the first RTP packet after the SDP/ICE handshake completed.
const REMOTE_TRACK_TIMEOUT: Duration = Duration::from_secs(15);
/// Granularity of the remote-track wait loop (event-driven with a bounded fallback poll).
const TRACK_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// How long to wait for the agent-created `ctrl` channel before giving up on remote control.
///
/// An M2 agent never opens one; after this deadline the controller continues video-only.
const CTRL_OPEN_TIMEOUT: Duration = Duration::from_secs(5);

/// Upper bound on each shutdown wait (ctr writer join, final `ReleaseAll`).
///
/// The peer may stop draining SCTP, in which case a writer blocked in `CtrlSender::send` would
/// wait forever. Every wait at exit is bounded by this and then teardown continues.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

/// Parsed command line.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Options {
    url: String,
    target: String,
    password: String,
    title: String,
    /// Acceptance-only: feed [`TEST_INPUT_SCRIPT`] once the ctrl channel is open.
    test_input: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            url: DEFAULT_URL.to_owned(),
            target: String::new(),
            password: String::new(),
            title: DEFAULT_TITLE.to_owned(),
            test_input: false,
        }
    }
}

fn next_value<I>(args: &mut I, flag: &str) -> Result<String, String>
where
    I: Iterator<Item = String>,
{
    args.next()
        .ok_or_else(|| format!("missing value for `{flag}`"))
}

fn parse_options<I>(args: I) -> Result<Options, String>
where
    I: IntoIterator<Item = String>,
{
    let mut options = Options::default();
    let mut args = args.into_iter();
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--url" => options.url = next_value(&mut args, "--url")?,
            "--target" => options.target = next_value(&mut args, "--target")?,
            "--password" => options.password = next_value(&mut args, "--password")?,
            "--title" => options.title = next_value(&mut args, "--title")?,
            // Boolean flag: no value follows, so it must not consume the next argument.
            "--test-input" => options.test_input = true,
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    if options.url.is_empty() {
        return Err("--url must not be empty".to_owned());
    }
    if options.target.is_empty() {
        return Err("--target <9-digit device id> is required".to_owned());
    }
    if options.password.is_empty() {
        return Err("--password <the agent's one-time password> is required".to_owned());
    }
    if options.title.is_empty() {
        return Err("--title must not be empty".to_owned());
    }
    Ok(options)
}

fn print_usage() {
    println!("Usage: reachly-controller --target <device id> --password <password> [options]");
    println!();
    println!("  --url <ws://host:port/ws>   signaling endpoint (default {DEFAULT_URL})");
    println!("  --target <id>               9-digit device id printed by the agent (required)");
    println!("  --password <pw>             one-time password printed by the agent (required)");
    println!("  --title <text>              window title (default \"{DEFAULT_TITLE}\")");
    println!("  --test-input                acceptance hook: feed a fixed scripted sequence once");
    println!("                              the ctrl channel is open (not for normal use)");
}

fn main() -> std::process::ExitCode {
    init_logging();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args
        .iter()
        .any(|argument| argument == "--help" || argument == "-h")
    {
        print_usage();
        return std::process::ExitCode::SUCCESS;
    }
    let options = match parse_options(args) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("reachly-controller: {message}");
            print_usage();
            return std::process::ExitCode::FAILURE;
        }
    };

    match run(options) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("reachly-controller: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// Everything after CLI parsing: tokio setup, handshake, window and the blocking run loop.
fn run(options: Options) -> Result<(), Box<dyn std::error::Error>> {
    // Acceptance numbers are quoted relative to process start (`--test-input` / m3 record).
    let launched = Instant::now();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    // The session (signaling client + peer connection) must outlive the blocking render loop:
    // dropping it would tear down the WebRTC transport the video pump is reading from.
    let (mut session, video, events, slot) = runtime.block_on(connect(&options))?;
    info!(
        session_id = session.session_id().unwrap_or("<none>"),
        "controller media session ready"
    );
    // Input is part of an M3 controller: wait for the agent-created ctrl channel (spec plan R1).
    // An M2 agent never opens one; after the bounded wait the controller continues video-only
    // instead of exiting, so an M2 agent's screen can still be viewed.
    let ctrl = match runtime.block_on(session.wait_ctrl(CTRL_OPEN_TIMEOUT)) {
        Ok(ctrl) => Some(ctrl),
        Err(SessionError::Timeout { .. }) => {
            // The wait can expire just as the channel opens (or the `CtrlOpened` event was
            // consumed by the handshake loop). Re-check once before degrading: adopting a late
            // sender is what keeps input working instead of leaving the session video-only.
            match session.ctrl_sender() {
                Some(ctrl) => {
                    debug!("the ctrl input channel opened after the wait timed out; adopting it");
                    Some(ctrl)
                }
                None => {
                    warn!(
                        timeout = ?CTRL_OPEN_TIMEOUT,
                        "the agent did not open the ctrl input channel; continuing video-only \
                         without keyboard/mouse input"
                    );
                    None
                }
            }
        }
        Err(error) => {
            return Err(format!("waiting for the ctrl input channel failed: {error}").into());
        }
    };
    let ctrl_open_ms = launched.elapsed().as_millis();
    if ctrl.is_some() {
        info!(elapsed_ms = ctrl_open_ms, "controller input channel ready");
    }

    let mut window = Window::new(&options.title, WINDOW_WIDTH, WINDOW_HEIGHT)?;
    window.enable_input_capture()?;
    let renderer = RenderTarget::new(window.hwnd())?;
    info!(
        adapter = %renderer.adapter().name,
        width = renderer.client_size().0,
        height = renderer.client_size().1,
        "controller renderer ready"
    );
    let pump_slot = Arc::clone(&slot);
    let mut pipeline = ControllerPipeline::new(window, renderer, slot)?;
    // The window thread hands encoded records to this bounded queue; the tokio task writes them
    // to the ctrl channel in order and never blocks the window. Without ctrl (an M2 agent) there
    // is no forwarder and the window's input is simply dropped.
    let (mut input, input_writer) = match ctrl.as_ref() {
        Some(ctrl) => {
            let (input, input_records) = InputForwarder::bounded();
            let writer = runtime.spawn(InputForwarder::drain(input_records, ctrl.clone()));
            (Some(input), Some(writer))
        }
        None => (None, None),
    };
    // The pump must hold the flag the pipeline polls; start it once the pipeline exists and owns
    // the (otherwise frame-holding) latest slot.
    let _pump = runtime.spawn(pump_video(
        video,
        events,
        pipeline.stream_end_flag(),
        pump_slot,
    ));
    // Acceptance-only hook: the channel is open, so the scripted sequence can go through the
    // exact production forwarder and writer task without waiting for a human to type.
    if options.test_input {
        match input.as_mut() {
            Some(input) => {
                info!(
                    events = TEST_INPUT_SCRIPT.len(),
                    "feeding the scripted acceptance input through the real forwarder"
                );
                feed_test_input(input);
            }
            None => warn!(
                "the --test-input hook is ignored: this agent has no ctrl input channel (an M2 \
                 agent?)"
            ),
        }
    }
    let outcome = pipeline.run_with_input(&mut |events| {
        if let Some(input) = input.as_mut() {
            input.on_events(events);
        }
    });
    let input_stats = input
        .as_ref()
        .map(InputForwarder::stats)
        .unwrap_or_default();
    let stats = pipeline.stats();
    // Closing the queue lets the writer task finish. The join is bounded: if the peer stopped
    // draining SCTP, the writer may be blocked in `CtrlSender::send` behind the 16 KiB
    // DataChannel buffer, and closing the transport below is what makes that send fail fast.
    drop(input.take());
    let mut writer = input_writer;
    let mut writer_joined = writer.is_none();
    if let Some(writer) = writer.as_mut() {
        match runtime.block_on(wait_bounded(&mut *writer, SHUTDOWN_TIMEOUT)) {
            Some(Ok(())) => writer_joined = true,
            Some(Err(error)) => {
                writer_joined = true;
                warn!(%error, "the ctrl input writer task did not finish cleanly");
            }
            None => warn!(
                timeout = ?SHUTDOWN_TIMEOUT,
                "the ctrl input writer did not finish; closing the media transport to unblock it"
            ),
        }
    }
    // Window close, stream end and fatal pipeline errors all stop input. Send the final
    // ReleaseAll only when the queue already drained (otherwise it could overtake a record the
    // writer is still sending). It is best effort: the send is bounded and a closed or jammed
    // transport is logged, not waited on. The agent also releases on session loss, which is the
    // real guarantee that no key stays held.
    let final_release_sent = match (writer_joined, ctrl.as_ref()) {
        (true, Some(ctrl)) => {
            match runtime.block_on(wait_bounded(
                ctrl.send(InputForwarder::release_all_record()),
                SHUTDOWN_TIMEOUT,
            )) {
                Some(Ok(())) => {
                    info!("queued the final ReleaseAll after the session ended (best effort)");
                    true
                }
                Some(Err(error)) => {
                    debug!(%error, "sending the final ReleaseAll failed");
                    false
                }
                None => {
                    warn!(
                        timeout = ?SHUTDOWN_TIMEOUT,
                        "sending the final ReleaseAll timed out; it is best effort"
                    );
                    false
                }
            }
        }
        _ => false,
    };
    // Close the peer connection before the last writer wait and before dropping the session, so
    // the agent sees DTLS/ICE close immediately and a blocked DataChannel send fails fast.
    if let Err(error) = runtime.block_on(session.transport().close()) {
        warn!(%error, "closing the media transport failed");
    }
    if !writer_joined && let Some(writer) = writer.as_mut() {
        match runtime.block_on(wait_bounded(&mut *writer, SHUTDOWN_TIMEOUT)) {
            Some(Ok(())) => debug!("the ctrl input writer finished after the transport closed"),
            Some(Err(error)) => warn!(%error, "the ctrl input writer task failed"),
            None => warn!(
                timeout = ?SHUTDOWN_TIMEOUT,
                "the ctrl input writer is still not finished; continuing to exit"
            ),
        }
    }
    drop(writer);
    let reason = outcome?;
    print_summary(
        &options,
        session.session_id(),
        reason,
        stats,
        input_stats,
        ctrl_open_ms,
        final_release_sent,
    );

    drop(session);
    match reason {
        ExitReason::WindowClosed | ExitReason::StreamEnded => Ok(()),
        ExitReason::DecodeFatal => Err("the H.264 decoder cannot continue this stream".into()),
    }
}

/// Wait at most `limit` for `future`; `None` means it did not finish in time.
///
/// Every shutdown wait goes through this so a peer that stops draining SCTP cannot hang the
/// controller's exit.
async fn wait_bounded<F: std::future::Future>(future: F, limit: Duration) -> Option<F::Output> {
    tokio::time::timeout(limit, future).await.ok()
}

/// Connect, negotiate and wait for the remote video track.
async fn connect(
    options: &Options,
) -> Result<
    (
        ControllerSession,
        VideoReceiver,
        broadcast::Receiver<TransportEvent>,
        Arc<LatestSlot<Arc<AccessUnit>>>,
    ),
    Box<dyn std::error::Error>,
> {
    let mut session = ControllerSession::connect(&options.url, &options.target, &options.password)
        .await
        .map_err(|error| format!("connect/negotiate failed: {error}"))?;
    info!(target = %options.target, "controller connected to signaling");

    // Subscribe before negotiating: `RemoteTrackOpened` fires on the first RTP packet and the
    // broadcast channel only delivers events after the subscription.
    let transport = session.transport();
    let mut events = transport.events();
    session
        .negotiate()
        .await
        .map_err(|error| format!("connect/negotiate failed: {error}"))?;

    let started = Instant::now();
    let video = loop {
        if let Some(video) = session.video() {
            break video;
        }
        if started.elapsed() >= REMOTE_TRACK_TIMEOUT {
            return Err(format!(
                "the agent did not send any video within {} s",
                REMOTE_TRACK_TIMEOUT.as_secs()
            )
            .into());
        }
        match tokio::time::timeout(TRACK_POLL_INTERVAL, events.recv()).await {
            Ok(Ok(TransportEvent::RemoteTrackOpened)) => {
                debug!("remote video track opened");
            }
            Ok(Ok(TransportEvent::Failed(reason))) => {
                return Err(format!("media transport failed: {reason}").into());
            }
            Ok(Ok(_)) => {}
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped))) => {
                debug!(skipped, "transport event receiver lagged");
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                return Err("media transport event channel closed".into());
            }
            // Timeout: loop and try `session.video()` again; this also covers an event that was
            // broadcast just before the subscription became effective.
            Err(_) => {}
        }
    };
    info!("remote video receiver ready");

    // The slot is shared with the render loop before any frame is stored; the pump fills it.
    let slot = Arc::new(LatestSlot::new());
    Ok((session, video, events, slot))
}

/// Tokio task: forward every received access unit into the latest-wins slot.
///
/// `VideoReceiver::recv` already implements latest-wins at the transport layer; a second
/// capacity-1 slot keeps the same contract between the async task and the blocking render loop.
/// When the remote stream ends (`recv() == None`) or the transport reports
/// `Disconnected`/`Failed`, the task sets `stream_ended` so `ControllerPipeline::run` returns
/// instead of leaving a frozen window.
async fn pump_video(
    mut video: VideoReceiver,
    mut events: broadcast::Receiver<TransportEvent>,
    stream_ended: Arc<AtomicBool>,
    slot: Arc<LatestSlot<Arc<AccessUnit>>>,
) {
    loop {
        tokio::select! {
            unit = video.recv() => match unit {
                Some(unit) => slot.store(unit),
                None => {
                    stream_ended.store(true, Ordering::Release);
                    debug!("the remote video track ended");
                    return;
                }
            },
            event = events.recv() => match event {
                Ok(TransportEvent::Disconnected) => {
                    stream_ended.store(true, Ordering::Release);
                    debug!("media transport disconnected; ending the stream");
                    return;
                }
                Ok(TransportEvent::Failed(reason)) => {
                    stream_ended.store(true, Ordering::Release);
                    debug!(%reason, "media transport failed; ending the stream");
                    return;
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    debug!(skipped, "transport event receiver lagged");
                }
                Err(broadcast::error::RecvError::Closed) => {
                    // The session object is dropped at shutdown; stop forwarding.
                    stream_ended.store(true, Ordering::Release);
                    return;
                }
            },
        }
    }
}

/// Print the final summary the acceptance record quotes.
fn print_summary(
    options: &Options,
    session_id: Option<&str>,
    reason: ExitReason,
    stats: ControllerStats,
    input: ForwardStats,
    ctrl_open_ms: u128,
    final_release_sent: bool,
) {
    println!();
    println!("==== controller summary ====");
    println!("target         : {}", options.target);
    println!("session        : {}", session_id.unwrap_or("<none>"));
    println!("result         : {reason:?}");
    println!("frames presented: {}", stats.frames_presented);
    println!("frames dropped  : {}", stats.frames_dropped);
    println!("frames decoded  : {}", stats.frames_decoded);
    println!("overwritten     : {}", stats.overwritten);
    println!("input ctrl open : {ctrl_open_ms} ms after launch");
    println!("input sent      : {}", input.sent);
    println!(
        "input dropped   : {} moves, {} events",
        input.dropped_moves, input.dropped_events
    );
    println!(
        "input release   : {}",
        if final_release_sent {
            "sent (best effort)"
        } else {
            "not sent (no ctrl, closed or timed out)"
        }
    );
    println!(
        "decode p50/p95  : {:.2} / {:.2} ms",
        stats.decode_p50_ms, stats.decode_p95_ms
    );
    println!(
        "backend         : {}",
        stats.backend.map_or("none", DecoderBackend::as_str)
    );
    match stats.luma {
        Some(luma) => println!(
            "luma            : min={} max={} mean={:.1} variance={:.1} pixels={} uniform={}",
            luma.min,
            luma.max,
            luma.mean,
            luma.variance,
            luma.pixels,
            luma.is_uniform()
        ),
        None => println!("luma            : n/a (one-shot readback unavailable or not reached)"),
    }
}

/// Install a `RUST_LOG`-driven subscriber; default level `info`.
fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_TITLE, DEFAULT_URL, Options, parse_options};
    use std::time::Duration;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn cli_parses_the_required_arguments_and_optional_overrides() {
        let options = parse_options(args(&[
            "--url",
            "ws://127.0.0.1:18080/ws",
            "--target",
            "123456789",
            "--password",
            "12345678",
            "--title",
            "Reachly M2",
        ]))
        .expect("all options parse");
        assert_eq!(
            options,
            Options {
                url: "ws://127.0.0.1:18080/ws".to_owned(),
                target: "123456789".to_owned(),
                password: "12345678".to_owned(),
                title: "Reachly M2".to_owned(),
                test_input: false,
            }
        );
    }

    #[test]
    fn cli_parses_the_acceptance_hook_without_consuming_a_value() {
        let options = parse_options(args(&[
            "--target",
            "123456789",
            "--password",
            "12345678",
            "--test-input",
        ]))
        .expect("the boolean flag parses");
        assert!(options.test_input);
        assert!(
            !parse_options(args(&["--target", "1", "--password", "x"]))
                .expect("normal flags parse")
                .test_input,
            "the hook is off by default"
        );
    }

    #[test]
    fn the_acceptance_script_moves_clicks_types_and_releases() {
        use reachly_controller::TEST_INPUT_SCRIPT;
        use reachly_protocol::input::{Button, InputEvent};

        assert_eq!(TEST_INPUT_SCRIPT.len(), 7);
        assert_eq!(
            TEST_INPUT_SCRIPT[0],
            InputEvent::Move {
                x: 16_384,
                y: 16_384
            },
            "the first move targets 25% of both axes"
        );
        assert_eq!(
            TEST_INPUT_SCRIPT[1],
            InputEvent::Move {
                x: 49_151,
                y: 39_321
            },
            "the second move targets 75% / 60%"
        );
        assert_eq!(
            TEST_INPUT_SCRIPT[2],
            InputEvent::Button {
                button: Button::Left,
                down: true
            }
        );
        assert_eq!(
            TEST_INPUT_SCRIPT[3],
            InputEvent::Button {
                button: Button::Left,
                down: false
            }
        );
        assert_eq!(
            TEST_INPUT_SCRIPT[4],
            InputEvent::Key {
                scancode: 0x1E,
                extended: false,
                down: true
            }
        );
        assert_eq!(
            TEST_INPUT_SCRIPT[5],
            InputEvent::Key {
                scancode: 0x1E,
                extended: false,
                down: false
            }
        );
        assert_eq!(TEST_INPUT_SCRIPT[6], InputEvent::ReleaseAll);
    }

    #[test]
    fn cli_requires_the_target_password_and_url() {
        assert!(
            parse_options(args(&["--password", "x"]))
                .expect_err("target is required")
                .contains("--target")
        );
        assert!(
            parse_options(args(&["--target", "123456789"]))
                .expect_err("password is required")
                .contains("--password")
        );
        assert!(
            parse_options(args(&["--url", "", "--target", "1", "--password", "x"]))
                .expect_err("url must not be empty")
                .contains("--url")
        );
    }

    #[test]
    fn cli_rejects_unknown_flags_and_missing_values() {
        assert!(
            parse_options(args(&["--bogus"]))
                .expect_err("unknown flag")
                .contains("unknown argument")
        );
        assert!(
            parse_options(args(&["--target"]))
                .expect_err("missing value")
                .contains("missing value")
        );
    }

    #[test]
    fn defaults_are_the_documented_ones() {
        let options = Options::default();
        assert_eq!(options.url, DEFAULT_URL);
        assert_eq!(options.title, DEFAULT_TITLE);
        assert!(options.target.is_empty());
        assert_eq!(super::WINDOW_WIDTH, 1280);
        assert_eq!(super::WINDOW_HEIGHT, 720);
        assert_eq!(super::REMOTE_TRACK_TIMEOUT, Duration::from_secs(15));
    }

    #[tokio::test]
    async fn shutdown_waits_are_bounded_instead_of_hanging() {
        use std::time::Instant;
        use tokio::time::Duration;

        assert_eq!(
            super::wait_bounded(std::future::ready(7), Duration::from_secs(1)).await,
            Some(7),
            "a future that finishes is returned"
        );

        let started = Instant::now();
        let never =
            super::wait_bounded(std::future::pending::<()>(), Duration::from_millis(50)).await;
        assert_eq!(never, None, "a stuck future must time out");
        assert!(started.elapsed() >= Duration::from_millis(50));
        assert!(
            super::SHUTDOWN_TIMEOUT <= Duration::from_secs(2),
            "the exit wait stays close to one second"
        );
    }
}

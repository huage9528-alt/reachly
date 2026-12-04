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
//! ```
//!
//! # 退出
//!
//! 用户关闭窗口（`WM_CLOSE`）是正常退出：`ControllerPipeline::run` 返回
//! [`reachly_controller::ExitReason::WindowClosed`]，进程退出码 0。远端流结束（agent 退出、
//! 传输断开）返回 `StreamEnded`，同样以 0 退出并打印最终统计；解码器 surface 错误会以
//! `DecodeFatal` 结束并打印原因，退出码非 0。渲染器/设备错误通过 `?` 上报。
//!
//! 本文件不含 `unsafe`；控端的 Win32 代码集中在 `reachly-controller` 的库模块（窗口、
//! 渲染器）中，是 AGENTS.md §3 记录的唯一豁免。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use reachly_controller::{
    ControllerPipeline, ControllerStats, ExitReason, LatestSlot, RenderTarget, Window,
};
use reachly_decode_win::DecoderBackend;
use reachly_session::ControllerSession;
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

/// Parsed command line.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Options {
    url: String,
    target: String,
    password: String,
    title: String,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            url: DEFAULT_URL.to_owned(),
            target: String::new(),
            password: String::new(),
            title: DEFAULT_TITLE.to_owned(),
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
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    // The session (signaling client + peer connection) must outlive the blocking render loop:
    // dropping it would tear down the WebRTC transport the video pump is reading from.
    let (session, video, events, slot) = runtime.block_on(connect(&options))?;
    info!(
        session_id = session.session_id().unwrap_or("<none>"),
        "controller media session ready"
    );

    let window = Window::new(&options.title, WINDOW_WIDTH, WINDOW_HEIGHT)?;
    let renderer = RenderTarget::new(window.hwnd())?;
    info!(
        adapter = %renderer.adapter().name,
        width = renderer.client_size().0,
        height = renderer.client_size().1,
        "controller renderer ready"
    );
    let pump_slot = Arc::clone(&slot);
    let mut pipeline = ControllerPipeline::new(window, renderer, slot)?;
    // The pump must hold the flag the pipeline polls; start it once the pipeline exists and owns
    // the (otherwise frame-holding) latest slot.
    let _pump = runtime.spawn(pump_video(
        video,
        events,
        pipeline.stream_end_flag(),
        pump_slot,
    ));
    let reason = pipeline.run()?;
    let stats = pipeline.stats();
    print_summary(&options, session.session_id(), reason, stats);

    // Close the peer connection before dropping the session so the agent sees DTLS/ICE close
    // immediately instead of waiting for a timeout, then drop the session deliberately.
    if let Err(error) = runtime.block_on(session.transport().close()) {
        warn!(%error, "closing the media transport failed");
    }
    drop(session);
    match reason {
        ExitReason::WindowClosed | ExitReason::StreamEnded => Ok(()),
        ExitReason::DecodeFatal => Err("the H.264 decoder cannot continue this stream".into()),
    }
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
            }
        );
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
}

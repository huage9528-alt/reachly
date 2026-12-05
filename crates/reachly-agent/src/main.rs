//! `reachly-agent`：受控端可执行文件，把采集、编码、会话与传输装配成一条真实链路。
//!
//! 启动顺序（与 M0 探针保持一致）：
//!
//! 1. 初始化进程 DPI 感知（必须先于显示器枚举，否则 150% 缩放下看到的是逻辑像素）；
//! 2. 枚举显示器并按 `--display` 选中一个；
//! 3. `CaptureSource::start` 启动 WGC 采集（失败就退出，不假装已经在线）；
//! 4. `AgentSession::register` 注册设备、打印 9 位设备 ID 与一次性口令；
//! 5. 循环 `accept_one()`：每接进一台控端就启动一条采集 → 编码 → 发送管线，并在 ctrl 通道
//!    打开后启动键鼠注入桥接。
//!
//! 口令校验永远在受控端完成（[`reachly_session::AgentSession`] 内部用 HMAC 证明比对），
//! 信令服务只转发消息，看不到密码明文。
//!
//! # 生命周期
//!
//! - 一台控端一条会话、一条管线。会话结束（Ctrl-C、controller 断开、传输失败）时先停下输入
//!   桥接（它保证松开所有按住的键），再 `stop()` 管线（编码线程与转换器在同一条线程上析构），
//!   最后关闭媒体连接；下一台控端会重新启动采集源。
//! - ctrl 通道在媒体连接建立后异步打开：会话在 select 里等 `TransportEvent::CtrlOpened`，
//!   最多 [`CTRL_OPEN_TIMEOUT`]；没打开就只用画面继续，不静默假装有输入。
//! - Ctrl-C 只让主循环退出：`Drop` 依次停下管线和采集线程，不会留下悬挂的 WGC 会话。
//! - 每 1 秒一条 `info!` 统计行，同时给出 `AgentStats`（编码/发送/输入）与 `CaptureSource` 的
//!   采集健康度；热路径本身不做逐帧日志。
//!
//! # 不在本文件
//!
//! 光标叠加与剪贴板属于后续里程碑；本 bin 只负责画面通路、输入桥接装配与会话装配。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use reachly_agent::{
    AgentConfig, AgentCounters, AgentPipeline, AgentStats, DEFAULT_MAX_EVENTS_PER_SEC, InputBridge,
};
use reachly_capture_win::display::{Display, enumerate_displays, init_process_dpi_awareness};
use reachly_capture_win::{CaptureSource, CaptureStats, CaptureStatsHandle};
use reachly_input_win::{SendInputInjector, cursor_position};
use reachly_protocol::identity::DeviceIdentity;
use reachly_session::{AcceptedSession, AgentSession, CtrlReceiver};
use reachly_transport::TransportEvent;
use tokio::sync::watch;
use tracing::{debug, error, info, warn};

/// Default signaling endpoint (matches the M0 probe and the signaling server default).
const DEFAULT_URL: &str = "ws://127.0.0.1:8080/ws";
/// `enumerate_displays` sorts the primary display first, so index 0 is the conventional target.
const DEFAULT_DISPLAY: usize = 0;
/// Spec §3.3 default frame rate and bitrate.
const DEFAULT_FPS: u32 = 60;
const DEFAULT_BITRATE_BPS: u32 = 8_000_000;
/// Two seconds per GOP at the configured frame rate (spec §3.3).
const GOP_SECONDS: u32 = 2;
/// How often the session summary line is emitted.
const SUMMARY_INTERVAL: Duration = Duration::from_secs(1);
/// How long one accepted session waits for the `ctrl` input channel to open.
///
/// The channel opens asynchronously after the media transport connects (SCTP association), so the
/// wait is bounded rather than polled: 10 s covers a slow ICE handshake plus a slow association.
/// Input is a degradation, not a session failure — the screen keeps streaming after the deadline,
/// because a controller without ctrl support (an M2 build) must still be able to see the desktop.
const CTRL_OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// Input events per second accepted from the controller (see `reachly_agent::input`).
const INPUT_EVENTS_PER_SEC: u32 = DEFAULT_MAX_EVENTS_PER_SEC;
/// Upper bound on how long teardown waits for the input bridge to release held input.
///
/// The bridge re-checks its stop flag every `reachly_agent::STOP_POLL_INTERVAL` (50 ms), so this
/// should never be reached; it only keeps a buggy bridge from hanging the session shutdown.
const INPUT_STOP_TIMEOUT: Duration = Duration::from_secs(1);

/// Parsed command line.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Options {
    url: String,
    display: usize,
    fps: u32,
    bitrate_bps: u32,
    password: Option<String>,
    /// Acceptance-only: log `GetCursorPos` before/after each session (`--diagnostic-cursor`).
    diagnostic_cursor: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            url: DEFAULT_URL.to_owned(),
            display: DEFAULT_DISPLAY,
            fps: DEFAULT_FPS,
            bitrate_bps: DEFAULT_BITRATE_BPS,
            password: None,
            diagnostic_cursor: false,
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

fn parse_value<T, I>(args: &mut I, flag: &str) -> Result<T, String>
where
    T: std::str::FromStr,
    I: Iterator<Item = String>,
{
    let value = next_value(args, flag)?;
    value
        .parse::<T>()
        .map_err(|_| format!("invalid value `{value}` for `{flag}`"))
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
            "--display" => options.display = parse_value(&mut args, "--display")?,
            "--fps" => options.fps = parse_value(&mut args, "--fps")?,
            "--bitrate" => options.bitrate_bps = parse_value(&mut args, "--bitrate")?,
            "--password" => options.password = Some(next_value(&mut args, "--password")?),
            // Acceptance-only boolean flag: it does not consume a value.
            "--diagnostic-cursor" => options.diagnostic_cursor = true,
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    if options.fps == 0 {
        return Err("--fps must be greater than zero".to_owned());
    }
    if options.bitrate_bps == 0 {
        return Err("--bitrate must be greater than zero".to_owned());
    }
    if options.url.is_empty() {
        return Err("--url must not be empty".to_owned());
    }
    // An empty password would register and print an empty secret while the controller rejects
    // empty input; fail at the CLI instead of half-starting a session.
    if options.password.as_deref().is_some_and(str::is_empty) {
        return Err("--password must not be empty".to_owned());
    }
    Ok(options)
}

/// Generate an 8-digit one-time password with rejection sampling (no modulo bias).
///
/// This mirrors the M0 probe: the password never leaves this process; only the HMAC proof does.
fn random_one_time_password() -> Result<String, Box<dyn std::error::Error>> {
    let mut password = String::with_capacity(8);
    let mut bytes = [0u8; 16];
    while password.len() < 8 {
        getrandom::fill(&mut bytes)
            .map_err(|error| format!("failed to generate the one-time password: {error}"))?;
        for byte in bytes {
            if byte < 250 {
                password.push(char::from(b'0' + byte % 10));
                if password.len() == 8 {
                    break;
                }
            }
        }
    }
    Ok(password)
}

fn print_usage() {
    println!("Usage: reachly-agent [options]");
    println!();
    println!("  --url <ws://host:port/ws>   signaling endpoint (default {DEFAULT_URL})");
    println!("  --display <index>           monitor index from the enumeration (default 0)");
    println!("  --fps <n>                   capture/encode frame rate (default {DEFAULT_FPS})");
    println!(
        "  --bitrate <bps>             H.264 target bitrate in bits/s (default {DEFAULT_BITRATE_BPS})"
    );
    println!("  --password <pw>             fixed password; omitted = print a random one-time one");
    println!(
        "  --diagnostic-cursor         acceptance only: log GetCursorPos before/after each session"
    );
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            // Error text goes to stderr so scripts can separate it from the evidence on stdout.
            eprintln!("reachly-agent: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    // DPI awareness must be process state before any display enumeration (plan: physical pixels).
    init_process_dpi_awareness()?;
    init_logging();

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args
        .iter()
        .any(|argument| argument == "--help" || argument == "-h")
    {
        print_usage();
        return Ok(());
    }
    let options = parse_options(args)?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(run_agent(options))
}

async fn run_agent(options: Options) -> Result<(), Box<dyn std::error::Error>> {
    let displays = enumerate_displays()?;
    for (index, display) in displays.iter().enumerate() {
        println!(
            "display[{index}]: {} {}x{} primary={} virtual={}",
            display.name, display.width, display.height, display.is_primary, display.is_virtual
        );
    }
    let target_display = displays.get(options.display).ok_or_else(|| {
        format!(
            "--display {} is out of range: {} display(s) found",
            options.display,
            displays.len()
        )
    })?;
    let config = AgentConfig {
        fps: options.fps,
        bitrate_bps: options.bitrate_bps,
        gop_frames: options.fps.saturating_mul(GOP_SECONDS).max(1),
    };
    config.validate()?;

    // The source is created before registration (as the brief specifies) so a capture failure is
    // reported before a controller is told the device is online. It feeds the first accepted
    // session; later sessions start a fresh source because a pipeline owns its source.
    let mut pending_source = Some(CaptureSource::start(target_display)?);
    info!(
        display = %target_display.name,
        width = target_display.width,
        height = target_display.height,
        "capture source ready"
    );

    let password = match options.password.as_deref() {
        Some(password) => password.to_owned(),
        None => random_one_time_password()?,
    };
    // M2 keeps the M0/P0 ephemeral identity: a fresh key pair per process, documented in spec §4.2.
    let identity = DeviceIdentity::generate()?;
    let device_id = identity.device_id().to_string();
    let mut session = AgentSession::register(&options.url, identity, &password).await?;

    println!("agent device id = {device_id}");
    println!("agent one-time password = {password}");
    println!("agent waiting for a controller (Ctrl-C to stop)");

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        match tokio::signal::ctrl_c().await {
            Ok(()) => {
                info!("Ctrl-C received; shutting down");
                let _ = shutdown_tx.send(true);
            }
            Err(error) => warn!(%error, "could not install the Ctrl-C handler"),
        }
    });

    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        let accepted = tokio::select! {
            result = session.accept_one() => result,
            _ = shutdown_rx.changed() => break,
        };
        let accepted = match accepted {
            Ok(Some(accepted)) => accepted,
            Ok(None) => {
                info!("signaling connection closed; the agent exits");
                break;
            }
            // Only a lost signaling client is fatal; everything else belongs to one controller
            // session (auth timeout, unexpected message, transport/SDP failure). A stranger who
            // can reach signaling must not be able to kill the agent with a bare ConnectRequest.
            Err(error) if error.is_fatal_for_agent() => {
                error!(%error, "signaling failed; the agent exits");
                return Err(error.into());
            }
            Err(error) => {
                warn!(%error, "controller session failed; waiting for the next one");
                info!("waiting for a controller");
                continue;
            }
        };

        let session_id = accepted.session_id.clone();
        match run_session(
            accepted,
            &mut pending_source,
            target_display,
            config,
            &mut shutdown_rx,
            options.diagnostic_cursor,
        )
        .await
        {
            Ok(end) => {
                info!(%session_id, ?end, "controller session ended");
                // Ctrl-C is the only case where the outer loop is about to exit; every other end
                // means the agent is available again (the next `accept_one` call waits here).
                if end != SessionEnd::Shutdown {
                    info!("waiting for a controller");
                }
            }
            Err(error) => {
                // A single failed session must not take down the agent: close it, log, keep
                // waiting for the next controller. A fatal signaling failure surfaces next loop.
                error!(%session_id, %error, "controller session failed");
            }
        }
    }

    info!("agent stopped");
    Ok(())
}

/// One wake-up of the session select loop.
///
/// The loop has four independent inputs — shutdown, the 1 Hz statistics tick, the bounded wait for
/// the ctrl channel, and the media transport event stream — so collapsing them into one value keeps
/// the body a plain `match` and keeps the borrow of `accepted.events()` inside one scope.
enum SessionStep {
    /// Ctrl-C (or the signaling loop shutting down).
    Shutdown,
    /// One-second statistics tick; also the pipeline health check.
    Tick,
    /// [`CTRL_OPEN_TIMEOUT`] elapsed without `TransportEvent::CtrlOpened`.
    CtrlDeadline,
    /// A media transport event, or the end of the event stream.
    Event(Result<TransportEvent, tokio::sync::broadcast::error::RecvError>),
}

/// The input bridge task of one accepted session.
struct InputTask {
    /// Set to ask the bridge to stop; its own stop poll bounds how long it takes to notice.
    stop: Arc<AtomicBool>,
    /// The bridge task. Joining it proves the final `release_all` already ran.
    handle: tokio::task::JoinHandle<()>,
}

impl InputTask {
    /// Spawn the bridge for an opened ctrl channel.
    ///
    /// The injector is created inside the session, not at startup: `SendInputInjector` tracks the
    /// keys *it* pressed, so a stale instance must never survive into the next controller.
    fn spawn(receiver: CtrlReceiver, counters: Arc<AgentCounters>, session_id: &str) -> Self {
        let mut bridge = InputBridge::new(SendInputInjector::new(), INPUT_EVENTS_PER_SEC)
            .with_counters(counters);
        let stop = Arc::new(AtomicBool::new(false));
        let task_stop = Arc::clone(&stop);
        let task_session = session_id.to_owned();
        let handle = tokio::spawn(async move {
            match bridge.run(receiver, task_stop).await {
                Ok(()) => debug!(session = %task_session, "input bridge stopped"),
                // The controlled machine refused an injected event (UIPI, secure desktop, ...).
                // That will not recover for this session: report it once, keep the video up.
                Err(error) => warn!(
                    session = %task_session,
                    %error,
                    "input injection failed; this session keeps streaming video without input"
                ),
            }
        });
        info!(
            %session_id,
            max_events_per_sec = INPUT_EVENTS_PER_SEC,
            "input bridge started"
        );
        Self { stop, handle }
    }

    /// Ask the bridge to stop, then wait (bounded, then unbounded) until it released held input.
    ///
    /// This must complete before the local machine is left alone: after it returns, the injector
    /// has released every key and button it pressed (or already failed to, which is reported).
    async fn stop(mut self, session_id: &str) {
        self.stop.store(true, Ordering::Release);
        let joined = tokio::time::timeout(INPUT_STOP_TIMEOUT, &mut self.handle).await;
        match joined {
            Ok(Ok(())) => debug!(%session_id, "input bridge joined"),
            // A panic is already visible in the log; the release may have been skipped with it.
            Ok(Err(error)) => warn!(%session_id, %error, "the input bridge task failed"),
            Err(_) => {
                // The timeout is diagnostic only: the bridge polls its stop flag every
                // `STOP_POLL_INTERVAL` (50 ms), so reaching this means a bug, but aborting the
                // task here could drop it before `release_all` and leave a key held. Keep joining
                // instead; the task's own poll guarantees it notices the stop flag.
                warn!(
                    %session_id,
                    timeout = ?INPUT_STOP_TIMEOUT,
                    "the input bridge did not stop in time; joining it instead of aborting so the \
                     final release cannot be skipped"
                );
                match self.handle.await {
                    Ok(()) => debug!(%session_id, "input bridge joined after the deadline"),
                    Err(error) => warn!(%session_id, %error, "the input bridge task failed"),
                }
            }
        }
    }
}

/// Why a controller session ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionEnd {
    /// Ctrl-C (or the signaling loop shutting down).
    Shutdown,
    /// The transport reported `Disconnected`: the controller's peer connection is gone.
    ControllerGone,
    /// The transport reported failure (ICE/DTLS error, peer gone).
    TransportFailed,
    /// The capture/encode pipeline stopped on its own (display gone, no hardware encoder, ...).
    PipelineEnded,
    /// The transport event channel closed (peer connection dropped).
    TransportClosed,
}

/// The end-of-session decision for one transport event.
///
/// M2 has no reconnection or session-resume path: `Disconnected` means the controller window
/// closed, its process exited, or the link dropped, and keeping the capture/encode pipeline alive
/// would encode for nobody. Ending the session here is what lets the agent return to
/// `accept_one` and serve the next controller. The variant is kept only for the log/summary
/// reason; both terminal events take the same shutdown path.
fn session_end_for(event: &TransportEvent) -> Option<SessionEnd> {
    match event {
        TransportEvent::Disconnected => Some(SessionEnd::ControllerGone),
        TransportEvent::Failed(_) => Some(SessionEnd::TransportFailed),
        _ => None,
    }
}

/// Take the ctrl receiver if the channel has opened, and start the input bridge for the session.
///
/// Returns `false` when the channel has no receiver yet (or one was already taken); the caller
/// turns that into a wait, a timeout warning, or a protocol inconsistency.
fn start_input_bridge(
    accepted: &AcceptedSession,
    counters: &Arc<AgentCounters>,
    slot: &mut Option<InputTask>,
) -> bool {
    if slot.is_some() {
        return false;
    }
    let Some(receiver) = accepted.ctrl_receiver() else {
        return false;
    };
    *slot = Some(InputTask::spawn(
        receiver,
        Arc::clone(counters),
        &accepted.session_id,
    ));
    true
}

/// Run one accepted session: capture → encode → send until Ctrl-C or the controller disconnects.
async fn run_session(
    mut accepted: AcceptedSession,
    pending_source: &mut Option<CaptureSource>,
    display: &Display,
    config: AgentConfig,
    shutdown: &mut watch::Receiver<bool>,
    diagnostic_cursor: bool,
) -> Result<SessionEnd, Box<dyn std::error::Error>> {
    let session_id = accepted.session_id.clone();
    // Acceptance-only read-out (`--diagnostic-cursor`, off by default): the controlled machine's
    // cursor position when the session starts. `--test-input` on the controller injects absolute
    // coordinates, and the final summary reports where the cursor actually landed. Without the
    // flag no `GetCursorPos` call and no cursor field in the log is produced.
    let cursor_before = diagnostic_cursor.then(cursor_position).flatten();
    // Take the sender out instead of moving the field: the rest of the handle (transport/close)
    // stays usable after this point.
    let Some(video_sender) = accepted.video_sender.take() else {
        error!(%session_id, "the accepted session has no video sender");
        accepted.close().await?;
        return Ok(SessionEnd::TransportClosed);
    };

    let source = match pending_source.take() {
        Some(source) => source,
        None => CaptureSource::start(display)?,
    };
    let capture_stats = source.stats_handle();
    let device = source.device().clone();
    let context = source.context().clone();
    // `start_capture` spawns the tokio send task that forwards capacity-1 encoded samples to
    // `VideoSender`; the encode thread owns the capture source from here on.
    let mut pipeline = AgentPipeline::start_capture(source, device, context, config, video_sender)?;
    info!(%session_id, "agent pipeline started");
    // The bridge records its counters into the pipeline snapshot, so the 1 Hz line reports input
    // alongside video without a second snapshot or a second lock.
    let counters = pipeline.counters();

    let mut ticker = tokio::time::interval(SUMMARY_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // The ctrl channel opens asynchronously after the media transport connects. Waiting for it is
    // a select branch, not a blocking await, so video events keep being handled while we wait.
    let mut input_task: Option<InputTask> = None;
    let mut ctrl_pending = true;
    let ctrl_deadline = tokio::time::sleep(CTRL_OPEN_TIMEOUT);
    tokio::pin!(ctrl_deadline);

    let end = loop {
        let step = {
            // Re-borrow the event stream each iteration: the arms below need the rest of `accepted`
            // (to take the ctrl receiver) once the select future — and its borrow — is gone.
            let events = accepted.events();
            tokio::select! {
                _ = shutdown.changed() => SessionStep::Shutdown,
                _ = ticker.tick() => SessionStep::Tick,
                _ = &mut ctrl_deadline, if ctrl_pending => SessionStep::CtrlDeadline,
                event = events.recv() => SessionStep::Event(event),
            }
        };
        match step {
            SessionStep::Shutdown => break SessionEnd::Shutdown,
            SessionStep::Tick => {
                log_summary(
                    &pipeline,
                    &capture_stats,
                    "tick",
                    diagnostic_cursor.then_some(CursorTrace {
                        before: cursor_before,
                        after: None,
                    }),
                );
                // The encode thread owns the capture source; if it ended (display removed,
                // capture item closed, no hardware encoder), this session has no producer left.
                if !pipeline.is_running() {
                    pipeline.stop();
                    let reason = pipeline
                        .exit_reason()
                        .map_or("unknown", |reason| reason.as_str());
                    warn!(%session_id, reason, "capture pipeline ended; closing the session");
                    break SessionEnd::PipelineEnded;
                }
            }
            SessionStep::CtrlDeadline => {
                ctrl_pending = false;
                if start_input_bridge(&accepted, &counters, &mut input_task) {
                    // The channel opened but the event was missed (a lagged receiver, a transport
                    // that opened ctrl before broadcasting). Input still works; note it and move on.
                    info!(
                        %session_id,
                        "the ctrl channel opened after the wait deadline; input bridge started"
                    );
                } else {
                    // Input is a degradation, not a session failure: an M2 controller has no ctrl
                    // channel, and the screen stream is still useful. Say so instead of pretending.
                    warn!(
                        %session_id,
                        timeout = ?CTRL_OPEN_TIMEOUT,
                        "the ctrl input channel did not open; this session continues without keyboard/mouse input"
                    );
                }
            }
            SessionStep::Event(Ok(TransportEvent::CtrlOpened)) => {
                ctrl_pending = false;
                if input_task.is_some() {
                    debug!(%session_id, "ignoring a duplicate CtrlOpened");
                } else if start_input_bridge(&accepted, &counters, &mut input_task) {
                    debug!(%session_id, "ctrl input channel opened");
                } else {
                    warn!(
                        %session_id,
                        "the transport reported CtrlOpened without a usable ctrl receiver"
                    );
                }
            }
            SessionStep::Event(Ok(event)) => {
                if let Some(reason) = session_end_for(&event) {
                    info!(
                        %session_id,
                        reason = ?reason,
                        "media transport ended the session; returning to accept_one"
                    );
                    break reason;
                }
                match event {
                    TransportEvent::LocalCandidate(candidate) => {
                        debug!(%session_id, candidate = %candidate.candidate, "local ICE candidate");
                    }
                    other => debug!(%session_id, ?other, "media transport event"),
                }
            }
            SessionStep::Event(Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped))) => {
                debug!(%session_id, skipped, "transport event receiver lagged");
            }
            SessionStep::Event(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                break SessionEnd::TransportClosed;
            }
        }
    };

    // Stop the input bridge first: its final `release_all` must reach the controlled machine and no
    // event may be injected after the final summary was taken.
    if let Some(task) = input_task {
        task.stop(&session_id).await;
    }
    // Stop the encode thread before closing the peer connection: `stop` joins it, so the capture
    // source, encoder MFTs and immediate context are all released on their owning thread first.
    pipeline.stop();
    // Sample after the bridge stopped (its final `release_all` already ran) so the final summary
    // contains the settled position the controller's absolute moves produced.
    log_summary(
        &pipeline,
        &capture_stats,
        "final",
        diagnostic_cursor.then(|| CursorTrace {
            before: cursor_before,
            after: cursor_position(),
        }),
    );
    accepted.close().await?;
    Ok(end)
}

/// Cursor samples quoted by the M3 acceptance record (`GetCursorPos` before/after a session).
#[derive(Clone, Copy, Debug, Default)]
struct CursorTrace {
    /// The controlled machine's cursor when the session started.
    before: Option<(i32, i32)>,
    /// The position after the session stopped; `None` on the 1 Hz tick line.
    after: Option<(i32, i32)>,
}

/// Format one optional cursor sample for the summary line.
fn format_cursor(position: Option<(i32, i32)>) -> String {
    position.map_or_else(|| "<unavailable>".to_owned(), |(x, y)| format!("({x},{y})"))
}

/// Emit one summary line combining encode/send statistics with capture health.
///
/// The counts come from shared atomics, so this runs while the encode thread keeps working and
/// never blocks the hot path. `cursor` is the acceptance read-out described by [`CursorTrace`];
/// it is `None` unless `--diagnostic-cursor` asked for it, in which case the line has no cursor
/// fields at all.
fn log_summary(
    pipeline: &AgentPipeline,
    capture: &CaptureStatsHandle,
    event: &'static str,
    cursor: Option<CursorTrace>,
) {
    let stats: AgentStats = pipeline.stats();
    let capture: CaptureStats = capture.snapshot();
    // The cursor fields are absent (not "<unavailable>") unless the acceptance diagnostic flag is
    // on; a macro keeps the two field lists from drifting.
    macro_rules! summary {
        ($($cursor_fields:tt)*) => {{
            info!(
                event,
                captured = stats.frames_captured,
                encoded = stats.frames_encoded,
                sent = stats.samples_sent,
                dropped = stats.samples_dropped,
                encode_errors = stats.encode_errors,
                send_errors = stats.send_errors,
                input_applied = stats.input_events_applied,
                input_dropped = stats.input_events_dropped,
                input_invalid = stats.input_events_invalid,
                $($cursor_fields)*
                rebuilds = stats.encode_rebuilds,
                encode_p50_ms = f64::from(stats.encode_p50_ms),
                encode_p95_ms = f64::from(stats.encode_p95_ms),
                backend = stats.backend.map_or("none", |backend| backend.as_str()),
                hardware_available = stats.hardware_available.unwrap_or(false),
                capture_arrived = capture.arrived,
                capture_published = capture.published,
                capture_empty_gets = capture.empty_gets,
                capture_copy_errors = capture.copy_errors,
                capture_rebuilds = capture.rebuilds,
                "agent session summary"
            );
        }};
    }
    match cursor {
        Some(cursor) => summary!(
            cursor_before = %format_cursor(cursor.before),
            cursor_after = %format_cursor(cursor.after),
        ),
        None => summary!(),
    }
}

/// Install a `RUST_LOG`-driven subscriber; default level `info`.
///
/// `try_init` is used so embedding the binary in a test harness that already installed a
/// subscriber does not panic.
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
    use super::{
        DEFAULT_BITRATE_BPS, DEFAULT_DISPLAY, DEFAULT_FPS, DEFAULT_URL, Options, SessionEnd,
        parse_options, session_end_for,
    };
    use reachly_transport::TransportEvent;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn cli_defaults_match_the_brief() {
        let options = parse_options(args(&[])).expect("empty args use defaults");
        assert_eq!(
            options,
            Options {
                url: DEFAULT_URL.to_owned(),
                display: DEFAULT_DISPLAY,
                fps: DEFAULT_FPS,
                bitrate_bps: DEFAULT_BITRATE_BPS,
                password: None,
                diagnostic_cursor: false,
            }
        );
    }

    #[test]
    fn cli_parses_every_option() {
        let options = parse_options(args(&[
            "--url",
            "ws://127.0.0.1:18080/ws",
            "--display",
            "1",
            "--fps",
            "30",
            "--bitrate",
            "4000000",
            "--password",
            "12345678",
        ]))
        .expect("all options parse");
        assert_eq!(
            options,
            Options {
                url: "ws://127.0.0.1:18080/ws".to_owned(),
                display: 1,
                fps: 30,
                bitrate_bps: 4_000_000,
                password: Some("12345678".to_owned()),
                diagnostic_cursor: false,
            }
        );
    }

    #[test]
    fn the_cursor_diagnostic_flag_is_off_by_default_and_does_not_consume_a_value() {
        assert!(
            !parse_options(args(&[]))
                .expect("empty args use defaults")
                .diagnostic_cursor,
            "the acceptance diagnostic must be off by default"
        );
        let options = parse_options(args(&["--password", "12345678", "--diagnostic-cursor"]))
            .expect("the flag parses");
        assert!(options.diagnostic_cursor);
    }

    #[test]
    fn cli_rejects_bad_input() {
        assert!(
            parse_options(args(&["--display"]))
                .expect_err("missing value")
                .contains("missing value")
        );
        assert!(
            parse_options(args(&["--bogus", "1"]))
                .expect_err("unknown flag")
                .contains("unknown argument")
        );
        assert!(
            parse_options(args(&["--fps", "sixty"]))
                .expect_err("invalid number")
                .contains("invalid value")
        );
        for bad in [["--fps", "0"], ["--bitrate", "0"], ["--url", ""]] {
            let error = parse_options(args(&bad)).expect_err("invalid value");
            assert!(!error.is_empty(), "arguments {bad:?} must be rejected");
        }
    }

    #[test]
    fn the_generated_password_is_eight_decimal_digits() {
        let password = super::random_one_time_password().expect("generate a password");
        assert_eq!(password.len(), 8);
        assert!(password.bytes().all(|byte| byte.is_ascii_digit()));
    }

    #[test]
    fn an_empty_password_is_rejected_at_the_cli() {
        let error = parse_options(args(&["--password", ""])).expect_err("empty password");
        assert_eq!(error, "--password must not be empty");
    }

    #[test]
    fn a_disconnected_or_failed_transport_ends_the_session() {
        assert_eq!(
            session_end_for(&TransportEvent::Disconnected),
            Some(SessionEnd::ControllerGone),
            "a closed controller window must not leave the encode pipeline running"
        );
        assert_eq!(
            session_end_for(&TransportEvent::Failed("ice failed".to_owned())),
            Some(SessionEnd::TransportFailed)
        );
        assert_eq!(
            session_end_for(&TransportEvent::Connected),
            None,
            "healthy events must not end the session"
        );
        assert_eq!(session_end_for(&TransportEvent::RemoteTrackOpened), None);
    }
}

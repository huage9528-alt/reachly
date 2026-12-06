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
//! main thread : Window::pump -> take -> H264Decoder::decode -> present (waitable or vsync)
//! main thread : Window::take_input_events -> InputForwarder -> bounded queue (32)
//! tokio task  : bounded queue -> CtrlSender::send (ctrl DataChannel)
//! main thread : Ctrl+Alt+1..9 -> dedicated queue -> CtrlSender::send (SelectDisplay)
//! tokio task  : CtrlReceiver::recv -> DisplayList -> window title
//! tokio task  : AU drop detected -> CtrlSender::send(RequestKeyframe), at most once / 500 ms
//! tokio task  : stall watchdog -> RequestKeyframe after 1 s without a frame, warn (hourly) at 3 s
//! tokio task  : clipboard poll (200 ms) <-> ClipSender/ClipReceiver (clip DataChannel)
//! ```
//!
//! # 切屏热键、标题与剪贴板（M4）
//!
//! 窗口在 Raw Input 路径上识别 `Ctrl+Alt+1..9`（纯判定见
//! [`reachly_controller::window::hotkey_for`]），按下与抬起都被吞掉，不会作为按键转发给受控端。
//! 选中的显示器序号走一条**独立**的无界队列与 writer 任务，直接写 `ctrl` 通道——切屏是明确的
//! 用户动作，不经过输入转发器的丢帧/限速策略，并单独计数（`display_switches_sent`）。
//!
//! ctrl 接收端由一个任务解码：受控端下发的 `DisplayList{active,count}` 存进共享原子状态，窗口
//! 线程每秒/每帧轮询并在值变化时把标题改成 `Reachly — 显示器 active+1/count`；`count == 0` 或
//! `active >= count` 的畸形记录不改标题。剪贴板同步每 200 ms 轮询本机序列号（自写/已应用跳过，
//! 防止回环），读到文本后经 `clip` 通道发送；收到远端文本解码为 UTF-8 后写本机。
//!
//! 统计行除帧/解码数据外还输出 `rtt`、`loss`、`bitrate_tier`（按实测入向码率取最接近的
//! 8/4/2 Mbps 档）、`inbound` 与热键/剪贴板计数；没有测量值一律显示 `unknown`，绝不显示 0。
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
//! 剪贴板与 ctrl 读取任务用同一个 `stop` 标志停止：任务在两次 200 ms 轮询之间不持有 OS 资源，
//! 所以先做有界 join、超时才 abort。热键 writer 与输入 writer 同规则——先关队列让任务排空，
//! 有界 join，必要时等 transport 关闭让阻塞的 `send` 快速失败，最后再 join/abort 一次。
//!
//! `--test-input` 是**仅用于验收**的钩子：ctrl 通道打开后，不经过 Raw Input，直接把
//! [`TEST_INPUT_SCRIPT`] 逐条喂给真实的 [`InputForwarder`]，让单机回环也能证明
//! 「捕获之后」的整条链路（合并 → 编码 → ctrl DataChannel → 受控端注入）。产品路径不读这个
//! 开关；它存在的唯一理由是让验收证据可复现，见 `docs/m3-acceptance.md`。
//!
//! # 被监督模式（M6：`--events` / `--password-stdin`）
//!
//! 外壳用 `--events` 拉起控端引擎：本模块通过 [`EventOutput`] 把事件写到 stdout，人类输出与
//! tracing 日志走 stderr，两条流绝不混写。`--password-stdin` 在握手前从 stdin 读一行
//! `password <8 digits>`，密码因此不出现在进程命令行上；`--events` 时窗口创建后再启动
//! [`spawn_control_watcher`]，读到 `stop` 或 EOF 就向窗口 post `WM_CLOSE`，复用正常的
//! 「关窗 → ReleaseAll → 拆卸会话」路径（spec §6.4）。没有 `--events` 的独立 CLI 不启动看门狗，
//! 因为 m0–m5 验收命令的 stdin 可能是 NUL 或重定向。
//!
//! 控端的 Win32 代码集中在库模块（窗口、渲染器）中，是 AGENTS.md §3 记录的豁免；本文件新增的
//! `unsafe` 只有看门狗里的一次 `PostMessageW`（见 [`spawn_control_watcher`]）。

use std::io::BufRead;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use reachly_decode_win::DecoderBackend;
use reachly_engine_events::{EndReason, EngineEvent, ErrorCode};
use reachly_protocol::input::{self, InputEvent, MAX_EVENT_SIZE};
use reachly_session::{
    ControllerSession, CtrlReceiver, CtrlSender, IcePolicy, SessionConfig, SessionError,
    WebrtcMedia,
};
use reachly_transport::{AccessUnit, TransportEvent, VideoReceiver};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};

use reachly_input_win::KeyHook;

use crate::clipboard::ClipboardSync;
use crate::{
    ControllerCounters, ControllerPipeline, ControllerStats, ExitReason, ForwardStats,
    InputForwarder, LatestSlot, LinkSampler, PipelineError, PipelineHooks, RenderError,
    RenderTarget, SessionSummary, TEST_INPUT_SCRIPT, Window, WindowError, feed_test_input,
    format_bitrate_tier, format_loss, format_mbps, format_rtt,
};

/// Where one controller run sends its human-readable lines and its structured engine events.
///
/// The CLI uses [`StdoutOutput`]; the supervised engine (`--events`) plugs in [`EventOutput`] so
/// `evt ...` lines travel on stdout while human lines and logs stay out of the event stream.
pub trait ControllerOutput {
    /// One human-readable line (the evidence the CLI prints today).
    fn human(&self, line: &str);

    /// One structured engine event; the CLI ignores them.
    fn event(&self, event: &EngineEvent);
}

/// The CLI's output: human lines go to stdout, engine events are ignored.
pub struct StdoutOutput;

impl ControllerOutput for StdoutOutput {
    fn human(&self, line: &str) {
        println!("{line}");
    }

    fn event(&self, _event: &EngineEvent) {}
}

/// The supervised engine's output: `evt ...` lines to stdout, human lines to stderr.
///
/// Mirrors the agent's implementation: the shell parses stdout as events and forwards stderr into
/// `controller.log`, so the two streams must never mix. The writer is behind a mutex because
/// [`ControllerOutput`] is shared by reference; one `event` call writes exactly one flushed line.
pub struct EventOutput<W: std::io::Write + Send> {
    out: std::sync::Mutex<W>,
}

impl<W: std::io::Write + Send> EventOutput<W> {
    /// Wrap the event stream (stdout for the supervised engine).
    pub fn new(out: W) -> Self {
        Self {
            out: std::sync::Mutex::new(out),
        }
    }
}

impl<W: std::io::Write + Send> ControllerOutput for EventOutput<W> {
    fn human(&self, line: &str) {
        // stderr is the shell's log, not the event pipe. Writing human lines here keeps them out of
        // the `evt ...` stream the parent parses.
        eprintln!("{line}");
    }

    fn event(&self, event: &EngineEvent) {
        // A poisoned lock means another thread panicked mid-line. Dropping one event is better
        // than panicking the controller, which owns the window and the held input.
        if let Ok(mut out) = self.out.lock() {
            let _ = writeln!(out, "{}", event.line());
            // The parent reads the pipe as lines; flush so an event is never held in a buffer.
            let _ = out.flush();
        }
    }
}

/// The error returned by [`run`].
///
/// The assembly keeps its detailed error types (`WindowError`, `RenderError`, ...); this wrapper
/// turns them into one opaque library error that the bin prints as
/// `reachly-controller: {error}`.
#[derive(Debug)]
pub struct AppError(Box<dyn std::error::Error + Send + Sync>);

impl std::fmt::Display for AppError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

impl std::error::Error for AppError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

impl From<String> for AppError {
    fn from(message: String) -> Self {
        Self(message.into())
    }
}

impl From<std::io::Error> for AppError {
    fn from(error: std::io::Error) -> Self {
        Self(Box::new(error))
    }
}

impl From<WindowError> for AppError {
    fn from(error: WindowError) -> Self {
        Self(Box::new(error))
    }
}

impl From<RenderError> for AppError {
    fn from(error: RenderError) -> Self {
        Self(Box::new(error))
    }
}

impl From<PipelineError> for AppError {
    fn from(error: PipelineError) -> Self {
        Self(Box::new(error))
    }
}

/// Default signaling endpoint (matches the M0 probe and the signaling server default).
const DEFAULT_URL: &str = "ws://127.0.0.1:8080/ws";
/// Window title used when `--title` is omitted (the shell passes its own title anyway).
const DEFAULT_TITLE: &str = "Reachly";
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

/// How long to wait for the agent-created `clip` channel before continuing without clipboard sync.
///
/// An M3 agent never opens one; clipboard sync is a convenience, so a bounded wait at startup is
/// all it gets before the session continues without it.
const CLIP_OPEN_TIMEOUT: Duration = Duration::from_secs(2);

/// Upper bound on the 1 Hz transport-statistics read.
///
/// The read runs on the render thread (the session object is not shareable with a task), so a
/// slow driver must not stall the picture: the sample is skipped and the previous measurement is
/// kept. A normal read is microseconds; the bound only caps the rare failure path.
const STATS_READ_TIMEOUT: Duration = Duration::from_millis(100);

/// How often the ctrl reader checks its stop flag while blocked on the channel.
///
/// The channel has no "stop" variant; a bounded poll is what lets teardown join the task quickly.
const CTRL_READER_POLL_INTERVAL: Duration = Duration::from_millis(200);

/// How long the controller tolerates a `Disconnected` media transport before ending the stream.
///
/// M5 T7: a disconnect is no longer terminal. The agent (the offerer) runs the ICE restart
/// policy, renegotiates over signaling and the transport comes back as `Connected`; the
/// controller only has to wait. 60 s matches the agent-side restart give-up window (spec §6), so
/// when the remote really is gone the window ends instead of freezing forever.
const DISCONNECT_GIVE_UP: Duration = Duration::from_secs(60);

/// Minimum spacing between `RequestKeyframe` records the receiver may send.
///
/// A lost access unit triggers a request; the same burst of loss often spans several packets, so a
/// 500 ms floor keeps a lossy link from turning recovery into a control flood while still letting a
/// 60 fps stream recover within ~200 ms of the sender applying the request.
const KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_millis(500);

/// How often the receive pump checks whether the assembler dropped an access unit.
///
/// Checking on every received packet would tie the detection to the stream rate; this tick makes a
/// drop visible even when the following packets are sparse, at negligible cost (a relaxed atomic
/// load).
const KEYFRAME_CHECK_INTERVAL: Duration = Duration::from_millis(25);

/// How long the picture may make no progress at all before the controller asks for a keyframe.
///
/// "Progress" is either a newly delivered access unit or a frame coming out of the decoder. One
/// second is long enough that ordinary jitter and one lost frame recover on their own, short enough
/// that a silently stalled stream does not stay frozen for the user.
const STALL_REQUEST_AFTER: Duration = Duration::from_secs(1);

/// How long without a decoded frame before the controller writes a warning.
///
/// This is twice [`STALL_REQUEST_AFTER`]: the keyframe request is the fix, the log line only exists
/// so a stuck session leaves evidence.
const STALL_WARN_AFTER: Duration = Duration::from_secs(3);

/// Minimum spacing between stall warnings (once an hour: a static desktop may stall forever).
const STALL_WARN_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Capacity of the dedicated hotkey queue between the window thread and the ctrl writer.
///
/// A display switch is a deliberate user action, not a stream, so a handful of slots is plenty;
/// the writer drains two-byte records far faster than a human presses keys. The bound is what
/// keeps a stuck writer from growing memory when a hotkey auto-repeats; overflow is dropped and
/// counted in `display_switch_dropped`.
const HOTKEY_QUEUE_CAPACITY: usize = 4;

/// Upper bound on each shutdown wait (ctr writer join, final `ReleaseAll`).
///
/// The peer may stop draining SCTP, in which case a writer blocked in `CtrlSender::send` would
/// wait forever. Every wait at exit is bounded by this and then teardown continues.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

/// Parsed command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControllerOptions {
    /// Signaling endpoint.
    pub url: String,
    /// 9-digit device id of the agent to control.
    pub target: String,
    /// One-time password from `--password`; empty when `--password-stdin` supplies it.
    pub password: String,
    /// `--password-stdin`: read `password <8 digits>` from the first stdin line before the
    /// handshake, so the secret never appears in the process command line.
    pub password_stdin: bool,
    /// Window title.
    pub title: String,
    /// Acceptance-only: feed [`TEST_INPUT_SCRIPT`] once the ctrl channel is open.
    pub test_input: bool,
    /// `--stun` URLs, in the order given. Operator configuration, never wire data.
    pub stun_urls: Vec<String>,
    /// `--turn` URLs; the credentials arrive from signaling at session time.
    pub turn_urls: Vec<String>,
    /// `--ice-policy`; `None` means "derive it from the configured TURN URLs" (session default).
    pub ice_policy: Option<IcePolicy>,
    /// `--events`: supervised mode; engine events on stdout, human output and logs on stderr.
    pub events: bool,
}

impl Default for ControllerOptions {
    fn default() -> Self {
        Self {
            url: DEFAULT_URL.to_owned(),
            target: String::new(),
            password: String::new(),
            password_stdin: false,
            title: DEFAULT_TITLE.to_owned(),
            test_input: false,
            stun_urls: Vec::new(),
            turn_urls: Vec::new(),
            ice_policy: None,
            events: false,
        }
    }
}

/// Append one `--stun` / `--turn` value; both flags are repeatable and accept a comma-separated
/// list, so a deployment can pass one flag per URL or a single joined argument.
fn push_urls(target: &mut Vec<String>, value: &str, flag: &str) -> Result<(), String> {
    for part in value.split(',') {
        let url = part.trim();
        if url.is_empty() {
            return Err(format!("`{flag}` contains an empty URL"));
        }
        target.push(url.to_owned());
    }
    Ok(())
}

/// Parse the `--ice-policy` value: only the two documented modes are accepted.
fn parse_ice_policy(value: &str) -> Result<IcePolicy, String> {
    match value {
        "direct" => Ok(IcePolicy::Direct),
        // `relay` forces TURN-only candidates; with no TURN URL/credentials the connection fails
        // instead of silently falling back to a direct path.
        "relay" => Ok(IcePolicy::Relay),
        other => Err(format!(
            "invalid value `{other}` for `--ice-policy` (expected `direct` or `relay`)"
        )),
    }
}

/// Build the session configuration from the operator flags.
///
/// With no `--ice-policy` the policy is derived exactly as the session crate does it (TURN URLs
/// configured ⇒ allow relay, otherwise direct); an explicit flag always wins.
fn session_config(options: &ControllerOptions) -> SessionConfig {
    let mut config =
        SessionConfig::with_ice_urls(options.stun_urls.clone(), options.turn_urls.clone());
    if let Some(policy) = options.ice_policy {
        config.ice_policy = policy;
    }
    config
}

fn next_value<I>(args: &mut I, flag: &str) -> Result<String, String>
where
    I: Iterator<Item = String>,
{
    args.next()
        .ok_or_else(|| format!("missing value for `{flag}`"))
}

/// Both password sources at once would be ambiguous (and `--password` is exactly what
/// `--password-stdin` exists to keep out of the process command line).
const PASSWORD_SOURCES_CONFLICT: &str =
    "`--password` and `--password-stdin` are mutually exclusive; give exactly one";

/// The password from one `--password-stdin` line: exactly `password ` followed by 8 digits.
///
/// One space only, no surrounding text: the line is a private parent/child contract (spec §6.1),
/// and anything else is a config error rather than a silently wrong secret. A trailing newline is
/// tolerated because the caller reads a whole line.
pub fn parse_auth_line(line: &str) -> Option<String> {
    let line = line.trim_end_matches(['\r', '\n']);
    let password = line.strip_prefix("password ")?;
    (password.len() == 8 && password.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| password.to_owned())
}

pub fn parse_options<I>(args: I) -> Result<ControllerOptions, String>
where
    I: IntoIterator<Item = String>,
{
    let mut options = ControllerOptions::default();
    let mut password_given = false;
    let mut args = args.into_iter();
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--url" => options.url = next_value(&mut args, "--url")?,
            "--target" => options.target = next_value(&mut args, "--target")?,
            "--password" => {
                if options.password_stdin {
                    return Err(PASSWORD_SOURCES_CONFLICT.to_owned());
                }
                options.password = next_value(&mut args, "--password")?;
                password_given = true;
            }
            "--password-stdin" => {
                if password_given {
                    return Err(PASSWORD_SOURCES_CONFLICT.to_owned());
                }
                options.password_stdin = true;
            }
            "--title" => options.title = next_value(&mut args, "--title")?,
            "--stun" => {
                let value = next_value(&mut args, "--stun")?;
                push_urls(&mut options.stun_urls, &value, "--stun")?;
            }
            "--turn" => {
                let value = next_value(&mut args, "--turn")?;
                push_urls(&mut options.turn_urls, &value, "--turn")?;
            }
            "--ice-policy" => {
                let value = next_value(&mut args, "--ice-policy")?;
                options.ice_policy = Some(parse_ice_policy(&value)?);
            }
            // Boolean flags: no value follows, so they must not consume the next argument.
            "--test-input" => options.test_input = true,
            "--events" => options.events = true,
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    if options.url.is_empty() {
        return Err("--url must not be empty".to_owned());
    }
    if options.target.is_empty() {
        return Err("--target <9-digit device id> is required".to_owned());
    }
    if options.password.is_empty() && !options.password_stdin {
        // Keep the historical wording byte-identical: m3-m5 acceptance greps it. `--password-stdin`
        // is documented in `print_usage` instead of changing this line.
        return Err("--password <the agent's one-time password> is required".to_owned());
    }
    if options.title.is_empty() {
        return Err("--title must not be empty".to_owned());
    }
    Ok(options)
}

pub fn print_usage() {
    println!("Usage: reachly-controller --target <device id> --password <password> [options]");
    println!();
    println!("  --url <ws://host:port/ws>   signaling endpoint (default {DEFAULT_URL})");
    println!("  --target <id>               9-digit device id printed by the agent (required)");
    println!("  --password <pw>             one-time password printed by the agent (required)");
    println!(
        "  --password-stdin            read `password <8 digits>` from stdin instead of --password"
    );
    println!("                              (mutually exclusive with --password)");
    println!("  --title <text>              window title (default \"{DEFAULT_TITLE}\")");
    println!("  --stun <url>                STUN URL (repeatable, comma-separated); no default");
    println!("  --turn <url>                TURN URL (repeatable, comma-separated); no default");
    println!(
        "  --ice-policy direct|relay   override the derived ICE policy (default: relay URLs present => allow-relay)"
    );
    println!("  --events                    emit `evt ...` engine events on stdout; human output");
    println!(
        "                              and logs go to stderr, and stdin stop/EOF closes the window"
    );
    println!("  --test-input                acceptance hook: feed a fixed scripted sequence once");
    println!("                              the ctrl channel is open (not for normal use)");
}

/// Read the one-time password from the first stdin line (`password <8 digits>`).
///
/// `--password-stdin` keeps the secret out of the process command line (spec §12.2). The line is
/// read before the handshake and before [`spawn_control_watcher`] exists, so the watcher can never
/// swallow it; the shared [`std::io::Stdin`] buffer keeps later lines available to the watcher.
fn read_password_from_stdin() -> Result<String, AppError> {
    let mut line = String::new();
    let read = std::io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|error| format!("reading the password from stdin failed: {error}"))?;
    if read == 0 {
        return Err("stdin ended before the `password <8 digits>` line"
            .to_owned()
            .into());
    }
    parse_auth_line(&line).ok_or_else(|| {
        "invalid password line on stdin (expected `password <8 digits>`)"
            .to_owned()
            .into()
    })
}

/// Watch the shell's stdin in `--events` mode: `stop` or EOF closes the video window.
///
/// This is what keeps the engine from orphaning an invisible window when the shell exits or is
/// killed (spec §6.4). The close goes through the normal `WM_CLOSE` path, so the pipeline sends its
/// final `ReleaseAll` and tears the session down exactly like a user closing the window. Any other
/// line (including a `password ...` line that was not consumed earlier) is ignored.
///
/// Only called in `--events` mode: the standalone CLI's stdin may be NUL or redirected, and turning
/// that into an immediate close would regress the m0–m5 behaviour.
pub fn spawn_control_watcher(hwnd: HWND) {
    // `HWND` contains a raw pointer and is not `Send`. The watcher thread only needs the handle
    // value to post a message; the window itself stays owned by the thread that created it.
    let handle = hwnd.0 as usize;
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut input = stdin.lock();
        let mut line = String::new();
        loop {
            line.clear();
            match input.read_line(&mut line) {
                // EOF: the shell is gone, so the window must not outlive it.
                Ok(0) => break,
                Ok(_) if line.trim() == "stop" => break,
                Ok(_) => {}
                // A read error (broken pipe included) means the same thing as EOF here.
                Err(_) => break,
            }
        }
        // SAFETY: `handle` came from a live window this process owns; `PostMessageW` only queues
        // `WM_CLOSE` for the owning thread and does not dereference the handle. Posting from a
        // second thread is allowed by Win32, and a window that already closed just makes the
        // message a no-op error.
        unsafe {
            let _ = PostMessageW(
                Some(HWND(handle as *mut core::ffi::c_void)),
                WM_CLOSE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    });
}

/// Report a fatal engine event when a fallible step fails, then keep the failure propagating.
///
/// The bin still prints the same `reachly-controller: {error}` on stderr and exits 1; the event only
/// tells the shell the *category* before the process dies.
fn fatal_on<T, E>(
    out: &dyn ControllerOutput,
    code: ErrorCode,
    result: Result<T, E>,
) -> Result<T, E> {
    if result.is_err() {
        out.event(&EngineEvent::Fatal { code });
    }
    result
}

/// Map a session error onto the engine event's error vocabulary.
fn session_error_code(error: &SessionError) -> ErrorCode {
    match error {
        SessionError::AuthRejected { .. }
        | SessionError::FingerprintRejected { .. }
        | SessionError::FingerprintMismatch { .. } => ErrorCode::Auth,
        SessionError::ConnectFailed { .. } => ErrorCode::Offline,
        SessionError::Transport(_) | SessionError::TransportFailed { .. } => ErrorCode::Transport,
        SessionError::Signaling(_)
        | SessionError::Closed { .. }
        | SessionError::SignalingReconnected
        | SessionError::RegisterRejected { .. }
        | SessionError::Timeout { .. }
        | SessionError::UnexpectedMessage { .. }
        | SessionError::Protocol(_) => ErrorCode::Signaling,
        SessionError::Identity(_) | SessionError::Rng(_) => ErrorCode::Internal,
    }
}

/// Whether this run ended because the controller left, in which case the agent gets an `Abort`.
///
/// `WindowClosed` covers the three normal exits (the user closing the window, the user stopping,
/// and the shell's `stop`/EOF watcher posting `WM_CLOSE`). `StreamEnded` is the peer's decision
/// and `DecodeFatal` is a local failure: neither claims a clean departure from the agent.
fn controller_left(reason: ExitReason) -> bool {
    matches!(reason, ExitReason::WindowClosed)
}

/// Send the single `Abort` of a graceful end.
///
/// Called at most once, only for [`ExitReason::WindowClosed`]. A failure is logged at `debug!`
/// and swallowed: the signaling socket close already removes the session server-side, so a lost
/// best-effort `Abort` must not turn a clean user exit into an error.
fn abort_on_graceful_end<F>(reason: ExitReason, abort: F)
where
    F: FnOnce() -> Result<(), SessionError>,
{
    if !controller_left(reason) {
        return;
    }
    if let Err(error) = abort() {
        debug!(%error, "sending Abort to the agent failed");
    }
}

/// Everything after CLI parsing: tokio setup, handshake, window and the blocking run loop.
pub fn run(mut options: ControllerOptions, out: &dyn ControllerOutput) -> Result<(), AppError> {
    // `--password-stdin` is consumed before anything else touches stdin: the events watcher starts
    // much later (after the window exists), so it can never read the secret line first.
    if options.password_stdin {
        options.password = fatal_on(out, ErrorCode::Config, read_password_from_stdin())?;
    }
    // Acceptance numbers are quoted relative to process start (`--test-input` / m3 record).
    let launched = Instant::now();
    let runtime = fatal_on(
        out,
        ErrorCode::Internal,
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build(),
    )?;

    let config = session_config(&options);
    info!(
        policy = config.ice_policy.as_str(),
        stun_urls = config.stun_urls.len(),
        turn_urls = config.turn_urls.len(),
        "effective ICE configuration"
    );
    out.human(&format!(
        "controller ice policy = {} (stun_urls={}, turn_urls={})",
        config.ice_policy.as_str(),
        config.stun_urls.len(),
        config.turn_urls.len()
    ));
    // The session (signaling client + peer connection) must outlive the blocking render loop:
    // dropping it would tear down the WebRTC transport the video pump is reading from.
    let (mut session, video, events, slot) = runtime.block_on(connect(&options, config, out))?;
    info!(
        session_id = session.session_id().unwrap_or("<none>"),
        "controller media session ready"
    );
    // The remote video track exists, so the shell can switch from "connecting" to the window.
    out.event(&EngineEvent::MediaReady);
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
            out.event(&EngineEvent::Fatal {
                code: session_error_code(&error),
            });
            return Err(format!("waiting for the ctrl input channel failed: {error}").into());
        }
    };
    let ctrl_open_ms = launched.elapsed().as_millis();
    if ctrl.is_some() {
        info!(elapsed_ms = ctrl_open_ms, "controller input channel ready");
    }

    // Shared session counters and the stop flag of the tasks that live next to the render loop.
    let counters = Arc::new(ControllerCounters::new());
    let stop = Arc::new(AtomicBool::new(false));
    // Latest DisplayList from the agent, packed as `count << 8 | active`; 0 means "no list"
    // (also what a malformed `count == 0` record stores, so it can never change the title).
    let displays = Arc::new(AtomicU32::new(0));

    // Decode the agent's control records (DisplayList) into the shared title state. The reader is
    // a task because `CtrlReceiver::recv` is async and the window thread must never block on it.
    let ctrl_receiver = session.ctrl_receiver();
    if ctrl.is_some() && ctrl_receiver.is_none() {
        warn!(
            "the ctrl channel is open but its receiver is unavailable; the window title will not \
             show the display list"
        );
    }
    let ctrl_reader = ctrl_receiver.map(|receiver| {
        runtime.spawn(read_ctrl_records(
            receiver,
            Arc::clone(&displays),
            Arc::clone(&stop),
        ))
    });
    // Hotkeys get their own writer: a display switch is a deliberate user action, not lossy mouse
    // input, so it bypasses the forwarder's queue and rate limit and is counted separately. The
    // queue is bounded: a stuck writer or an auto-repeating hotkey drops (and counts) instead of
    // growing without limit.
    let (control, control_rx) = mpsc::channel::<Bytes>(HOTKEY_QUEUE_CAPACITY);
    let control_writer = ctrl.as_ref().map(|ctrl| {
        runtime.spawn(write_control_records(
            control_rx,
            ctrl.clone(),
            Arc::clone(&counters),
        ))
    });
    // Clipboard sync starts once the clip channel opens. The M4 agent opens ctrl and clip
    // together, so an agent without ctrl is not an M4 peer and is not worth the bounded wait; an
    // M3 agent has ctrl but no clip and the session continues without it.
    let clipboard_task = if ctrl.is_some() || session.clip_sender().is_some() {
        start_clipboard(
            &runtime,
            &mut session,
            Arc::clone(&stop),
            Arc::clone(&counters),
        )
    } else {
        debug!("the agent opened neither ctrl nor clip; continuing video-only");
        None
    };

    let mut window = fatal_on(
        out,
        ErrorCode::Internal,
        Window::new(&options.title, WINDOW_WIDTH, WINDOW_HEIGHT),
    )?;
    // Supervised mode owns the window from stdin: `stop` or EOF posts `WM_CLOSE`, so both a normal
    // shell exit and a killed shell take the normal close path instead of orphaning an invisible
    // window. The standalone CLI never starts this watcher (its stdin may be NUL or redirected).
    if options.events {
        spawn_control_watcher(window.hwnd());
    }
    // Keyboard source: exactly one of the low-level hook (system shortcuts reach the remote) and
    // the Raw Input keyboard path. Two sources would forward every key twice.
    let _keyhook = match KeyHook::start(window.hwnd()) {
        Ok(hook) => {
            window.attach_keyhook(hook.shared());
            fatal_on(
                out,
                ErrorCode::Internal,
                window.enable_mouse_input_capture(),
            )?;
            Some(hook)
        }
        Err(error) => {
            info!(
                %error,
                "low-level keyboard hook unavailable; system shortcuts will act locally"
            );
            fatal_on(out, ErrorCode::Internal, window.enable_input_capture())?;
            None
        }
    };
    let renderer = fatal_on(out, ErrorCode::Internal, RenderTarget::new(window.hwnd()))?;
    info!(
        adapter = %renderer.adapter().name,
        width = renderer.client_size().0,
        height = renderer.client_size().1,
        "controller renderer ready"
    );
    let pump_slot = Arc::clone(&slot);
    let mut pipeline = fatal_on(
        out,
        ErrorCode::Internal,
        ControllerPipeline::new(window, renderer, slot),
    )?;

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
    let decoded_frames = pipeline.decoded_frames_flag();
    let incomplete_units = pipeline.incomplete_flag();
    let _pump = runtime.spawn(pump_video(
        video,
        events,
        pipeline.stream_end_flag(),
        decoded_frames,
        incomplete_units,
        pump_slot,
        ctrl.clone(),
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
    let mut hooks = ControllerHooks {
        input: input.as_mut(),
        control: &control,
        displays: &displays,
        session: &session,
        runtime: &runtime,
        sampler: LinkSampler::new(),
        counters: Arc::clone(&counters),
        last: SessionSummary::default(),
        control_error_logged: false,
    };
    let outcome = pipeline.run_with_hooks(&mut hooks);
    let final_session = hooks.last();
    // Release the borrows of `input` and `session` before the shutdown path takes over.
    drop(hooks);
    // Tell the agent this controller is leaving *before* the teardown waits: `send` only queues
    // the envelope, and `drop(session)` aborts the signaling writer task, so an `Abort` queued at
    // the very end could be discarded unflushed. Only a normal user/watcher close counts as
    // leaving; a failed connect or a fatal decode never matches `controller_left`.
    if let Ok(reason) = &outcome
        && controller_left(*reason)
    {
        abort_on_graceful_end(*reason, || runtime.block_on(session.abort()));
    }
    let input_stats = input
        .as_ref()
        .map(InputForwarder::stats)
        .unwrap_or_default();
    let stats = pipeline.stats();
    let waitable_swapchain = pipeline.uses_waitable_swapchain();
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
    // Closing the hotkey queue lets its writer drain what is already queued. A display switch is
    // two bytes, so this normally finishes immediately; the same bounded-then-rejoin rule as the
    // input writer applies when the peer stopped draining SCTP.
    drop(control);
    let mut control_writer = control_writer;
    let mut control_joined = control_writer.is_none();
    if let Some(writer) = control_writer.as_mut() {
        control_joined = wait_task(&runtime, writer, "display-switch writer");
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
    // Stop the clipboard and ctrl-reader tasks before the transport goes away. Both re-check the
    // shared stop flag every 200 ms; the join is bounded and a task that misses the deadline is
    // aborted (neither holds an OS resource between ticks, so aborting cannot leak a clipboard
    // handle or a channel).
    stop.store(true, Ordering::Release);
    if let Some(task) = clipboard_task {
        stop_task(&runtime, task, "clipboard sync");
    }
    if let Some(task) = ctrl_reader {
        stop_task(&runtime, task, "ctrl reader");
    }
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
    if !control_joined && let Some(writer) = control_writer.as_mut() {
        let joined = wait_task(&runtime, writer, "display-switch writer");
        if !joined {
            debug!("the display-switch writer is still blocked; aborting it");
            writer.abort();
            let _ = runtime.block_on(&mut *writer);
        }
    }
    drop(control_writer);
    let reason = fatal_on(out, ErrorCode::Internal, outcome)?;
    print_summary(
        &options,
        session.session_id(),
        reason,
        FinalReport {
            stats,
            waitable_swapchain,
            input: input_stats,
            session: final_session,
            final_release_sent,
        },
        ctrl_open_ms,
        out,
    );

    // Normal end paths only (window closed by the user, `stop`, or the shell's EOF watcher): the
    // `Abort` was queued above, before the teardown waits, so the signaling writer can flush it.
    drop(session);
    match reason {
        // Both a user/watcher close and the remote stream ending are normal session endings.
        ExitReason::WindowClosed | ExitReason::StreamEnded => {
            out.event(&EngineEvent::Ended {
                reason: EndReason::PeerClosed,
            });
            Ok(())
        }
        ExitReason::DecodeFatal => {
            out.event(&EngineEvent::Fatal {
                code: ErrorCode::Internal,
            });
            Err("the H.264 decoder cannot continue this stream"
                .to_owned()
                .into())
        }
    }
}

/// Wait at most `limit` for `future`; `None` means it did not finish in time.
///
/// Every shutdown wait goes through this so a peer that stops draining SCTP cannot hang the
/// controller's exit.
async fn wait_bounded<F: std::future::Future>(future: F, limit: Duration) -> Option<F::Output> {
    tokio::time::timeout(limit, future).await.ok()
}

/// Wait at most [`SHUTDOWN_TIMEOUT`] for a task that ends when its input queue closes.
///
/// Returns whether it finished; a timed-out task is left for the caller to re-wait after the
/// transport closed (which is what makes a blocked DataChannel send fail) or to abort.
fn wait_task(
    runtime: &tokio::runtime::Runtime,
    task: &mut JoinHandle<()>,
    name: &'static str,
) -> bool {
    match runtime.block_on(wait_bounded(&mut *task, SHUTDOWN_TIMEOUT)) {
        Some(Ok(())) => {
            debug!(task = name, "controller task joined");
            true
        }
        Some(Err(error)) => {
            warn!(task = name, %error, "a controller task failed");
            true
        }
        None => {
            warn!(
                task = name,
                timeout = ?SHUTDOWN_TIMEOUT,
                "a controller task did not finish; waiting for it again after the transport closes"
            );
            false
        }
    }
}

/// Stop a task with a bounded join, aborting it if it misses the deadline.
///
/// Used for the tasks that hold a stop flag and re-check it between ticks (clipboard sync and the
/// ctrl reader): neither holds an OS resource while waiting, so aborting cannot leak anything.
fn stop_task(runtime: &tokio::runtime::Runtime, mut task: JoinHandle<()>, name: &'static str) {
    match runtime.block_on(wait_bounded(&mut task, SHUTDOWN_TIMEOUT)) {
        Some(Ok(())) => debug!(task = name, "controller task joined"),
        Some(Err(error)) => warn!(task = name, %error, "a controller task failed"),
        None => {
            warn!(
                task = name,
                timeout = ?SHUTDOWN_TIMEOUT,
                "a controller task did not stop in time; aborting it"
            );
            task.abort();
            let _ = runtime.block_on(task);
        }
    }
}

/// Start clipboard sync once the `clip` channel opens; `None` means this session has none.
///
/// The channel opens asynchronously after `Connected`. An M3 agent never opens one, so the wait
/// is bounded and the session continues without clipboard sync.
fn start_clipboard(
    runtime: &tokio::runtime::Runtime,
    session: &mut ControllerSession,
    stop: Arc<AtomicBool>,
    counters: Arc<ControllerCounters>,
) -> Option<JoinHandle<()>> {
    let sender = match session.clip_sender() {
        Some(sender) => sender,
        None => match runtime.block_on(session.wait_clip(CLIP_OPEN_TIMEOUT)) {
            Ok(sender) => sender,
            Err(error) => {
                warn!(
                    %error,
                    timeout = ?CLIP_OPEN_TIMEOUT,
                    "the agent did not open the clipboard channel; clipboard sync is disabled \
                     for this session"
                );
                return None;
            }
        },
    };
    let Some(receiver) = session.clip_receiver() else {
        warn!("the clip channel opened without a receiver; clipboard sync is disabled");
        return None;
    };
    info!("controller clipboard sync started");
    Some(runtime.spawn(ClipboardSync::new(counters).run(sender, receiver, stop)))
}

/// Decode `ctrl` records from the agent and publish the latest `DisplayList` for the title.
///
/// The controller has no other control action to perform, so non-`DisplayList` records are
/// ignored on purpose. A malformed record is counted and logged once; the channel itself is the
/// agent's, so corruption is a bug worth one line, not a reason to stop reading.
async fn read_ctrl_records(
    mut receiver: CtrlReceiver,
    displays: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
) {
    let mut invalid = 0u64;
    let mut logged = false;
    let mut ticker = tokio::time::interval(CTRL_READER_POLL_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                if stop.load(Ordering::Acquire) {
                    debug!("the controller ctrl reader is stopping");
                    return;
                }
            }
            record = receiver.recv() => {
                let Some(bytes) = record else {
                    debug!("the ctrl channel closed; the controller ctrl reader stops");
                    return;
                };
                match input::decode(&bytes) {
                    Ok(InputEvent::DisplayList { active, count }) => {
                        // `count == 0` packs to 0 ("no list"), so it can never reach the title.
                        let packed = if count == 0 {
                            0
                        } else {
                            (u32::from(count) << 8) | u32::from(active)
                        };
                        displays.store(packed, Ordering::Release);
                    }
                    Ok(event) => {
                        debug!(?event, "ignoring a ctrl record the controller does not act on");
                    }
                    Err(error) => {
                        invalid = invalid.saturating_add(1);
                        if !logged {
                            logged = true;
                            warn!(
                                %error,
                                invalid,
                                "dropping malformed ctrl records from the agent; later ones are \
                                 counted only"
                            );
                        }
                    }
                }
            }
        }
    }
}

/// Write `SelectDisplay` records from the hotkey queue to the `ctrl` channel, in order.
///
/// A failed send means the channel is unusable; the task stops and `CtrlSender::send` returning
/// `Closed` is what the next hotkey observes.
async fn write_control_records(
    mut receiver: mpsc::Receiver<Bytes>,
    ctrl: CtrlSender,
    counters: Arc<ControllerCounters>,
) {
    while let Some(record) = receiver.recv().await {
        match ctrl.send(record).await {
            Ok(()) => counters.record_display_switch_sent(),
            Err(error) => {
                warn!(
                    %error,
                    "sending a display-switch record failed; stopping the control writer"
                );
                return;
            }
        }
    }
    debug!("the controller display-switch writer finished");
}

/// The bin side of [`PipelineHooks`]: forwards input, sends hotkeys and samples the session.
///
/// Every call runs on the window thread. `on_input` and `on_display_select` only enqueue (never
/// wait on the network); `session_summary` is the one blocking call, bounded by
/// [`STATS_READ_TIMEOUT`] once per second.
struct ControllerHooks<'a> {
    /// The input forwarder, absent when the agent did not open the ctrl channel.
    input: Option<&'a mut InputForwarder>,
    /// Dedicated hotkey queue; a display switch bypasses the input forwarder's loss policy.
    control: &'a mpsc::Sender<Bytes>,
    /// Latest packed `DisplayList` from the ctrl reader.
    displays: &'a AtomicU32,
    /// The session, read for transport statistics.
    session: &'a ControllerSession,
    /// Runtime used to drive the stats read from the window thread.
    runtime: &'a tokio::runtime::Runtime,
    /// Derives the inbound bitrate from successive stats snapshots.
    sampler: LinkSampler,
    /// Shared counters of the session tasks.
    counters: Arc<ControllerCounters>,
    /// The most recent summary returned to the pipeline.
    last: SessionSummary,
    /// Whether a closed hotkey queue was already logged.
    control_error_logged: bool,
}

impl ControllerHooks<'_> {
    /// The last summary the pipeline asked for (used for the final printed summary).
    fn last(&self) -> SessionSummary {
        self.last
    }
}

impl PipelineHooks for ControllerHooks<'_> {
    fn on_input(&mut self, events: Vec<InputEvent>) {
        if let Some(input) = self.input.as_deref_mut() {
            input.on_events(events);
        }
    }

    fn on_display_select(&mut self, index: u8) {
        let mut record = BytesMut::with_capacity(MAX_EVENT_SIZE);
        input::encode(&InputEvent::SelectDisplay { index }, &mut record);
        match self.control.try_send(Bytes::copy_from_slice(&record)) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.counters.record_display_switch_dropped();
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                if !self.control_error_logged {
                    self.control_error_logged = true;
                    debug!(
                        index,
                        "the display-switch writer is gone; dropping hotkey selections"
                    );
                }
            }
        }
    }

    fn take_display_list(&mut self) -> Option<(u8, u8)> {
        let packed = self.displays.swap(0, Ordering::AcqRel);
        (packed != 0).then_some(((packed & 0xff) as u8, (packed >> 8) as u8))
    }

    fn session_summary(&mut self) -> SessionSummary {
        // The session object cannot be handed to a task, so the 1 Hz read is driven from this
        // thread; the bound keeps a slow driver from stalling the picture for more than a moment.
        let stats = self
            .runtime
            .block_on(wait_bounded(
                self.session.transport_stats(),
                STATS_READ_TIMEOUT,
            ))
            .flatten();
        let link = self.sampler.observe(stats, Instant::now());
        self.last = SessionSummary {
            rtt_ms: link.rtt_ms,
            fraction_lost: link.fraction_lost,
            bitrate_bps: link.bitrate_bps,
            relay: link.relay,
            counts: self.counters.snapshot(),
        };
        self.last
    }
}

/// Connect, negotiate and wait for the remote video track.
///
/// Emits `Connecting` first and a classified `Fatal` for every handshake/transport failure, so the
/// shell learns the category before `run` returns the same error string it always printed.
async fn connect(
    options: &ControllerOptions,
    config: SessionConfig,
    out: &dyn ControllerOutput,
) -> Result<
    (
        ControllerSession,
        VideoReceiver,
        broadcast::Receiver<TransportEvent>,
        Arc<LatestSlot<Arc<AccessUnit>>>,
    ),
    AppError,
> {
    out.event(&EngineEvent::Connecting);
    let mut session = ControllerSession::connect_with(
        &options.url,
        &options.target,
        &options.password,
        Arc::new(WebrtcMedia::default()),
        config,
    )
    .await
    .map_err(|error| {
        out.event(&EngineEvent::Fatal {
            code: session_error_code(&error),
        });
        AppError::from(format!("connect/negotiate failed: {error}"))
    })?;
    info!(target = %options.target, "controller connected to signaling");

    // Subscribe before negotiating: `RemoteTrackOpened` fires on the first RTP packet and the
    // broadcast channel only delivers events after the subscription.
    let transport = session.transport();
    let mut events = transport.events();
    session.negotiate().await.map_err(|error| {
        out.event(&EngineEvent::Fatal {
            code: session_error_code(&error),
        });
        AppError::from(format!("connect/negotiate failed: {error}"))
    })?;

    let started = Instant::now();
    let video = loop {
        if let Some(video) = session.video() {
            break video;
        }
        if started.elapsed() >= REMOTE_TRACK_TIMEOUT {
            out.event(&EngineEvent::Fatal {
                code: ErrorCode::Transport,
            });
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
                out.event(&EngineEvent::Fatal {
                    code: ErrorCode::Transport,
                });
                return Err(format!("media transport failed: {reason}").into());
            }
            Ok(Ok(_)) => {}
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped))) => {
                debug!(skipped, "transport event receiver lagged");
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                out.event(&EngineEvent::Fatal {
                    code: ErrorCode::Transport,
                });
                return Err("media transport event channel closed".to_owned().into());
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

/// The `ctrl` record that asks the agent to force an IDR.
fn keyframe_request_record() -> Bytes {
    let mut record = BytesMut::with_capacity(MAX_EVENT_SIZE);
    input::encode(&InputEvent::RequestKeyframe, &mut record);
    record.freeze()
}

/// Rate limiter for "the assembler dropped an AU, ask for a keyframe".
///
/// Detection is level-based: [`VideoReceiver::incomplete_units`] only grows, and every observation
/// after the previous request would otherwise fire again. A drop that happens during the 500 ms
/// cooldown stays pending and is sent when the window opens, so a burst of losses still produces
/// exactly one request per window instead of being lost entirely. `now` is injected so the
/// behaviour is unit-tested with a fake clock (AGENTS.md §4).
#[derive(Debug, Default)]
struct KeyframeThrottle {
    /// Highest dropped-AU count observed so far.
    seen_dropped: u64,
    /// A loss was observed but no request could be sent yet (cooldown).
    pending: bool,
    /// When the previous request was sent.
    last_sent: Option<Instant>,
}

impl KeyframeThrottle {
    /// Record the current dropped-AU count; `true` means send one `RequestKeyframe` now.
    fn observe(&mut self, dropped: u64, now: Instant) -> bool {
        if dropped > self.seen_dropped {
            self.seen_dropped = dropped;
            self.pending = true;
        }
        if !self.pending {
            return false;
        }
        if let Some(last_sent) = self.last_sent
            && now.saturating_duration_since(last_sent) < KEYFRAME_REQUEST_INTERVAL
        {
            return false;
        }
        self.pending = false;
        self.last_sent = Some(now);
        true
    }

    /// Queue a request from another trigger (the stall watchdog) into the same cooldown.
    ///
    /// `observe` still owns the actual send decision, so a stall request cannot bypass the
    /// [`KEYFRAME_REQUEST_INTERVAL`] floor and double-send with a loss-driven request.
    fn mark_pending(&mut self) {
        self.pending = true;
    }
}

/// One stall-watchdog observation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct StallAction {
    /// Ask the agent for one keyframe (at most once per stall episode).
    request_keyframe: bool,
    /// Write the "no frame for a while" warning (at most once per [`STALL_WARN_INTERVAL`]).
    warn: bool,
}

/// Detects a picture that stopped making progress even though nothing was counted as lost.
///
/// The receive pump feeds it two monotonic counters: access units delivered by the assembler
/// ([`VideoReceiver::published_units`]) and frames that came out of the decoder
/// (`ControllerPipeline::decoded_frames_flag`). Either one increasing is progress.
///
/// This covers the silent-stall cases a loss counter cannot: the stream went quiet, or packets
/// keep arriving but none of them completes an access unit. After [`STALL_REQUEST_AFTER`] without
/// progress it asks for exactly one keyframe; after [`STALL_WARN_AFTER`] without a decoded frame it
/// warns, throttled to [`STALL_WARN_INTERVAL`] so a static desktop does not flood the log.
///
/// `now` is injected so the timing rules are unit-tested with a fake clock (AGENTS.md §4).
#[derive(Debug, Default)]
struct StallWatchdog {
    /// Last observed delivered-AU count.
    last_published: u64,
    /// Last observed decoded-frame count.
    last_decoded: u64,
    /// When either counter last increased.
    last_activity: Option<Instant>,
    /// When a frame last came out of the decoder.
    last_decoded_at: Option<Instant>,
    /// Whether the current stall episode already produced a keyframe request.
    requested: bool,
    /// When the stall warning was last written.
    last_warn: Option<Instant>,
}

impl StallWatchdog {
    /// Record one observation; the caller carries out the returned actions.
    fn observe(&mut self, now: Instant, published: u64, decoded: u64) -> StallAction {
        if self.last_activity.is_none() {
            self.last_activity = Some(now);
            self.last_decoded_at = Some(now);
        }

        let progressed = published > self.last_published || decoded > self.last_decoded;
        if decoded > self.last_decoded {
            self.last_decoded_at = Some(now);
        }
        self.last_published = published;
        self.last_decoded = decoded;
        if progressed {
            self.last_activity = Some(now);
            self.requested = false;
        }

        let mut action = StallAction::default();
        let idle = now.saturating_duration_since(self.last_activity.unwrap_or(now));
        if idle >= STALL_REQUEST_AFTER && !self.requested {
            self.requested = true;
            action.request_keyframe = true;
        }

        let since_decode = now.saturating_duration_since(self.last_decoded_at.unwrap_or(now));
        if since_decode >= STALL_WARN_AFTER
            && self
                .last_warn
                .is_none_or(|last| now.saturating_duration_since(last) >= STALL_WARN_INTERVAL)
        {
            self.last_warn = Some(now);
            action.warn = true;
        }
        action
    }
}

/// Tokio task: forward every received access unit into the latest-wins slot.
///
/// `VideoReceiver::recv` already implements latest-wins at the transport layer; a second
/// capacity-1 slot keeps the same contract between the async task and the blocking render loop.
/// When the remote stream ends (`recv() == None`) or the transport reports
/// `Disconnected`/`Failed`, the task sets `stream_ended` so `ControllerPipeline::run` returns
/// instead of leaving a frozen window.
///
/// The same task watches the assembler's dropped-AU counter and sends `RequestKeyframe` over
/// `ctrl` (at most once per [`KEYFRAME_REQUEST_INTERVAL`]). It is the first place that can observe
/// the loss, so recovery does not wait for the decoder to notice a corrupt picture. A
/// [`StallWatchdog`] adds the case where no loss is counted at all (stream went quiet, or packets
/// stop completing an access unit): one request after 1 s without progress, a throttled warning
/// after 3 s without a decoded frame.
async fn pump_video(
    mut video: VideoReceiver,
    mut events: broadcast::Receiver<TransportEvent>,
    stream_ended: Arc<AtomicBool>,
    decoded_frames: Arc<AtomicU64>,
    incomplete_units: Arc<AtomicU64>,
    slot: Arc<LatestSlot<Arc<AccessUnit>>>,
    ctrl: Option<CtrlSender>,
) {
    // Set while the transport reports Disconnected; a renegotiated ICE restart brings it back to
    // Connected. Only the give-up window below turns a disconnect into "the stream ended".
    let mut disconnected_at: Option<tokio::time::Instant> = None;
    let mut keyframes = KeyframeThrottle::default();
    let mut stall = StallWatchdog::default();
    let mut keyframe_ticker = tokio::time::interval(KEYFRAME_CHECK_INTERVAL);
    keyframe_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        // Check before the select: `video.recv()` holds a mutable borrow for the whole select, so
        // the counters must be read while no receive future is alive. The ticker guarantees this
        // runs even when no packet arrives for a while.
        let now = Instant::now();
        let published = video.published_units();
        let decoded = decoded_frames.load(Ordering::Relaxed);
        incomplete_units.store(video.incomplete_units(), Ordering::Relaxed);
        let action = stall.observe(now, published, decoded);
        if action.warn {
            warn!(
                published,
                decoded,
                threshold_s = STALL_WARN_AFTER.as_secs(),
                "the video stream has produced no frame for a while; the picture may be frozen"
            );
        }
        if action.request_keyframe {
            keyframes.mark_pending();
        }
        if let Some(ctrl) = ctrl.as_ref()
            && keyframes.observe(video.incomplete_units(), now)
        {
            match ctrl.send(keyframe_request_record()).await {
                Ok(()) => debug!("asked the agent for a keyframe after a lost access unit"),
                Err(error) => {
                    debug!(%error, "sending a keyframe request over ctrl failed");
                }
            }
        }
        let deadline = disconnected_at;
        let give_up = async move {
            match deadline {
                Some(at) => tokio::time::sleep_until(at + DISCONNECT_GIVE_UP).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(give_up);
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
                    // Not terminal: the agent runs the ICE restart policy. Remember when the
                    // outage began so a permanent one still closes the window.
                    if disconnected_at.is_none() {
                        disconnected_at = Some(tokio::time::Instant::now());
                    }
                    debug!(
                        give_up = ?DISCONNECT_GIVE_UP,
                        "media transport disconnected; waiting for an ICE restart"
                    );
                }
                Ok(TransportEvent::Connected) => {
                    if disconnected_at.take().is_some() {
                        debug!("media transport recovered after an ICE restart");
                    }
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
            _ = keyframe_ticker.tick() => {
                // The checks above run on the next iteration; this arm only exists to wake the
                // task when no RTP packet or transport event arrives for a while. It also drives
                // the stall warning when there is no ctrl channel to request a keyframe on.
            },
            _ = &mut give_up, if disconnected_at.is_some() => {
                stream_ended.store(true, Ordering::Release);
                debug!(
                    give_up = ?DISCONNECT_GIVE_UP,
                    "the media transport did not recover from the disconnect; ending the stream"
                );
                return;
            },
        }
    }
}

/// The parts of the final report gathered from the pipeline, the input forwarder and the session
/// tasks. Grouped so [`print_summary`] stays a small function.
struct FinalReport {
    /// Frame and decode counters.
    stats: ControllerStats,
    /// Whether the session presented on the low-latency waitable swapchain.
    waitable_swapchain: bool,
    /// Input forwarding counters.
    input: ForwardStats,
    /// Link measurements and session-task counters.
    session: SessionSummary,
    /// Whether the final `ReleaseAll` was queued (best effort).
    final_release_sent: bool,
}

/// Print the final summary the acceptance record quotes.
fn print_summary(
    options: &ControllerOptions,
    session_id: Option<&str>,
    reason: ExitReason,
    report: FinalReport,
    ctrl_open_ms: u128,
    out: &dyn ControllerOutput,
) {
    let FinalReport {
        stats,
        waitable_swapchain,
        input,
        session,
        final_release_sent,
    } = report;
    out.human("");
    out.human("==== controller summary ====");
    out.human(&format!("target         : {}", options.target));
    out.human(&format!(
        "session        : {}",
        session_id.unwrap_or("<none>")
    ));
    out.human(&format!("result         : {reason:?}"));
    out.human(&format!("frames presented: {}", stats.frames_presented));
    out.human(&format!("frames dropped  : {}", stats.frames_dropped));
    out.human(&format!("frames decoded  : {}", stats.frames_decoded));
    out.human(&format!("overwritten     : {}", stats.overwritten));
    out.human(&format!("frames incomplete: {}", stats.incomplete));
    out.human(&format!(
        "swapchain       : {} ({} present timeouts)",
        if waitable_swapchain {
            "waitable"
        } else {
            "vsync"
        },
        stats.present_timeouts
    ));
    out.human(&format!(
        "recv→present    : {:.2} / {:.2} ms",
        stats.recv_to_present_p50_ms, stats.recv_to_present_p95_ms
    ));
    out.human(&format!(
        "present         : {:.2} / {:.2} ms",
        stats.present_p50_ms, stats.present_p95_ms
    ));
    out.human(&format!(
        "input age       : {:.2} / {:.2} ms",
        stats.input_age_p50_ms, stats.input_age_p95_ms
    ));
    out.human(&format!("link rtt        : {}", format_rtt(session.rtt_ms)));
    out.human(&format!(
        "link loss       : {}",
        format_loss(session.fraction_lost)
    ));
    out.human(&format!(
        "bitrate tier    : {} (measured inbound {})",
        format_bitrate_tier(session.bitrate_bps),
        format_mbps(session.bitrate_bps)
    ));
    out.human(&format!(
        "display switches: {} sent, {} dropped (queue full)",
        session.counts.display_switches_sent, session.counts.display_switch_dropped
    ));
    out.human(&format!(
        "clipboard       : {} sent, {} received, {} skipped",
        session.counts.clipboard_sent,
        session.counts.clipboard_received,
        session.counts.clipboard_dropped
    ));
    out.human(&format!("input ctrl open : {ctrl_open_ms} ms after launch"));
    out.human(&format!("input sent      : {}", input.sent));
    out.human(&format!(
        "input dropped   : {} moves, {} events",
        input.dropped_moves, input.dropped_events
    ));
    out.human(&format!(
        "input release   : {}",
        if final_release_sent {
            "sent (best effort)"
        } else {
            "not sent (no ctrl, closed or timed out)"
        }
    ));
    out.human(&format!(
        "decode p50/p95  : {:.2} / {:.2} ms",
        stats.decode_p50_ms, stats.decode_p95_ms
    ));
    out.human(&format!(
        "backend         : {}",
        stats.backend.map_or("none", DecoderBackend::as_str)
    ));
    match stats.luma {
        Some(luma) => out.human(&format!(
            "luma            : min={} max={} mean={:.1} variance={:.1} pixels={} uniform={}",
            luma.min,
            luma.max,
            luma.mean,
            luma.variance,
            luma.pixels,
            luma.is_uniform()
        )),
        None => out.human("luma            : n/a (one-shot readback unavailable or not reached)"),
    }
}

/// Install a `RUST_LOG`-driven subscriber; default level `info`.
///
/// `events` selects the writer: the supervised engine (`--events`) logs to **stderr**, which the
/// shell forwards into `controller.log` (stdout is the event pipe); the standalone CLI keeps its
/// historical stdout writer, so the m0–m5 captures are unchanged.
///
/// `try_init` is used so embedding the binary in a test harness that already installed a subscriber
/// does not panic.
pub fn init_logging(events: bool) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false);
    if events {
        let _ = builder.with_writer(std::io::stderr).try_init();
    } else {
        let _ = builder.try_init();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ControllerOptions, DEFAULT_TITLE, DEFAULT_URL, KEYFRAME_REQUEST_INTERVAL, KeyframeThrottle,
        STALL_REQUEST_AFTER, STALL_WARN_AFTER, STALL_WARN_INTERVAL, StallAction, StallWatchdog,
        abort_on_graceful_end, controller_left, keyframe_request_record, parse_auth_line,
        parse_options, session_config,
    };
    use crate::ExitReason;
    use std::time::{Duration, Instant};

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
            ControllerOptions {
                url: "ws://127.0.0.1:18080/ws".to_owned(),
                target: "123456789".to_owned(),
                password: "12345678".to_owned(),
                password_stdin: false,
                title: "Reachly M2".to_owned(),
                test_input: false,
                stun_urls: Vec::new(),
                turn_urls: Vec::new(),
                ice_policy: None,
                events: false,
            }
        );
    }

    #[test]
    fn ice_urls_and_the_policy_are_wired_into_the_session_config() {
        let options = parse_options(args(&[
            "--target",
            "123456789",
            "--password",
            "12345678",
            "--stun",
            "stun:a.example.com:3478",
            "--turn",
            "turn:a.example.com:3478,turn:b.example.com:3478",
            "--ice-policy",
            "relay",
        ]))
        .expect("ICE flags parse");
        assert_eq!(options.turn_urls.len(), 2);
        assert_eq!(options.stun_urls.len(), 1);

        let config = session_config(&options);
        assert_eq!(config.ice_policy, super::IcePolicy::Relay);
        assert_eq!(config.turn_urls.len(), 2);
        assert_eq!(config.stun_urls.len(), 1);
        assert!(
            parse_options(args(&[
                "--target",
                "123456789",
                "--password",
                "12345678",
                "--ice-policy",
                "turbo",
            ]))
            .is_err(),
            "an unknown policy must be rejected"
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
        use crate::TEST_INPUT_SCRIPT;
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
        let options = ControllerOptions::default();
        assert_eq!(options.url, DEFAULT_URL);
        assert_eq!(options.title, DEFAULT_TITLE);
        assert!(options.target.is_empty());
        assert!(!options.password_stdin, "--password-stdin is opt-in");
        assert!(
            !options.events,
            "--events is opt-in (the CLI keeps its m0-m5 output)"
        );
        assert_eq!(super::WINDOW_WIDTH, 1280);
        assert_eq!(super::WINDOW_HEIGHT, 720);
        assert_eq!(super::REMOTE_TRACK_TIMEOUT, Duration::from_secs(15));
    }

    #[test]
    fn a_graceful_close_sends_one_abort_and_other_endings_send_none() {
        use std::cell::Cell;

        assert!(controller_left(ExitReason::WindowClosed));
        assert!(
            !controller_left(ExitReason::StreamEnded),
            "the peer ending the stream is not the controller leaving"
        );
        assert!(
            !controller_left(ExitReason::DecodeFatal),
            "a local fatal error must not claim a clean departure"
        );

        let calls = Cell::new(0);
        abort_on_graceful_end(ExitReason::WindowClosed, || {
            calls.set(calls.get() + 1);
            Ok(())
        });
        assert_eq!(
            calls.get(),
            1,
            "a normal close sends exactly one Abort envelope"
        );

        for reason in [ExitReason::StreamEnded, ExitReason::DecodeFatal] {
            abort_on_graceful_end(reason, || {
                calls.set(calls.get() + 1);
                Ok(())
            });
        }
        assert_eq!(
            calls.get(),
            1,
            "failed connects and fatal endings must not send Abort"
        );
    }

    #[test]
    fn a_failed_abort_is_logged_and_does_not_change_the_exit() {
        // The best-effort Abort must not turn a clean user exit into an error: the helper
        // swallows the failure (and logs it at debug!).
        abort_on_graceful_end(ExitReason::WindowClosed, || {
            Err(reachly_session::SessionError::Protocol(
                "the signaling client is gone".to_owned(),
            ))
        });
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

    #[test]
    fn a_lost_access_unit_requests_one_keyframe_per_500ms_window() {
        use std::time::Instant;

        let base = Instant::now();
        let mut throttle = KeyframeThrottle::default();
        assert!(
            throttle.observe(1, base),
            "the first observed drop sends a request immediately"
        );
        assert!(
            !throttle.observe(2, base + Duration::from_millis(100)),
            "a second loss inside the window must not send another request"
        );
        assert!(
            !throttle.observe(2, base + Duration::from_millis(499)),
            "the suppressed loss stays pending until the window opens"
        );
        assert!(
            throttle.observe(2, base + KEYFRAME_REQUEST_INTERVAL),
            "the pending loss is sent when the 500 ms window opens"
        );
        assert!(
            !throttle.observe(3, base + Duration::from_millis(600)),
            "a new loss re-enters the cooldown"
        );
        assert!(
            throttle.observe(3, base + Duration::from_millis(1_000)),
            "the next window sends the pending request"
        );
        assert!(
            !throttle.observe(3, base + Duration::from_millis(1_100)),
            "a level that stopped growing never sends again"
        );
    }

    #[test]
    fn the_keyframe_request_record_is_the_protocol_request() {
        use reachly_protocol::input::{self, InputEvent};

        let record = keyframe_request_record();
        assert_eq!(
            input::decode(&record).expect("the request record decodes"),
            InputEvent::RequestKeyframe
        );
    }

    #[test]
    fn a_watchdog_request_uses_the_same_cooldown_as_a_loss() {
        let base = Instant::now();
        let mut throttle = KeyframeThrottle::default();
        throttle.mark_pending();
        assert!(
            throttle.observe(0, base),
            "a stall request sends even when no access unit was dropped"
        );
        throttle.mark_pending();
        assert!(
            !throttle.observe(0, base + Duration::from_millis(100)),
            "the watchdog cannot bypass the 500 ms floor"
        );
        assert!(
            throttle.observe(0, base + KEYFRAME_REQUEST_INTERVAL),
            "a suppressed stall request is retried when the window opens"
        );
    }

    #[test]
    fn a_silent_stream_requests_one_keyframe_after_one_second() {
        let base = Instant::now();
        let mut watchdog = StallWatchdog::default();
        assert_eq!(
            watchdog.observe(base, 3, 2),
            StallAction::default(),
            "the first observation only establishes a baseline"
        );
        assert!(
            !watchdog
                .observe(base + STALL_REQUEST_AFTER - Duration::from_millis(1), 3, 2)
                .request_keyframe,
            "ordinary jitter below one second must not trigger a request"
        );
        let action = watchdog.observe(base + STALL_REQUEST_AFTER, 3, 2);
        assert!(
            action.request_keyframe,
            "a stream that stopped making progress must ask for a keyframe"
        );
        assert_eq!(
            watchdog.observe(base + Duration::from_secs(2), 3, 2),
            StallAction::default(),
            "one request per stall episode, not one per tick"
        );
    }

    #[test]
    fn a_new_access_unit_or_a_decoded_frame_ends_the_stall_episode() {
        let base = Instant::now();
        let mut watchdog = StallWatchdog::default();
        assert_eq!(watchdog.observe(base, 3, 2), StallAction::default());
        assert!(
            watchdog
                .observe(base + STALL_REQUEST_AFTER, 3, 2)
                .request_keyframe
        );

        // A newly delivered AU is progress, even before the decoder produces a frame.
        assert_eq!(
            watchdog.observe(base + Duration::from_secs(2), 4, 2),
            StallAction::default()
        );
        // ... and after another second of silence the next episode requests again.
        assert!(
            watchdog
                .observe(base + Duration::from_secs(3), 4, 2)
                .request_keyframe,
            "a later stall is a new episode"
        );
        // A decoded frame is progress too.
        assert_eq!(
            watchdog.observe(base + Duration::from_secs(4), 4, 3),
            StallAction::default()
        );
    }

    #[test]
    fn the_stall_warning_starts_at_three_seconds_and_is_hourly() {
        let base = Instant::now();
        let mut watchdog = StallWatchdog::default();
        assert!(!watchdog.observe(base, 0, 0).warn);
        assert!(!watchdog.observe(base + Duration::from_secs(2), 0, 0).warn);
        assert!(
            watchdog.observe(base + STALL_WARN_AFTER, 0, 0).warn,
            "three seconds without a decoded frame must leave one warning"
        );
        assert!(
            !watchdog.observe(base + Duration::from_secs(10), 0, 0).warn,
            "a static desktop must not flood the log"
        );
        assert!(
            watchdog
                .observe(base + STALL_WARN_INTERVAL + STALL_WARN_AFTER, 0, 0)
                .warn,
            "another warning is due after an hour"
        );
    }

    #[test]
    fn auth_line_is_exactly_prefixed_and_eight_digits() {
        assert_eq!(
            parse_auth_line("password 73912054").as_deref(),
            Some("73912054")
        );
        for bad in [
            "73912054",
            "password 7391",
            "password 7391205a",
            "password  73912054",
        ] {
            assert_eq!(parse_auth_line(bad), None, "{bad}");
        }
    }

    #[test]
    fn password_and_password_stdin_are_mutually_exclusive() {
        let error = parse_options(
            [
                "--target",
                "482193776",
                "--password",
                "73912054",
                "--password-stdin",
            ]
            .map(str::to_owned)
            .to_vec(),
        )
        .expect_err("both sources");
        assert!(error.contains("--password-stdin"), "{error}");
        assert!(
            parse_options(
                ["--target", "482193776", "--password-stdin"]
                    .map(str::to_owned)
                    .to_vec()
            )
            .is_ok()
        );
    }
}

//! 受控端会话装配：把采集、编码、会话与传输装配成一条真实链路。
//!
//! 这是 `reachly-agent` 的库入口（CLI 与后续的客户端外壳共用）；`main.rs` 只做进程级装配
//! （DPI 感知、日志、参数解析、tokio 运行时与退出码映射）。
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
//!   最多 [`CTRL_OPEN_TIMEOUT`]；没打开就只用画面继续，不静默假装有输入。ctrl 打开后受控端
//!   立即下发一次 `DisplayList{active,count}`，控端据此显示 `active+1/count` 并按序号切屏。
//! - 切屏请求（`SelectDisplay`）由输入桥接从 ctrl 记录里分流后送到会话循环，
//!   [`AgentPipeline::switch_display`] 在编码线程上换采集源并重建编码器；成功后重新下发
//!   `DisplayList`。切换进行中到达的请求合并成最新索引（`display_switch_coalesced`），一次
//!   切换结束最多再补一次，避免连发热键反复重建 WGC/编码器。枚举/采集/超时失败计入
//!   `display_switch_failures` 并保留当前显示器；切换后编码器重建失败会以
//!   `display-switch-failed` 结束会话（策略见 `pipeline` 模块文档）。
//! - `clip` 通道同样按 [`CLIP_OPEN_TIMEOUT`] 有界等待：打开后启动剪贴板同步任务，未打开则本
//!   会话没有剪贴板同步（画面与输入不受影响）。
//! - 码率自适应（spec §5）：会话循环每秒取一次 `transport_stats()` 喂给纯策略
//!   [`AdaptivePolicy`]；丢包 >5% 或 RTT >150ms 连续 2s 降一档，连续 10s 正常升一档
//!   （8→4→2 Mbps，每档停留 ≥5s）。动作只把目标档位发布给编码线程，编码器重建仍走
//!   `EncodeState` 路径；1 Hz 行输出当前档位、弱网持续时长与升降次数。
//! - Ctrl-C 只让主循环退出：`Drop` 依次停下管线和采集线程，不会留下悬挂的 WGC 会话。
//! - 每 1 秒一条 `info!` 统计行，同时给出 `AgentStats`（编码/发送/输入/切屏/剪贴板/控制记录）
//!   与 `CaptureSource` 的采集健康度；热路径本身不做逐帧日志。
//!
//! # 不在本模块
//!
//! 光标叠加不在本模块；剪贴板同步的记账逻辑在 [`crate::clipboard`]，本模块只负责
//! 等 `clip` 通道打开后启动任务并给它真实的 `Clipboard`/`ClipSender`/`ClipReceiver`。
//! 切屏的采集源替换与编码器重建在 [`crate::pipeline`]，本模块只处理控制记录、
//! 下发 `DisplayList` 并维护当前选中的显示器。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use reachly_capture_win::display::{Display, enumerate_displays};
use reachly_capture_win::{CaptureError, CaptureSource, CaptureStats, CaptureStatsHandle};
use reachly_engine_events::{EndReason, EngineEvent, ErrorCode};
use reachly_input_win::{SendInputInjector, cursor_position};
use reachly_protocol::identity::{DeviceIdentity, IdentityError as ProtocolIdentityError};
use reachly_session::{
    AcceptedSession, AgentSession, ClipReceiver, ClipSender, CtrlReceiver, CtrlSender, IcePolicy,
    IceRestartState, SessionConfig, SessionError, WebrtcMedia,
};
use reachly_transport::TransportEvent;
use tokio::sync::watch;
use tracing::{debug, error, info, warn};

use crate::password::{DpapiPasswordStore, PasswordStore};
use crate::{
    AdaptivePolicy, AgentConfig, AgentCounters, AgentPipeline, AgentStats, ClipboardSync,
    ControlAction, ControlSlot, DEFAULT_MAX_EVENTS_PER_SEC, DpapiStore, IdentityError, InputBridge,
    PipelineError, RelayPolicy, RelayTransition, SwitchError, load_or_create, relay_bitrate_cap,
    relay_label,
};

/// Where one agent run sends its human-readable lines and its structured engine events.
///
/// The CLI uses [`StdoutOutput`]; the client shell plugs in its own implementation so `evt ...`
/// lines can travel on a pipe while human lines stay out of the event stream.
pub trait AgentOutput {
    /// One human-readable line (the evidence the CLI prints today).
    fn human(&self, line: &str);

    /// One structured engine event; the CLI ignores them.
    fn event(&self, event: &EngineEvent);
}

/// The CLI's output: human lines go to stdout, engine events are ignored.
pub struct StdoutOutput;

impl AgentOutput for StdoutOutput {
    fn human(&self, line: &str) {
        println!("{line}");
    }

    fn event(&self, _event: &EngineEvent) {}
}

/// The supervised engine's output: `evt ...` lines go to the event stream, human lines to stderr.
///
/// The split is type-level password hygiene: the `event` stream is the only place the one-time
/// password ever appears, and it goes to the parent's pipe (never to a file). `human` lines are
/// diagnostics the supervisor writes into `agent.log`, so nothing secret may be passed to them —
/// the one secret-bearing line (`agent one-time password = ...`) is only emitted on the
/// [`StdoutOutput`] path (see [`run`]).
///
/// The writer is behind a [`std::sync::Mutex`] because [`AgentOutput`] is shared by reference;
/// `event` writes exactly one `event.line() + "\n"` per call so a line can never be interleaved.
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

impl<W: std::io::Write + Send> AgentOutput for EventOutput<W> {
    fn human(&self, line: &str) {
        // stderr is the supervisor's log, not the event pipe. Writing human lines here keeps them
        // out of the `evt ...` stream the shell parses.
        eprintln!("{line}");
    }

    fn event(&self, event: &EngineEvent) {
        // A poisoned lock means another thread panicked mid-line. Dropping one event is better
        // than panicking the agent, which owns the controller session and the held input.
        if let Ok(mut out) = self.out.lock() {
            let _ = writeln!(out, "{}", event.line());
            // The parent reads the pipe as lines; flush so an event is never held in a buffer
            // while the engine waits for the next one.
            let _ = out.flush();
        }
    }
}

/// Watch the supervisor's stdin: `stop` or EOF requests the same shutdown as Ctrl-C.
///
/// `stop` is the supervised engine's cooperative stop command; EOF means the supervisor is gone
/// (killed or crashed), so the engine must not outlive it (spec §6.4). Read errors are treated
/// like EOF: a broken pipe carries the same meaning and there is nothing to report to a parent
/// that cannot read its own stdin. Only opened in `--events` mode, so the standalone CLI keeps its
/// m0–m5 behaviour (stdin may be NUL or redirected).
pub fn spawn_stop_watcher<R>(input: R, shutdown: watch::Sender<bool>) -> std::thread::JoinHandle<()>
where
    R: std::io::BufRead + Send + 'static,
{
    std::thread::spawn(move || {
        let mut input = input;
        let mut line = String::new();
        loop {
            line.clear();
            match input.read_line(&mut line) {
                // EOF: the supervisor closed the pipe.
                Ok(0) => break,
                Ok(_) => {
                    if line.trim() == "stop" {
                        break;
                    }
                }
                // A read error (broken pipe included) is indistinguishable from EOF here, and
                // both mean "the supervisor wants this engine gone".
                Err(_) => break,
            }
        }
        // `send` only fails when the agent already dropped every receiver (it is exiting), and
        // there is then nobody left to tell.
        let _ = shutdown.send(true);
    })
}

/// The error returned by [`run`].
///
/// The session assembly keeps its detailed error types (`CaptureError`, `SessionError`, ...); this
/// wrapper turns them into one opaque library error that the bin prints as
/// `reachly-agent: {error}`.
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

impl From<CaptureError> for AppError {
    fn from(error: CaptureError) -> Self {
        Self(Box::new(error))
    }
}

impl From<PipelineError> for AppError {
    fn from(error: PipelineError) -> Self {
        Self(Box::new(error))
    }
}

impl From<ProtocolIdentityError> for AppError {
    fn from(error: ProtocolIdentityError) -> Self {
        Self(Box::new(error))
    }
}

impl From<IdentityError> for AppError {
    fn from(error: IdentityError) -> Self {
        Self(Box::new(error))
    }
}

impl From<SessionError> for AppError {
    fn from(error: SessionError) -> Self {
        Self(Box::new(error))
    }
}

/// Default signaling endpoint (matches the M0 probe and the signaling server default).
pub const DEFAULT_URL: &str = "ws://127.0.0.1:8080/ws";
/// `enumerate_displays` sorts the primary display first, so index 0 is the conventional target.
pub const DEFAULT_DISPLAY: usize = 0;
/// Spec §3.3 default frame rate and bitrate.
pub const DEFAULT_FPS: u32 = 60;
pub const DEFAULT_BITRATE_BPS: u32 = 8_000_000;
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
/// How long one accepted session waits for the `clip` (clipboard-text) channel to open.
///
/// The clip channel opens on the same SCTP association as ctrl. Clipboard sync is a degradation,
/// not a session failure: after this deadline the session keeps streaming video without clipboard
/// sync, exactly like a missing ctrl channel keeps video without input.
const CLIP_OPEN_TIMEOUT: Duration = Duration::from_secs(5);
/// Input events per second accepted from the controller (see [`crate::input`]).
const INPUT_EVENTS_PER_SEC: u32 = DEFAULT_MAX_EVENTS_PER_SEC;
/// Upper bound on how long teardown waits for the input bridge to release held input.
///
/// The bridge re-checks its stop flag every [`crate::STOP_POLL_INTERVAL`] (50 ms), so this
/// should never be reached; it only keeps a buggy bridge from hanging the session shutdown.
const INPUT_STOP_TIMEOUT: Duration = Duration::from_secs(1);
/// Upper bound on how long teardown waits for the clipboard task.
///
/// The task checks its stop flag on every poll tick (200 ms), so this should never be reached. If
/// it is, the task is aborted: it holds no OS resource between ticks, so aborting cannot leak a
/// clipboard handle.
const CLIPBOARD_STOP_TIMEOUT: Duration = Duration::from_secs(1);
/// Upper bound on the 1 Hz adaptive-bitrate stats read inside the session select loop.
///
/// The facade already bounds one read at 2 s and the transport at 1 s; awaiting that directly in
/// the loop would delay shutdown, ctrl records and transport events by up to that long. 100 ms is
/// an order of magnitude above a healthy read (microseconds) while keeping the select loop
/// responsive; a timed-out read is treated as "unknown", exactly like a failed one.
const TRANSPORT_STATS_TIMEOUT: Duration = Duration::from_millis(100);

/// Parsed command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentOptions {
    /// Signaling endpoint.
    pub url: String,
    /// Index into the display enumeration.
    pub display: usize,
    /// Capture/encode frame rate.
    pub fps: u32,
    /// H.264 target bitrate.
    pub bitrate_bps: u32,
    /// Hard ceiling on the stream bitrate; also clamps the relay ceiling.
    pub max_bitrate_bps: u32,
    /// Bitrate ceiling applied while the media path is relayed.
    pub relay_bitrate_bps: u32,
    /// Fixed password; `None` means "generate a one-time one".
    pub password: Option<String>,
    /// `--fixed-password`: load the fixed password from this DPAPI file; conflicts with `--password`.
    pub fixed_password: Option<PathBuf>,
    /// `--stun` URLs, in the order given. Operator configuration, never wire data.
    pub stun_urls: Vec<String>,
    /// `--turn` URLs; the credentials arrive from signaling at session time.
    pub turn_urls: Vec<String>,
    /// `--ice-policy`; `None` means "derive it from the configured TURN URLs" (session default).
    pub ice_policy: Option<IcePolicy>,
    /// Acceptance-only: log `GetCursorPos` before/after each session (`--diagnostic-cursor`).
    pub diagnostic_cursor: bool,
    /// `--identity`: load/persist the device identity at this path; `None` keeps the per-process
    /// ephemeral identity.
    pub identity: Option<PathBuf>,
    /// `--events`: emit `evt ...` lines for the client shell instead of human output.
    pub events: bool,
}

impl Default for AgentOptions {
    fn default() -> Self {
        Self {
            url: DEFAULT_URL.to_owned(),
            display: DEFAULT_DISPLAY,
            fps: DEFAULT_FPS,
            bitrate_bps: DEFAULT_BITRATE_BPS,
            max_bitrate_bps: DEFAULT_BITRATE_BPS,
            relay_bitrate_bps: crate::RELAY_MAX_BITRATE_BPS,
            password: None,
            fixed_password: None,
            stun_urls: Vec::new(),
            turn_urls: Vec::new(),
            ice_policy: None,
            diagnostic_cursor: false,
            identity: None,
            events: false,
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
        // `relay` forces TURN-only candidates; it is the acceptance switch for the relay path.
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
pub fn session_config(options: &AgentOptions) -> SessionConfig {
    let mut config =
        SessionConfig::with_ice_urls(options.stun_urls.clone(), options.turn_urls.clone());
    if let Some(policy) = options.ice_policy {
        config.ice_policy = policy;
    }
    if options.fixed_password.is_some() {
        // A fixed password is long-lived; hold off the next accept after a rejection so an
        // online attacker cannot try passwords at full connection rate.
        config.rejection_delay = Duration::from_secs(2);
    }
    config
}

pub fn parse_options<I>(args: I) -> Result<AgentOptions, String>
where
    I: IntoIterator<Item = String>,
{
    let mut options = AgentOptions::default();
    let mut args = args.into_iter();
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--url" => options.url = next_value(&mut args, "--url")?,
            "--display" => options.display = parse_value(&mut args, "--display")?,
            "--fps" => options.fps = parse_value(&mut args, "--fps")?,
            "--bitrate" => options.bitrate_bps = parse_value(&mut args, "--bitrate")?,
            "--max-bitrate" => options.max_bitrate_bps = parse_value(&mut args, "--max-bitrate")?,
            "--relay-bitrate" => {
                options.relay_bitrate_bps = parse_value(&mut args, "--relay-bitrate")?
            }
            "--password" => options.password = Some(next_value(&mut args, "--password")?),
            "--fixed-password" => {
                let value = next_value(&mut args, "--fixed-password")?;
                if value.is_empty() {
                    return Err("--fixed-password must not be empty".to_owned());
                }
                options.fixed_password = Some(PathBuf::from(value));
            }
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
            "--identity" => {
                options.identity = Some(PathBuf::from(next_value(&mut args, "--identity")?))
            }
            // Boolean flag: it does not consume a value.
            "--events" => options.events = true,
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
    if options.max_bitrate_bps == 0 {
        return Err("--max-bitrate must be greater than zero".to_owned());
    }
    if options.relay_bitrate_bps == 0 {
        return Err("--relay-bitrate must be greater than zero".to_owned());
    }
    if options.url.is_empty() {
        return Err("--url must not be empty".to_owned());
    }
    // An empty password would register and print an empty secret while the controller rejects
    // empty input; fail at the CLI instead of half-starting a session.
    if options.password.as_deref().is_some_and(str::is_empty) {
        return Err("--password must not be empty".to_owned());
    }
    if options.password.is_some() && options.fixed_password.is_some() {
        return Err("--password and --fixed-password are mutually exclusive".to_owned());
    }
    Ok(options)
}

/// Generate an 8-digit one-time password with rejection sampling (no modulo bias).
///
/// This mirrors the M0 probe: the password never leaves this process; only the HMAC proof does.
pub fn random_one_time_password() -> Result<String, AppError> {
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

/// Load the fixed password from its DPAPI file.
///
/// A missing file is a configuration error, not "generate a new one": the controller already holds
/// the fixed password, so silently replacing it would make every connection fail.
fn load_fixed_password(path: &Path) -> Result<String, String> {
    match DpapiPasswordStore::new(path).load() {
        Ok(Some(password)) => Ok(password),
        Ok(None) => Err(format!(
            "the fixed password file {} is missing",
            path.display()
        )),
        Err(error) => Err(error.to_string()),
    }
}

/// Print the CLI usage on stdout (the `--help` / `-h` short circuit in the bin calls this).
pub fn print_usage() {
    let out = StdoutOutput;
    out.human("Usage: reachly-agent [options]");
    out.human("");
    out.human(&format!(
        "  --url <ws://host:port/ws>   signaling endpoint (default {DEFAULT_URL})"
    ));
    out.human("  --display <index>           monitor index from the enumeration (default 0)");
    out.human(&format!(
        "  --fps <n>                   capture/encode frame rate (default {DEFAULT_FPS})"
    ));
    out.human(&format!(
        "  --bitrate <bps>             H.264 target bitrate in bits/s (default {DEFAULT_BITRATE_BPS})"
    ));
    out.human(&format!(
        "  --max-bitrate <bps>         hard bitrate ceiling; also clamps --relay-bitrate (default {DEFAULT_BITRATE_BPS})"
    ));
    out.human(&format!(
        "  --relay-bitrate <bps>       bitrate ceiling while the media path is relayed (default {})",
        crate::RELAY_MAX_BITRATE_BPS
    ));
    out.human(
        "  --password <pw>             fixed password; omitted = print a random one-time one",
    );
    out.human(
        "  --fixed-password <path>     load the fixed password from a DPAPI file; conflicts with --password",
    );
    out.human(
        "  --identity <path>           load/persist the device identity at <path>; omitted = a fresh identity per process",
    );
    out.human(
        "  --events                    emit `evt ...` engine events on stdout; supervised mode stops on stdin stop/EOF",
    );
    out.human("  --stun <url>                STUN URL (repeatable, comma-separated); no default");
    out.human("  --turn <url>                TURN URL (repeatable, comma-separated); no default");
    out.human(
        "  --ice-policy direct|relay   override the derived ICE policy (default: relay URLs present => allow-relay)",
    );
    out.human(
        "  --diagnostic-cursor         acceptance only: log GetCursorPos before/after each session",
    );
}

/// The display the agent is currently capturing.
///
/// Survives display switches and controller sessions: the next controller starts on the display
/// the previous one left the agent on, and the `DisplayList` active index always matches the
/// source that was actually started.
pub struct ActiveDisplay {
    /// Index into the enumeration at the time the display was selected.
    pub index: usize,
    /// Capture target (holds the `HMONITOR`).
    pub display: Display,
    /// Display count at the time the display was selected.
    pub count: usize,
}

/// The effective encoder target and relay ceiling after applying `--max-bitrate`.
///
/// `--bitrate` is the desired target and `--relay-bitrate` the relay-mode cap; the hard
/// `--max-bitrate` clamps both. The relay cap is still applied as an upper bound by the encode
/// thread, so it can only lower the target, never raise it.
pub fn effective_bitrate_limits(options: &AgentOptions) -> (u32, u32) {
    let target = options.bitrate_bps.min(options.max_bitrate_bps);
    let relay = relay_bitrate_cap(options.relay_bitrate_bps, options.max_bitrate_bps);
    (target, relay)
}

/// Run one fallible startup step and report a fatal engine event when it fails.
///
/// The failure still propagates: the bin keeps printing the same `reachly-agent: {error}` on
/// stderr and exiting with code 1, while the shell learns the *category* before the process dies.
fn fatal_on<T, E>(out: &dyn AgentOutput, code: ErrorCode, result: Result<T, E>) -> Result<T, E> {
    if result.is_err() {
        out.event(&EngineEvent::Fatal { code });
    }
    result
}

/// Run the agent: register, then serve one controller session after another until shutdown.
pub async fn run(options: AgentOptions, out: &dyn AgentOutput) -> Result<(), AppError> {
    // Supervised mode (`--events`) owns its output: events on stdout, human lines on stderr. The
    // standalone CLI keeps the caller's `StdoutOutput`, so its stdout evidence stays byte-identical.
    // Selecting here (rather than in the bin) is what makes `reachly-agent --events` work too.
    let event_output = options.events.then(|| EventOutput::new(std::io::stdout()));
    let out: &dyn AgentOutput = match &event_output {
        Some(event_out) => event_out,
        None => out,
    };
    // One shutdown flag for every source: the stdin watcher (supervised mode), Ctrl-C and the
    // session loops all observe this channel, so `stop`, EOF and Ctrl-C take the same exit path
    // (including the input bridge's final `release_all`). Created before anything is spawned.
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    if options.events {
        // A supervised engine's stdin is its supervisor: `stop` asks for the same graceful
        // shutdown as Ctrl-C, and EOF means the supervisor died, so the engine must not orphan.
        // `StdinLock` is deliberately not `Send`, so the watcher thread gets its own buffered
        // handle to the same stdin instead of the caller's lock (the watcher is the only reader).
        spawn_stop_watcher(
            std::io::BufReader::new(std::io::stdin()),
            shutdown_tx.clone(),
        );
    }

    let displays = fatal_on(out, ErrorCode::Display, enumerate_displays())?;
    for (index, display) in displays.iter().enumerate() {
        out.human(&format!(
            "display[{index}]: {} {}x{} primary={} virtual={}",
            display.name, display.width, display.height, display.is_primary, display.is_virtual
        ));
    }
    let Some(target_display) = displays.get(options.display) else {
        // Nothing can be captured: a misconfigured `--display` is fatal, with the same message the
        // process prints on stderr.
        out.event(&EngineEvent::Fatal {
            code: ErrorCode::Display,
        });
        return Err(format!(
            "--display {} is out of range: {} display(s) found",
            options.display,
            displays.len()
        )
        .into());
    };
    let (bitrate_bps, relay_bitrate_bps) = effective_bitrate_limits(&options);
    let config = AgentConfig {
        fps: options.fps,
        bitrate_bps,
        relay_bitrate_bps,
        gop_frames: options.fps.saturating_mul(GOP_SECONDS).max(1),
    };
    fatal_on(out, ErrorCode::Config, config.validate())?;
    info!(
        requested_bitrate_bps = options.bitrate_bps,
        effective_bitrate_bps = bitrate_bps,
        max_bitrate_bps = options.max_bitrate_bps,
        relay_bitrate_bps,
        "effective bitrate policy"
    );
    // Printed (not only logged) so the operator sees the values before a controller connects.
    out.human(&format!(
        "agent bitrate = {bitrate_bps} bps (requested {}, max {}, relay cap {relay_bitrate_bps})",
        options.bitrate_bps, options.max_bitrate_bps
    ));

    // The source is created before registration (as the brief specifies) so a capture failure is
    // reported before a controller is told the device is online. It feeds the first accepted
    // session; later sessions start a fresh source because a pipeline owns its source.
    let mut pending_source = Some(fatal_on(
        out,
        ErrorCode::Capture,
        CaptureSource::start(target_display),
    )?);
    let mut active_display = ActiveDisplay {
        index: options.display,
        display: target_display.clone(),
        count: displays.len(),
    };
    info!(
        display = %target_display.name,
        width = target_display.width,
        height = target_display.height,
        "capture source ready"
    );

    let password = match (
        options.password.as_deref(),
        options.fixed_password.as_deref(),
    ) {
        (Some(password), _) => password.to_owned(),
        // A missing/corrupt fixed-password file is a configuration failure, not a reason to mint
        // a new password: the controller holds the fixed one and would never authenticate.
        (None, Some(path)) => fatal_on(out, ErrorCode::Config, load_fixed_password(path))?,
        // An OS RNG failure means no secret can be generated: nothing can start, so report it
        // before the process exits 1 (the shell would otherwise show only a generic crash).
        (None, None) => fatal_on(out, ErrorCode::Internal, random_one_time_password())?,
    };
    // M6 keeps the M2 ephemeral identity only when no `--identity` path is given. With a path the
    // Ed25519 seed is loaded from (or created in) the DPAPI-protected store, so the device ID is
    // stable across restarts (spec §8). A corrupt store is an error: never regenerate silently,
    // because the peer may still hold the old device ID.
    let (identity, device_id) = match options.identity.as_deref() {
        Some(path) => {
            let loaded = fatal_on(
                out,
                ErrorCode::Internal,
                load_or_create(&DpapiStore::new(path)),
            )?;
            info!(path = %path.display(), "loaded the persisted device identity");
            (loaded.identity, loaded.device_id.to_string())
        }
        None => {
            let identity = fatal_on(out, ErrorCode::Internal, DeviceIdentity::generate())?;
            let device_id = identity.device_id().to_string();
            (identity, device_id)
        }
    };
    let ice_config = session_config(&options);
    info!(
        policy = ice_config.ice_policy.as_str(),
        stun_urls = ice_config.stun_urls.len(),
        turn_urls = ice_config.turn_urls.len(),
        "effective ICE configuration"
    );
    out.human(&format!(
        "agent ice policy = {} (stun_urls={}, turn_urls={})",
        ice_config.ice_policy.as_str(),
        ice_config.stun_urls.len(),
        ice_config.turn_urls.len()
    ));
    let mut session = fatal_on(
        out,
        ErrorCode::Signaling,
        AgentSession::register_with(
            &options.url,
            identity,
            &password,
            Arc::new(WebrtcMedia::default()),
            ice_config,
        )
        .await,
    )?;

    // The password is a secret and travels only in the `evt ready` line (the parent reads it from
    // the pipe and shows it in the UI). The human line that used to print it stays for the
    // standalone CLI (`StdoutOutput`) only, so a supervised engine's stderr / `agent.log` never
    // contains it; the event line itself is the one place M6 wants the secret to appear.
    out.event(&EngineEvent::Ready {
        id: device_id.clone(),
        password: password.clone(),
    });
    out.human(&format!("agent device id = {device_id}"));
    if !options.events {
        out.human(&format!("agent one-time password = {password}"));
    }
    out.human("agent waiting for a controller (Ctrl-C to stop)");
    out.event(&EngineEvent::Waiting);

    // The Ctrl-C task owns the original sender; the stdin watcher (supervised mode only) holds a
    // clone, so either source reaches the same `shutdown_rx` and the same exit path.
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
                // The signaling connection ended for good (the reconnect policy gave up or the
                // server closed it), so this engine can never serve another controller. In
                // supervised mode that is a fatal failure: the shell must not keep showing a
                // live-looking `waiting` over a dead engine (it shows 出错了 and can retry). The
                // standalone CLI keeps its historical clean exit 0.
                if options.events {
                    out.event(&EngineEvent::Fatal {
                        code: ErrorCode::Signaling,
                    });
                    error!("signaling connection closed; the agent exits");
                    return Err("signaling connection closed; the agent exits"
                        .to_owned()
                        .into());
                }
                info!("signaling connection closed; the agent exits");
                break;
            }
            // Only a lost signaling client is fatal; everything else belongs to one controller
            // session (auth timeout, unexpected message, transport/SDP failure). A stranger who
            // can reach signaling must not be able to kill the agent with a bare ConnectRequest.
            Err(error) if error.is_fatal_for_agent() => {
                out.event(&EngineEvent::Fatal {
                    code: ErrorCode::Signaling,
                });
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
        // Emitted as soon as `accept_one` handed us a controller: the shell must leave `waiting`
        // before the (possibly slow) pipeline and transport setup starts.
        out.event(&EngineEvent::Connected {
            session: session_id.clone(),
        });
        match run_session(
            accepted,
            &mut pending_source,
            &mut active_display,
            config,
            &mut shutdown_rx,
            options.diagnostic_cursor,
        )
        .await
        {
            Ok(end) => {
                info!(%session_id, ?end, "controller session ended");
                out.event(&EngineEvent::Ended {
                    reason: end_reason_for(end),
                });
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
                // The session was already announced as `connected`, so it must also be announced
                // as ended or the shell would stay in `connected`. A local failure that is not a
                // transport error is the vocabulary's catch-all `local_stop`.
                out.event(&EngineEvent::Ended {
                    reason: EndReason::LocalStop,
                });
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
    /// [`CLIP_OPEN_TIMEOUT`] elapsed without `TransportEvent::ClipOpened`.
    ClipDeadline,
    /// One session-control record from the input bridge.
    Control(ControlAction),
    /// The input bridge ended, so its control channel is closed (never selected again).
    ControlClosed,
    /// A media transport event, or the end of the event stream.
    Event(Result<TransportEvent, tokio::sync::broadcast::error::RecvError>),
    /// The session's ICE restart state changed; `false` means the watch channel closed.
    RestartState(bool),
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
    fn spawn(
        receiver: CtrlReceiver,
        counters: Arc<AgentCounters>,
        session_id: &str,
        control: Arc<ControlSlot>,
    ) -> Self {
        let mut bridge = InputBridge::new(SendInputInjector::new(), INPUT_EVENTS_PER_SEC)
            .with_counters(counters)
            .with_control_slot(control);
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

/// The clipboard-sync task of one accepted session.
struct ClipboardTask {
    /// Set to ask the task to stop; it checks the flag on every poll tick (200 ms).
    stop: Arc<AtomicBool>,
    /// The task itself; aborted only if joining exceeds [`CLIPBOARD_STOP_TIMEOUT`].
    handle: tokio::task::JoinHandle<()>,
}

impl ClipboardTask {
    /// Spawn clipboard sync for an opened `clip` channel.
    ///
    /// The real clipboard is opened lazily per poll, so a busy clipboard degrades one poll, never
    /// the video stream.
    fn spawn(
        sender: ClipSender,
        receiver: ClipReceiver,
        counters: Arc<AgentCounters>,
        session_id: &str,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let task_stop = Arc::clone(&stop);
        let task_session = session_id.to_owned();
        let sync = ClipboardSync::new(counters);
        let handle = tokio::spawn(async move {
            sync.run(sender, receiver, task_stop).await;
            debug!(session = %task_session, "clipboard sync task finished");
        });
        info!(%session_id, "clipboard sync started");
        Self { stop, handle }
    }

    /// Ask the task to stop and join it (bounded; abort only if the bounded join timed out).
    async fn stop(mut self, session_id: &str) {
        self.stop.store(true, Ordering::Release);
        match tokio::time::timeout(CLIPBOARD_STOP_TIMEOUT, &mut self.handle).await {
            Ok(Ok(())) => debug!(%session_id, "clipboard sync joined"),
            Ok(Err(error)) => warn!(%session_id, %error, "the clipboard sync task failed"),
            Err(_) => {
                // The task only holds the clipboard during one synchronous read/write, so
                // aborting it between ticks cannot leave the clipboard open.
                warn!(
                    %session_id,
                    timeout = ?CLIPBOARD_STOP_TIMEOUT,
                    "the clipboard sync task did not stop in time; aborting it"
                );
                self.handle.abort();
            }
        }
    }
}

/// Why a controller session ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionEnd {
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

/// Map how one session ended onto the engine event vocabulary's `Ended.reason`.
///
/// The brief's table: stop/signal → `Shutdown`; peer closed → `PeerClosed`; transport error →
/// `Transport`; anything else → `LocalStop`. `TransportClosed` is the peer connection being gone
/// (the event channel closed), not a transport error, so it maps to `PeerClosed`.
pub fn end_reason_for(end: SessionEnd) -> EndReason {
    match end {
        SessionEnd::Shutdown => EndReason::Shutdown,
        SessionEnd::ControllerGone | SessionEnd::TransportClosed => EndReason::PeerClosed,
        SessionEnd::TransportFailed => EndReason::Transport,
        SessionEnd::PipelineEnded => EndReason::LocalStop,
    }
}

/// The end-of-session decision for one transport event.
///
/// `Disconnected` is deliberately **not** terminal any more (M5 T7): it is the trigger for the
/// session's ICE restart policy, which either recovers the link or gives up with a clear reason
/// (published on [`AcceptedSession::restart_state`]). `Failed` still ends the session immediately,
/// and the restart monitor closes the transport when its policy gives up, which ends the stream
/// through the event channel. The variant is kept only for the log/summary reason.
pub fn session_end_for(event: &TransportEvent) -> Option<SessionEnd> {
    match event {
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
    control: &Arc<ControlSlot>,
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
        Arc::clone(control),
    ));
    true
}

/// Take the `clip` endpoints if the channel has opened, and start the clipboard sync task.
///
/// Returns `false` when the channel has no usable sender/receiver yet (or one was already taken).
fn start_clipboard(
    accepted: &AcceptedSession,
    counters: &Arc<AgentCounters>,
    slot: &mut Option<ClipboardTask>,
) -> bool {
    if slot.is_some() {
        return false;
    }
    // Take the sender first: on a momentarily missing sender the receiver must stay untaken, or
    // clipboard sync would be disabled for the rest of the session.
    let Some(sender) = accepted.clip_sender() else {
        return false;
    };
    let Some(receiver) = accepted.clip_receiver() else {
        return false;
    };
    *slot = Some(ClipboardTask::spawn(
        sender,
        receiver,
        Arc::clone(counters),
        &accepted.session_id,
    ));
    true
}

/// Send the agent's current `DisplayList` on the `ctrl` channel.
///
/// Sent once after ctrl opens and again after every successful switch, so the controller can show
/// `active + 1 / count` without knowing display names (plan ruling R2). A failure is logged, not
/// fatal: the stream keeps running and the next switch retries the record.
pub async fn send_display_list(
    sender: &CtrlSender,
    active: &ActiveDisplay,
    session_id: &str,
) -> bool {
    let active_index = u8::try_from(active.index).unwrap_or(u8::MAX);
    let count = u8::try_from(active.count).unwrap_or(u8::MAX);
    let record: BytesMut = crate::display_list_record(active_index, count);
    match sender.send(record.freeze()).await {
        Ok(()) => {
            debug!(%session_id, active = active_index, count, "sent the display list");
            true
        }
        Err(error) => {
            warn!(%session_id, %error, "sending the display list failed");
            false
        }
    }
}

/// Perform one display switch and update the active display / `DisplayList` state.
///
/// Out-of-range indices are dropped and counted as ignored control records (never clamped to a
/// different monitor). Enumerate/capture/timeout failures are counted in
/// `display_switch_failures` and the current display keeps streaming; a post-switch encoder
/// rebuild failure is detected by the pipeline itself and ends the session with
/// `display-switch-failed`.
async fn switch_once(
    index: u8,
    pipeline: &AgentPipeline,
    active: &mut ActiveDisplay,
    ctrl_sender: &Option<CtrlSender>,
    counters: &Arc<AgentCounters>,
    session_id: &str,
) {
    if usize::from(index) == active.index {
        // A repeat request for the already-active display (a hotkey pressed twice or a stale
        // controller): re-send the list so the controller can resynchronise, but do not tear down
        // and restart WGC for nothing.
        debug!(%session_id, index, "ignoring a SelectDisplay for the active display");
        counters.record_display_switch_resend();
        if let Some(sender) = ctrl_sender {
            send_display_list(sender, active, session_id).await;
        }
        return;
    }

    match pipeline.switch_display(index).await {
        Ok(switched) => {
            let target = switched.display;
            info!(
                %session_id,
                index = switched.index,
                display = %target.name,
                count = switched.count,
                "switched the capture display"
            );
            active.index = switched.index;
            active.display = target;
            active.count = switched.count;
            match ctrl_sender {
                Some(sender) => {
                    send_display_list(sender, active, session_id).await;
                }
                None => debug!(
                    %session_id,
                    "no ctrl sender is open; the display list will be sent when it opens"
                ),
            }
        }
        Err(SwitchError::OutOfRange { index, count }) => {
            counters.record_control_ignored();
            debug!(
                %session_id,
                index,
                count,
                "dropping a SelectDisplay whose index is out of range"
            );
        }
        Err(error) => {
            // The old display keeps streaming (see `AgentPipeline::switch_display`); this is a
            // failed request, not a reason to end the session.
            counters.record_display_switch_failure();
            warn!(
                %session_id,
                index,
                %error,
                "display switch failed; keeping the current display"
            );
        }
    }
}

/// Run one accepted session: capture → encode → send until Ctrl-C or the controller disconnects.
async fn run_session(
    mut accepted: AcceptedSession,
    pending_source: &mut Option<CaptureSource>,
    active_display: &mut ActiveDisplay,
    config: AgentConfig,
    shutdown: &mut watch::Receiver<bool>,
    diagnostic_cursor: bool,
) -> Result<SessionEnd, AppError> {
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
        None => {
            // A new controller starts on the display the previous session left active. The
            // enumeration may have changed in between (hot-plug, resolution), so re-resolve the
            // index/count before the `DisplayList` is sent for this session.
            if let Ok(displays) = enumerate_displays()
                && let Some(index) = displays
                    .iter()
                    .position(|display| display.id == active_display.display.id)
            {
                active_display.index = index;
                active_display.count = displays.len();
                active_display.display = displays[index].clone();
            }
            CaptureSource::start(&active_display.display)?
        }
    };
    let capture_stats = source.stats_handle();
    let device = source.device().clone();
    let context = source.context().clone();
    let relay_bitrate_bps = config.relay_bitrate_bps;
    // `start_capture` spawns the tokio send task that forwards capacity-1 encoded samples to
    // `VideoSender`; the encode thread owns the capture source from here on.
    let mut pipeline = AgentPipeline::start_capture(source, device, context, config, video_sender)?;
    info!(%session_id, "agent pipeline started");
    // The bridge records its counters into the pipeline snapshot, so the 1 Hz line reports input
    // alongside video without a second snapshot or a second lock.
    let counters = pipeline.counters();
    // Adaptive bitrate (spec §5): the session loop is the only place that can await the transport
    // statistics, so the policy lives here and only publishes a rung to the encode thread. The
    // configured bitrate is its ceiling; a weak link steps 8 -> 4 -> 2 Mbit/s and a sustained
    // recovery climbs back, both under the policy's own hysteresis.
    let mut adaptive = AdaptivePolicy::new(config.bitrate_bps);
    // Relay mode (spec §5, M5): the same 1 Hz stats sample that feeds the adaptive policy also
    // tells whether the selected candidate pair is relayed. The transition is counted and logged
    // once; the cap itself is applied on the encode thread through `set_relay_mode`.
    let mut relay_policy = RelayPolicy::new();
    // Latest raw relay sample, so the summary line can distinguish `false` from `unknown`.
    let mut relay_sample: Option<bool> = None;

    // The input bridge owns the ctrl receiver; control actions it demultiplexes arrive here. The
    // bounded latest-wins slot is created before the bridge starts so its `recv` can be a
    // permanent select arm; a burst of hotkeys can never grow memory or queue a second switch.
    let control = Arc::new(ControlSlot::new());
    let mut control_open = true;
    // The ctrl sender is set once the channel opens; it is how `DisplayList` reaches the
    // controller and is reused after every display switch.
    let mut ctrl_sender: Option<CtrlSender> = None;

    let mut ticker = tokio::time::interval(SUMMARY_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // The ctrl channel opens asynchronously after the media transport connects. Waiting for it is
    // a select branch, not a blocking await, so video events keep being handled while we wait.
    let mut input_task: Option<InputTask> = None;
    // ICE restart state: the session facade recovers a short disconnect or closes the session
    // when the policy gives up. `Disconnected` alone is not a reason to end (see `session_end_for`).
    let mut restart_state = accepted.restart_state();
    let mut ctrl_pending = true;
    let ctrl_deadline = tokio::time::sleep(CTRL_OPEN_TIMEOUT);
    tokio::pin!(ctrl_deadline);
    // The clip channel opens the same way; clipboard sync is a bounded-wait degradation.
    let mut clipboard_task: Option<ClipboardTask> = None;
    let mut clip_pending = true;
    let clip_deadline = tokio::time::sleep(CLIP_OPEN_TIMEOUT);
    tokio::pin!(clip_deadline);

    let end = loop {
        let step = {
            // Re-borrow the event stream each iteration: the arms below need the rest of `accepted`
            // (to take the ctrl receiver) once the select future — and its borrow — is gone.
            let events = accepted.events();
            tokio::select! {
                _ = shutdown.changed() => SessionStep::Shutdown,
                _ = ticker.tick() => SessionStep::Tick,
                _ = &mut ctrl_deadline, if ctrl_pending => SessionStep::CtrlDeadline,
                _ = &mut clip_deadline, if clip_pending => SessionStep::ClipDeadline,
                action = control.recv(), if control_open => match action {
                    Some(action) => SessionStep::Control(action),
                    None => SessionStep::ControlClosed,
                },
                state = restart_state.changed() => SessionStep::RestartState(state.is_ok()),
                event = events.recv() => SessionStep::Event(event),
            }
        };
        match step {
            SessionStep::Shutdown => break SessionEnd::Shutdown,
            SessionStep::Tick => {
                // One stats snapshot per second feeds the adaptive policy. The read is bounded
                // tightly (see [`TRANSPORT_STATS_TIMEOUT`]) so a wedged driver cannot stall the
                // select loop; it never blocks the encode thread (the rung is an atomic).
                let stats =
                    tokio::time::timeout(TRANSPORT_STATS_TIMEOUT, accepted.transport_stats())
                        .await
                        .ok()
                        .flatten();
                let action = adaptive.observe(Instant::now(), stats);
                if let Some(bitrate_bps) = action.bitrate() {
                    pipeline.set_adaptive_bitrate(bitrate_bps);
                    debug!(
                        %session_id,
                        bitrate_bps,
                        action = action.as_str(),
                        "adaptive bitrate step requested"
                    );
                }
                // Relay mode is re-evaluated on the same 1 Hz sample. Unknown samples (a failed
                // read, or a report without a selected pair) keep the current mode; only a
                // confirmed relayed/direct pair transitions, and each transition is logged once.
                relay_sample = stats.and_then(|stats| stats.relay);
                match relay_policy.observe(stats) {
                    RelayTransition::Entered => {
                        counters.record_relay_mode_enter();
                        pipeline.set_relay_mode(true);
                        info!(
                            %session_id,
                            relay_bitrate_bps,
                            "the selected ICE candidate pair is relayed; capping the stream at 30 fps and the configured relay bitrate"
                        );
                    }
                    RelayTransition::Exited => {
                        counters.record_relay_mode_exit();
                        pipeline.set_relay_mode(false);
                        info!(
                            %session_id,
                            "the media path is no longer relayed; restoring the configured quality"
                        );
                    }
                    RelayTransition::Unchanged => {}
                }
                // Sample the source that is active now, not the one the session started with:
                // a display switch replaces the capture source (and its counters) on the encode
                // thread, so the initial handle would freeze for the rest of the session.
                let capture = pipeline
                    .capture_stats()
                    .unwrap_or_else(|| capture_stats.clone());
                log_summary(
                    &pipeline,
                    &capture,
                    adaptive_line(&adaptive),
                    relay_sample,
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
                if start_input_bridge(&accepted, &counters, &control, &mut input_task) {
                    // The channel opened but the event was missed (a lagged receiver, a transport
                    // that opened ctrl before broadcasting). Input still works; note it and move on.
                    info!(
                        %session_id,
                        "the ctrl channel opened after the wait deadline; input bridge started"
                    );
                    ctrl_sender = accepted.ctrl_sender();
                    if let Some(sender) = &ctrl_sender {
                        send_display_list(sender, active_display, &session_id).await;
                    }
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
            SessionStep::ClipDeadline => {
                clip_pending = false;
                if start_clipboard(&accepted, &counters, &mut clipboard_task) {
                    info!(
                        %session_id,
                        "the clip channel opened after the wait deadline; clipboard sync started"
                    );
                } else {
                    // Clipboard sync needs its own DataChannel; without it the controller can not
                    // paste local text remotely. Video and input are unaffected.
                    warn!(
                        %session_id,
                        timeout = ?CLIP_OPEN_TIMEOUT,
                        "the clip channel did not open; this session continues without clipboard sync"
                    );
                }
            }
            SessionStep::Control(ControlAction::SelectDisplay { index }) => {
                // WGC start is a user-triggered slow path: this await can block the select loop
                // for up to `SWITCH_TIMEOUT` (5 s), so a wedged capture start delays Ctrl-C and
                // transport events by that bound. It is never on the frame path and the bound is
                // explicit; shutdown resumes as soon as the switch returns or times out.
                switch_once(
                    index,
                    &pipeline,
                    active_display,
                    &ctrl_sender,
                    &counters,
                    &session_id,
                )
                .await;
                // Handle at most one request that arrived while the switch ran. The bounded slot
                // itself already collapsed a hotkey burst to the newest index (and counted the
                // overwritten ones), so one extra switch per wake-up is the worst case.
                match control.try_take() {
                    Some(ControlAction::SelectDisplay { index }) => {
                        switch_once(
                            index,
                            &pipeline,
                            active_display,
                            &ctrl_sender,
                            &counters,
                            &session_id,
                        )
                        .await;
                    }
                    Some(ControlAction::RequestKeyframe) => pipeline.request_keyframe(),
                    None => {}
                }
            }
            SessionStep::Control(ControlAction::RequestKeyframe) => {
                // The MFT is thread-affine, so the session loop only publishes the request; the
                // encode thread applies it with `Encoder::force_keyframe`. A typed failure there
                // is counted and logged, never a reason to rebuild the whole pipeline or end the
                // session: the receiver retries on the next lost AU.
                pipeline.request_keyframe();
                debug!(
                    %session_id,
                    "forwarding RequestKeyframe to the encode thread"
                );
            }
            SessionStep::ControlClosed => {
                // The bridge ended, so `recv()` would return `None` immediately from now on;
                // disabling the select arm keeps the loop from spinning on a closed channel.
                control_open = false;
                debug!(%session_id, "the input bridge ended; no more session control records");
            }
            SessionStep::RestartState(open) => {
                if !open {
                    // The watcher is only closed when the accepted session itself is dropped;
                    // that cannot happen while this loop owns it. Keep serving the stream.
                    debug!(%session_id, "the ICE restart state watcher closed");
                    continue;
                }
                match restart_state.borrow_and_update().clone() {
                    IceRestartState::Closed(reason) => {
                        info!(
                            %session_id,
                            %reason,
                            "the ICE restart policy closed the session; returning to accept_one"
                        );
                        break SessionEnd::ControllerGone;
                    }
                    IceRestartState::Restarted => {
                        info!(%session_id, "the media link recovered after an ICE restart");
                    }
                    other => debug!(%session_id, ?other, "ICE restart state changed"),
                }
            }
            SessionStep::Event(Ok(TransportEvent::CtrlOpened)) => {
                ctrl_pending = false;
                if input_task.is_some() {
                    debug!(%session_id, "ignoring a duplicate CtrlOpened");
                } else if start_input_bridge(&accepted, &counters, &control, &mut input_task) {
                    debug!(%session_id, "ctrl input channel opened");
                    ctrl_sender = accepted.ctrl_sender();
                    match &ctrl_sender {
                        Some(sender) => {
                            send_display_list(sender, active_display, &session_id).await;
                        }
                        None => warn!(
                            %session_id,
                            "CtrlOpened was reported without a usable ctrl sender; the display list is not sent"
                        ),
                    }
                } else {
                    warn!(
                        %session_id,
                        "the transport reported CtrlOpened without a usable ctrl receiver"
                    );
                }
            }
            SessionStep::Event(Ok(TransportEvent::ClipOpened)) => {
                clip_pending = false;
                if clipboard_task.is_some() {
                    debug!(%session_id, "ignoring a duplicate ClipOpened");
                } else if start_clipboard(&accepted, &counters, &mut clipboard_task) {
                    debug!(%session_id, "clip channel opened; clipboard sync started");
                } else {
                    warn!(
                        %session_id,
                        "the transport reported ClipOpened without usable clip endpoints"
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
    // The clipboard task does not touch input state; stop it before the final summary so its last
    // applied text is included in the counters.
    if let Some(task) = clipboard_task {
        task.stop(&session_id).await;
    }
    // Stop the encode thread before closing the peer connection: `stop` joins it, so the capture
    // source, encoder MFTs and immediate context are all released on their owning thread first.
    pipeline.stop();
    // Sample after the bridge stopped (its final `release_all` already ran) so the final summary
    // contains the settled position the controller's absolute moves produced.
    let capture = pipeline
        .capture_stats()
        .unwrap_or_else(|| capture_stats.clone());
    log_summary(
        &pipeline,
        &capture,
        adaptive_line(&adaptive),
        relay_sample,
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

/// The adaptive-bitrate fields of one summary line.
///
/// The step counters come from the shared [`AgentStats`] (the encode thread counts the requests it
/// applies); the current rung and the running weak timer come from the policy this session loop
/// owns. `weak_ms = 0` means the link is not weak right now (or no stats arrived yet), not that it
/// is unknown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdaptiveLine {
    /// Bitrate of the current rung, in bits per second.
    pub bitrate_bps: u32,
    /// How long the link has been continuously weak, in milliseconds.
    pub weak_ms: u64,
}

/// Snapshot the adaptive policy for one summary line.
pub fn adaptive_line(policy: &AdaptivePolicy) -> AdaptiveLine {
    AdaptiveLine {
        bitrate_bps: policy.bitrate_bps(),
        weak_ms: policy.weak_for(Instant::now()).map_or(0, |weak| {
            u64::try_from(weak.as_millis()).unwrap_or(u64::MAX)
        }),
    }
}

/// The three bitrate fields the 1 Hz line reports for M5 diagnosis.
///
/// `effective_bitrate_bps` is the bitrate the encoder was actually built with (after the static,
/// adaptive and relay caps); `adaptive` is the adaptive policy's current rung, so an operator can
/// tell whether a low effective bitrate comes from adaptivity or from the relay cap; `relay` is
/// the raw relay sample (`true`/`false`/`unknown`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BitrateSummary {
    pub effective_bitrate_bps: u32,
    pub relay: &'static str,
    pub adaptive: u32,
}

pub fn bitrate_summary(
    stats: &AgentStats,
    adaptive: AdaptiveLine,
    relay: Option<bool>,
) -> BitrateSummary {
    BitrateSummary {
        effective_bitrate_bps: stats.effective_bitrate_bps,
        relay: relay_label(relay),
        adaptive: adaptive.bitrate_bps,
    }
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
    adaptive: AdaptiveLine,
    relay: Option<bool>,
    event: &'static str,
    cursor: Option<CursorTrace>,
) {
    let stats: AgentStats = pipeline.stats();
    let capture: CaptureStats = capture.snapshot();
    let bitrates = bitrate_summary(&stats, adaptive, relay);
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
                display_switches = stats.display_switches,
                display_switch_coalesced = stats.display_switch_coalesced,
                display_switch_resends = stats.display_switch_resends,
                display_switch_failures = stats.display_switch_failures,
                clipboard_sent = stats.clipboard_sent,
                clipboard_received = stats.clipboard_received,
                clipboard_dropped = stats.clipboard_dropped,
                control_ignored = stats.control_records_ignored,
                control_dropped = stats.control_records_dropped,
                keyframe_requests = stats.keyframe_requests,
                keyframes_forced = stats.keyframes_forced,
                keyframe_failures = stats.keyframe_failures,
                static_mode = stats.static_mode.as_str(),
                static_throttle_enters = stats.static_throttle_enters,
                static_throttle_exits = stats.static_throttle_exits,
                effective_bitrate_bps = bitrates.effective_bitrate_bps,
                adaptive = bitrates.adaptive,
                adaptive_weak_ms = adaptive.weak_ms,
                adaptive_steps_down = stats.adaptive_steps_down,
                adaptive_steps_up = stats.adaptive_steps_up,
                relay = %bitrates.relay,
                relay_mode = stats.relay_mode,
                relay_mode_enters = stats.relay_mode_enters,
                relay_mode_exits = stats.relay_mode_exits,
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
/// `events` selects the writer: the supervised engine (`--events`) writes logs to **stderr**,
/// which the shell forwards into `agent.log` (non-`evt` stdout lines are discarded, so stdout
/// logging would be lost); the standalone CLI keeps its historical stdout writer, so m0–m5
/// captures are unchanged. **Embedding the engine (`reachly-client`, `--engine agent`) must call
/// this with `true`.**
///
/// `try_init` is used so embedding the binary in a test harness that already installed a
/// subscriber does not panic.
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
    use super::{AgentOutput, EventOutput, SessionEnd, end_reason_for, spawn_stop_watcher};
    use reachly_engine_events::{EndReason, EngineEvent};

    #[test]
    fn event_output_writes_exactly_one_line_per_event() {
        let mut buffer = Vec::new();
        {
            let out = EventOutput::new(&mut buffer);
            out.event(&EngineEvent::Waiting);
            out.human("agent waiting");
        }
        assert_eq!(String::from_utf8(buffer).expect("utf8"), "evt waiting\n");
    }

    #[test]
    fn the_stop_watcher_reacts_to_stop_and_to_eof() {
        for input in [&b"stop\n"[..], &b""[..]] {
            let (tx, rx) = tokio::sync::watch::channel(false);
            let handle = spawn_stop_watcher(input, tx);
            handle.join().expect("watcher thread");
            assert!(*rx.borrow(), "input {input:?} must request shutdown");
        }
    }

    #[test]
    fn the_stop_watcher_ignores_other_lines() {
        let (tx, rx) = tokio::sync::watch::channel(false);
        spawn_stop_watcher(&b"password 1\nnonsense\n"[..], tx)
            .join()
            .expect("watcher");
        assert!(
            *rx.borrow(),
            "EOF after ignored lines must still request shutdown"
        );
    }

    /// The brief's `Ended.reason` table: stop/signal → shutdown, peer close → peer_closed,
    /// transport error → transport, everything else → local_stop.
    #[test]
    fn session_ends_map_to_the_engine_end_reasons() {
        assert_eq!(end_reason_for(SessionEnd::Shutdown), EndReason::Shutdown);
        assert_eq!(
            end_reason_for(SessionEnd::ControllerGone),
            EndReason::PeerClosed
        );
        assert_eq!(
            end_reason_for(SessionEnd::TransportClosed),
            EndReason::PeerClosed
        );
        assert_eq!(
            end_reason_for(SessionEnd::TransportFailed),
            EndReason::Transport
        );
        assert_eq!(
            end_reason_for(SessionEnd::PipelineEnded),
            EndReason::LocalStop
        );
    }
}

//! The controller's decode-to-present pipeline.
//!
//! # What this module does
//!
//! It connects the async network receiver to the single window/D3D11 thread (plan ruling R2):
//!
//! ```text
//! tokio task (Task 8):                 pipeline thread (this module):
//! VideoReceiver::recv().await          Window::pump -> resize on WM_SIZE
//!        |                                 |
//!        v                                 v
//! LatestSlot::store(Arc<AccessUnit>)  LatestSlot::take -> H264Decoder::decode
//!                                           -> RenderTarget::present_nv12_visible (VSync)
//! ```
//!
//! [`ControllerPipeline::run`] blocks on that thread until the window closes; the network task is
//! merely the producer of [`LatestSlot`] and is spawned by whoever owns the tokio runtime.
//!
//! # Latest-frame semantics
//!
//! [`LatestSlot`] holds **at most one** access unit. A newer unit replaces an unconsumed older
//! one and increments [`LatestSlot::overwritten`]; nothing ever queues. A slow renderer therefore
//! drops frames instead of accumulating latency, which is the same contract as the transport
//! receiver's `watch` channel (spec §3.2, AGENTS.md red line 4). [`ControllerStats::overwritten`]
//! reports those misses separately from frames the pipeline decoded but never showed
//! ([`ControllerStats::frames_dropped`]).
//!
//! # Pacing
//!
//! Since M8 the loop never sleeps through a vertical blank: the renderer presents with
//! `Present(0, 0)` behind a bounded frame-latency wait (or `Present(1, 0)` on the vsynced fallback),
//! and an iteration that presented nothing waits for **messages** instead of sleeping. `WM_INPUT`
//! and the video slot's wake message interrupt that wait immediately, so input is never held behind
//! a timer tick.
//!
//! - **Minimized window** (client size `0`): `present_nv12_visible` is a documented no-op, so the
//!   loop waits for one display frame (16 ms at 60 Hz). Decoding continues, which keeps the
//!   decoder's reference state warm so restoring the window shows a live picture immediately.
//! - **Nothing presented this iteration** (no access unit, decode error, minimized): the loop waits
//!   up to [`IDLE_PACING`] for a message, which is the same mechanism that bounds how quickly a
//!   stream end or a new frame is noticed.
//!
//! # Error policy
//!
//! Decoder errors must never kill the process (a lossy network produces corrupt access units by
//! design):
//!
//! - A **decode failure** (empty/corrupt access unit, MFT rejecting this input, ...) counts as one
//!   dropped frame, is logged at most once per second, and the loop keeps pumping the window.
//! - A **surface/texture error** ([`DecodeError::Win32`], or a decoded texture the renderer cannot
//!   sample) is fatal for the stream and stops the loop with [`ExitReason::DecodeFatal`].
//! - A **renderer/device error** (device removed, swapchain failure) is returned as
//!   [`PipelineError::Render`]; the controller bin prints it and exits. Recreating the
//!   window/renderer mid-session is deferred to a later milestone.
//!
//! Window close (`WM_CLOSE` -> `WM_DESTROY` -> `WM_QUIT`) is not an error: `run` returns
//! [`ExitReason::WindowClosed`] and never calls [`std::process::exit`].
//!
//! # Statistics
//!
//! Counters are plain integers (plus a fixed-size [`RollingStats`] window for decode latency); the
//! frame path never logs per frame. `run` emits exactly one `info!` summary line per second and one
//! final line when it stops, and [`ControllerPipeline::stats`] returns the same snapshot on demand.

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reachly_decode_win::{DecodeError, DecoderBackend, DecoderConfig, H264Decoder};
use reachly_protocol::input::InputEvent;
use reachly_transport::AccessUnit;
use tracing::{debug, error, info, warn};
use windows::Win32::Foundation::HWND;

use crate::renderer::{LumaStats, RenderError, RenderTarget};
use crate::stats::{RollingStats, SessionSummary};
use crate::window::{TitleStats, Window, display_title, window_title};

/// How long the pipeline pauses while the window is minimized.
///
/// A minimized window has no backbuffer, so `present_nv12_visible` is a no-op and VSync no longer
/// paces the loop; without this pause the loop would spin at 100% CPU (Task 5 review finding).
/// One 60 Hz display frame is enough to decode at stream rate without burning a core.
const MINIMIZED_PACING: Duration = Duration::from_millis(16);

/// How long the loop waits for a message when it presented nothing.
///
/// M8 replaced the fixed 1 ms sleep with `MsgWaitForMultipleObjectsEx`: `WM_INPUT` and the video
/// slot's wake message interrupt the wait immediately, so this value only bounds how often an
/// idle session wakes up (and how quickly it notices `stream_ended`). A short 1 ms timeout would
/// wake the thread 1000 times a second for nothing.
const IDLE_PACING: Duration = Duration::from_millis(50);

/// Decode-latency samples retained for the p50/p95 in [`ControllerStats`] (~4 s at 60 fps).
const DECODE_SAMPLE_WINDOW: usize = 240;

/// How often [`ControllerPipeline::run`] emits its one-line statistic summary.
const SUMMARY_INTERVAL: Duration = Duration::from_secs(1);

/// How often a rejected access unit may produce a log line (lossy links reject many frames).
const ERROR_LOG_INTERVAL: Duration = Duration::from_secs(1);

/// After this many presented frames, read the luma plane once for the acceptance pixel check.
///
/// One readback per session is a diagnostic, not a frame-path cost; AGENTS.md red line 1 forbids
/// per-frame GPU→CPU readback.
const LUMA_CHECK_AFTER_FRAMES: u64 = 60;

/// Capacity-1 handoff between the async receiver and the pipeline thread.
///
/// The tokio receiver task calls [`LatestSlot::store`]; [`ControllerPipeline::run`] calls
/// [`LatestSlot::take`]. A store that finds an unconsumed value replaces it and increments
/// [`LatestSlot::overwritten`] — the slot never holds more than one value and never blocks.
///
/// The slot is `Send + Sync` (a [`Mutex`] plus atomics), so the receiver task and the
/// window/D3D11 thread can share one `Arc<LatestSlot<Arc<AccessUnit>>>`.
pub struct LatestSlot<T> {
    /// At most one value; `None` means the consumer has caught up.
    value: Mutex<Option<T>>,
    /// Total number of [`LatestSlot::store`] calls.
    stored: AtomicU64,
    /// Total number of [`LatestSlot::take`] calls that returned a value.
    taken: AtomicU64,
    /// Number of stores that replaced a value nobody had taken yet.
    overwritten: AtomicU64,
    /// Window to wake after a store, so the render loop's message wait returns immediately.
    ///
    /// `0` means "no window" (tests and the render probe): no message is posted.
    wake_hwnd: AtomicIsize,
}

impl<T> LatestSlot<T> {
    /// Create an empty slot.
    pub fn new() -> Self {
        Self {
            value: Mutex::new(None),
            stored: AtomicU64::new(0),
            taken: AtomicU64::new(0),
            overwritten: AtomicU64::new(0),
            wake_hwnd: AtomicIsize::new(0),
        }
    }

    /// Tell the slot which window to post [`WM_APP_FRAME_READY`] to after every store.
    ///
    /// Called once by the pipeline owner on the window thread; the posting side is the async
    /// receiver task, and `PostMessageW` is safe from any thread.
    pub fn set_wake_hwnd(&self, hwnd: HWND) {
        self.wake_hwnd.store(hwnd.0 as isize, Ordering::Relaxed);
    }

    /// Publish the newest value, replacing (and counting) an unconsumed one.
    pub fn store(&self, value: T) {
        self.stored.fetch_add(1, Ordering::Relaxed);
        // Replace under the lock, then drop the replaced value after unlocking: a payload type
        // with a slow (or panicking) destructor must not extend the critical section.
        let replaced = self.lock().replace(value);
        if replaced.is_some() {
            self.overwritten.fetch_add(1, Ordering::Relaxed);
        }
        self.wake();
    }

    /// Post the wake message if a window was registered; a dead window simply fails the post.
    fn wake(&self) {
        let raw = self.wake_hwnd.load(Ordering::Relaxed);
        if raw == 0 {
            return;
        }
        crate::window::post_frame_ready(HWND(raw as *mut _));
    }

    /// Take the newest value, emptying the slot; `None` when nothing is pending.
    pub fn take(&self) -> Option<T> {
        let value = self.lock().take();
        if value.is_some() {
            self.taken.fetch_add(1, Ordering::Relaxed);
        }
        value
    }

    /// Whether the slot currently holds a value the pipeline has not taken yet.
    pub fn is_empty(&self) -> bool {
        self.lock().is_none()
    }

    /// Number of values published so far.
    pub fn stored(&self) -> u64 {
        self.stored.load(Ordering::Relaxed)
    }

    /// Number of values consumed so far.
    pub fn taken(&self) -> u64 {
        self.taken.load(Ordering::Relaxed)
    }

    /// Number of unconsumed values that a newer store replaced.
    pub fn overwritten(&self) -> u64 {
        self.overwritten.load(Ordering::Relaxed)
    }

    /// Lock the value, recovering from a poisoned mutex.
    ///
    /// The critical section only moves `Option<T>`; a panic inside it can only come from `T`'s
    /// destructor, and the slot's own state is still consistent (the value was replaced or taken).
    /// Recovering keeps a misbehaving payload type from turning every later frame into a panic.
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<T>> {
        self.value
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl<T> Default for LatestSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

/// Counter snapshot of one pipeline run.
///
/// All counters are monotonic for the lifetime of the [`ControllerPipeline`]; the latency
/// percentiles only cover the most recent 240 decoded frames (about four seconds at 60 fps).
/// `0.0`/`None` mean "no sample yet", not "zero latency".
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ControllerStats {
    /// Frames actually shown on the window (the renderer completed `Present`).
    pub frames_presented: u64,
    /// Access units consumed but never shown: decode failures, or frames decoded while the window
    /// was minimized. A decoder that consumes input without producing a frame yet (reordering
    /// warm-up) is not counted here: no frame was lost.
    pub frames_dropped: u64,
    /// Access units that decoded into a frame (both presented and dropped ones).
    pub frames_decoded: u64,
    /// Access units the receiver replaced in [`LatestSlot`] before the pipeline took them.
    pub overwritten: u64,
    /// Access units the receiver could not assemble because RTP packets were missing.
    pub incomplete: u64,
    /// Median time from an access unit arriving at the transport to the frame being presented.
    pub recv_to_present_p50_ms: f32,
    /// p95 of the receive-to-present time.
    pub recv_to_present_p95_ms: f32,
    /// Median duration of one `Present` call (includes any frame-latency wait).
    pub present_p50_ms: f32,
    /// p95 duration of one `Present` call.
    pub present_p95_ms: f32,
    /// Median wait of a captured input event before the loop picked it up.
    pub input_age_p50_ms: f32,
    /// p95 wait of a captured input event before the loop picked it up.
    pub input_age_p95_ms: f32,
    /// Bounded frame-latency waits that timed out (the driver did not signal within 100 ms).
    pub present_timeouts: u64,
    /// Median decode latency of the retained samples, in milliseconds (`0.0` when empty).
    pub decode_p50_ms: f32,
    /// p95 decode latency of the retained samples, in milliseconds (`0.0` when empty).
    pub decode_p95_ms: f32,
    /// Decode backend of the most recently decoded frame; `None` before the first frame.
    pub backend: Option<DecoderBackend>,
    /// One-shot luma statistics of a decoded frame (`None` when the check has not run or failed).
    ///
    /// This is the acceptance-level pixel check: a real desktop is not uniform, unlike a black or
    /// blank frame. It is diagnostic only and never read per frame.
    pub luma: Option<LumaStats>,
}

/// Why [`ControllerPipeline::run`] stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitReason {
    /// The user (or the owner process) closed the window: `WM_CLOSE`/`WM_DESTROY`/`WM_QUIT`.
    WindowClosed,
    /// The remote stream ended (agent exited, transport disconnected/failed, track ended).
    StreamEnded,
    /// A decoder surface/texture error. The stream cannot be decoded on this decoder any more.
    DecodeFatal,
}

/// Everything [`ControllerPipeline::new`] can fail to set up.
#[derive(Debug, thiserror::Error)]
pub enum PipelineError {
    /// COM (MTA) initialization failed on the pipeline thread.
    #[error("com initialization failed (hr={hr:#x})")]
    Com {
        /// Failing `HRESULT`.
        hr: i32,
    },

    /// The H.264 decoder could not be created (no decoder MFT, rejected media type, ...).
    #[error("decoder creation failed: {0}")]
    Decoder(#[from] DecodeError),

    /// The renderer failed at a point where the caller can rebuild it (device removed, swapchain).
    #[error("renderer failed: {0}")]
    Render(#[from] RenderError),
}

/// Pure per-run counters plus the bounded decode-latency window.
///
/// Split from [`ControllerPipeline`] so the accounting rules are unit-testable without a GPU,
/// a decoder or a window.
#[derive(Debug)]
struct Metrics {
    /// Frames presented on the window.
    frames_presented: u64,
    /// Access units consumed but not shown.
    frames_dropped: u64,
    /// Access units decoded into a frame.
    frames_decoded: u64,
    /// Decode latency of recent frames, in milliseconds.
    decode_ms: RollingStats,
    /// Time from `AccessUnit::received_at` to `Present` returning, in milliseconds.
    recv_to_present_ms: RollingStats,
    /// Duration of a single `present_nv12_visible` call, in milliseconds.
    present_ms: RollingStats,
    /// How long a captured input event waited before the loop took it, in milliseconds.
    input_age_ms: RollingStats,
    /// Backend reported by the most recent decoded frame.
    backend: Option<DecoderBackend>,
    /// One-shot luma statistics captured after [`LUMA_CHECK_AFTER_FRAMES`] presented frames.
    luma: Option<LumaStats>,
}

impl Metrics {
    /// Empty counters with a fresh latency window.
    fn new() -> Self {
        Self {
            frames_presented: 0,
            frames_dropped: 0,
            frames_decoded: 0,
            decode_ms: RollingStats::new(DECODE_SAMPLE_WINDOW),
            recv_to_present_ms: RollingStats::new(DECODE_SAMPLE_WINDOW),
            present_ms: RollingStats::new(DECODE_SAMPLE_WINDOW),
            input_age_ms: RollingStats::new(DECODE_SAMPLE_WINDOW),
            backend: None,
            luma: None,
        }
    }

    /// Account for one decoded frame: it was either shown or dropped.
    fn record_frame(&mut self, decode_ms: f32, backend: DecoderBackend, presented: bool) {
        self.frames_decoded = self.frames_decoded.saturating_add(1);
        if presented {
            self.frames_presented = self.frames_presented.saturating_add(1);
        } else {
            self.frames_dropped = self.frames_dropped.saturating_add(1);
        }
        self.decode_ms.push(decode_ms);
        self.backend = Some(backend);
    }

    /// Account for one access unit that never became a frame (decode failure).
    fn record_dropped_access_unit(&mut self) {
        self.frames_dropped = self.frames_dropped.saturating_add(1);
    }

    /// Account for one presented frame's two timing samples.
    ///
    /// `recv_to_present_ms` is measured from the access unit's arrival at the transport;
    /// `present_ms` is the `Present` call itself. Kept apart so a slow decoder and a slow
    /// swapchain are distinguishable in the summary.
    fn record_timing(&mut self, recv_to_present_ms: f32, present_ms: f32) {
        self.recv_to_present_ms.push(recv_to_present_ms);
        self.present_ms.push(present_ms);
    }

    /// Account for how long one batch of captured input waited for the loop.
    fn record_input_age(&mut self, age: Duration) {
        self.input_age_ms.push(age.as_secs_f32() * 1_000.0);
    }

    /// Build the plain-data snapshot Task 8 reads.
    fn snapshot(
        &self,
        overwritten: u64,
        incomplete: u64,
        present_timeouts: u64,
    ) -> ControllerStats {
        ControllerStats {
            frames_presented: self.frames_presented,
            frames_dropped: self.frames_dropped,
            frames_decoded: self.frames_decoded,
            overwritten,
            incomplete,
            present_timeouts,
            recv_to_present_p50_ms: self.recv_to_present_ms.p50().unwrap_or(0.0),
            recv_to_present_p95_ms: self.recv_to_present_ms.p95().unwrap_or(0.0),
            present_p50_ms: self.present_ms.p50().unwrap_or(0.0),
            present_p95_ms: self.present_ms.p95().unwrap_or(0.0),
            input_age_p50_ms: self.input_age_ms.p50().unwrap_or(0.0),
            input_age_p95_ms: self.input_age_ms.p95().unwrap_or(0.0),
            decode_p50_ms: self.decode_ms.p50().unwrap_or(0.0),
            decode_p95_ms: self.decode_ms.p95().unwrap_or(0.0),
            backend: self.backend,
            luma: self.luma,
        }
    }
}

/// How long one pipeline iteration should wait for a message before trying again.
///
/// `None` means a frame was presented this iteration, so there is nothing to wait for: the next
/// iteration drains the window queue and takes whatever arrived meanwhile.
///
/// - Minimized (zero in either client axis): `present_nv12_visible` is a no-op, so wait for one
///   display frame instead of spinning (Task 5 review finding).
/// - Visible but nothing was presented: the wait is message-driven (see [`Window::wait_for_messages`]),
///   so a frame or an input event wakes it immediately and this value only bounds idle wakeups.
fn idle_delay(client: (u32, u32), presented: bool) -> Option<Duration> {
    if client.0 == 0 || client.1 == 0 {
        Some(MINIMIZED_PACING)
    } else if presented {
        None
    } else {
        Some(IDLE_PACING)
    }
}

/// Whether a decoder error means the D3D11 surface layer failed (fatal) rather than this access
/// unit being undecodable (expected on packet loss, counted and skipped).
///
/// The decoder reports D3D11 texture/allocation failures as [`DecodeError::Win32`]; every other
/// variant describes the bitstream or an MFT state machine and is recoverable by feeding the next
/// access unit.
fn is_fatal_decode_error(error: &DecodeError) -> bool {
    matches!(error, DecodeError::Win32 { .. })
}

/// Whether a render error means the decoded texture itself is unusable (fatal for the stream).
///
/// Device loss is *not* in this set: the owner can rebuild the window and renderer for that.
fn is_fatal_texture_error(error: &RenderError) -> bool {
    matches!(
        error,
        RenderError::NotSampleable { .. }
            | RenderError::UnsupportedFormat { .. }
            | RenderError::InvalidFrameSize { .. }
    )
}

/// Whether the shared stream-end flag asks the render loop to stop.
///
/// Factored out so the decision is testable without a GPU, window or decoder.
fn stream_end_exit(ended: &AtomicBool) -> Option<ExitReason> {
    ended
        .load(Ordering::Acquire)
        .then_some(ExitReason::StreamEnded)
}

/// Everything the pipeline loop reports to (or reads from) the bin's session wiring.
///
/// The pipeline runs on the window/D3D11 thread, so a hook must never block: forward input to a
/// bounded queue, hand hotkeys to a non-blocking channel, and read shared atomics for the summary.
/// Every method has a no-op default, so tests and the render probe implement only what they need.
pub trait PipelineHooks {
    /// One batch of captured window input (empty when nothing was captured).
    fn on_input(&mut self, events: Vec<InputEvent>) {
        let _ = events;
    }

    /// `Ctrl+Alt+1..9` selected a display; the key itself was already swallowed by the window.
    ///
    /// This bypasses the input forwarder's lossy rate limit: a display switch is a deliberate
    /// user action, not high-frequency pointer input, so it goes straight to a dedicated
    /// `ctrl` writer and is counted separately.
    fn on_display_select(&mut self, index: u8) {
        let _ = index;
    }

    /// The latest display list from the agent, if it changed since the previous call.
    fn take_display_list(&mut self) -> Option<(u8, u8)> {
        None
    }

    /// The link/counter values for the summary line (once per second and at stop).
    fn session_summary(&mut self) -> SessionSummary {
        SessionSummary::default()
    }
}

/// Hooks that do nothing: the pipeline used by tests and the render probe.
struct NoHooks;

impl PipelineHooks for NoHooks {}

/// Adapts the input-only closure API to [`PipelineHooks`].
struct InputOnly<F>(F);

impl<F: FnMut(Vec<InputEvent>)> PipelineHooks for InputOnly<F> {
    fn on_input(&mut self, events: Vec<InputEvent>) {
        (self.0)(events);
    }
}

/// The decode-to-present pipeline: window, renderer, decoder and the latest-frame slot.
///
/// Create it, then [`ControllerPipeline::run`] it to completion on the thread that owns the
/// window and the D3D11 device. All fields are dropped on that thread; the struct is not
/// `Send`/`Sync` because its renderer and decoder are thread-affine.
pub struct ControllerPipeline {
    /// D3D11 renderer. Declared before the window so the swapchain is released before the HWND
    /// (fields drop in declaration order; DXGI must not outlive its window).
    renderer: RenderTarget,
    /// Win32 window whose message queue drives the loop.
    window: Window,
    /// Media Foundation H.264 decoder on the renderer's D3D11 device.
    decoder: H264Decoder,
    /// Latest access unit published by the tokio receiver task.
    video: Arc<LatestSlot<Arc<AccessUnit>>>,
    /// Per-run counters.
    metrics: Metrics,
    /// Number of decoder errors seen (logged at most once per [`ERROR_LOG_INTERVAL`]).
    decode_errors: u64,
    /// Value of `decode_errors` at the last error log line.
    reported_decode_errors: u64,
    /// When the last decoder-error line was written.
    last_decode_error_log: Option<Instant>,
    /// Set by the network pump when the remote stream is over; the render loop must stop.
    stream_ended: Arc<AtomicBool>,
    /// Decoded-frame count, read by the network pump's stall watchdog.
    ///
    /// The watchdog needs a decode-side progress signal ("did a frame actually come out?") that
    /// the receiver task can observe without touching this thread-affine pipeline. It is a plain
    /// relaxed counter: the watchdog only needs to see it change, never an exact value.
    decoded_frames: Arc<AtomicU64>,
    /// Access units the receiver could not assemble, read by the network pump.
    ///
    /// `VideoReceiver` owns the counter; the pump copies it here once per iteration so the
    /// thread-affine pipeline can report it without touching the receiver.
    incomplete_units: Arc<AtomicU64>,
    /// Whether the one-shot luma readback has run.
    luma_checked: bool,
    /// Whether the software-decode warning was already emitted.
    software_decode_warned: bool,
    /// Whether a title-update failure was already logged (never flood from a per-frame path).
    title_error_logged: bool,
    /// Latest valid `DisplayList`; `None` until the agent reports one.
    display: Option<(u8, u8)>,
    /// Latest relay-mode sample from the 1 Hz stats read; `None` = unknown.
    relay: Option<bool>,
    /// Latest measured fps/RTT the 1 Hz tick put in the title.
    title_stats: Option<TitleStats>,
}

impl ControllerPipeline {
    /// Create the H.264 decoder on `renderer`'s D3D11 device and take ownership of the window.
    ///
    /// Must be called on the thread that owns `window` and `renderer` (plan ruling R2): the
    /// decoder is created on that thread, initialized COM (MTA) for it, and will be dropped on it.
    /// The renderer's device was created with `D3D11_CREATE_DEVICE_VIDEO_SUPPORT` by
    /// [`RenderTarget::new`], which the decoder requires.
    pub fn new(
        window: Window,
        renderer: RenderTarget,
        video: Arc<LatestSlot<Arc<AccessUnit>>>,
    ) -> Result<Self, PipelineError> {
        // MFT activation goes through COM; the decoder is created and used only on this thread.
        windows::core::init_mta().map_err(|error| PipelineError::Com { hr: error.code().0 })?;
        // The receiver task posts this message after storing a frame, which wakes the message wait
        // below without polling. Set before the loop starts so no first frame is missed.
        video.set_wake_hwnd(window.hwnd());
        let decoder = H264Decoder::new(renderer.device(), DecoderConfig::default())?;
        debug!(
            mft = decoder.name(),
            backend = decoder.backend().as_str(),
            adapter = %renderer.adapter().name,
            width = renderer.client_size().0,
            height = renderer.client_size().1,
            "created the controller pipeline"
        );
        Ok(Self {
            renderer,
            window,
            decoder,
            video,
            metrics: Metrics::new(),
            decode_errors: 0,
            reported_decode_errors: 0,
            last_decode_error_log: None,
            stream_ended: Arc::new(AtomicBool::new(false)),
            decoded_frames: Arc::new(AtomicU64::new(0)),
            incomplete_units: Arc::new(AtomicU64::new(0)),
            luma_checked: false,
            software_decode_warned: false,
            title_error_logged: false,
            display: None,
            relay: None,
            title_stats: None,
        })
    }

    /// The flag the network pump sets when the remote stream ends.
    ///
    /// The pump is a tokio task, so the flag is the only shared state between it and this
    /// thread-affine pipeline. Set it on `VideoReceiver::recv() == None` or on a transport
    /// `Disconnected`/`Failed`.
    pub fn stream_end_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stream_ended)
    }

    /// The decoded-frame counter the network pump's stall watchdog reads.
    ///
    /// Incremented once per access unit that decoded into a frame (whether or not it was
    /// presented). The watchdog uses "this stopped changing" together with "no new access unit was
    /// delivered" to detect a stalled picture that no packet-loss counter would reveal.
    pub fn decoded_frames_flag(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.decoded_frames)
    }

    /// The counter the network pump updates with `VideoReceiver::incomplete_units()`.
    ///
    /// The summary reports it next to the presented/dropped counters: an incomplete access unit
    /// never reaches the decoder, so without this number a lossy link looks like an idle one.
    pub fn incomplete_flag(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.incomplete_units)
    }

    /// A snapshot of the counters and decode-latency percentiles.
    pub fn stats(&self) -> ControllerStats {
        self.metrics.snapshot(
            self.video.overwritten(),
            self.incomplete_units.load(Ordering::Relaxed),
            self.renderer.present_timeouts(),
        )
    }

    /// Whether this session presents on the low-latency waitable path.
    pub fn uses_waitable_swapchain(&self) -> bool {
        self.renderer.uses_waitable_swapchain()
    }

    /// Run until the window closes (or a fatal decoder error stops the stream).
    ///
    /// Each iteration drains the window messages, applies a pending resize, takes the latest
    /// access unit (if any), decodes it, presents it on this thread and paces itself. Blocks
    /// until the loop exits; never calls [`std::process::exit`].
    ///
    /// This is [`Self::run_with_hooks`] without any hooks: it drops the captured window input and
    /// reports no session values, which is what callers that do not forward input (tests, the
    /// render probe) want.
    pub fn run(&mut self) -> Result<ExitReason, PipelineError> {
        self.run_with_hooks(&mut NoHooks)
    }

    /// Like [`Self::run`], but hands every batch of captured window input to `on_input`.
    ///
    /// Kept as the input-only convenience API; the controller bin uses
    /// [`Self::run_with_hooks`] to also send hotkeys and report link statistics.
    pub fn run_with_input<F>(&mut self, on_input: &mut F) -> Result<ExitReason, PipelineError>
    where
        F: FnMut(Vec<InputEvent>),
    {
        self.run_with_hooks(&mut InputOnly(on_input))
    }

    /// Run the pipeline, reporting input, display hotkeys, title updates and session statistics.
    ///
    /// Every hook runs on the window/D3D11 thread, once per loop iteration (or once per second for
    /// [`PipelineHooks::session_summary`]), and must not block.
    pub fn run_with_hooks(
        &mut self,
        hooks: &mut dyn PipelineHooks,
    ) -> Result<ExitReason, PipelineError> {
        let started = Instant::now();
        let mut last_summary = started;
        let mut presented_at_summary = 0u64;

        loop {
            // Input must be mapped through the video rect (not the whole client) and a click on a
            // black bar must not become an edge click on the agent. Set the viewport *before*
            // `pump`: `WM_INPUT` is dispatched inside the pump, so it has to see the rect of the
            // last presented frame. Setting it after the pump would map the first batch after a
            // resize (and every batch) with the rect from before the previous present, because
            // the update would only land after this pump already drained the messages. The next
            // iteration then picks up the new rect once the resize frame has been presented.
            // `last_fit` is empty before the first present, which suppresses all pointer events
            // until there is a picture.
            self.window.set_input_viewport(self.renderer.last_fit());
            let pump = self.window.pump();
            // Forward input before the quit check: a focus loss observed in the last pump still
            // owes the agent its ReleaseAll.
            let (events, age) = self.window.take_input_events_with_age();
            if let Some(age) = age {
                self.metrics.record_input_age(age);
            }
            hooks.on_input(events);
            // Hotkey presses are swallowed by the window, so they never reach `on_input`; send
            // them directly rather than through the forwarder's lossy queue.
            for index in self.window.take_display_hotkeys() {
                hooks.on_display_select(index);
            }
            // M8b: with the keyboard hook installed, display selects arrive as local actions
            // (the Raw Input hotkey filter above never sees the keys). The window already handled
            // its own actions (fullscreen, keyboard mode).
            for action in self.window.take_local_actions() {
                if let reachly_input_win::LocalAction::SelectDisplay(index) = action {
                    hooks.on_display_select(index);
                }
            }
            if let Some((active, count)) = hooks.take_display_list() {
                self.apply_display_title(active, count);
            }
            if pump.quit {
                let session = hooks.session_summary();
                self.log_summary(
                    session,
                    started.elapsed(),
                    self.metrics.frames_presented,
                    "stopped",
                );
                return Ok(ExitReason::WindowClosed);
            }
            if let Some(reason) = stream_end_exit(&self.stream_ended) {
                let session = hooks.session_summary();
                self.log_summary(
                    session,
                    started.elapsed(),
                    self.metrics.frames_presented,
                    "stream-ended",
                );
                return Ok(reason);
            }
            if pump.resized {
                let (width, height) = self.window.client_size();
                self.renderer.resize(width, height)?;
            }

            let mut presented = false;
            if let Some(unit) = self.video.take() {
                let decode_started = Instant::now();
                match self.decoder.decode(&unit.data) {
                    Ok(Some(frame)) => {
                        self.decoded_frames.fetch_add(1, Ordering::Relaxed);
                        if frame.backend == DecoderBackend::Software && !self.software_decode_warned
                        {
                            self.software_decode_warned = true;
                            warn!(
                                "decoder is running the software fallback; the UI indicator for \
                                 degraded decode is deferred"
                            );
                        }
                        let decode_ms = (decode_started.elapsed().as_secs_f64() * 1_000.0) as f32;
                        let presented_before = self.renderer.frames_presented();
                        let present_started = Instant::now();
                        match self
                            .renderer
                            .present_nv12_visible(&frame.texture, (frame.width, frame.height))
                        {
                            Ok(()) => {
                                presented = self.renderer.frames_presented() > presented_before;
                                self.metrics
                                    .record_frame(decode_ms, frame.backend, presented);
                                if presented {
                                    let presented_at = Instant::now();
                                    let present_ms = (presented_at - present_started).as_secs_f64()
                                        as f32
                                        * 1_000.0;
                                    let recv_to_present_ms =
                                        (presented_at - unit.received_at).as_secs_f64() as f32
                                            * 1_000.0;
                                    self.metrics.record_timing(recv_to_present_ms, present_ms);
                                }
                                if presented
                                    && !self.luma_checked
                                    && self.metrics.frames_presented >= LUMA_CHECK_AFTER_FRAMES
                                {
                                    self.luma_checked = true;
                                    match self.renderer.read_luma_stats(&frame.texture) {
                                        Ok(luma) => {
                                            info!(
                                                min = luma.min,
                                                max = luma.max,
                                                mean = luma.mean,
                                                variance = luma.variance,
                                                pixels = luma.pixels,
                                                uniform = luma.is_uniform(),
                                                "one-shot luma check of the presented frame"
                                            );
                                            self.metrics.luma = Some(luma);
                                        }
                                        Err(error) => warn!(
                                            %error,
                                            "one-shot luma readback failed; pixel check unavailable"
                                        ),
                                    }
                                }
                            }
                            // A decoded texture the shader cannot sample is a surface error, not
                            // a device failure: every later frame would fail the same way.
                            Err(error) if is_fatal_texture_error(&error) => {
                                error!(
                                    error = %error,
                                    "the decoded texture cannot be sampled; stopping the pipeline"
                                );
                                let session = hooks.session_summary();
                                self.log_summary(
                                    session,
                                    started.elapsed(),
                                    self.metrics.frames_presented,
                                    "stopped",
                                );
                                return Ok(ExitReason::DecodeFatal);
                            }
                            Err(error) => return Err(PipelineError::Render(error)),
                        }
                    }
                    // The decoder consumed the input without producing a frame yet (reordering
                    // warm-up). Nothing was lost, so it is not counted as a dropped frame.
                    Ok(None) => {}
                    Err(error) => {
                        self.metrics.record_dropped_access_unit();
                        self.decode_errors = self.decode_errors.saturating_add(1);
                        if is_fatal_decode_error(&error) {
                            error!(
                                error = %error,
                                "fatal decoder error (surface/texture); stopping the pipeline"
                            );
                            let session = hooks.session_summary();
                            self.log_summary(
                                session,
                                started.elapsed(),
                                self.metrics.frames_presented,
                                "stopped",
                            );
                            return Ok(ExitReason::DecodeFatal);
                        }
                        self.log_decode_error(&error);
                    }
                }
            }

            let now = Instant::now();
            let since_summary = now.duration_since(last_summary);
            if since_summary >= SUMMARY_INTERVAL {
                let presented_now = self.metrics.frames_presented;
                let session = hooks.session_summary();
                let seconds = since_summary.as_secs_f32().max(f32::EPSILON);
                let fps = presented_now.saturating_sub(presented_at_summary) as f32 / seconds;
                // The title follows the 1 Hz sample: relay mode decides the direct/degraded
                // segment, and the same tick supplies the measured rate and RTT.
                self.apply_link_stats(
                    session.relay,
                    TitleStats {
                        fps,
                        rtt_ms: session.rtt_ms.map(|value| value as f32),
                        keyboard_local: self.window.keyboard_mode()
                            == Some(reachly_input_win::KeyboardMode::Local),
                    },
                );
                self.log_summary(
                    session,
                    since_summary,
                    presented_now.saturating_sub(presented_at_summary),
                    "tick",
                );
                last_summary = now;
                presented_at_summary = presented_now;
            }

            if let Some(pause) = idle_delay(self.renderer.client_size(), presented) {
                // M8: wait for a message instead of sleeping. `WM_INPUT` and the video slot's
                // wake message both interrupt this immediately, so input no longer waits out a
                // timer tick and a frame is taken as soon as it lands.
                self.window.wait_for_messages(pause);
            }
        }
    }

    /// Log a decoder error line at most once per [`ERROR_LOG_INTERVAL`].
    ///
    /// Every rejected access unit is already counted as dropped; the line exists to explain why
    /// the picture stalls without flooding the log on a lossy link.
    fn log_decode_error(&mut self, error: &DecodeError) {
        let now = Instant::now();
        let due = self
            .last_decode_error_log
            .is_none_or(|last| now.duration_since(last) >= ERROR_LOG_INTERVAL);
        if !due {
            return;
        }
        let since_last = self
            .decode_errors
            .saturating_sub(self.reported_decode_errors);
        self.reported_decode_errors = self.decode_errors;
        self.last_decode_error_log = Some(now);
        warn!(
            errors = since_last,
            last = %error,
            "decoder rejected access units; dropping them and continuing"
        );
    }

    /// Apply a `DisplayList` to the window title, logging a failure at most once.
    fn apply_display_title(&mut self, active: u8, count: u8) {
        // Malformed/out-of-range lists (including `count == 0`) leave the title untouched.
        if display_title(active, count).is_none() {
            return;
        }
        self.display = Some((active, count));
        self.apply_title();
    }

    /// Apply one 1 Hz sample (relay state plus measured fps/RTT) to the title.
    ///
    /// `Some(true)` appends the degraded-mode suffix, `Some(false)` appends `直连`, and `None`
    /// (unknown) appends neither. The display list is retained, so the title always composes the
    /// three known pieces.
    fn apply_link_stats(&mut self, relay: Option<bool>, stats: TitleStats) {
        self.relay = relay;
        self.title_stats = Some(stats);
        self.apply_title();
    }

    /// Render and apply the dynamic title, or restore the configured base title.
    fn apply_title(&mut self) {
        let title = window_title(self.display, self.relay, self.title_stats)
            .unwrap_or_else(|| self.window.base_title().to_owned());
        if let Err(error) = self.window.set_title(&title)
            && !self.title_error_logged
        {
            self.title_error_logged = true;
            warn!(
                %error,
                display_active = self.display.map(|(active, _)| active),
                relay = ?self.relay,
                "updating the window title failed"
            );
        }
    }

    /// Emit one statistic line (per second during the run, once when it stops).
    fn log_summary(
        &self,
        session: SessionSummary,
        interval: Duration,
        presented_in_interval: u64,
        event: &'static str,
    ) {
        let stats = self.stats();
        let seconds = interval.as_secs_f64().max(f64::EPSILON);
        let counts = session.counts;
        info!(
            event,
            seconds,
            fps = presented_in_interval as f64 / seconds,
            presented = stats.frames_presented,
            dropped = stats.frames_dropped,
            decoded = stats.frames_decoded,
            overwritten = stats.overwritten,
            incomplete = stats.incomplete,
            recv_to_present_p50_ms = f64::from(stats.recv_to_present_p50_ms),
            recv_to_present_p95_ms = f64::from(stats.recv_to_present_p95_ms),
            present_p50_ms = f64::from(stats.present_p50_ms),
            present_p95_ms = f64::from(stats.present_p95_ms),
            input_age_p50_ms = f64::from(stats.input_age_p50_ms),
            input_age_p95_ms = f64::from(stats.input_age_p95_ms),
            present_timeouts = stats.present_timeouts,
            swapchain = if self.renderer.uses_waitable_swapchain() {
                "waitable"
            } else {
                "vsync"
            },
            decode_p50_ms = f64::from(stats.decode_p50_ms),
            decode_p95_ms = f64::from(stats.decode_p95_ms),
            backend = stats.backend.map_or("none", DecoderBackend::as_str),
            rtt = %session.rtt_field(),
            loss = %session.loss_field(),
            relay = %session.relay_field(),
            bitrate_tier = %session.bitrate_tier_field(),
            inbound = %session.inbound_field(),
            display_switches_sent = counts.display_switches_sent,
            display_switch_dropped = counts.display_switch_dropped,
            clipboard_sent = counts.clipboard_sent,
            clipboard_received = counts.clipboard_received,
            clipboard_dropped = counts.clipboard_dropped,
            "controller pipeline summary"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DECODE_SAMPLE_WINDOW, IDLE_PACING, MINIMIZED_PACING, Metrics, idle_delay,
        is_fatal_decode_error, is_fatal_texture_error, stream_end_exit,
    };
    use crate::renderer::RenderError;
    use reachly_decode_win::{DecodeError, DecoderBackend};
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    #[test]
    fn timing_samples_are_kept_in_their_own_windows() {
        let mut metrics = Metrics::new();
        metrics.record_frame(2.0, DecoderBackend::Software, true);
        metrics.record_timing(30.0, 4.0);
        metrics.record_timing(40.0, 5.0);
        metrics.record_timing(50.0, 6.0);
        let stats = metrics.snapshot(0, 7, 0);
        assert_eq!(stats.recv_to_present_p50_ms, 40.0);
        assert_eq!(stats.recv_to_present_p95_ms, 50.0);
        assert_eq!(stats.present_p50_ms, 5.0);
        assert_eq!(stats.present_p95_ms, 6.0);
        assert_eq!(stats.incomplete, 7);
        assert_eq!(
            stats.decode_p50_ms, 2.0,
            "timing samples must not pollute the decode window"
        );
    }

    #[test]
    fn timing_windows_report_zero_before_any_sample() {
        let stats = Metrics::new().snapshot(0, 0, 0);
        assert_eq!(stats.recv_to_present_p50_ms, 0.0);
        assert_eq!(stats.recv_to_present_p95_ms, 0.0);
        assert_eq!(stats.present_p50_ms, 0.0);
        assert_eq!(stats.present_p95_ms, 0.0);
        assert_eq!(stats.incomplete, 0);
    }

    #[test]
    fn input_age_samples_populate_the_summary() {
        let mut metrics = Metrics::new();
        metrics.record_input_age(Duration::from_millis(4));
        metrics.record_input_age(Duration::from_millis(5));
        metrics.record_input_age(Duration::from_millis(6));
        let stats = metrics.snapshot(0, 0, 0);
        assert_eq!(stats.input_age_p50_ms, 5.0);
        assert_eq!(stats.input_age_p95_ms, 6.0);
        assert_eq!(stats.present_timeouts, 0);
    }

    #[test]
    fn a_presented_frame_updates_every_counter_consistently() {
        let mut metrics = Metrics::new();
        metrics.record_frame(2.5, DecoderBackend::Hardware, true);
        let stats = metrics.snapshot(0, 0, 0);
        assert_eq!(stats.frames_decoded, 1);
        assert_eq!(stats.frames_presented, 1);
        assert_eq!(stats.frames_dropped, 0);
        assert_eq!(stats.decode_p50_ms, 2.5);
        assert_eq!(stats.decode_p95_ms, 2.5);
        assert_eq!(stats.backend, Some(DecoderBackend::Hardware));
    }

    #[test]
    fn every_consumed_access_unit_is_presented_or_dropped() {
        let mut metrics = Metrics::new();
        // Three presented frames, one decoded while minimized, two undecodable access units.
        metrics.record_frame(1.0, DecoderBackend::Hardware, true);
        metrics.record_frame(1.0, DecoderBackend::Hardware, true);
        metrics.record_frame(1.0, DecoderBackend::Hardware, true);
        metrics.record_frame(4.0, DecoderBackend::Software, false);
        metrics.record_dropped_access_unit();
        metrics.record_dropped_access_unit();
        let stats = metrics.snapshot(0, 0, 0);
        assert_eq!(stats.frames_decoded, 4);
        assert_eq!(stats.frames_presented, 3);
        assert_eq!(stats.frames_dropped, 3);
        assert_eq!(
            stats.frames_presented + stats.frames_dropped,
            6,
            "six consumed access units must each be presented or dropped"
        );
    }

    #[test]
    fn dropped_access_units_are_not_counted_as_decoded() {
        let mut metrics = Metrics::new();
        metrics.record_dropped_access_unit();
        let stats = metrics.snapshot(0, 0, 0);
        assert_eq!(stats.frames_dropped, 1);
        assert_eq!(stats.frames_decoded, 0);
        assert_eq!(stats.frames_presented, 0);
        assert_eq!(stats.backend, None);
    }

    #[test]
    fn decode_latency_percentiles_use_the_rolling_window() {
        let mut metrics = Metrics::new();
        for sample in 1..=100 {
            metrics.record_frame(sample as f32, DecoderBackend::Hardware, true);
        }
        let stats = metrics.snapshot(0, 0, 0);
        assert_eq!(stats.decode_p50_ms, 51.0, "nearest-rank p50 of 1..=100");
        assert_eq!(stats.decode_p95_ms, 95.0, "nearest-rank p95 of 1..=100");

        // The window is bounded: beyond its capacity the oldest samples are evicted, not kept.
        for sample in 101..=300 {
            metrics.record_frame(sample as f32, DecoderBackend::Hardware, true);
        }
        assert_eq!(
            metrics.decode_ms.len(),
            DECODE_SAMPLE_WINDOW,
            "the latency window never grows without bound"
        );
        let stats = metrics.snapshot(0, 0, 0);
        assert_ne!(
            stats.decode_p50_ms, 51.0,
            "the oldest samples were evicted from the window"
        );
    }

    #[test]
    fn the_slot_overwrite_counter_appears_in_the_snapshot() {
        let metrics = Metrics::new();
        let stats = metrics.snapshot(7, 0, 0);
        assert_eq!(stats.overwritten, 7);
        assert_eq!(stats.frames_dropped, 0, "overwrites are not dropped frames");
        assert_eq!(stats.frames_presented, 0);
        assert_eq!(stats.luma, None, "no pixel check before the first frame");
    }

    #[test]
    fn the_stream_end_flag_drives_the_new_exit_reason() {
        let ended = AtomicBool::new(false);
        assert_eq!(stream_end_exit(&ended), None);
        ended.store(true, std::sync::atomic::Ordering::Release);
        assert_eq!(
            stream_end_exit(&ended),
            Some(super::ExitReason::StreamEnded),
            "a finished remote stream must make run() return, not freeze the window"
        );
    }

    #[test]
    fn a_minimized_window_pauses_for_one_display_frame() {
        assert_eq!(idle_delay((0, 0), false), Some(MINIMIZED_PACING));
        // A zero client size wins even if the renderer reported a present (it cannot, but the
        // decision must not depend on that coincidence).
        assert_eq!(idle_delay((1_280, 0), true), Some(MINIMIZED_PACING));
        assert_eq!(idle_delay((0, 720), false), Some(MINIMIZED_PACING));
    }

    #[test]
    fn a_visible_window_that_presented_is_paced_by_vsync() {
        assert_eq!(
            idle_delay((1_280, 720), true),
            None,
            "Present(0, 0) returns immediately after the frame-latency wait"
        );
    }

    #[test]
    fn a_visible_window_that_presented_nothing_pauses_briefly() {
        assert_eq!(idle_delay((1_280, 720), false), Some(IDLE_PACING));
        // Both are message-wait timeouts, not sleeps; the value only bounds idle wakeups, so the
        // old "idle shorter than minimized" ordering no longer applies. What matters is that both
        // stay short enough to notice a stream end quickly.
        assert!(IDLE_PACING <= Duration::from_millis(100));
        assert!(MINIMIZED_PACING <= Duration::from_millis(100));
    }

    #[test]
    fn only_surface_layer_decode_errors_are_fatal() {
        assert!(is_fatal_decode_error(&DecodeError::Win32 {
            context: "ID3D11Device::CreateTexture2D(decoder frame)",
            hr: 0x8007_000E_u32 as i32,
        }));
        // Corrupt/lost access units are expected on a lossy link: count and continue.
        assert!(!is_fatal_decode_error(&DecodeError::EmptyAccessUnit));
        assert!(!is_fatal_decode_error(&DecodeError::NoNalUnits));
        assert!(!is_fatal_decode_error(&DecodeError::MediaFoundation {
            context: "IMFTransform::ProcessInput(h264 decoder)",
            hr: 0x8007_000E_u32 as i32,
        }));
        assert!(!is_fatal_decode_error(&DecodeError::MediaTypeRejected {
            stage: "decoder output (nv12)",
            hr: 1,
        }));
        assert!(!is_fatal_decode_error(&DecodeError::TooManyPendingFrames));
        assert!(!is_fatal_decode_error(&DecodeError::InvalidState(
            "decoder event loop did not converge"
        )));
        assert!(!is_fatal_decode_error(&DecodeError::BufferTooSmall {
            needed: 1024,
            capacity: 0,
        }));
        assert!(!is_fatal_decode_error(&DecodeError::NoDecoder {
            hardware_available: false,
            software_available: false,
        }));
    }

    #[test]
    fn unusable_frame_textures_are_fatal_but_device_loss_is_not() {
        assert!(is_fatal_texture_error(&RenderError::NotSampleable {
            bind_flags: 0,
            array_size: 1,
        }));
        assert!(is_fatal_texture_error(&RenderError::UnsupportedFormat {
            format: 0,
        }));
        assert!(is_fatal_texture_error(&RenderError::InvalidFrameSize {
            visible_width: 1_920,
            visible_height: 1_080,
            coded_width: 1_920,
            coded_height: 1_088,
        }));
        // Recoverable by rebuilding the renderer/window (Task 8), so not a decode-fatal reason.
        assert!(!is_fatal_texture_error(&RenderError::DeviceLost { hr: 1 }));
        assert!(!is_fatal_texture_error(&RenderError::NotDrawable(
            "the swapchain has no backbuffer"
        )));
    }
}

#[cfg(test)]
mod desktop_tests {
    //! These need an interactive desktop, a D3D11 GPU and an H.264 decoder MFT, so they are
    //! `#[ignore]`d. Run them manually with
    //! `cargo test -p reachly-controller --lib -- --ignored`.

    use std::sync::Arc;

    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};

    use super::{ControllerPipeline, ExitReason, LatestSlot};
    use crate::renderer::RenderTarget;
    use crate::window::Window;

    /// The window-close contract: the pipeline sets itself up on the real WGC/MF/D3D11 stack and
    /// `run` returns [`ExitReason::WindowClosed`] when `WM_CLOSE` arrives, without touching the
    /// process exit code.
    #[test]
    #[ignore = "requires an interactive desktop, a D3D11 GPU and an H.264 decoder MFT"]
    fn the_pipeline_starts_and_exits_when_the_window_closes() {
        let window = Window::new("reachly pipeline smoke", 240, 180).expect("create window");
        let hwnd = window.hwnd();
        let renderer = RenderTarget::new(hwnd).expect("create render target");
        let video = Arc::new(LatestSlot::new());
        let mut pipeline =
            ControllerPipeline::new(window, renderer, video).expect("create the pipeline");

        let stats = pipeline.stats();
        assert_eq!(stats.frames_presented, 0);
        assert_eq!(stats.frames_decoded, 0);
        assert_eq!(stats.frames_dropped, 0);
        assert_eq!(stats.backend, None);

        // SAFETY: `hwnd` is live and owned by this thread; WM_CLOSE carries scalar-only params.
        unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) }.expect("post wm_close");
        assert_eq!(
            pipeline.run().expect("run the pipeline"),
            ExitReason::WindowClosed,
            "closing the window is a normal exit, not an error"
        );
        let stats = pipeline.stats();
        assert_eq!(stats.frames_presented, 0, "no frame was ever fed");
        assert_eq!(stats.backend, None);
    }
}

//! Counters and latency statistics for the agent pipeline.
//!
//! The frame path only performs atomic increments plus one bounded latency push
//! ([`RollingStats::push`]); percentile computation happens when Task 8 reads [`AgentStats`],
//! never per frame. [`AgentCounters`] is shared behind an `Arc`, so statistics stay readable
//! **while** the encode thread runs — Task 6's "`stats()` is unreadable while `run()` blocks"
//! problem must not repeat here.
//!
//! The input bridge (Task 7) records into the same [`AgentCounters`], so the bin's 1 Hz line and
//! final summary report video and input counts from one snapshot
//! ([`AgentStats::input_events_applied`] and friends). Those counters are written on the bridge's
//! tokio task, not on the encode thread; they are plain relaxed atomics for the same reason. The
//! M4 session loop and clipboard task record display switches, clipboard traffic and ignored
//! control records the same way, so one snapshot still covers the whole session.
//!
//! Nothing in this module touches Win32, a GPU or Media Foundation, so its behaviour is
//! unit-tested on any machine.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use reachly_encode_win::EncoderBackend;

/// Number of encode-latency samples retained for the p50/p95 in [`AgentStats`].
///
/// 240 samples is about four seconds at 60 fps: long enough to smooth driver jitter, short
/// enough that a stale outlier from a window drag does not shadow the current latency.
pub const ENCODE_SAMPLE_WINDOW: usize = 240;

/// A fixed-capacity window over the most recent samples.
///
/// Percentiles use the nearest-rank method over a sorted snapshot (the same convention as the M1
/// capture benchmark and the controller's [`RollingStats`]): `rank = round((len - 1) * p)`. With a
/// single sample both percentiles are that sample. Non-finite samples (NaN/inf) are ignored: they
/// would poison the sort and are always a caller bug, not a latency.
#[derive(Clone, Debug)]
pub struct RollingStats {
    /// Maximum number of retained samples (at least 1).
    capacity: usize,
    /// Most recent samples, oldest first.
    samples: VecDeque<f32>,
}

impl RollingStats {
    /// Create a window that keeps at most `capacity` samples (clamped to at least 1).
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            capacity,
            // Reserve once so the hot path never reallocates.
            samples: VecDeque::with_capacity(capacity.min(4096)),
        }
    }

    /// Push one sample, evicting the oldest when the window is full.
    pub fn push(&mut self, sample: f32) {
        if !sample.is_finite() {
            return;
        }
        if self.samples.len() == self.capacity {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
    }

    /// Median (p50) of the retained samples, or `None` when empty.
    pub fn p50(&self) -> Option<f32> {
        self.percentile(0.50)
    }

    /// p95 of the retained samples, or `None` when empty.
    pub fn p95(&self) -> Option<f32> {
        self.percentile(0.95)
    }

    /// Number of retained samples.
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    /// Whether no samples are retained.
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// Nearest-rank percentile over a sorted copy of the window.
    fn percentile(&self, percent: f64) -> Option<f32> {
        if self.samples.is_empty() {
            return None;
        }
        let mut sorted: Vec<f32> = self.samples.iter().copied().collect();
        sorted.sort_unstable_by(f32::total_cmp);
        let last = sorted.len() - 1;
        let rank = (last as f64 * percent.clamp(0.0, 1.0)).round() as usize;
        sorted.get(rank.min(last)).copied()
    }
}

impl Default for RollingStats {
    fn default() -> Self {
        Self::new(ENCODE_SAMPLE_WINDOW)
    }
}

/// Stream mode chosen by the static-scene policy (spec §5).
///
/// `Normal` is the negotiated frame rate and bitrate; `Throttled` is the reduced static-scene mode
/// ([`crate::static_scene::THROTTLE_FPS`] and at most
/// [`crate::static_scene::THROTTLE_MAX_BITRATE_BPS`]). Reported in the 1 Hz summary line so a
/// still desktop is visible in the log instead of looking like a stalled stream.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StreamMode {
    /// Negotiated frame rate and bitrate.
    #[default]
    Normal,
    /// Reduced frame rate/bitrate for a static scene.
    Throttled,
}

impl StreamMode {
    /// Short label used by the summary log lines.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Throttled => "throttled",
        }
    }
}

/// Encoder capabilities and rebuild count reported by an encode stage.
///
/// A stage returns this through [`crate::FrameEncoder::status`]; the pipeline copies a changed
/// value into [`AgentCounters`] (rare events only — first build and resolution rebuilds), so the
/// frame path never stores capabilities.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StageStatus {
    /// Backend chosen by the most recently created encoder; `None` before the first frame.
    pub backend: Option<EncoderBackend>,
    /// Whether a D3D11-aware H.264 hardware encoder exists; `None` before the first frame.
    pub hardware_available: Option<bool>,
    /// Number of times the converter/encoder pair was recreated after a capture size change.
    pub rebuilds: u64,
    /// Bitrate the most recently built encoder was configured with (after the static, adaptive
    /// and relay caps); `0` before the first successful build.
    pub bitrate_bps: u32,
}

/// Counter snapshot of one agent pipeline run.
///
/// Every field is monotonic for the lifetime of the pipeline (percentiles only cover the retained
/// [`ENCODE_SAMPLE_WINDOW`]); `0.0`/`None` mean "no sample yet", not "zero latency".
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AgentStats {
    /// Frames handed to the pipeline by [`crate::FrameSource::next_frame`].
    pub frames_captured: u64,
    /// Frames that produced at least one encoded sample (encode failures are not counted here).
    pub frames_encoded: u64,
    /// Encoded samples accepted by the sink (for the real sink: the capacity-1 send channel).
    ///
    /// A sample counts as "sent" once it is handed to the transport task; a transport failure
    /// after that point is counted in [`AgentStats::send_errors`] instead.
    pub samples_sent: u64,
    /// Encoded samples the sink refused because it was full or closed (network behind).
    pub samples_dropped: u64,
    /// Frames whose colour conversion or encode call failed (counted, logged at most once/second).
    pub encode_errors: u64,
    /// Encoded samples the transport task failed to send (counted, logged at most once/second).
    pub send_errors: u64,
    /// Times the converter/encoder pair was recreated after a capture resolution change.
    pub encode_rebuilds: u64,
    /// Median encode latency of the retained samples, in milliseconds (`0.0` when empty).
    pub encode_p50_ms: f32,
    /// p95 encode latency of the retained samples, in milliseconds (`0.0` when empty).
    pub encode_p95_ms: f32,
    /// Encoder backend of the most recently created encoder; `None` before the first frame.
    pub backend: Option<EncoderBackend>,
    /// Whether a hardware H.264 encoder exists; `None` before the first frame.
    pub hardware_available: Option<bool>,
    /// Input events decoded from the `ctrl` channel and injected into the controlled machine.
    ///
    /// A wire `ReleaseAll` counts as applied; the bridge's own end-of-session release is not a
    /// wire event and is not counted. Stays `0` when the session never opened the ctrl channel.
    pub input_events_applied: u64,
    /// Input events dropped by the input bridge's rate limit (never malformed records).
    pub input_events_dropped: u64,
    /// `ctrl` records the input bridge could not decode (unknown kind, truncated, trailing bytes).
    pub input_events_invalid: u64,
    /// `SelectDisplay` control records that successfully switched the capture target.
    pub display_switches: u64,
    /// `SelectDisplay` requests absorbed into a newer request while a switch was in flight.
    ///
    /// The session keeps one pending switch slot (latest index wins); every request that
    /// overwrites a still-pending one is counted here instead of restarting WGC/encoder.
    pub display_switch_coalesced: u64,
    /// `SelectDisplay` requests for the display that was already active.
    ///
    /// The session re-sends `DisplayList` instead of restarting WGC; this counts those resends so
    /// the acceptance run can tell "the hotkey was seen" from "a real switch happened".
    pub display_switch_resends: u64,
    /// Display switches that failed: enumerate/capture/timeout errors, or the encoder rebuild for
    /// the new device failed after the capture source started (that failure ends the session).
    pub display_switch_failures: u64,
    /// Clipboard-text messages the agent queued on the `clip` channel.
    ///
    /// A send counts once it is queued by the transport, not when the controller applies it.
    pub clipboard_sent: u64,
    /// Remote clipboard-text messages the agent applied to the local clipboard.
    pub clipboard_received: u64,
    /// Clipboard work the worker skipped: oversize text, invalid UTF-8, or a failed local write.
    ///
    /// A held/busy clipboard (`ClipboardOpen` or a read error) counts **once per skipped poll**,
    /// so this counter can grow by up to five per second while another process holds the
    /// clipboard; it is a poll counter, not a "distinct content" counter.
    pub clipboard_dropped: u64,
    /// Control records (`kind 6..=8`) the agent received but deliberately did not act on.
    ///
    /// That is: a peer-sent `DisplayList` (the agent is the sender) and a `SelectDisplay` index
    /// that is out of range when handled. `RequestKeyframe` is **not** inert any more: it is
    /// forwarded to the encode thread and counted in [`AgentStats::keyframe_requests`].
    pub control_records_ignored: u64,
    /// Control records dropped by the bridge's control rate limit (10/s) or because a keyframe
    /// request would have discarded a pending display switch.
    pub control_records_dropped: u64,
    /// `RequestKeyframe` records the session forwarded to the encode thread.
    ///
    /// This counts requests that reached [`crate::AgentPipeline::request_keyframe`], not requests
    /// the controller actually saw fulfilled; the next two counters cover the encoder side.
    pub keyframe_requests: u64,
    /// Forced-IDR requests the encoder accepted (`CODECAPI_AVEncVideoForceKeyFrame`).
    pub keyframes_forced: u64,
    /// Forced-IDR requests the encoder rejected (the MFT has no `ICodecAPI` or refused the
    /// setting). A failure is counted and logged, never fatal.
    pub keyframe_failures: u64,
    /// Times the static-scene policy switched to the throttled settings (spec §5).
    pub static_throttle_enters: u64,
    /// Times the static-scene policy restored the configured settings after a change or input.
    pub static_throttle_exits: u64,
    /// Current stream mode chosen by the static-scene policy.
    pub static_mode: StreamMode,
    /// Times the adaptive policy lowered the encoder's bitrate one rung (spec §5).
    ///
    /// Counted by the encode thread when it consumes the session loop's request, so the counter
    /// reflects steps that reached the pipeline (a request that is already covered by the
    /// static-scene bitrate cap is still counted, but does not rebuild the encoder).
    pub adaptive_steps_down: u64,
    /// Times the adaptive policy raised the encoder's bitrate one rung.
    pub adaptive_steps_up: u64,
    /// Times the session entered relay mode (the selected candidate pair became relayed).
    pub relay_mode_enters: u64,
    /// Times the session left relay mode and restored the configured quality.
    pub relay_mode_exits: u64,
    /// Whether the relay quality cap is currently applied.
    pub relay_mode: bool,
    /// Bitrate the current encoder was built with, after the static, adaptive and relay caps.
    ///
    /// `0` before the first successful encoder build. This is the value the 1 Hz line reports as
    /// `effective_bitrate_bps`, so an operator can tell a genuinely low stream from one that is
    /// merely configured low.
    pub effective_bitrate_bps: u32,
}

/// Shared counters of one pipeline run.
///
/// The encode thread updates them with relaxed atomics; [`AgentCounters::snapshot`] can be called
/// from any thread at any time without blocking the pipeline for longer than one short lock.
#[derive(Debug)]
pub struct AgentCounters {
    frames_captured: AtomicU64,
    frames_encoded: AtomicU64,
    samples_sent: AtomicU64,
    samples_dropped: AtomicU64,
    encode_errors: AtomicU64,
    send_errors: AtomicU64,
    /// Input bridge counters (written on the bridge's tokio task).
    input_events_applied: AtomicU64,
    input_events_dropped: AtomicU64,
    input_events_invalid: AtomicU64,
    /// Session-control and clipboard counters (written on the session/clipboard tasks).
    display_switches: AtomicU64,
    display_switch_coalesced: AtomicU64,
    display_switch_resends: AtomicU64,
    display_switch_failures: AtomicU64,
    clipboard_sent: AtomicU64,
    clipboard_received: AtomicU64,
    clipboard_dropped: AtomicU64,
    control_records_ignored: AtomicU64,
    control_records_dropped: AtomicU64,
    /// On-demand keyframe counters (written by the session loop and the encode thread).
    keyframe_requests: AtomicU64,
    keyframes_forced: AtomicU64,
    keyframe_failures: AtomicU64,
    /// Static-scene throttling counters and the current mode flag.
    static_throttle_enters: AtomicU64,
    static_throttle_exits: AtomicU64,
    static_throttled: AtomicBool,
    /// Adaptive-bitrate step counters (written by the encode thread when it applies a request).
    adaptive_steps_down: AtomicU64,
    adaptive_steps_up: AtomicU64,
    /// Relay-mode transition counters and the current cap flag (written by the session loop).
    relay_mode_enters: AtomicU64,
    relay_mode_exits: AtomicU64,
    relay_mode: AtomicBool,
    /// Encode latency window; the only lock on the frame path (held for one `push`).
    encode_ms: Mutex<RollingStats>,
    /// Capabilities and rebuild count of the encode stage (changes only at build/rebuild).
    status: Mutex<StageStatus>,
}

impl AgentCounters {
    /// Empty counters with a fresh latency window.
    pub fn new() -> Self {
        Self {
            frames_captured: AtomicU64::new(0),
            frames_encoded: AtomicU64::new(0),
            samples_sent: AtomicU64::new(0),
            samples_dropped: AtomicU64::new(0),
            encode_errors: AtomicU64::new(0),
            send_errors: AtomicU64::new(0),
            input_events_applied: AtomicU64::new(0),
            input_events_dropped: AtomicU64::new(0),
            input_events_invalid: AtomicU64::new(0),
            display_switches: AtomicU64::new(0),
            display_switch_coalesced: AtomicU64::new(0),
            display_switch_resends: AtomicU64::new(0),
            display_switch_failures: AtomicU64::new(0),
            clipboard_sent: AtomicU64::new(0),
            clipboard_received: AtomicU64::new(0),
            clipboard_dropped: AtomicU64::new(0),
            control_records_ignored: AtomicU64::new(0),
            control_records_dropped: AtomicU64::new(0),
            keyframe_requests: AtomicU64::new(0),
            keyframes_forced: AtomicU64::new(0),
            keyframe_failures: AtomicU64::new(0),
            static_throttle_enters: AtomicU64::new(0),
            static_throttle_exits: AtomicU64::new(0),
            static_throttled: AtomicBool::new(false),
            adaptive_steps_down: AtomicU64::new(0),
            adaptive_steps_up: AtomicU64::new(0),
            relay_mode_enters: AtomicU64::new(0),
            relay_mode_exits: AtomicU64::new(0),
            relay_mode: AtomicBool::new(false),
            encode_ms: Mutex::new(RollingStats::new(ENCODE_SAMPLE_WINDOW)),
            status: Mutex::new(StageStatus::default()),
        }
    }

    /// Count one frame taken from the source.
    pub fn record_frame_captured(&self) {
        self.frames_captured.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one successfully encoded frame and its encode latency.
    pub fn record_frame_encoded(&self, encode_ms: f32) {
        self.frames_encoded.fetch_add(1, Ordering::Relaxed);
        self.encode_latency().push(encode_ms);
    }

    /// Count one sample accepted by the sink.
    pub fn record_sample_sent(&self) {
        self.samples_sent.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one sample the sink refused (channel full or closed).
    pub fn record_sample_dropped(&self) {
        self.samples_dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one frame whose conversion/encode call failed.
    pub fn record_encode_error(&self) {
        self.encode_errors.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one sample the transport task failed to send.
    pub fn record_send_error(&self) {
        self.send_errors.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one input event injected into the controlled machine.
    pub fn record_input_applied(&self) {
        self.input_events_applied.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one input event dropped by the input bridge's rate limit.
    pub fn record_input_dropped(&self) {
        self.input_events_dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one `ctrl` record the input bridge could not decode.
    pub fn record_input_invalid(&self) {
        self.input_events_invalid.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one successful display switch.
    pub fn record_display_switch(&self) {
        self.display_switches.fetch_add(1, Ordering::Relaxed);
    }

    /// Count display switch requests absorbed into a newer pending request.
    pub fn record_display_switch_coalesced(&self, count: u64) {
        self.display_switch_coalesced
            .fetch_add(count, Ordering::Relaxed);
    }

    /// Count one `SelectDisplay` for the already-active display (a `DisplayList` resend).
    pub fn record_display_switch_resend(&self) {
        self.display_switch_resends.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one failed display switch (enumerate/capture/timeout or a failed encoder rebuild).
    pub fn record_display_switch_failure(&self) {
        self.display_switch_failures.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one clipboard-text message queued on the `clip` channel.
    pub fn record_clipboard_sent(&self) {
        self.clipboard_sent.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one remote clipboard-text message applied to the local clipboard.
    pub fn record_clipboard_received(&self) {
        self.clipboard_received.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one clipboard change/message the worker skipped.
    pub fn record_clipboard_dropped(&self) {
        self.clipboard_dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one control record the agent received but did not act on.
    pub fn record_control_ignored(&self) {
        self.control_records_ignored.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one control record dropped by the control rate limit / slot policy.
    pub fn record_control_dropped(&self) {
        self.control_records_dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one `RequestKeyframe` forwarded to the encode thread.
    pub fn record_keyframe_request(&self) {
        self.keyframe_requests.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one forced-IDR request the encoder accepted.
    pub fn record_keyframe_forced(&self) {
        self.keyframes_forced.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one forced-IDR request the encoder rejected.
    pub fn record_keyframe_failure(&self) {
        self.keyframe_failures.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one switch to the static-scene throttled settings.
    pub fn record_static_throttle_enter(&self) {
        self.static_throttle_enters.fetch_add(1, Ordering::Relaxed);
        self.static_throttled.store(true, Ordering::Relaxed);
    }

    /// Count one restore of the configured settings after a static scene ended.
    pub fn record_static_throttle_exit(&self) {
        self.static_throttle_exits.fetch_add(1, Ordering::Relaxed);
        self.static_throttled.store(false, Ordering::Relaxed);
    }

    /// Count one adaptive step to a lower bitrate rung.
    pub fn record_adaptive_step_down(&self) {
        self.adaptive_steps_down.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one adaptive step to a higher bitrate rung.
    pub fn record_adaptive_step_up(&self) {
        self.adaptive_steps_up.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one transition into relay mode and mark the cap active.
    pub fn record_relay_mode_enter(&self) {
        self.relay_mode_enters.fetch_add(1, Ordering::Relaxed);
        self.relay_mode.store(true, Ordering::Relaxed);
    }

    /// Count one transition out of relay mode and mark the cap inactive.
    pub fn record_relay_mode_exit(&self) {
        self.relay_mode_exits.fetch_add(1, Ordering::Relaxed);
        self.relay_mode.store(false, Ordering::Relaxed);
    }

    /// Input activity observable from the encode thread, as a monotonic counter.
    ///
    /// The input bridge records every input record it decodes here: applied events in
    /// [`AgentStats::input_events_applied`] and the ones its rate limit dropped in
    /// [`AgentStats::input_events_dropped`]. Both mean the controller produced user activity, which
    /// is what the static-scene policy must react to. Reading it is two relaxed atomic loads, so
    /// the encode loop can compare it on every iteration without a lock.
    pub fn input_activity(&self) -> u64 {
        self.input_events_applied.load(Ordering::Relaxed)
            + self.input_events_dropped.load(Ordering::Relaxed)
    }

    /// Publish the encode stage's capabilities/rebuild count (called only when it changes).
    pub fn update_status(&self, status: StageStatus) {
        *self.lock_status() = status;
    }

    /// Plain-data snapshot Task 8 can log or expose.
    pub fn snapshot(&self) -> AgentStats {
        let status = *self.lock_status();
        let encode_ms = self.encode_latency();
        AgentStats {
            frames_captured: self.frames_captured.load(Ordering::Relaxed),
            frames_encoded: self.frames_encoded.load(Ordering::Relaxed),
            samples_sent: self.samples_sent.load(Ordering::Relaxed),
            samples_dropped: self.samples_dropped.load(Ordering::Relaxed),
            encode_errors: self.encode_errors.load(Ordering::Relaxed),
            send_errors: self.send_errors.load(Ordering::Relaxed),
            input_events_applied: self.input_events_applied.load(Ordering::Relaxed),
            input_events_dropped: self.input_events_dropped.load(Ordering::Relaxed),
            input_events_invalid: self.input_events_invalid.load(Ordering::Relaxed),
            display_switches: self.display_switches.load(Ordering::Relaxed),
            display_switch_coalesced: self.display_switch_coalesced.load(Ordering::Relaxed),
            display_switch_resends: self.display_switch_resends.load(Ordering::Relaxed),
            display_switch_failures: self.display_switch_failures.load(Ordering::Relaxed),
            clipboard_sent: self.clipboard_sent.load(Ordering::Relaxed),
            clipboard_received: self.clipboard_received.load(Ordering::Relaxed),
            clipboard_dropped: self.clipboard_dropped.load(Ordering::Relaxed),
            control_records_ignored: self.control_records_ignored.load(Ordering::Relaxed),
            control_records_dropped: self.control_records_dropped.load(Ordering::Relaxed),
            keyframe_requests: self.keyframe_requests.load(Ordering::Relaxed),
            keyframes_forced: self.keyframes_forced.load(Ordering::Relaxed),
            keyframe_failures: self.keyframe_failures.load(Ordering::Relaxed),
            static_throttle_enters: self.static_throttle_enters.load(Ordering::Relaxed),
            static_throttle_exits: self.static_throttle_exits.load(Ordering::Relaxed),
            adaptive_steps_down: self.adaptive_steps_down.load(Ordering::Relaxed),
            adaptive_steps_up: self.adaptive_steps_up.load(Ordering::Relaxed),
            relay_mode_enters: self.relay_mode_enters.load(Ordering::Relaxed),
            relay_mode_exits: self.relay_mode_exits.load(Ordering::Relaxed),
            relay_mode: self.relay_mode.load(Ordering::Relaxed),
            static_mode: if self.static_throttled.load(Ordering::Relaxed) {
                StreamMode::Throttled
            } else {
                StreamMode::Normal
            },
            encode_rebuilds: status.rebuilds,
            encode_p50_ms: encode_ms.p50().unwrap_or(0.0),
            encode_p95_ms: encode_ms.p95().unwrap_or(0.0),
            backend: status.backend,
            hardware_available: status.hardware_available,
            effective_bitrate_bps: status.bitrate_bps,
        }
    }

    /// Lock the latency window, recovering from a poisoned mutex.
    ///
    /// The critical section only pushes into a pre-allocated deque; a panic inside it can only
    /// come from a caller bug, and the window is still a valid (possibly partially updated) ring.
    fn encode_latency(&self) -> MutexGuard<'_, RollingStats> {
        self.encode_ms
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Lock the status, recovering from a poisoned mutex (see [`Self::encode_latency`]).
    fn lock_status(&self) -> MutexGuard<'_, StageStatus> {
        self.status.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Default for AgentCounters {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{AgentCounters, ENCODE_SAMPLE_WINDOW, RollingStats, StageStatus};
    use reachly_encode_win::EncoderBackend;

    #[test]
    fn nearest_rank_percentiles_match_the_project_convention() {
        let mut stats = RollingStats::new(100);
        for sample in 1..=100 {
            stats.push(sample as f32);
        }
        assert_eq!(stats.p50(), Some(51.0));
        assert_eq!(stats.p95(), Some(95.0));
    }

    #[test]
    fn the_latency_window_is_bounded_and_evicts_the_oldest_samples() {
        let mut stats = RollingStats::new(4);
        for sample in 1..=10 {
            stats.push(sample as f32);
        }
        assert_eq!(stats.len(), 4, "the window never grows past its capacity");
        assert_eq!(
            stats.p50(),
            Some(9.0),
            "only the newest four samples (7, 8, 9, 10) remain; nearest-rank p50 is 9"
        );
        assert_eq!(stats.p95(), Some(10.0));
    }

    #[test]
    fn non_finite_samples_are_ignored() {
        let mut stats = RollingStats::new(4);
        stats.push(f32::NAN);
        stats.push(f32::INFINITY);
        assert!(stats.is_empty());
        stats.push(2.5);
        assert_eq!(stats.p50(), Some(2.5));
    }

    #[test]
    fn counters_aggregate_the_whole_frame_path() {
        let counters = AgentCounters::new();
        counters.record_frame_captured();
        counters.record_frame_captured();
        counters.record_frame_encoded(2.0);
        counters.record_sample_sent();
        counters.record_sample_sent();
        counters.record_sample_dropped();
        counters.record_encode_error();
        counters.record_send_error();
        counters.record_input_applied();
        counters.record_input_applied();
        counters.record_input_dropped();
        counters.record_input_invalid();
        counters.record_display_switch();
        counters.record_display_switch_coalesced(1);
        counters.record_display_switch_resend();
        counters.record_display_switch_failure();
        counters.record_clipboard_sent();
        counters.record_clipboard_received();
        counters.record_clipboard_dropped();
        counters.record_control_ignored();
        counters.record_control_ignored();
        counters.record_control_dropped();
        counters.record_keyframe_request();
        counters.record_keyframe_forced();
        counters.record_keyframe_failure();
        counters.record_static_throttle_enter();
        counters.record_static_throttle_exit();
        counters.record_relay_mode_enter();
        counters.record_relay_mode_exit();

        let stats = counters.snapshot();
        assert_eq!(stats.frames_captured, 2);
        assert_eq!(stats.frames_encoded, 1);
        assert_eq!(stats.samples_sent, 2);
        assert_eq!(stats.samples_dropped, 1);
        assert_eq!(stats.encode_errors, 1);
        assert_eq!(stats.send_errors, 1);
        assert_eq!(stats.input_events_applied, 2);
        assert_eq!(stats.input_events_dropped, 1);
        assert_eq!(stats.input_events_invalid, 1);
        assert_eq!(stats.display_switches, 1);
        assert_eq!(stats.display_switch_coalesced, 1);
        assert_eq!(stats.display_switch_resends, 1);
        assert_eq!(stats.display_switch_failures, 1);
        assert_eq!(stats.clipboard_sent, 1);
        assert_eq!(stats.clipboard_received, 1);
        assert_eq!(stats.clipboard_dropped, 1);
        assert_eq!(stats.control_records_ignored, 2);
        assert_eq!(stats.control_records_dropped, 1);
        assert_eq!(stats.keyframe_requests, 1);
        assert_eq!(stats.keyframes_forced, 1);
        assert_eq!(stats.keyframe_failures, 1);
        assert_eq!(stats.static_throttle_enters, 1);
        assert_eq!(stats.static_throttle_exits, 1);
        assert_eq!(stats.relay_mode_enters, 1);
        assert_eq!(stats.relay_mode_exits, 1);
        assert!(!stats.relay_mode, "the last relay transition left the mode");
        assert_eq!(
            stats.static_mode,
            super::StreamMode::Normal,
            "the last transition was a restore"
        );
        assert_eq!(
            counters.input_activity(),
            3,
            "applied and rate-limited input both count as user activity"
        );
        assert_eq!(stats.encode_p50_ms, 2.0);
        assert_eq!(stats.backend, None);
        assert_eq!(stats.hardware_available, None);
    }

    #[test]
    fn the_status_is_visible_in_the_snapshot() {
        let counters = AgentCounters::new();
        counters.update_status(StageStatus {
            backend: Some(EncoderBackend::Hardware),
            hardware_available: Some(true),
            rebuilds: 3,
            bitrate_bps: 4_000_000,
        });
        let stats = counters.snapshot();
        assert_eq!(stats.backend, Some(EncoderBackend::Hardware));
        assert_eq!(stats.hardware_available, Some(true));
        assert_eq!(stats.encode_rebuilds, 3);
        assert_eq!(
            stats.effective_bitrate_bps, 4_000_000,
            "the 1 Hz line reports the bitrate the current encoder was built with"
        );
    }

    #[test]
    fn adaptive_steps_are_counted_and_reported() {
        let counters = AgentCounters::new();
        assert_eq!(counters.snapshot().adaptive_steps_down, 0);
        assert_eq!(counters.snapshot().adaptive_steps_up, 0);
        counters.record_adaptive_step_down();
        counters.record_adaptive_step_down();
        counters.record_adaptive_step_up();
        let stats = counters.snapshot();
        assert_eq!(stats.adaptive_steps_down, 2);
        assert_eq!(stats.adaptive_steps_up, 1);
    }

    #[test]
    fn the_default_window_is_the_documented_size() {
        assert_eq!(RollingStats::default().len(), 0);
        assert_eq!(ENCODE_SAMPLE_WINDOW, 240);
    }
}

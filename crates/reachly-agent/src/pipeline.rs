//! The agent's capture → convert/encode → send pipeline.
//!
//! # Three stages, no queueing
//!
//! ```text
//! capture thread (inside CaptureSource)      encode thread (this module)          tokio task
//!  WGC FrameArrived -> latest-frame slot  -> FrameSource::next_frame
//!                                            -> FrameEncoder::encode (BGRA -> NV12 -> H.264)
//!                                            -> FrameSink::try_send (capacity-1 channel)
//!                                                                                  -> VideoSender::send_access_unit
//! ```
//!
//! Capture already implements latest-frame-wins internally, so the pipeline never queues frames.
//! The hand-off from the encode thread to the transport task is a [`tokio::sync::mpsc`] channel of
//! capacity [`SAMPLE_CHANNEL_CAPACITY`] (one) filled with `try_send`: a full channel means the
//! network is behind, so that sample is **dropped and counted**, never queued and never blocked on.
//! This is the same contract as the controller's render slot and AGENTS.md red line 4.
//!
//! # Test seams
//!
//! The encode loop is generic over three small traits ([`FrameSource`], [`FrameEncoder`],
//! [`FrameSink`]) and is exported as [`run_pipeline`]. The real source is
//! [`reachly_capture_win::CaptureSource`]; the real stage is [`EncodePipeline`] (the converter and
//! encoder pair, recreated on resolution changes); the real sink is [`ChannelSink`]. Tests drive
//! [`run_pipeline`] with fakes, so the drop/backpressure semantics are verified without a GPU,
//! a desktop or Media Foundation.
//!
//! [`FrameSource`] cannot yield the real [`reachly_capture_win::Frame`] in a test: a `Frame`
//! borrows a live D3D11 texture and its recycling pool is private to `capture-win`. The trait
//! therefore has an associated `Frame` type; for the real source it is exactly
//! `Result<Option<Frame>, CaptureError>`, and a unit test pins that impl by type.
//!
//! # Encoder configuration
//!
//! One [`EncoderConfig`] is derived from [`AgentConfig`] per resolution: 60 fps by default, the
//! configured H.264 bitrate (8 Mbit/s by default), a 120-frame GOP and `low_latency`; the encode
//! crate itself always requests zero B-frames (`CODECAPI_AVEncMPVDefaultBPictureCount = 0`), so no
//! duplicate default is defined here. If the encoder reports a software backend, a missing
//! hardware encoder, or rejected optional settings, that is logged **once at startup** and
//! reported through [`AgentStats`].
//!
//! # Resolution changes
//!
//! Capture rebuilds can change the frame size. [`EncodePipeline`] notices the new size and
//! recreates the converter, encoder and NV12 target for it (counted as a rebuild, logged once per
//! change); it never feeds a mismatched size to the encoder.
//!
//! # Static-scene throttling (spec §5)
//!
//! Every [`SIGNATURE_SAMPLE_EVERY`] captured frames the loop asks the encode stage for a content
//! signature and feeds it to [`StaticScenePolicy`]. The real signature is a 16×16 GPU downsample
//! copied to a staging texture and `Map`ped for 1 KiB ([`reachly_encode_win::frame_signature`]) —
//! a control-path readback bounded to ~15 Hz, never part of the GPU picture path. Ten consecutive
//! identical samples switch the encoder to 5 fps and at most 500 kbit/s; a different sample, any
//! input event, or a display switch restores the configured settings immediately. The stage
//! rebuilds its encoder through the same `EncodeState` path as a resolution change, and the send
//! task's RTP timestamp step follows the new rate (200 ms while throttled).
//!
//! While throttled, captured frames closer than [`THROTTLED_FRAME_INTERVAL`] (200 ms) to the last
//! encoded frame are skipped, but they are still sampled, so motion is noticed within four captured
//! frames (~67 ms at 60 fps). Input is observed through [`AgentCounters::input_activity`], which the
//! input bridge already updates for every event, so an input restore happens on the next loop
//! iteration instead of waiting for the 200 ms tick. A signature readback failure disables the
//! optimisation for the session (logged once) and the stream keeps its configured rate: throttling
//! is an optimisation and must never stop or degrade the picture path.
//!
//! # Adaptive bitrate (spec §5)
//!
//! The session loop owns [`crate::adaptive::AdaptivePolicy`] — it is the only place that can await
//! the accepted session's `transport_stats()` — and feeds it one stats snapshot per second. A
//! [`crate::adaptive::Action`] requests a rung through
//! [`AgentPipeline::set_adaptive_bitrate`], which publishes it in the lock-free
//! [`AdaptiveBitrate`] handle the encode loop reads. The loop then hands the new rate to the stage
//! through the same [`FrameEncoder::set_stream_settings`] call — and therefore the same
//! `EncodeState` rebuild — that static-scene throttling uses.
//!
//! Two overrides can be active at once, and they do not own the same knob:
//!
//! - **Static-scene throttling** sets the frame rate and caps the bitrate: while throttled the
//!   stream is [`THROTTLE_FPS`] at no more than [`THROTTLE_MAX_BITRATE_BPS`].
//! - **Adaptive bitrate** only lowers the bitrate rung, never the frame rate.
//!
//! The effective settings are therefore `fps = throttled ? 5 : configured` and
//! `bitrate = throttled ? min(adaptive, 500 kbit/s) : min(adaptive, configured)`: the static tier
//! wins on the frame rate and caps the bitrate, the adaptive rung selects the bitrate otherwise,
//! and neither can raise the configured ceiling. A change that leaves the effective settings
//! identical does not rebuild the encoder (for example an adaptive step while a 500 kbit/s static
//! cap is already in force) and is **not** counted as an adaptive step: the counters describe
//! settings the stream actually switched to, not requests the policy made. Steps are counted by
//! the encode thread when it consumes a rung that changes the effective settings, so
//! [`AgentStats::adaptive_steps_down`] / [`AgentStats::adaptive_steps_up`] describe the real
//! transitions.
//!
//! A third, independent override is **relay mode** ([`crate::relay`]): when the selected ICE
//! candidate pair is relayed, the session loop asks for a ceiling of
//! [`RELAY_MAX_FPS`](crate::relay::RELAY_MAX_FPS) /
//! [`RELAY_MAX_BITRATE_BPS`](crate::relay::RELAY_MAX_BITRATE_BPS). The cap is applied **last** in
//! [`StreamRateState::desired`], on top of the combined static/adaptive settings, so it is a hard
//! upper bound that neither of the other two can exceed; leaving relay restores exactly the
//! settings the first two ask for. Captured frames closer than the capped interval (33 ms at
//! 30 fps) are skipped like the static tier, so the encoded rate matches the SPS/RTP step.
//!
//! A display switch resets the stage to the configured device and settings
//! ([`EncodePipeline::on_source_changed`]); the loop re-applies the current adaptive rung
//! afterwards, so a switched stream does not silently return to the ceiling bitrate. It also
//! re-pushes the configured frame duration to the sink, because the stage reset does not touch the
//! sink: a 60 fps stream must not leave the switch carrying the 200 ms sample duration of a
//! previously throttled display.
//!
//! # Display switching
//!
//! [`AgentPipeline::switch_display`] resolves a wire index against a fresh
//! [`reachly_capture_win::display::enumerate_displays`] and asks the encode thread to swap the
//! capture source. The swap happens **on the encode thread**: it starts the new WGC source first
//! (so a failure keeps the old one running), then drops the old [`CaptureSource`], which joins its
//! capture thread and closes the WGC session. Because every source owns its own D3D11 device, the
//! wrapper also hands the new device/context to the encode stage through
//! [`FrameSource::take_source_change`] / [`FrameEncoder::on_source_changed`]; the converter,
//! encoder and device manager bound to the old device are dropped and rebuilt before the first new
//! frame is encoded. A new Media Foundation H.264 encoder begins with an IDR, so the switch
//! naturally produces a keyframe; the rebuild is what the controller sees as the first new-display
//! frame. A controller's `RequestKeyframe` does not rebuild the encoder: it is forwarded to the
//! encode thread through [`KeyframeRequest`] and applied with
//! [`reachly_encode_win::Encoder::force_keyframe`]; a typed failure is counted and logged, never
//! fatal.
//!
//! [`FrameSource::take_source_change`] and [`FrameEncoder::on_source_changed`] have no-op defaults
//! so fakes (and any non-capture source) are unaffected; only [`SwitchableSource`] /
//! [`EncodePipeline`] use them.
//!
//! ## Post-switch rebuild failure
//!
//! [`AgentPipeline::switch_display`] returns as soon as the new WGC source started; the encoder
//! rebuild for the new device/size happens on the first frame from it. If that rebuild fails, the
//! pipeline **ends the session** with [`ExitReason::DisplaySwitchFailed`] and one `warn!`, and
//! counts [`AgentStats::display_switch_failures`](crate::AgentStats::display_switch_failures).
//! This is the chosen policy, not a degraded mode: the controller has already been told (via
//! `DisplayList`) that the new display is active, so continuing would stream nothing while
//! claiming otherwise. The session's tick observes the stopped pipeline and closes it with the
//! `display-switch-failed` reason.
//!
//! # Shutdown
//!
//! [`AgentPipeline::stop`] sets an [`AtomicBool`] and joins the encode thread. The loop checks
//! the flag before every frame and its idle wait is bounded by [`IDLE_PACING`] (50 ms), so an idle
//! pipeline stops within that bound and a busy one stops after the frame in flight. The encoder and
//! converter are dropped **on the encode thread**
//! (MFTs and the immediate context are thread-affine). There is no `flush()` on stop: a live
//! stream does not need the tail samples and draining would block shutdown.
//!
//! # What is not here
//!
//! Signaling, session wiring, the CLI, cursor capture and input injection are out of scope for
//! this module (Task 8 assembles the binary). Keyframe-on-demand is here: the controller-side
//! trigger lives in the controller's receive pump, and this module only applies the request.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use reachly_capture_win::display::{Display, enumerate_displays};
use reachly_capture_win::{CaptureError, CaptureSource, CaptureStatsHandle, Frame};
use reachly_encode_win::{
    ColorConverter, DeviceManager, EncodeError, EncodedSample, Encoder, EncoderBackend,
    EncoderConfig, FrameSignatureReader, create_nv12_texture,
};
use reachly_transport::VideoSender;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tracing::{debug, error, info, warn};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D};

use crate::control::select_display;
use crate::input::{Clock, SystemClock};
use crate::relay::{RELAY_MAX_BITRATE_BPS, relay_cap};
use crate::static_scene::{
    Decision, StaticScenePolicy, StreamSettings, THROTTLE_FPS, THROTTLE_MAX_BITRATE_BPS,
};
use crate::stats::{AgentCounters, AgentStats, StageStatus};

/// Default capture/encode frame rate for M2 (spec §3.3).
pub const DEFAULT_FPS: u32 = 60;
/// Default H.264 bitrate when the caller does not negotiate one (8 Mbit/s).
pub const DEFAULT_BITRATE_BPS: u32 = 8_000_000;
/// Default keyframe interval in frames: one second at [`DEFAULT_FPS`].
///
/// One second is the fallback bound for a lost P frame: the receiver asks for a forced keyframe
/// (see [`AgentPipeline::request_keyframe`]), and this GOP caps how long the picture can stay
/// corrupt if that request cannot be delivered.
pub const DEFAULT_GOP_FRAMES: u32 = 60;
/// Capacity of the encode-thread → transport-task channel.
///
/// One slot is the whole point: the encode thread must never wait for the network. A full slot
/// means the transport is still sending the previous sample, so the new one is dropped instead of
/// queued (AGENTS.md red line 4).
pub const SAMPLE_CHANNEL_CAPACITY: usize = 1;

/// How long the encode thread waits for a captured frame before re-checking `stop`.
///
/// WGC is change driven: a static desktop produces `Ok(None)` on every poll. The wait is woken
/// immediately by the capture callback, so this value only bounds how long an idle pipeline takes
/// to notice `stop` (and how often the idle loop wakes). The old 1 ms park was really a ~15.6 ms
/// sleep because of the Windows timer granularity, which added up to one display frame of latency
/// to every captured frame.
const IDLE_PACING: Duration = Duration::from_millis(50);

/// How often the encode thread emits its one-line statistic summary.
const SUMMARY_INTERVAL: Duration = Duration::from_secs(1);

/// How often an encode failure may produce a log line (a broken encoder fails every frame).
const ERROR_LOG_INTERVAL: Duration = Duration::from_secs(1);

/// How many captured frames between two static-scene signature samples.
///
/// Four frames is ~15 Hz at 60 fps: enough to notice a change within ~67 ms, while the 1 KiB GPU
/// readback (see [`FrameSignatureReader`]) stays off three of every four frames. Sampling is counted
/// on captured frames, not encoded ones, so the detection rate does not drop when the encoder is
/// throttled to 5 fps.
pub const SIGNATURE_SAMPLE_EVERY: u32 = 4;
/// Minimum spacing between encoded frames while the static-scene policy says `Throttled`.
///
/// 200 ms is exactly 5 fps (spec §5). While throttled, a frame that arrives sooner is captured and
/// sampled but not encoded; the signature sample is what notices that the scene started moving
/// again, and an input event restores the full rate before the next 200 ms tick.
pub const THROTTLED_FRAME_INTERVAL: Duration = Duration::from_millis(200);

/// Minimum spacing between encoded frames at `fps`.
///
/// The encoded frame rate must follow the effective settings, not the capture rate: when the
/// static tier drops to [`THROTTLE_FPS`] or the relay cap lowers the stream to
/// [`RELAY_MAX_FPS`](crate::relay::RELAY_MAX_FPS), frames closer than this interval are captured
/// (and signature-sampled) but not encoded. Sending 60 fps while the SPS and RTP step claim a lower
/// rate would make the RTP timeline run faster than real time. `fps == 0` is clamped like every
/// other rate in this module.
fn encoded_frame_interval(fps: u32) -> Duration {
    Duration::from_nanos(1_000_000_000 / u64::from(fps.max(1)))
}

/// How long [`AgentPipeline::switch_display`] waits for the encode thread to start the new source.
///
/// Starting a WGC capture (device + frame pool + first frame) takes tens of milliseconds; five
/// seconds leaves room for a slow driver while still failing a wedged encode thread instead of
/// hanging the session loop forever.
const SWITCH_TIMEOUT: Duration = Duration::from_secs(5);

/// H.264 encoder settings the agent negotiates for a stream.
///
/// `fps`, `bitrate_bps` and `gop_frames` map one-to-one onto [`EncoderConfig`]; the encode crate
/// owns the remaining defaults (CBR rate control, zero B-frames, profile). The bitrate is the
/// value negotiated with the session/CLI (Task 8) and defaults to [`DEFAULT_BITRATE_BPS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgentConfig {
    /// Frame rate written to the H.264 SPS and used for RTP sample durations.
    pub fps: u32,
    /// Target H.264 bitrate in bits per second.
    pub bitrate_bps: u32,
    /// Bitrate ceiling applied while the media path is relayed.
    ///
    /// Already clamped by the operator's `--max-bitrate` when the session is assembled; the relay
    /// cap itself still only lowers the effective bitrate (see [`crate::relay::relay_cap`]).
    pub relay_bitrate_bps: u32,
    /// Keyframe interval in frames.
    pub gop_frames: u32,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            fps: DEFAULT_FPS,
            bitrate_bps: DEFAULT_BITRATE_BPS,
            relay_bitrate_bps: RELAY_MAX_BITRATE_BPS,
            gop_frames: DEFAULT_GOP_FRAMES,
        }
    }
}

impl AgentConfig {
    /// The encode crate's config for a stream of `width` × `height`.
    ///
    /// No B-frames are requested: the encode crate always sets
    /// `CODECAPI_AVEncMPVDefaultBPictureCount = 0`, so there is no field to duplicate here.
    pub fn encoder_config(self, width: u32, height: u32) -> EncoderConfig {
        EncoderConfig {
            width,
            height,
            fps: self.fps,
            bitrate_bps: self.bitrate_bps,
            gop_frames: self.gop_frames,
            // Remote desktop must not wait for a frame to complete its reordering window.
            low_latency: true,
        }
    }

    /// Media duration of one frame, used as the RTP sample duration.
    pub fn frame_duration(self) -> Duration {
        // `validate` rejects zero; `max(1)` keeps this total instead of panicking on misuse.
        Duration::from_nanos(1_000_000_000 / u64::from(self.fps.max(1)))
    }

    /// Reject settings the encode crate would reject on every frame anyway.
    pub fn validate(self) -> Result<(), PipelineError> {
        if self.fps == 0 {
            return Err(PipelineError::InvalidConfig("fps must be non-zero"));
        }
        if self.bitrate_bps == 0 {
            return Err(PipelineError::InvalidConfig("bitrate_bps must be non-zero"));
        }
        if self.relay_bitrate_bps == 0 {
            return Err(PipelineError::InvalidConfig(
                "relay_bitrate_bps must be non-zero",
            ));
        }
        if self.gop_frames == 0 {
            return Err(PipelineError::InvalidConfig("gop_frames must be non-zero"));
        }
        Ok(())
    }
}

/// The D3D11 device/context a capture source produces its frames on.
///
/// A display switch replaces the capture source and therefore its device: capture textures are
/// not shared across devices, so the converter and encoder bound to the old device cannot consume
/// the new frames. [`FrameSource::take_source_change`] reports this pair and
/// [`FrameEncoder::on_source_changed`] rebinds the encode stage to it.
#[derive(Clone)]
pub struct SourceDevice {
    /// The capture device the new frames belong to.
    pub device: ID3D11Device,
    /// The immediate context of that capture device.
    pub context: ID3D11DeviceContext,
}

/// Source of captured frames.
///
/// Mirrors [`CaptureSource::next_frame`] exactly for the real implementation
/// (`Result<Option<Frame>, CaptureError>`); the associated type exists so tests can feed frames
/// that do not require a D3D11 device.
pub trait FrameSource {
    /// One captured frame. The real implementation uses [`reachly_capture_win::Frame`].
    type Frame;

    /// Take the latest frame; `Ok(None)` means "no new frame yet", never "busy-wait".
    fn next_frame(&mut self) -> Result<Option<Self::Frame>, CaptureError>;

    /// Block until a frame may be available or `timeout` elapses.
    ///
    /// Called after `next_frame` returned `Ok(None)`, instead of a fixed sleep. The real source
    /// wakes immediately when a captured frame arrives; the default no-op keeps test fakes (which
    /// never block) unchanged.
    fn wait_frame(&mut self, _timeout: Duration) {}

    /// A device change produced by the last [`Self::next_frame`] call, if the source can switch
    /// its capture target. The pipeline applies it to the encoder before the next frame.
    ///
    /// The default `None` is right for every source that never changes device (all test fakes and
    /// any non-WGC source).
    fn take_source_change(&mut self) -> Option<SourceDevice> {
        None
    }
}

impl FrameSource for CaptureSource {
    type Frame = Frame;

    fn next_frame(&mut self) -> Result<Option<Frame>, CaptureError> {
        CaptureSource::next_frame(self)
    }

    fn wait_frame(&mut self, timeout: Duration) {
        self.wait_for_frame(timeout);
    }
}

/// One encode step: convert a captured frame to NV12 on the GPU and encode it to H.264.
///
/// The real implementation is [`EncodePipeline`]. Errors are per-frame (a corrupt conversion, a
/// rejected encoder input): the loop counts them, logs at most once per second and keeps going.
pub trait FrameEncoder {
    /// The frame type produced by the matching [`FrameSource`].
    type Frame;

    /// Encode one frame, returning zero or more Annex-B access units.
    fn encode(&mut self, frame: &Self::Frame) -> Result<Vec<EncodedSample>, EncodeError>;

    /// Ask the stage to encode its next frame as a keyframe.
    ///
    /// The session loop cannot call this directly (the MFT is thread-affine); it publishes a
    /// request through [`KeyframeRequest`] and [`run_pipeline_with_overrides`] calls this on the
    /// encode thread. The default returns a typed error for stages that cannot force one; the
    /// caller counts the failure and keeps streaming.
    fn force_keyframe(&mut self) -> Result<(), EncodeError> {
        Err(EncodeError::InvalidState(
            "this encode stage cannot force a keyframe",
        ))
    }

    /// The stream settings this stage uses when the scene is not throttled.
    ///
    /// `None` (the default) opts the stage out of both rate overrides — static-scene throttling and
    /// adaptive bitrate — which is what every test fake that only cares about drop semantics does.
    /// The real [`EncodePipeline`] returns the negotiated [`AgentConfig`], which is both the
    /// settings [`StaticScenePolicy`] restores and the ceiling [`crate::adaptive::AdaptivePolicy`]
    /// may not exceed.
    fn normal_settings(&self) -> Option<StreamSettings> {
        None
    }

    /// A cheap content hash of `frame`, or `None` when the stage cannot sample it.
    ///
    /// The real implementation reads back a 16×16 GPU downsample (1 KiB, control path); fakes that
    /// opt in return scripted hashes. [`run_pipeline`] calls this at most every
    /// [`SIGNATURE_SAMPLE_EVERY`] captured frames and only when [`Self::normal_settings`] is `Some`.
    fn frame_signature(&mut self, _frame: &Self::Frame) -> Result<Option<u64>, EncodeError> {
        Ok(None)
    }

    /// Ask the stage to encode at `settings` from the next frame on.
    ///
    /// The real stage rebuilds its encoder lazily through the same `EncodeState` path used for a
    /// resolution change. Both overrides arrive here: the static-scene policy's
    /// [`THROTTLE_FPS`]/[`THROTTLE_MAX_BITRATE_BPS`] settings and the combined adaptive rung (see
    /// [`StreamRateState`]). The default no-op is correct for stages that do not participate in
    /// either override.
    fn set_stream_settings(&mut self, _settings: StreamSettings) {}

    /// Encoder capabilities and rebuild count, for diagnostics.
    ///
    /// The default (no capabilities) is what test fakes need; the loop only copies this into the
    /// shared counters when the value changes, so implementing it costs nothing per frame.
    fn status(&self) -> StageStatus {
        StageStatus::default()
    }

    /// Called on the encode thread when the capture source (and its D3D11 device) changed.
    ///
    /// Implementations must drop every resource bound to the old device here and rebuild lazily
    /// for the new one. The default no-op is right for fakes whose frames own no GPU resources.
    fn on_source_changed(&mut self, source: SourceDevice) {
        drop(source);
    }

    /// Failed encoder rebuilds that happened after a display switch.
    ///
    /// A non-zero increase is terminal: the controller was told the new display is active, but no
    /// stream can be produced for it, so [`run_pipeline`] returns
    /// [`ExitReason::DisplaySwitchFailed`] and the session closes with a clear reason. The default
    /// `0` means the stage never switches devices (all test fakes).
    fn switch_failures(&self) -> u64 {
        0
    }
}

/// Sync-side hand-off for encoded samples.
///
/// `try_send` must never block: returning `false` means "dropped because the network is behind".
/// The real implementation is [`ChannelSink`]; tests use counters and budgets.
pub trait FrameSink: Send + Sync {
    /// Offer one sample; `true` means accepted, `false` means dropped (and counted as such).
    fn try_send(&self, sample: EncodedSample) -> bool;

    /// Tell the sink how much media time the next samples represent.
    ///
    /// Static-scene throttling changes the encoded frame rate, and the RTP timestamp step must
    /// follow it or the receiver's jitter buffer sees 5 fps frames arriving with 60 fps timestamps.
    /// The default no-op is right for test sinks; [`ChannelSink`] forwards it to the send task.
    fn set_frame_duration(&self, _duration: Duration) {}
}

/// [`FrameSink`] over the capacity-1 channel shared with the transport task.
///
/// `try_send` maps a full channel (network behind) and a closed channel (transport task gone) to
/// `false`; neither blocks the encode thread.
pub struct ChannelSink {
    sender: mpsc::Sender<EncodedSample>,
    /// Set once when the channel is observed closed, so the close is logged once, not per frame.
    closed_logged: AtomicBool,
    /// Media duration of one sample in nanoseconds, shared with the send task.
    ///
    /// Seeded with the configured frame duration and updated by the pipeline when the static-scene
    /// policy changes the encoder's frame rate.
    frame_duration_nanos: Arc<AtomicU64>,
}

impl ChannelSink {
    /// Wrap an existing bounded channel sender with a zero (unknown) frame duration.
    pub fn new(sender: mpsc::Sender<EncodedSample>) -> Self {
        Self::with_frame_duration(sender, Duration::ZERO)
    }

    /// Wrap a sender and seed the media duration one encoded sample represents.
    pub fn with_frame_duration(sender: mpsc::Sender<EncodedSample>, duration: Duration) -> Self {
        Self {
            sender,
            closed_logged: AtomicBool::new(false),
            frame_duration_nanos: Arc::new(AtomicU64::new(
                u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX),
            )),
        }
    }

    /// Create the real capacity-[`SAMPLE_CHANNEL_CAPACITY`] channel and its duration handle.
    ///
    /// The returned handle is shared with the send task; the pipeline updates it when throttling
    /// changes the frame rate so RTP timestamps advance by the real media duration.
    pub fn channel_with_duration(
        duration: Duration,
    ) -> (Self, mpsc::Receiver<EncodedSample>, Arc<AtomicU64>) {
        let (sender, receiver) = mpsc::channel(SAMPLE_CHANNEL_CAPACITY);
        let sink = Self::with_frame_duration(sender, duration);
        let handle = Arc::clone(&sink.frame_duration_nanos);
        (sink, receiver, handle)
    }

    /// Create the real capacity-[`SAMPLE_CHANNEL_CAPACITY`] channel with a zero duration.
    pub fn channel() -> (Self, mpsc::Receiver<EncodedSample>) {
        let (sender, receiver) = mpsc::channel(SAMPLE_CHANNEL_CAPACITY);
        (Self::new(sender), receiver)
    }
}

impl FrameSink for ChannelSink {
    fn try_send(&self, sample: EncodedSample) -> bool {
        match self.sender.try_send(sample) {
            Ok(()) => true,
            // Network behind: drop this sample, keep the stream live.
            Err(mpsc::error::TrySendError::Full(_)) => false,
            Err(mpsc::error::TrySendError::Closed(_)) => {
                if !self.closed_logged.swap(true, Ordering::Relaxed) {
                    warn!("the video send task is gone; dropping encoded samples without blocking");
                }
                false
            }
        }
    }

    fn set_frame_duration(&self, duration: Duration) {
        self.frame_duration_nanos.store(
            u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }
}

/// Why the encode loop stopped.
#[derive(Debug)]
pub enum ExitReason {
    /// [`AgentPipeline::stop`] (or a dropped [`AgentPipeline`]) ended the run.
    Stopped,
    /// The capture source reported that its session is over (`CaptureError::ItemClosed`).
    SourceClosed,
    /// The capture source returned a terminal error; the loop logged it and stopped.
    SourceFailed(CaptureError),
    /// No D3D11-aware H.264 encoder (or GPU converter) exists.
    ///
    /// M2 deliberately has no software-encoder fallback: a software MFT would require a per-frame
    /// GPU→CPU readback (AGENTS.md red line 1), so the pipeline stops and the session is closed
    /// instead of silently degrading or spinning on a per-frame error.
    EncoderUnavailable,
    /// The capture source switched to a new display, but the encoder could not be rebuilt for the
    /// new device/size.
    ///
    /// The controller was already told (by `DisplayList`) that the new display is active, so
    /// continuing to run would stream nothing for a display it believes it is watching. The
    /// session closes with this reason instead; see [`EncodePipeline::on_source_changed`].
    DisplaySwitchFailed,
}

impl ExitReason {
    /// Short label used by the summary log line.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::SourceClosed => "source-closed",
            Self::SourceFailed(_) => "source-failed",
            Self::EncoderUnavailable => "encoder-unavailable",
            Self::DisplaySwitchFailed => "display-switch-failed",
        }
    }
}

/// Everything that can stop the pipeline from starting.
#[derive(Debug, thiserror::Error)]
pub enum PipelineError {
    /// The agent configuration would be rejected by every encoder frame.
    #[error("invalid agent configuration: {0}")]
    InvalidConfig(&'static str),

    /// The capacity-1 send task can only be spawned from inside a tokio runtime.
    #[error("the video send task needs a tokio runtime")]
    NoRuntime,

    /// The dedicated encode thread could not be created.
    #[error("failed to start the encode thread: {0}")]
    ThreadStart(#[from] std::io::Error),
}

/// A completed display switch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplaySwitch {
    /// The selected index in the display enumeration used for this switch.
    pub index: usize,
    /// The display now being captured.
    pub display: Display,
    /// Display count at switch time; sent back to the controller in `DisplayList`.
    pub count: usize,
}

/// Everything that can make [`AgentPipeline::switch_display`] fail.
#[derive(Debug, thiserror::Error)]
pub enum SwitchError {
    /// The pipeline was started with an arbitrary source (tests), so it has no capture target.
    #[error("this pipeline has no capture source to switch")]
    NotSwitchable,

    /// Re-enumerating the displays failed; the current display keeps streaming.
    #[error("enumerating displays failed: {0}")]
    Enumerate(#[source] CaptureError),

    /// The controller asked for a display that does not exist; the request is dropped (never
    /// clamped to another monitor) and the current display keeps streaming.
    #[error("display index {index} is out of range: {count} display(s) found")]
    OutOfRange {
        /// The wire index that was requested.
        index: u8,
        /// Number of displays at handling time.
        count: usize,
    },

    /// The encode thread is gone, so the switch cannot be handled.
    #[error("the encode thread is gone; the display was not switched")]
    PipelineGone,

    /// Starting the new WGC source failed. The old source is still running; the session keeps
    /// streaming the current display.
    #[error("the new display did not start: {0}")]
    Capture(#[source] CaptureError),

    /// The encode thread did not act on the request within [`SWITCH_TIMEOUT`].
    #[error("the display switch did not complete within {timeout:?}")]
    Timeout {
        /// The bounded wait that expired.
        timeout: Duration,
    },
}

/// One display switch request handed to the encode thread.
struct SwitchRequest {
    /// The resolved display to start capturing.
    display: Display,
    /// Reply with the capture result; the old source is replaced only on success.
    reply: oneshot::Sender<Result<(), CaptureError>>,
}

/// A [`FrameSource`] that can swap its [`CaptureSource`] from another thread.
///
/// The swap runs inside [`FrameSource::next_frame`], i.e. on the encode thread: the current source
/// is thread-affine, and the old WGC session must be closed on the thread that owns it. The new
/// source starts **before** the old one is dropped, so a failed start leaves the previous display
/// streaming.
struct SwitchableSource {
    current: CaptureSource,
    requests: std_mpsc::Receiver<SwitchRequest>,
    /// Device of the most recently started source, taken by the pipeline on the next iteration.
    changed: Option<SourceDevice>,
    /// Health counters of the **current** source, shared with the session loop.
    ///
    /// A switch replaces the source (and its counter set); the session must sample the new one or
    /// `capture_arrived`/`published` freeze at the old display's last values for the rest of the
    /// session. The slot is updated on the encode thread, where the swap happens.
    stats: Arc<Mutex<CaptureStatsHandle>>,
}

impl SwitchableSource {
    fn new(
        current: CaptureSource,
        requests: std_mpsc::Receiver<SwitchRequest>,
        stats: Arc<Mutex<CaptureStatsHandle>>,
    ) -> Self {
        Self {
            current,
            requests,
            changed: None,
            stats,
        }
    }

    /// The current source's D3D11 device/context (COM references, cloned).
    fn source_device(&self) -> SourceDevice {
        SourceDevice {
            device: self.current.device().clone(),
            context: self.current.context().clone(),
        }
    }
}

impl FrameSource for SwitchableSource {
    type Frame = Frame;

    fn wait_frame(&mut self, timeout: Duration) {
        // A pending switch request is only handled by `next_frame`; the wait therefore bounds how
        // long a display switch can take to be noticed (the switch timeout is 5 s, far larger).
        self.current.wait_for_frame(timeout);
    }

    fn next_frame(&mut self) -> Result<Option<Frame>, CaptureError> {
        // Handle at most one switch per poll; a queued second request is handled on the next
        // iteration (~1 ms later), which bounds the work done in one call.
        if let Ok(request) = self.requests.try_recv() {
            match CaptureSource::start(&request.display) {
                Ok(source) => {
                    // Publish the new source's health counters before the old source (and its
                    // counter set) is dropped: the session loop keeps sampling through this slot.
                    *self
                        .stats
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = source.stats_handle();
                    let previous = std::mem::replace(&mut self.current, source);
                    // Joining the old capture thread here is what prevents a leaked WGC session.
                    drop(previous);
                    self.changed = Some(self.source_device());
                    let _ = request.reply.send(Ok(()));
                    // The new source may already have a frame, but the encoder is still bound to
                    // the old device. Report "no frame" so the loop applies the change first.
                    return Ok(None);
                }
                Err(error) => {
                    // Keep the old source: the session continues on the current display.
                    let _ = request.reply.send(Err(error));
                }
            }
        }
        self.current.next_frame()
    }

    fn take_source_change(&mut self) -> Option<SourceDevice> {
        self.changed.take()
    }
}

/// Lock-free hand-off for an adaptive bitrate rung from the session loop to the encode thread.
///
/// The session loop is the only place that can await the transport statistics, but the encoder must
/// be reconfigured on the encode thread. [`AgentPipeline::set_adaptive_bitrate`] stores the newest
/// rung here (the most recent request wins) and the encode loop compares it with the rate it last
/// applied; a plain atomic is enough because the value is an absolute target, not an event stream.
#[derive(Debug, Default)]
pub struct AdaptiveBitrate {
    /// Requested bitrate in bits per second; `0` means "no adaptive override".
    requested: AtomicU32,
}

impl AdaptiveBitrate {
    /// A handle with no request yet (the stream stays at the configured bitrate).
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask for `bitrate_bps` from the next encode-loop iteration on.
    pub fn request(&self, bitrate_bps: u32) {
        self.requested.store(bitrate_bps, Ordering::Release);
    }

    /// The requested rung, or `None` when no adaptive step happened.
    pub fn requested(&self) -> Option<u32> {
        match self.requested.load(Ordering::Acquire) {
            0 => None,
            bitrate_bps => Some(bitrate_bps),
        }
    }
}

/// Lock-free hand-off for relay mode from the session loop to the encode thread.
///
/// The session loop owns the 1 Hz `TransportStats` read (the only place that can await it) and
/// calls [`AgentPipeline::set_relay_mode`] on a transition. The encode thread compares the flag
/// with the mode it last applied and reconciles the effective settings through the normal
/// [`FrameEncoder::set_stream_settings`] rebuild path. Only the confirmed `relay == Some(true)`
/// state is stored: unknown samples never enter or exit the mode ([`crate::relay::RelayPolicy`]
/// decides that at the sample site).
#[derive(Debug, Default)]
pub struct RelayMode {
    /// `true` while the session loop has observed a relayed selected candidate pair.
    enabled: AtomicBool,
}

impl RelayMode {
    /// A handle in direct mode (no relay observed yet).
    pub fn new() -> Self {
        Self::default()
    }

    /// Enable or disable the relay quality cap from the next encode-loop iteration on.
    pub fn request(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
    }

    /// Whether the relay cap is currently requested.
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }
}

/// Lock-free hand-off for an on-demand keyframe request from the session loop to the encode thread.
///
/// `ICodecAPI` is thread-affine like every MFT, so the session loop cannot call
/// [`reachly_encode_win::Encoder::force_keyframe`] directly. It bumps a monotonic sequence here and
/// the encode loop compares it with the sequence it last applied; consecutive requests that arrive
/// between two iterations collapse into one force (latest-wins, the same contract as every other
/// over-the-wire control).
#[derive(Debug, Default)]
pub struct KeyframeRequest {
    /// Monotonic request sequence; `0` means no request yet.
    sequence: AtomicU64,
}

impl KeyframeRequest {
    /// A handle with no pending request.
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask the encode thread for a keyframe on its next iteration.
    pub fn request(&self) {
        self.sequence.fetch_add(1, Ordering::AcqRel);
    }

    /// The newest request sequence.
    pub fn requested(&self) -> u64 {
        self.sequence.load(Ordering::Acquire)
    }
}

/// The independent overrides that decide the encoder's stream rate.
///
/// The static-scene policy owns the frame rate (and caps the bitrate); the adaptive policy owns the
/// bitrate rung below the configured ceiling; relay mode caps both as a final upper bound.
/// [`Self::desired`] is the single place where the three are combined, so a display switch, an
/// input event, a signature sample, an adaptive request and a relay transition all converge on the
/// same settings.
struct StreamRateState {
    /// Configured settings: the frame rate to restore and the bitrate ceiling.
    normal: StreamSettings,
    /// Whether the static-scene policy currently asks for the throttled settings.
    throttled: bool,
    /// Current adaptive bitrate rung (starts at the configured bitrate).
    adaptive_bitrate_bps: u32,
    /// Whether the media path is currently relayed (applies the relay ceiling last).
    relay: bool,
    /// Bitrate ceiling applied while [`Self::relay`] is true (`--relay-bitrate`, clamped by
    /// `--max-bitrate`).
    relay_max_bitrate_bps: u32,
    /// The settings most recently handed to the encode stage.
    ///
    /// `None` means the stage was reset externally (a display switch calls
    /// [`FrameEncoder::on_source_changed`]) and the next reconciliation must hand the effective
    /// settings over again, including the RTP sample duration. This is deliberately not
    /// `StreamSettings::default()`: a display switch must force the *configured* frame duration
    /// back to the sink even when the stream was already at the configured rate.
    applied: Option<StreamSettings>,
}

impl StreamRateState {
    #[cfg(test)]
    fn new(normal: StreamSettings) -> Self {
        Self::with_relay_cap(normal, RELAY_MAX_BITRATE_BPS)
    }

    /// A state whose relay ceiling is the session's configured (and already clamped) value.
    fn with_relay_cap(normal: StreamSettings, relay_max_bitrate_bps: u32) -> Self {
        Self {
            normal,
            throttled: false,
            adaptive_bitrate_bps: normal.bitrate_bps,
            relay: false,
            relay_max_bitrate_bps: relay_max_bitrate_bps.max(1),
            applied: Some(normal),
        }
    }

    /// Select a new adaptive rung and report whether that changed the *effective* settings.
    ///
    /// A rung that is already covered by the static-scene bitrate cap changes the policy's target
    /// but not the encoder's settings; it is not an adaptive step the stream actually took, so it
    /// is not counted.
    fn set_adaptive_bitrate(&mut self, requested: u32) -> bool {
        let before = self.desired();
        self.adaptive_bitrate_bps = requested;
        self.desired() != before
    }

    /// Enter or leave relay mode and report whether that changed the *effective* settings.
    ///
    /// A relay transition that leaves the settings identical (for example while the static tier is
    /// already at 5 fps / 500 kbit/s) asks for no encoder rebuild.
    fn set_relay(&mut self, relay: bool) -> bool {
        let before = self.desired();
        self.relay = relay;
        self.desired() != before
    }

    /// The effective settings of all overrides.
    ///
    /// Throttling wins on the frame rate and caps the bitrate; adaptivity selects the bitrate
    /// otherwise; neither can exceed the configured ceiling. The relay cap is applied to the
    /// result **last**, so it is a hard upper bound on both knobs.
    fn desired(&self) -> StreamSettings {
        let combined = if self.throttled {
            StreamSettings {
                fps: THROTTLE_FPS.min(self.normal.fps),
                bitrate_bps: self.adaptive_bitrate_bps.min(THROTTLE_MAX_BITRATE_BPS),
            }
        } else {
            StreamSettings {
                fps: self.normal.fps,
                bitrate_bps: self.adaptive_bitrate_bps.min(self.normal.bitrate_bps),
            }
        };
        let (fps, bitrate_bps) = relay_cap(
            combined.fps,
            combined.bitrate_bps,
            self.relay,
            self.relay_max_bitrate_bps,
        );
        StreamSettings { fps, bitrate_bps }
    }
}

/// Hand the effective settings to the encode stage, but only when they changed.
///
/// This is the only place that calls [`FrameEncoder::set_stream_settings`], so a decision that does
/// not change the effective rate never rebuilds the encoder. The RTP sample duration follows the
/// frame rate, not the bitrate: it is updated only when the fps component changes (5 fps ↔ 60 fps).
fn apply_stream_rates<E: FrameEncoder, K: FrameSink>(
    encoder: &mut E,
    sink: &K,
    rates: &mut StreamRateState,
) {
    let desired = rates.desired();
    let Some(applied) = rates.applied else {
        // The stage was reset by a display switch: hand the effective settings and the sample
        // duration over unconditionally. The sink may still carry the 200 ms step of a throttled
        // display, and nothing else would ever reset it to the configured 60 fps step.
        encoder.set_stream_settings(desired);
        sink.set_frame_duration(Duration::from_nanos(
            1_000_000_000 / u64::from(desired.fps.max(1)),
        ));
        rates.applied = Some(desired);
        return;
    };
    if desired == applied {
        return;
    }
    let fps_changed = desired.fps != applied.fps;
    encoder.set_stream_settings(desired);
    if fps_changed {
        sink.set_frame_duration(Duration::from_nanos(
            1_000_000_000 / u64::from(desired.fps.max(1)),
        ));
    }
    rates.applied = Some(desired);
}

/// Apply a [`Decision`] to the encode stage and its counters.
///
/// The policy only reports transitions, so this is exactly the "rebuild once per mode change"
/// point: [`Decision::Unchanged`] does nothing, `Normal`/`Throttled` update the mode (counting the
/// static throttle transition) and reconcile the effective settings.
fn apply_static_decision<E: FrameEncoder, K: FrameSink>(
    counters: &AgentCounters,
    encoder: &mut E,
    sink: &K,
    rates: &mut StreamRateState,
    decision: Decision,
) {
    if decision.settings().is_none() {
        return;
    }
    match decision {
        Decision::Normal { .. } => {
            rates.throttled = false;
            counters.record_static_throttle_exit();
        }
        Decision::Throttled { .. } => {
            rates.throttled = true;
            counters.record_static_throttle_enter();
        }
        Decision::Unchanged => return,
    }
    apply_stream_rates(encoder, sink, rates);
}

/// Apply one capture-source change to the encode stage, the rate tracker and the sink.
///
/// `notify` is the only device-carrying part: production passes the real
/// [`SourceDevice`] to [`FrameEncoder::on_source_changed`], while the rate-rebinding logic below
/// is independent of D3D11. Keeping the two apart is what makes the whole branch — including the
/// encoder notification and the RTP-duration update — unit-testable without a GPU (the regression
/// for "a 60 fps stream kept the 200 ms step of a throttled display").
///
/// `on_source_changed` resets the stage to the configured settings, so the loop must forget what
/// it last handed over ([`StreamRateState::applied`] = `None`). That forces
/// [`apply_stream_rates`] to push the **normal** sample duration to the sink even though the
/// effective settings are the configured ones and the display switch is not a rate change.
fn apply_source_change<E, K, F>(
    counters: &AgentCounters,
    encoder: &mut E,
    sink: &K,
    rates: &mut StreamRateState,
    policy: &mut StaticScenePolicy,
    notify: F,
) where
    E: FrameEncoder,
    K: FrameSink,
    F: FnOnce(&mut E),
{
    notify(encoder);
    rates.applied = None;
    // A display switch is user activity: the new scene starts at full rate, and a previously
    // throttled stream exits the static mode before the first frame from the new display.
    apply_static_decision(counters, encoder, sink, rates, policy.on_input());
    apply_stream_rates(encoder, sink, rates);
}

/// Body of the encode thread: capture → convert/encode → send, until stopped or the source ends.
///
/// Exported (not only used by [`AgentPipeline`]) so tests and embedders can drive the exact same
/// loop on a thread they own. The loop performs no per-frame logging: one summary line per second
/// plus rate-limited error lines.
///
/// Shutdown is bounded by [`IDLE_PACING`]: `stop` is checked before every poll and the thread only
/// ever parks for that short interval, so a stopped idle pipeline exits immediately.
pub fn run_pipeline<S, E, K>(
    source: &mut S,
    encoder: &mut E,
    sink: &K,
    counters: &AgentCounters,
    stop: &AtomicBool,
) -> ExitReason
where
    S: FrameSource,
    E: FrameEncoder<Frame = S::Frame>,
    K: FrameSink,
{
    run_pipeline_with(source, encoder, sink, counters, stop, &SystemClock)
}

/// [`run_pipeline`] with an injectable clock.
///
/// Production passes [`SystemClock`]. Tests pass a hand-advanced clock and move it from their fake
/// [`FrameSource`], so a synthetic one-second timeline drives the 200 ms throttled-frame spacing
/// without sleeping (AGENTS.md §4: time-dependent logic gets a `Clock`, never `sleep`).
pub fn run_pipeline_with<S, E, K, C>(
    source: &mut S,
    encoder: &mut E,
    sink: &K,
    counters: &AgentCounters,
    stop: &AtomicBool,
    clock: &C,
) -> ExitReason
where
    S: FrameSource,
    E: FrameEncoder<Frame = S::Frame>,
    K: FrameSink,
    C: Clock,
{
    run_pipeline_with_adaptive(source, encoder, sink, counters, stop, clock, None)
}

/// [`run_pipeline_with`] with an adaptive-bitrate request handle.
///
/// The real pipeline always passes `Some`: the session loop publishes rungs through
/// [`AgentPipeline::set_adaptive_bitrate`]. The loop reads the newest request at the top of every
/// iteration, counts whether it is a step down or up, and hands the combined settings to the stage
/// through [`apply_stream_rates`]. A stage that does not report [`FrameEncoder::normal_settings`]
/// has no rate to combine and ignores the handle (the same condition that opts it out of
/// static-scene throttling).
pub fn run_pipeline_with_adaptive<S, E, K, C>(
    source: &mut S,
    encoder: &mut E,
    sink: &K,
    counters: &AgentCounters,
    stop: &AtomicBool,
    clock: &C,
    adaptive: Option<&AdaptiveBitrate>,
) -> ExitReason
where
    S: FrameSource,
    E: FrameEncoder<Frame = S::Frame>,
    K: FrameSink,
    C: Clock,
{
    run_pipeline_with_overrides(
        source,
        encoder,
        sink,
        counters,
        stop,
        clock,
        RateOverrides {
            adaptive,
            relay: None,
            relay_bitrate_bps: RELAY_MAX_BITRATE_BPS,
            keyframe: None,
        },
    )
}

/// The lock-free rate handles the session loop publishes to the encode thread.
///
/// Grouped so the encode loop keeps a readable argument list; both are absolute targets, not event
/// streams, which is why one atomic each is enough.
#[derive(Clone, Copy, Debug, Default)]
struct RateOverrides<'a> {
    /// Newest adaptive bitrate rung, or `None` when the stage is not adapted.
    adaptive: Option<&'a AdaptiveBitrate>,
    /// Relay-mode flag, or `None` when the stage is not relay-aware.
    relay: Option<&'a RelayMode>,
    /// Bitrate ceiling the relay flag applies (already clamped by the hard ceiling).
    relay_bitrate_bps: u32,
    /// On-demand keyframe requests from the session loop.
    keyframe: Option<&'a KeyframeRequest>,
}

/// [`run_pipeline_with_adaptive`] with the relay-mode handle as well.
///
/// The real agent passes both: the session loop feeds [`crate::relay::RelayPolicy`] at 1 Hz and
/// calls [`AgentPipeline::set_relay_mode`] on a transition, while the adaptive rung arrives through
/// [`AdaptiveBitrate`]. The relay cap is combined into the same [`StreamRateState`], applied last,
/// and re-driven through the normal [`FrameEncoder::set_stream_settings`] rebuild path.
fn run_pipeline_with_overrides<S, E, K, C>(
    source: &mut S,
    encoder: &mut E,
    sink: &K,
    counters: &AgentCounters,
    stop: &AtomicBool,
    clock: &C,
    overrides: RateOverrides<'_>,
) -> ExitReason
where
    S: FrameSource,
    E: FrameEncoder<Frame = S::Frame>,
    K: FrameSink,
    C: Clock,
{
    let RateOverrides {
        adaptive,
        relay,
        relay_bitrate_bps,
        keyframe,
    } = overrides;
    let started = Instant::now();
    let mut last_summary = started;
    let mut captured_at_summary = 0u64;
    let mut last_status = encoder.status();
    counters.update_status(last_status);
    // Rebuild failures after a display switch are terminal; watch the stage's counter.
    let mut last_switch_failures = encoder.switch_failures();
    // Encode failures counted since the last warn line; a broken encoder fails every frame, so
    // the line itself is rate limited.
    let mut encode_errors_since_log = 0u64;
    let mut last_error_log: Option<Instant> = None;
    // On-demand keyframe requests: newest sequence applied, and the failure log throttle.
    let mut applied_keyframe_request = 0u64;
    let mut last_keyframe_error_log: Option<Instant> = None;

    // Static-scene throttling (spec §5). The policy exists only for stages that opt in through
    // `normal_settings`, and it is seeded with the negotiated values so a restore returns exactly
    // what the CLI/session configured.
    let normal_settings = encoder.normal_settings();
    let mut policy =
        normal_settings.map(|settings| StaticScenePolicy::new(settings.fps, settings.bitrate_bps));
    // The adaptive rung and the static throttle are combined by `StreamRateState`; it has the same
    // opt-in condition (`normal_settings`) because both overrides rewrite the encoder settings.
    let mut rates = normal_settings
        .map(|settings| StreamRateState::with_relay_cap(settings, relay_bitrate_bps));
    // The configured rate is the "no pacing" baseline: only an override that lowers the effective
    // frame rate (static 5 fps or the relay 30 fps cap) skips captured frames.
    let configured_fps = normal_settings.map_or(0, |settings| settings.fps);
    let mut frames_since_sample = 0u32;
    let mut last_input_activity = counters.input_activity();
    let mut last_encoded_at: Option<Instant> = None;
    // Set once if the GPU signature readback fails: static detection is an optimisation and must
    // not cost a failing MFT/readback attempt every few frames for the rest of the session.
    let mut signature_sampling = policy.is_some();

    loop {
        if stop.load(Ordering::Acquire) {
            let stats = log_summary(counters, started.elapsed(), 0, ExitReason::Stopped.as_str());
            debug!(
                encode_p50_ms = f64::from(stats.encode_p50_ms),
                "agent encode thread stopping"
            );
            return ExitReason::Stopped;
        }

        // Adaptive bitrate: the session loop publishes the newest rung; applying it here keeps the
        // encoder rebuild on the encode thread and through the normal `set_stream_settings` path.
        // Only a rung that changes the effective settings is counted as a step: a request already
        // covered by the static-scene cap changes the policy target, not the stream.
        if let (Some(rates), Some(handle)) = (rates.as_mut(), adaptive)
            && let Some(requested) = handle.requested()
            && requested != rates.adaptive_bitrate_bps
        {
            let previous = rates.adaptive_bitrate_bps;
            if rates.set_adaptive_bitrate(requested) {
                if requested < previous {
                    counters.record_adaptive_step_down();
                } else {
                    counters.record_adaptive_step_up();
                }
            }
            apply_stream_rates(encoder, sink, rates);
        }

        // Relay mode: the session loop publishes a confirmed relayed candidate pair; reconciling
        // it here keeps the encoder rebuild on the encode thread. The cap is applied inside
        // `StreamRateState::desired` last, and a transition already covered by a lower static tier
        // changes nothing and rebuilds nothing.
        if let (Some(rates), Some(handle)) = (rates.as_mut(), relay) {
            let enabled = handle.enabled();
            if enabled != rates.relay {
                rates.set_relay(enabled);
                apply_stream_rates(encoder, sink, rates);
            }
        }

        // A display switch already happened in `next_frame`; rebind the encode stage to the new
        // capture device before the first frame from it is encoded. The switch was user-initiated
        // and changes the content, so restore the configured rate immediately — and re-apply an
        // active adaptive rung, because the stage was reset to the configured bitrate. The sink's
        // RTP sample duration is rebound too: `on_source_changed` resets the stage, not the sink,
        // so a 60 fps stream must not keep the 200 ms step of a throttled display.
        if let Some(source) = source.take_source_change() {
            match (rates.as_mut(), policy.as_mut()) {
                (Some(rates), Some(policy)) => {
                    apply_source_change(counters, encoder, sink, rates, policy, |encoder| {
                        encoder.on_source_changed(source)
                    })
                }
                // Only one of the two can be `Some` in practice (both are created from
                // `normal_settings`), but a stage that opts out still needs its source rebind.
                _ => encoder.on_source_changed(source),
            }
        }

        // On-demand keyframe: the session loop cannot touch the MFT, so it only bumps the request
        // sequence. Applying it here (after a possible source rebind) keeps every encoder call on
        // the encode thread. A failure is counted and logged at most once per second, never fatal:
        // the receiver retries on the next lost frame and the GOP still bounds corruption.
        if let Some(handle) = keyframe {
            let requested = handle.requested();
            if requested > applied_keyframe_request {
                applied_keyframe_request = requested;
                match encoder.force_keyframe() {
                    Ok(()) => counters.record_keyframe_forced(),
                    Err(err) => {
                        counters.record_keyframe_failure();
                        let now = Instant::now();
                        let due = last_keyframe_error_log
                            .is_none_or(|last| now.duration_since(last) >= ERROR_LOG_INTERVAL);
                        if due {
                            warn!(
                                error = %err,
                                failures = counters.snapshot().keyframe_failures,
                                "forcing an encoder keyframe failed; continuing with the current encoder"
                            );
                            last_keyframe_error_log = Some(now);
                        }
                    }
                }
            }
        }

        // Input is observed through the shared counters: the input bridge already records every
        // applied event (and every rate-limited one) there. Checking before the frame poll means an
        // input restores the full rate on the next iteration, before the 200 ms throttle tick.
        let input_activity = counters.input_activity();
        if input_activity != last_input_activity {
            last_input_activity = input_activity;
            if let Some(policy) = policy.as_mut() {
                let decision = policy.on_input();
                if let Some(rates) = rates.as_mut() {
                    apply_static_decision(counters, encoder, sink, rates, decision);
                }
            }
        }

        match source.next_frame() {
            Ok(Some(frame)) => {
                counters.record_frame_captured();

                // Sample the 16×16 signature at a bounded rate: the Map is control-path work and
                // must not run on all 60 frames (or on every captured frame while throttled).
                if signature_sampling {
                    frames_since_sample = frames_since_sample.saturating_add(1);
                    if frames_since_sample >= SIGNATURE_SAMPLE_EVERY {
                        frames_since_sample = 0;
                        if let Some(policy) = policy.as_mut() {
                            match encoder.frame_signature(&frame) {
                                Ok(Some(hash)) => {
                                    let decision = policy.on_sample(hash);
                                    if let Some(rates) = rates.as_mut() {
                                        apply_static_decision(
                                            counters, encoder, sink, rates, decision,
                                        );
                                    }
                                }
                                Ok(None) => {}
                                Err(err) => {
                                    signature_sampling = false;
                                    let decision = policy.on_input();
                                    if let Some(rates) = rates.as_mut() {
                                        apply_static_decision(
                                            counters, encoder, sink, rates, decision,
                                        );
                                    }
                                    warn!(
                                        error = %err,
                                        "static-scene signature sampling failed; keeping the \
                                         configured frame rate for this session"
                                    );
                                }
                            }
                        }
                    }
                }

                // The encoded frame rate follows the effective settings (static tier or relay cap);
                // otherwise a 60 fps capture would keep feeding a stream whose SPS and RTP step
                // claim a lower rate. Frames are still captured and signature-sampled.
                let effective_fps = rates
                    .as_ref()
                    .map_or(configured_fps, |rates| rates.desired().fps);
                let now = clock.now();
                let due = last_encoded_at.is_none_or(|last| {
                    now.duration_since(last) >= encoded_frame_interval(effective_fps)
                });
                if effective_fps < configured_fps && !due {
                    // Captured and sampled but deliberately not encoded: the static 5 fps tier or
                    // the relay 30 fps cap. The next signature sample still notices a change.
                } else {
                    last_encoded_at = Some(now);
                    let encode_started = Instant::now();
                    let encoded = encoder.encode(&frame);
                    let encode_ms = (encode_started.elapsed().as_secs_f64() * 1_000.0) as f32;
                    if encoder.switch_failures() > last_switch_failures {
                        // The controller was told the new display is active; a rebuild failure means
                        // there is no stream for it, so end the session instead of sending nothing.
                        last_switch_failures = encoder.switch_failures();
                        counters.record_display_switch_failure();
                        let reason = ExitReason::DisplaySwitchFailed;
                        warn!(
                            failures = last_switch_failures,
                            "the encoder could not be rebuilt for the switched display; ending the session"
                        );
                        log_summary(counters, started.elapsed(), 0, reason.as_str());
                        return reason;
                    }
                    match encoded {
                        Ok(samples) => {
                            counters.record_frame_encoded(encode_ms);
                            for sample in samples {
                                if sink.try_send(sample) {
                                    counters.record_sample_sent();
                                } else {
                                    counters.record_sample_dropped();
                                }
                            }
                        }
                        Err(err) => {
                            counters.record_encode_error();
                            // Missing hardware is not a transient per-frame error: every retry would
                            // fail identically and the controller would just time out. Stop now, let
                            // the bin close the session, and log the one clear fatal line.
                            if matches!(
                                &err,
                                EncodeError::NoGpuEncoder { .. } | EncodeError::NoGpuConverter
                            ) {
                                error!(
                                    error = %err,
                                    "no hardware H.264 encoder/converter is available; stopping the \
                                     agent pipeline (M2 has no software fallback)"
                                );
                                let reason = ExitReason::EncoderUnavailable;
                                log_summary(counters, started.elapsed(), 0, reason.as_str());
                                return reason;
                            }
                            encode_errors_since_log = encode_errors_since_log.saturating_add(1);
                            let now = Instant::now();
                            let due = last_error_log
                                .is_none_or(|last| now.duration_since(last) >= ERROR_LOG_INTERVAL);
                            if due {
                                let total = counters.snapshot().encode_errors;
                                warn!(
                                    errors = encode_errors_since_log,
                                    total,
                                    error = %err,
                                    "encoding a captured frame failed; dropping it and continuing"
                                );
                                encode_errors_since_log = 0;
                                last_error_log = Some(now);
                            }
                        }
                    }
                }
            }
            Ok(None) => {
                // No new frame (WGC is change driven). Wait on the capture channel instead of
                // polling: the callback notifies immediately on every frame, so the old 1 ms park
                // (really ~15.6 ms of timer granularity) no longer taxes each frame.
                source.wait_frame(IDLE_PACING);
            }
            Err(CaptureError::ItemClosed) => {
                log_summary(
                    counters,
                    started.elapsed(),
                    0,
                    ExitReason::SourceClosed.as_str(),
                );
                return ExitReason::SourceClosed;
            }
            Err(err) => {
                error!(error = %err, "capture failed; stopping the agent pipeline");
                let reason = ExitReason::SourceFailed(err);
                log_summary(counters, started.elapsed(), 0, reason.as_str());
                return reason;
            }
        }

        // Capabilities only change when the stage (re)builds the encoder, i.e. rarely.
        let status = encoder.status();
        if status != last_status {
            counters.update_status(status);
            last_status = status;
        }

        let now = Instant::now();
        if now.duration_since(last_summary) >= SUMMARY_INTERVAL {
            let stats = counters.snapshot();
            let captured_in_interval = stats.frames_captured.saturating_sub(captured_at_summary);
            log_summary(
                counters,
                now.duration_since(last_summary),
                captured_in_interval,
                "tick",
            );
            captured_at_summary = stats.frames_captured;
            last_summary = now;
        }
    }
}

/// Emit one statistic line (per second during the run, once when it stops) and return the snapshot.
fn log_summary(
    counters: &AgentCounters,
    interval: Duration,
    captured_in_interval: u64,
    event: &'static str,
) -> AgentStats {
    let stats = counters.snapshot();
    let seconds = interval.as_secs_f64().max(f64::EPSILON);
    info!(
        event,
        seconds,
        fps = captured_in_interval as f64 / seconds,
        captured = stats.frames_captured,
        encoded = stats.frames_encoded,
        sent = stats.samples_sent,
        dropped = stats.samples_dropped,
        encode_errors = stats.encode_errors,
        send_errors = stats.send_errors,
        rebuilds = stats.encode_rebuilds,
        display_switches = stats.display_switches,
        display_switch_coalesced = stats.display_switch_coalesced,
        display_switch_resends = stats.display_switch_resends,
        display_switch_failures = stats.display_switch_failures,
        clipboard_sent = stats.clipboard_sent,
        clipboard_received = stats.clipboard_received,
        clipboard_dropped = stats.clipboard_dropped,
        control_ignored = stats.control_records_ignored,
        control_dropped = stats.control_records_dropped,
        static_mode = stats.static_mode.as_str(),
        static_throttle_enters = stats.static_throttle_enters,
        static_throttle_exits = stats.static_throttle_exits,
        adaptive_steps_down = stats.adaptive_steps_down,
        adaptive_steps_up = stats.adaptive_steps_up,
        encode_p50_ms = f64::from(stats.encode_p50_ms),
        encode_p95_ms = f64::from(stats.encode_p95_ms),
        backend = stats.backend.map_or("none", EncoderBackend::as_str),
        "agent pipeline summary"
    );
    stats
}

/// The real encode stage: BGRA capture texture → NV12 → H.264, all on one D3D11 device.
///
/// # Thread affinity
///
/// Create this **inside the encode thread** (via the factory passed to [`AgentPipeline::start`]):
/// the converter and encoder MFTs are created lazily on the first frame and must be dropped on the
/// same thread. Only the D3D11 device/context references are agile and may be created elsewhere.
///
/// # Device requirement
///
/// `device` and `context` must be the **same** D3D11 device the capture frames were copied on:
/// capture textures are not shared across devices, so a converter/encoder bound to another device
/// would fail (and, because `DeviceManager` binds the MFTs to this device, there is no fallback).
pub struct EncodePipeline {
    /// Encoder settings; the frame size comes from each captured frame.
    config: AgentConfig,
    /// Frame rate the next encoder build uses. Starts at `config.fps`; the static-scene policy may
    /// lower it to 5 fps and later restore it.
    fps: u32,
    /// Bitrate the next encoder build uses (same lifecycle as [`Self::fps`]).
    bitrate_bps: u32,
    /// Active converter/encoder/NV12 target; `None` until the first frame.
    state: Option<EncodeState>,
    /// DXGI device manager shared by the converter and the encoder; created on first build and
    /// reused across resolution rebuilds (reset token / device binding stay valid).
    manager: Option<DeviceManager>,
    /// Reusable 16×16 signature reader (control-path readback for static-scene detection).
    ///
    /// Kept outside [`EncodeState`] so an fps/bitrate rebuild does not re-create it; it is only
    /// rebuilt when the capture size or device changes.
    signature: Option<FrameSignatureReader>,
    /// Capabilities/rebuild count reported to the pipeline counters.
    status: StageStatus,
    /// Whether this stage already initialised COM (MTA) on its thread.
    com_initialized: bool,
    /// Capture size whose (re)build failed. Retried only when the size changes again: a persistent
    /// failure (unsupported resolution, no encoder MFT) must not re-enumerate MFTs every frame.
    failed_size: Option<(u32, u32)>,
    /// The capture device changed (display switch); the next build is a rebuild to log/count.
    pending_rebuild: bool,
    /// A display switch is waiting for the first successful build on the new capture device.
    ///
    /// If that build fails, the switch has effectively failed after the controller was told the
    /// new display is active; [`Self::switch_rebuild_failures`] records it and the pipeline ends.
    awaiting_switch_rebuild: bool,
    /// Encoder rebuild failures after a display switch (read by [`run_pipeline`] as terminal).
    switch_rebuild_failures: u64,
    // The device and immediate context must outlive the MFTs and the manager: fields drop in
    // declaration order, so keep them last.
    device: ID3D11Device,
    context: ID3D11DeviceContext,
}

/// One configured converter/encoder pair for a fixed capture size.
struct EncodeState {
    converter: ColorConverter,
    encoder: Encoder,
    /// NV12 render target: the converter's output and the encoder's input.
    nv12: ID3D11Texture2D,
    width: u32,
    height: u32,
    /// Frame rate/bitrate this encoder was actually built with.
    fps: u32,
    bitrate_bps: u32,
}

impl EncodePipeline {
    /// Create the stage on `device`/`context` (the capture device — see [`EncodePipeline`]).
    ///
    /// No COM object is created here, so this is cheap and safe to call from any thread; the MFTs
    /// are created on the first [`FrameEncoder::encode`] call, i.e. on the encode thread.
    pub fn new(device: ID3D11Device, context: ID3D11DeviceContext, config: AgentConfig) -> Self {
        Self {
            config,
            fps: config.fps,
            bitrate_bps: config.bitrate_bps,
            state: None,
            manager: None,
            signature: None,
            status: StageStatus::default(),
            com_initialized: false,
            failed_size: None,
            pending_rebuild: false,
            awaiting_switch_rebuild: false,
            switch_rebuild_failures: 0,
            device,
            context,
        }
    }

    /// Keyframe interval that keeps roughly the configured two-second GOP at `fps`.
    ///
    /// `AgentConfig::gop_frames` is derived from the configured rate; a throttled 5 fps stream must
    /// not inherit a 120-frame (24 s) GOP or a controller joining a static desktop would wait for a
    /// keyframe far too long. Scaling keeps the GOP duration constant across rebuilds.
    fn gop_for(&self, fps: u32) -> u32 {
        let configured_fps = u64::from(self.config.fps.max(1));
        let scaled = u64::from(self.config.gop_frames) * u64::from(fps) / configured_fps;
        u32::try_from(scaled.max(1)).unwrap_or(u32::MAX)
    }

    /// (Re)create the converter/encoder/NV12 target for `width` × `height`.
    ///
    /// Runs on the encode thread: it initialises COM (MTA) before activating any MFT. The device
    /// manager is created once and reused, exactly like the M1 capture benchmark.
    fn build(&mut self, width: u32, height: u32) -> Result<(), EncodeError> {
        // MFT activation goes through COM; the encode thread is a dedicated MTA thread. COM stays
        // initialised for the process lifetime, so initialise it once per stage, not per rebuild.
        if !self.com_initialized {
            windows::core::init_mta().map_err(|err| EncodeError::MediaFoundation {
                context: "CoIncrementMTAUsage (agent encode thread)",
                hr: err.code().0,
            })?;
            self.com_initialized = true;
        }

        let manager = match self.manager.as_ref() {
            Some(manager) => manager.clone(),
            None => {
                let manager = DeviceManager::new(&self.device)?;
                self.manager = Some(manager.clone());
                manager
            }
        };

        let mut encoder_config = self.config.encoder_config(width, height);
        encoder_config.fps = self.fps;
        encoder_config.bitrate_bps = self.bitrate_bps;
        encoder_config.gop_frames = self.gop_for(self.fps);
        let converter = ColorConverter::with_device_manager(
            &manager,
            &self.device,
            &self.context,
            width,
            height,
            width,
            height,
        )?;
        let (encoder, capabilities) =
            Encoder::with_device_manager(encoder_config, &manager, &self.device, &self.context)?;
        let nv12 = create_nv12_texture(&self.device, width, height)?;

        let rebuild = self.state.is_some() || self.pending_rebuild;
        if rebuild {
            self.status.rebuilds = self.status.rebuilds.saturating_add(1);
            info!(
                width,
                height,
                fps = self.fps,
                bitrate_bps = self.bitrate_bps,
                rebuilds = self.status.rebuilds,
                encoder = encoder.name(),
                "agent encoder recreated for a new capture resolution, display or stream rate"
            );
        } else {
            info!(
                width,
                height,
                encoder = encoder.name(),
                backend = capabilities.chosen.as_str(),
                hardware_available = capabilities.hardware_available,
                fps = self.fps,
                bitrate_bps = self.bitrate_bps,
                gop_frames = self.gop_for(self.fps),
                "agent encoder ready"
            );
            // "Log it once at startup": capabilities are known only after the first build.
            if capabilities.chosen != EncoderBackend::Hardware || !capabilities.hardware_available {
                warn!(
                    backend = capabilities.chosen.as_str(),
                    hardware_available = capabilities.hardware_available,
                    "agent encoder is running degraded: no hardware H.264 encoder is in use"
                );
            }
            if !encoder.unsupported_settings().is_empty() {
                warn!(
                    rejected = ?encoder.unsupported_settings(),
                    "agent encoder rejected optional settings (kept running)"
                );
            }
        }
        self.status.backend = Some(capabilities.chosen);
        self.status.hardware_available = Some(capabilities.hardware_available);
        self.status.bitrate_bps = self.bitrate_bps;

        self.state = Some(EncodeState {
            converter,
            encoder,
            nv12,
            width,
            height,
            fps: self.fps,
            bitrate_bps: self.bitrate_bps,
        });
        self.pending_rebuild = false;
        Ok(())
    }
}

impl FrameEncoder for EncodePipeline {
    type Frame = Frame;

    fn encode(&mut self, frame: &Frame) -> Result<Vec<EncodedSample>, EncodeError> {
        let size_changed = match self.state.as_ref() {
            Some(state) => state.width != frame.width || state.height != frame.height,
            None => true,
        };
        // A static-scene decision asks for new fps/bitrate; the rebuild itself is lazy and uses the
        // exact same path as a resolution change, so converter/encoder/NV12 stay consistent.
        let settings_changed = self
            .state
            .as_ref()
            .is_some_and(|state| state.fps != self.fps || state.bitrate_bps != self.bitrate_bps);
        if size_changed || settings_changed {
            if self.failed_size == Some((frame.width, frame.height)) {
                // Retrying a known-bad size would re-enumerate MFTs on every frame.
                return Err(EncodeError::InvalidState(
                    "the encoder could not be created for this capture size; waiting for a size change",
                ));
            }
            match self.build(frame.width, frame.height) {
                Ok(()) => {
                    self.awaiting_switch_rebuild = false;
                    self.failed_size = None;
                }
                Err(err) if !size_changed => {
                    // Only the stream settings changed; the running encoder is still valid, and a
                    // static-scene optimisation must never stop the stream. Revert to its settings
                    // so the next frame does not retry the rebuild, and keep encoding.
                    if let Some(state) = self.state.as_ref() {
                        self.fps = state.fps;
                        self.bitrate_bps = state.bitrate_bps;
                    }
                    warn!(
                        error = %err,
                        "rebuilding the encoder for a stream-rate change failed; keeping the current settings"
                    );
                }
                Err(err) => {
                    self.failed_size = Some((frame.width, frame.height));
                    if self.awaiting_switch_rebuild {
                        // The switch already told the controller the new display is active; a failed
                        // rebuild is terminal, not a transient per-frame error.
                        self.awaiting_switch_rebuild = false;
                        self.switch_rebuild_failures =
                            self.switch_rebuild_failures.saturating_add(1);
                    }
                    return Err(err);
                }
            }
        }
        let state = self.state.as_mut().ok_or(EncodeError::InvalidState(
            "the encode pipeline has no encoder after a successful build",
        ))?;
        // GPU path only: BGRA texture -> NV12 texture -> encoder input texture. The converter
        // flushes the context so the capture CopyResource submitted on this same thread runs first.
        state.converter.convert(&frame.texture, &state.nv12)?;
        state.encoder.push_frame(&state.nv12, frame.qpc_ticks)?;
        state.encoder.drain()
    }

    fn force_keyframe(&mut self) -> Result<(), EncodeError> {
        // The MFT is created lazily on the first frame; before that there is nothing to force.
        // The session counts the typed error and the controller retries on the next loss.
        let state = self.state.as_mut().ok_or(EncodeError::InvalidState(
            "the encode pipeline has no encoder to force a keyframe yet",
        ))?;
        state.encoder.force_keyframe()
    }

    fn normal_settings(&self) -> Option<StreamSettings> {
        Some(StreamSettings {
            fps: self.config.fps,
            bitrate_bps: self.config.bitrate_bps,
        })
    }

    fn frame_signature(&mut self, frame: &Frame) -> Result<Option<u64>, EncodeError> {
        // The stage builds lazily on the first encoded frame; before that there is nothing to
        // sample and the pipeline simply starts its sampling window one frame later.
        if self.state.is_none() {
            return Ok(None);
        }
        let reusable = self
            .signature
            .as_ref()
            .is_some_and(|reader| reader.source_size() == (frame.width, frame.height));
        if !reusable {
            let manager = self.manager.as_ref().ok_or(EncodeError::InvalidState(
                "the encode pipeline has no device manager for signature sampling",
            ))?;
            self.signature = Some(FrameSignatureReader::new(
                &self.device,
                &self.context,
                manager,
                frame.width,
                frame.height,
            )?);
        }
        let reader = self.signature.as_mut().ok_or(EncodeError::InvalidState(
            "the static-scene signature reader was not created",
        ))?;
        reader.signature(&frame.texture).map(Some)
    }

    fn set_stream_settings(&mut self, settings: StreamSettings) {
        // Store the request only: the rebuild happens on the next `encode`, exactly like a
        // resolution change, so the encoder MFT is never briefly absent from the frame path.
        self.fps = settings.fps.max(1);
        self.bitrate_bps = settings.bitrate_bps.max(1);
    }

    fn status(&self) -> StageStatus {
        self.status
    }

    fn on_source_changed(&mut self, source: SourceDevice) {
        // Running on the encode thread: drop the converter, encoder and NV12 target bound to the
        // old capture device *here*, then bind the stage to the new one. The next frame triggers
        // a fresh build (converter/encoder/NV12/device manager) for the new display. The signature
        // reader belongs to the old device/size as well, and the new scene starts at full rate.
        self.state = None;
        self.manager = None;
        self.signature = None;
        self.failed_size = None;
        self.fps = self.config.fps;
        self.bitrate_bps = self.config.bitrate_bps;
        self.device = source.device;
        self.context = source.context;
        self.pending_rebuild = true;
        self.awaiting_switch_rebuild = true;
    }

    fn switch_failures(&self) -> u64 {
        self.switch_rebuild_failures
    }
}

/// A running capture → encode → send pipeline.
///
/// Owns the dedicated encode thread and, for the real wiring, the tokio send task. Statistics are
/// readable at any time through [`AgentPipeline::stats`] / [`AgentPipeline::counters`], even while
/// the pipeline runs. Dropping the pipeline stops it.
pub struct AgentPipeline {
    counters: Arc<AgentCounters>,
    stop: Arc<AtomicBool>,
    encode_thread: Option<JoinHandle<ExitReason>>,
    /// Tokio task forwarding capacity-1 samples to the transport (`None` for the generic
    /// [`AgentPipeline::start`] used by tests).
    send_task: Option<tokio::task::JoinHandle<()>>,
    /// Switch requests to the encode thread; `None` when the pipeline has no capture source.
    switch: Option<std_mpsc::Sender<SwitchRequest>>,
    /// Newest adaptive bitrate rung for the encode thread (see [`AdaptiveBitrate`]).
    adaptive: Arc<AdaptiveBitrate>,
    /// Relay-mode flag for the encode thread (see [`RelayMode`]).
    relay: Arc<RelayMode>,
    /// On-demand keyframe requests for the encode thread (see [`KeyframeRequest`]).
    keyframe: Arc<KeyframeRequest>,
    /// Health counters of the current capture source; updated on every display switch so the
    /// session keeps sampling the new source instead of freezing on the old one.
    capture_stats: Option<Arc<Mutex<CaptureStatsHandle>>>,
    exit: Option<ExitReason>,
}

impl AgentPipeline {
    /// Start the encode thread with an arbitrary source, encode-stage factory and sink.
    ///
    /// `make_encoder` is called **on the encode thread**: Media Foundation transforms are
    /// thread-affine and must be created where they are used, so the stage cannot be built by the
    /// caller and moved in. For the real pipeline use [`AgentPipeline::start_capture`].
    pub fn start<S, F, E, K>(source: S, make_encoder: F, sink: K) -> Result<Self, PipelineError>
    where
        S: FrameSource + Send + 'static,
        F: FnOnce() -> E + Send + 'static,
        E: FrameEncoder<Frame = S::Frame>,
        K: FrameSink + 'static,
    {
        Self::start_with(
            source,
            make_encoder,
            sink,
            Arc::new(AgentCounters::new()),
            Arc::new(AtomicBool::new(false)),
            RELAY_MAX_BITRATE_BPS,
        )
    }

    /// Start the real pipeline: capture source + encode stage on the capture device + transport.
    ///
    /// Builds the capacity-1 channel, spawns the tokio task that awaits
    /// [`VideoSender::send_access_unit`] and starts the encode thread. Must be called from inside
    /// a tokio runtime (the send task needs one); returns [`PipelineError::NoRuntime`] otherwise.
    ///
    /// `device` and `context` must come from the **capture** D3D11 device (the one the frames were
    /// copied on): see [`EncodePipeline`] for why. Synchronous setup work stays off the tokio
    /// workers — only the send task is async.
    pub fn start_capture(
        source: CaptureSource,
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        config: AgentConfig,
        transport: VideoSender,
    ) -> Result<Self, PipelineError> {
        config.validate()?;
        let runtime =
            tokio::runtime::Handle::try_current().map_err(|_| PipelineError::NoRuntime)?;
        let (sink, samples, frame_duration) =
            ChannelSink::channel_with_duration(config.frame_duration());
        let counters = Arc::new(AgentCounters::new());
        let stop = Arc::new(AtomicBool::new(false));
        let (switch, requests) = std_mpsc::channel();
        let capture_stats = Arc::new(Mutex::new(source.stats_handle()));
        let relay_bitrate_bps = config.relay_bitrate_bps;
        let send_task = runtime.spawn(send_loop(
            samples,
            transport,
            Arc::clone(&counters),
            frame_duration,
        ));
        match Self::start_with(
            SwitchableSource::new(source, requests, Arc::clone(&capture_stats)),
            move || EncodePipeline::new(device, context, config),
            sink,
            counters,
            stop,
            relay_bitrate_bps,
        ) {
            Ok(mut pipeline) => {
                pipeline.send_task = Some(send_task);
                pipeline.switch = Some(switch);
                pipeline.capture_stats = Some(capture_stats);
                Ok(pipeline)
            }
            Err(err) => {
                send_task.abort();
                Err(err)
            }
        }
    }

    /// Shared counters, readable from another task while the pipeline runs.
    pub fn counters(&self) -> Arc<AgentCounters> {
        Arc::clone(&self.counters)
    }

    /// Health counters of the capture source that is active **right now**.
    ///
    /// `None` for the generic [`AgentPipeline::start`] (no real capture source). The handle is
    /// replaced on every display switch by the encode thread, so a session that samples it each
    /// tick keeps reporting the new display's counters instead of the initial source's frozen
    /// values.
    pub fn capture_stats(&self) -> Option<CaptureStatsHandle> {
        self.capture_stats.as_ref().map(|stats| {
            stats
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        })
    }

    /// A snapshot of the counters and encode-latency percentiles.
    pub fn stats(&self) -> AgentStats {
        self.counters.snapshot()
    }

    /// Ask the encode thread to switch to an adaptive bitrate rung.
    ///
    /// This is how the session loop applies a [`crate::adaptive::Action`]: a lock-free store that
    /// the encode thread picks up on its next iteration, where it goes through the normal
    /// [`FrameEncoder::set_stream_settings`] rebuild path. The newest request wins; a request equal
    /// to the rung already applied changes nothing.
    pub fn set_adaptive_bitrate(&self, bitrate_bps: u32) {
        self.adaptive.request(bitrate_bps);
    }

    /// Enable or disable the relay-mode quality cap.
    ///
    /// This is how the session loop applies a [`crate::relay::RelayTransition`]: a lock-free flag
    /// the encode thread picks up on its next iteration, where the cap is combined with the static
    /// and adaptive settings (last, as an upper bound) and pushed through the normal
    /// [`FrameEncoder::set_stream_settings`] rebuild path.
    pub fn set_relay_mode(&self, enabled: bool) {
        self.relay.request(enabled);
    }

    /// Ask the encode thread to force the next frame to be an IDR.
    ///
    /// The controller sends `RequestKeyframe` after it loses an access unit (see the controller's
    /// receive pump), which bounds the corruption to roughly one RTT instead of waiting for the
    /// GOP. The request is a monotonic sequence: a burst collapses to one force, and the encode
    /// loop counts success/failure in [`AgentStats::keyframe_requests`],
    /// [`AgentStats::keyframes_forced`] and [`AgentStats::keyframe_failures`].
    pub fn request_keyframe(&self) {
        self.counters.record_keyframe_request();
        self.keyframe.request();
    }

    /// Switch the capture source to display `index`.
    ///
    /// Re-enumerates the displays at call time (so a monitor attached mid-session is selectable),
    /// validates the wire index, then asks the encode thread to start the new
    /// [`CaptureSource`] and drop the old one. The converter/encoder pair is rebuilt for the new
    /// source's device and size before its first frame is encoded (a new H.264 encoder starts with
    /// an IDR, so the controller gets a keyframe naturally).
    ///
    /// # Failure policy
    ///
    /// - Out of range: [`SwitchError::OutOfRange`]; the request is dropped (counted by the caller)
    ///   and the current display keeps streaming.
    /// - The new source fails to start: [`SwitchError::Capture`]. The new source is started
    ///   **before** the old one is dropped, so the session keeps streaming the current display.
    /// - A dead encode thread: [`SwitchError::PipelineGone`]; the session observes
    ///   `is_running() == false` on its next tick and ends normally instead of faking a stream.
    ///   [`SwitchError::Timeout`] means the outcome is unknown: the encode thread may still finish
    ///   the swap later, leaving the recorded active display (and the controller's `DisplayList`)
    ///   stale until the next request. The five-second bound keeps that path exceptional.
    ///
    /// A successful switch is counted in [`AgentStats::display_switches`] before this returns.
    pub async fn switch_display(&self, index: u8) -> Result<DisplaySwitch, SwitchError> {
        let Some(requests) = self.switch.as_ref() else {
            return Err(SwitchError::NotSwitchable);
        };
        let displays = enumerate_displays().map_err(SwitchError::Enumerate)?;
        let Some(display) = select_display(&displays, index) else {
            return Err(SwitchError::OutOfRange {
                index,
                count: displays.len(),
            });
        };
        let count = displays.len();

        let (reply, response) = oneshot::channel();
        requests
            .send(SwitchRequest {
                display: display.clone(),
                reply,
            })
            .map_err(|_| SwitchError::PipelineGone)?;
        let result = match tokio::time::timeout(SWITCH_TIMEOUT, response).await {
            Ok(Ok(result)) => result,
            // The encode thread exited (or panicked) without answering.
            Ok(Err(_)) => return Err(SwitchError::PipelineGone),
            Err(_) => {
                return Err(SwitchError::Timeout {
                    timeout: SWITCH_TIMEOUT,
                });
            }
        };
        result.map_err(SwitchError::Capture)?;

        self.counters.record_display_switch();
        // `index`, `display` and `count` all come from the same enumeration that validated the
        // index, so the `DisplayList` sent afterwards is consistent with the switch.
        Ok(DisplaySwitch {
            index: usize::from(index),
            display,
            count,
        })
    }

    /// Whether the encode thread is still running.
    ///
    /// A `false` here means the loop ended on its own (`SourceClosed`, `SourceFailed`,
    /// `EncoderUnavailable`); the owner should call [`AgentPipeline::stop`] to join the thread and
    /// read [`AgentPipeline::exit_reason`]. Checked on the bin's 1 Hz tick so a stale session
    /// cannot outlive its capture source.
    pub fn is_running(&self) -> bool {
        self.encode_thread
            .as_ref()
            .is_some_and(|thread| !thread.is_finished())
    }

    /// Why the encode loop stopped, once [`AgentPipeline::stop`] (or `Drop`) joined it.
    pub fn exit_reason(&self) -> Option<&ExitReason> {
        self.exit.as_ref()
    }

    /// Stop the encode thread and abort the send task; idempotent.
    ///
    /// The loop checks the flag before every poll and its idle wait is bounded by [`IDLE_PACING`],
    /// so an idle pipeline exits within 50 ms and a busy one after the frame in flight. Encoder/converter are dropped on the
    /// encode thread when it exits.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.encode_thread.as_ref() {
            thread.thread().unpark();
        }
        if let Some(thread) = self.encode_thread.take() {
            match thread.join() {
                Ok(reason) => self.exit = Some(reason),
                Err(_) => error!("the agent encode thread panicked; no exit reason is available"),
            }
        }
        // The thread dropped the sink, closing the channel; the task either already observed the
        // close or is blocked in a send. Shutdown does not wait for the network.
        if let Some(task) = self.send_task.take() {
            task.abort();
        }
    }

    /// Spawn the encode thread with caller-provided counters/stop flag (shared with the send task).
    fn start_with<S, F, E, K>(
        source: S,
        make_encoder: F,
        sink: K,
        counters: Arc<AgentCounters>,
        stop: Arc<AtomicBool>,
        relay_bitrate_bps: u32,
    ) -> Result<Self, PipelineError>
    where
        S: FrameSource + Send + 'static,
        F: FnOnce() -> E + Send + 'static,
        E: FrameEncoder<Frame = S::Frame>,
        K: FrameSink + 'static,
    {
        let thread_counters = Arc::clone(&counters);
        let thread_stop = Arc::clone(&stop);
        let adaptive = Arc::new(AdaptiveBitrate::new());
        let thread_adaptive = Arc::clone(&adaptive);
        let relay = Arc::new(RelayMode::new());
        let thread_relay = Arc::clone(&relay);
        let keyframe = Arc::new(KeyframeRequest::new());
        let thread_keyframe = Arc::clone(&keyframe);
        let thread = thread::Builder::new()
            .name("reachly-agent-encode".to_owned())
            .spawn(move || {
                // The source, the stage and the sink live and die on this thread.
                let mut source = source;
                let mut encoder = make_encoder();
                run_pipeline_with_overrides(
                    &mut source,
                    &mut encoder,
                    &sink,
                    &thread_counters,
                    &thread_stop,
                    &SystemClock,
                    RateOverrides {
                        adaptive: Some(&thread_adaptive),
                        relay: Some(&thread_relay),
                        relay_bitrate_bps,
                        keyframe: Some(&thread_keyframe),
                    },
                )
            })?;
        Ok(Self {
            counters,
            stop,
            encode_thread: Some(thread),
            send_task: None,
            switch: None,
            adaptive,
            relay,
            keyframe,
            capture_stats: None,
            exit: None,
        })
    }
}

impl Drop for AgentPipeline {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Tokio task: forward encoded samples from the capacity-1 channel to the WebRTC track.
///
/// `try_send` on the encode side already guarantees this task never lets a backlog build up: while
/// this task awaits the (possibly slow) `send_access_unit`, the channel holds at most one sample
/// and newer ones are dropped. Transport errors are counted and logged at most once per second;
/// the stream keeps running because a lossy link produces transient send failures.
///
/// `frame_duration_nanos` is shared with the encode side and updated when the static-scene policy
/// changes the encoded frame rate, so the RTP timestamp step always matches the real media time of
/// the samples being sent (200 ms at 5 fps, the configured step otherwise).
async fn send_loop(
    mut samples: mpsc::Receiver<EncodedSample>,
    transport: VideoSender,
    counters: Arc<AgentCounters>,
    frame_duration_nanos: Arc<AtomicU64>,
) {
    let mut errors_since_log = 0u64;
    let mut last_error_log: Option<Instant> = None;
    while let Some(sample) = samples.recv().await {
        let nanos = frame_duration_nanos.load(Ordering::Relaxed);
        // Zero means "not provided" (a plain `ChannelSink::new`); one nanosecond is the closest
        // valid non-zero duration and never happens in the real pipeline, which seeds it.
        let frame_duration = Duration::from_nanos(nanos.max(1));
        if let Err(err) = transport
            .send_access_unit(&sample.data, frame_duration)
            .await
        {
            counters.record_send_error();
            errors_since_log = errors_since_log.saturating_add(1);
            let now = Instant::now();
            let due =
                last_error_log.is_none_or(|last| now.duration_since(last) >= ERROR_LOG_INTERVAL);
            if due {
                let total = counters.snapshot().send_errors;
                warn!(
                    errors = errors_since_log,
                    total,
                    error = %err,
                    "sending a video access unit failed; dropping it and continuing"
                );
                errors_since_log = 0;
                last_error_log = Some(now);
            }
        }
    }
    debug!("the video send task stopped because the sample channel closed");
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use super::{
        AdaptiveBitrate, AgentConfig, ChannelSink, DEFAULT_BITRATE_BPS, DEFAULT_FPS,
        DEFAULT_GOP_FRAMES, ExitReason, FrameEncoder, FrameSink, FrameSource, KeyframeRequest,
        PipelineError, RELAY_MAX_BITRATE_BPS, RateOverrides, StaticScenePolicy, StreamRateState,
        StreamSettings, THROTTLE_FPS, THROTTLE_MAX_BITRATE_BPS, apply_source_change,
        apply_stream_rates, encoded_frame_interval, run_pipeline_with_overrides,
    };
    use reachly_capture_win::{CaptureError, CaptureSource, Frame};
    use reachly_encode_win::{EncodeError, EncodedSample, EncoderConfig};

    use crate::input::SystemClock;
    use crate::relay::RELAY_MAX_FPS;
    use crate::static_scene::STATIC_FRAMES_BEFORE_THROTTLE;
    use crate::stats::AgentCounters;

    #[test]
    fn the_default_config_matches_the_brief() {
        let config = AgentConfig::default();
        assert_eq!(config.fps, 60);
        assert_eq!(config.bitrate_bps, 8_000_000);
        assert_eq!(config.relay_bitrate_bps, 8_000_000);
        assert_eq!(config.gop_frames, 60);
        assert_eq!(DEFAULT_FPS, 60);
        assert_eq!(DEFAULT_BITRATE_BPS, 8_000_000);
        assert_eq!(DEFAULT_GOP_FRAMES, 60);
    }

    #[test]
    fn the_encoder_config_carries_the_negotiated_bitrate_and_gop() {
        let config = AgentConfig {
            fps: 30,
            bitrate_bps: 4_000_000,
            relay_bitrate_bps: 6_000_000,
            gop_frames: 60,
        };
        assert_eq!(
            config.encoder_config(1_920, 1_080),
            EncoderConfig {
                width: 1_920,
                height: 1_080,
                fps: 30,
                bitrate_bps: 4_000_000,
                gop_frames: 60,
                low_latency: true,
            }
        );
    }

    #[test]
    fn the_frame_duration_is_one_over_the_frame_rate() {
        let duration = AgentConfig::default().frame_duration();
        let expected = 1.0 / 60.0;
        assert!(
            (duration.as_secs_f64() - expected).abs() < 1e-9,
            "60 fps must produce a 16.67 ms RTP sample duration"
        );
    }

    #[test]
    fn the_encoded_frame_interval_follows_the_effective_rate() {
        assert_eq!(
            encoded_frame_interval(THROTTLE_FPS),
            super::THROTTLED_FRAME_INTERVAL,
            "the static 5 fps tier keeps its 200 ms spacing"
        );
        assert_eq!(
            encoded_frame_interval(RELAY_MAX_FPS),
            Duration::from_nanos(33_333_333),
            "the relay 30 fps cap paces captured frames"
        );
        assert_eq!(
            encoded_frame_interval(0),
            Duration::from_secs(1),
            "a zero rate is clamped to 1 fps instead of dividing by zero"
        );
    }

    #[test]
    fn config_validation_rejects_unusable_values() {
        assert!(AgentConfig::default().validate().is_ok());
        assert!(matches!(
            AgentConfig {
                fps: 0,
                ..AgentConfig::default()
            }
            .validate(),
            Err(PipelineError::InvalidConfig(_))
        ));
        assert!(matches!(
            AgentConfig {
                bitrate_bps: 0,
                ..AgentConfig::default()
            }
            .validate(),
            Err(PipelineError::InvalidConfig(_))
        ));
        assert!(matches!(
            AgentConfig {
                relay_bitrate_bps: 0,
                ..AgentConfig::default()
            }
            .validate(),
            Err(PipelineError::InvalidConfig(_))
        ));
        assert!(matches!(
            AgentConfig {
                gop_frames: 0,
                ..AgentConfig::default()
            }
            .validate(),
            Err(PipelineError::InvalidConfig(_))
        ));
    }

    #[test]
    fn the_capture_source_implements_the_frame_source_trait_with_the_real_frame_type() {
        // Compile-time pin: `FrameSource` for `CaptureSource` must be exactly
        // `Result<Option<Frame>, CaptureError>` (plan ruling R5).
        fn assert_source<S: FrameSource<Frame = Frame>>() {}
        assert_source::<CaptureSource>();
    }

    #[test]
    fn the_channel_sink_is_capacity_one_and_never_blocks() {
        let (sink, _receiver) = ChannelSink::channel();
        assert!(
            sink.try_send(EncodedSample {
                data: vec![1],
                qpc_ticks: 0,
            }),
            "the first sample fills the single slot"
        );
        assert!(
            !sink.try_send(EncodedSample {
                data: vec![2],
                qpc_ticks: 0,
            }),
            "a full channel must report a drop instead of blocking"
        );
    }

    #[test]
    fn the_send_task_sees_the_frame_duration_the_pipeline_sets() {
        let (sink, _receiver, handle) =
            ChannelSink::channel_with_duration(Duration::from_nanos(16_666_666));
        assert_eq!(
            handle.load(Ordering::Relaxed),
            16_666_666,
            "the configured 60 fps step is the initial value"
        );
        sink.set_frame_duration(Duration::from_millis(200));
        assert_eq!(
            handle.load(Ordering::Relaxed),
            200_000_000,
            "a throttled 5 fps stream must step RTP timestamps by 200 ms"
        );
    }

    #[test]
    fn adaptive_and_static_overrides_combine_with_the_documented_precedence() {
        let normal = StreamSettings {
            fps: 60,
            bitrate_bps: 8_000_000,
        };
        let mut rates = StreamRateState::new(normal);
        assert_eq!(rates.desired(), normal);

        // An adaptive step alone lowers the bitrate and keeps the frame rate.
        rates.adaptive_bitrate_bps = 4_000_000;
        assert_eq!(
            rates.desired(),
            StreamSettings {
                fps: 60,
                bitrate_bps: 4_000_000,
            }
        );

        // A static scene wins the frame rate and caps the bitrate.
        rates.throttled = true;
        assert_eq!(
            rates.desired(),
            StreamSettings {
                fps: THROTTLE_FPS,
                bitrate_bps: THROTTLE_MAX_BITRATE_BPS,
            }
        );

        // The cap is below every adaptive rung, so the effective settings stay capped while the
        // policy still records the step.
        rates.adaptive_bitrate_bps = 2_000_000;
        assert_eq!(
            rates.desired(),
            StreamSettings {
                fps: THROTTLE_FPS,
                bitrate_bps: THROTTLE_MAX_BITRATE_BPS,
            }
        );

        // Restoring the full rate brings the current adaptive rung back.
        rates.throttled = false;
        assert_eq!(
            rates.desired(),
            StreamSettings {
                fps: 60,
                bitrate_bps: 2_000_000,
            }
        );

        // The adaptive rung can never raise the configured ceiling.
        rates.adaptive_bitrate_bps = 12_000_000;
        assert_eq!(
            rates.desired(),
            StreamSettings {
                fps: 60,
                bitrate_bps: 8_000_000,
            }
        );
    }

    #[test]
    fn stream_rate_changes_are_handed_to_the_stage_only_when_they_differ() {
        let mut rates = StreamRateState::new(StreamSettings {
            fps: 60,
            bitrate_bps: 8_000_000,
        });
        let mut encoder = RecordingEncoder::default();
        let sink = RecordingSink::default();

        // Re-applying the configured settings is not a rebuild.
        apply_stream_rates(&mut encoder, &sink, &mut rates);
        assert_eq!(encoder.calls, 0);

        rates.adaptive_bitrate_bps = 4_000_000;
        apply_stream_rates(&mut encoder, &sink, &mut rates);
        assert_eq!(
            encoder.history,
            vec![StreamSettings {
                fps: 60,
                bitrate_bps: 4_000_000,
            }],
            "an adaptive step requests the new bitrate"
        );
        assert_eq!(
            sink.nanos.load(Ordering::Relaxed),
            0,
            "a bitrate-only change must not touch the RTP sample duration"
        );

        rates.throttled = true;
        apply_stream_rates(&mut encoder, &sink, &mut rates);
        assert_eq!(
            encoder.history.last().copied(),
            Some(StreamSettings {
                fps: THROTTLE_FPS,
                bitrate_bps: THROTTLE_MAX_BITRATE_BPS,
            })
        );
        assert_eq!(
            sink.nanos.load(Ordering::Relaxed),
            200_000_000,
            "5 fps updates the RTP timestamp step to 200 ms"
        );

        rates.throttled = false;
        apply_stream_rates(&mut encoder, &sink, &mut rates);
        assert_eq!(
            encoder.history.last().copied(),
            Some(StreamSettings {
                fps: 60,
                bitrate_bps: 4_000_000,
            })
        );
        assert_eq!(sink.nanos.load(Ordering::Relaxed), 16_666_666);
    }

    #[test]
    fn the_relay_cap_is_applied_after_static_and_adaptive() {
        let mut rates = StreamRateState::new(StreamSettings {
            fps: 60,
            bitrate_bps: 8_000_000,
        });
        // An adaptive step alone lowers only the bitrate.
        assert!(rates.set_adaptive_bitrate(4_000_000));
        assert_eq!(
            rates.desired(),
            StreamSettings {
                fps: 60,
                bitrate_bps: 4_000_000,
            }
        );

        // Relay caps the frame rate as well, and applies last.
        assert!(rates.set_relay(true));
        assert_eq!(
            rates.desired(),
            StreamSettings {
                fps: 30,
                bitrate_bps: 4_000_000,
            }
        );

        // The static tier is already below the relay ceilings, so entering it changes nothing
        // and must not count as a rebuild.
        rates.throttled = true;
        assert_eq!(
            rates.desired(),
            StreamSettings {
                fps: THROTTLE_FPS,
                bitrate_bps: THROTTLE_MAX_BITRATE_BPS,
            }
        );
        assert!(
            !rates.set_relay(false),
            "a relay transition covered by the static cap changes no effective setting"
        );

        // Restoring the full rate brings back the adaptive rung, uncapped (relay is already off).
        rates.throttled = false;
        assert_eq!(
            rates.desired(),
            StreamSettings {
                fps: 60,
                bitrate_bps: 4_000_000,
            }
        );
    }

    /// The relay sample drives the cap through the same `StreamRateState` the encode loop uses.
    #[test]
    fn a_relay_stats_sample_caps_the_applied_settings_and_leaving_relay_restores() {
        use crate::relay::{RelayPolicy, RelayTransition};
        use reachly_transport::TransportStats;

        let mut policy = RelayPolicy::new();
        let mut rates = StreamRateState::new(StreamSettings {
            fps: 60,
            bitrate_bps: 8_000_000,
        });
        let mut encoder = RecordingEncoder::default();
        let sink = RecordingSink::default();

        assert_eq!(
            policy.observe(Some(TransportStats {
                relay: Some(true),
                ..TransportStats::default()
            })),
            RelayTransition::Entered
        );
        assert!(rates.set_relay(policy.active()));
        apply_stream_rates(&mut encoder, &sink, &mut rates);
        assert_eq!(
            encoder.history.last().copied(),
            Some(StreamSettings {
                fps: 30,
                bitrate_bps: 8_000_000,
            }),
            "the default relay cap asks the encoder for 30 fps / the configured 8 Mbit/s"
        );
        assert_eq!(
            sink.nanos.load(Ordering::Relaxed),
            33_333_333,
            "30 fps updates the RTP timestamp step"
        );

        assert_eq!(
            policy.observe(Some(TransportStats {
                relay: Some(false),
                ..TransportStats::default()
            })),
            RelayTransition::Exited
        );
        assert!(rates.set_relay(policy.active()));
        apply_stream_rates(&mut encoder, &sink, &mut rates);
        assert_eq!(
            encoder.history.last().copied(),
            Some(StreamSettings {
                fps: 60,
                bitrate_bps: 8_000_000,
            }),
            "leaving relay restores the configured quality"
        );
        assert_eq!(sink.nanos.load(Ordering::Relaxed), 16_666_666);
    }

    #[test]
    fn the_configured_relay_ceiling_is_applied_without_raising_the_adaptive_rung() {
        let mut rates = StreamRateState::with_relay_cap(
            StreamSettings {
                fps: 60,
                bitrate_bps: 12_000_000,
            },
            6_000_000,
        );
        assert!(rates.set_relay(true));
        assert_eq!(
            rates.desired(),
            StreamSettings {
                fps: 30,
                bitrate_bps: 6_000_000,
            },
            "the configured relay ceiling caps a 12 Mbit/s stream to 6 Mbit/s"
        );
        assert!(rates.set_adaptive_bitrate(4_000_000));
        assert_eq!(
            rates.desired(),
            StreamSettings {
                fps: 30,
                bitrate_bps: 4_000_000,
            },
            "the relay ceiling never raises a lower adaptive rung"
        );
        assert!(rates.set_relay(false));
        assert_eq!(
            rates.desired(),
            StreamSettings {
                fps: 60,
                bitrate_bps: 4_000_000,
            },
            "leaving relay restores the configured frame rate and keeps the adaptive rung"
        );
    }

    #[test]
    fn a_source_change_restores_the_normal_rtp_duration_without_a_rate_change() {
        // The regression: the old loop set `applied = normal` right after `on_source_changed`, so
        // `apply_stream_rates` saw "nothing changed" and never pushed the configured duration to
        // the sink. A stream that had been throttled to 5 fps kept 200 ms sample durations at
        // 60 fps after switching displays.
        let counters = AgentCounters::new();
        let mut policy = StaticScenePolicy::new(60, 8_000_000);
        let normal = StreamSettings {
            fps: 60,
            bitrate_bps: 8_000_000,
        };
        let mut rates = StreamRateState::new(normal);
        // The stage was reset and the loop has not reconciled yet, while the sink still carries
        // the throttled step.
        rates.applied = None;
        let mut encoder = RecordingEncoder::default();
        let sink = RecordingSink::default();
        sink.set_frame_duration(Duration::from_millis(200));
        let mut notified = 0u32;

        apply_source_change(
            &counters,
            &mut encoder,
            &sink,
            &mut rates,
            &mut policy,
            |_| notified += 1,
        );

        assert_eq!(
            notified, 1,
            "the capture-source notification runs exactly once"
        );
        assert_eq!(
            sink.nanos.load(Ordering::Relaxed),
            16_666_666,
            "a 60 fps stream must not keep the throttled 200 ms RTP step after a switch"
        );
        assert_eq!(
            encoder.history.last().copied(),
            Some(normal),
            "the configured settings are re-applied to the stage"
        );
        assert_eq!(
            counters.snapshot().static_throttle_exits,
            0,
            "a normal scene has no throttle exit to count"
        );

        // Even if the old code had left `applied` equal to the configured settings, the forced
        // reapply above must still have pushed the duration: check the invariant directly.
        let mut stale = StreamRateState::new(normal);
        stale.applied = Some(normal);
        let sink = RecordingSink::default();
        sink.set_frame_duration(Duration::from_millis(200));
        apply_source_change(
            &counters,
            &mut encoder,
            &sink,
            &mut stale,
            &mut policy,
            |_| {},
        );
        assert_eq!(sink.nanos.load(Ordering::Relaxed), 16_666_666);
    }

    #[test]
    fn a_source_change_reexits_throttling_and_reapplies_the_adaptive_rung() {
        let counters = AgentCounters::new();
        let mut policy = StaticScenePolicy::new(60, 8_000_000);
        for _ in 0..STATIC_FRAMES_BEFORE_THROTTLE {
            let _ = policy.on_sample(7);
        }
        let mut rates = StreamRateState::new(StreamSettings {
            fps: 60,
            bitrate_bps: 8_000_000,
        });
        rates.throttled = true;
        rates.adaptive_bitrate_bps = 4_000_000;
        rates.applied = Some(StreamSettings {
            fps: THROTTLE_FPS,
            bitrate_bps: THROTTLE_MAX_BITRATE_BPS,
        });
        let mut encoder = RecordingEncoder::default();
        let sink = RecordingSink::default();
        sink.set_frame_duration(Duration::from_millis(200));

        apply_source_change(
            &counters,
            &mut encoder,
            &sink,
            &mut rates,
            &mut policy,
            |_| {},
        );

        assert_eq!(
            encoder.history.last().copied(),
            Some(StreamSettings {
                fps: 60,
                bitrate_bps: 4_000_000,
            }),
            "the configured frame rate and the active adaptive rung are restored"
        );
        assert_eq!(sink.nanos.load(Ordering::Relaxed), 16_666_666);
        assert_eq!(counters.snapshot().static_throttle_exits, 1);
        assert!(!rates.throttled);
    }

    #[test]
    fn adaptive_requests_covered_by_the_static_cap_are_not_counted_as_steps() {
        let mut rates = StreamRateState::new(StreamSettings {
            fps: 60,
            bitrate_bps: 8_000_000,
        });
        assert!(
            rates.set_adaptive_bitrate(4_000_000),
            "a normal stream really changes settings on a step down"
        );
        rates.throttled = true;
        assert!(
            !rates.set_adaptive_bitrate(2_000_000),
            "the 500 kbit/s static cap already covers every adaptive rung"
        );
    }

    #[test]
    fn the_adaptive_request_handle_starts_empty_and_keeps_the_newest_rung() {
        let handle = AdaptiveBitrate::new();
        assert_eq!(handle.requested(), None);
        handle.request(4_000_000);
        assert_eq!(handle.requested(), Some(4_000_000));
        handle.request(2_000_000);
        assert_eq!(
            handle.requested(),
            Some(2_000_000),
            "the most recent rung wins"
        );
    }

    /// Source that yields `frames` frames and then closes, so a loop test terminates quickly.
    struct FramesThenClose {
        remaining: u32,
    }

    impl FrameSource for FramesThenClose {
        type Frame = ();

        fn next_frame(&mut self) -> Result<Option<()>, CaptureError> {
            if self.remaining == 0 {
                return Err(CaptureError::ItemClosed);
            }
            self.remaining -= 1;
            Ok(Some(()))
        }
    }

    /// Encoder stub that records `force_keyframe` calls and can pretend the MFT rejects them.
    #[derive(Default)]
    struct KeyframeRecordingEncoder {
        forced: usize,
        fail: bool,
    }

    impl FrameEncoder for KeyframeRecordingEncoder {
        type Frame = ();

        fn encode(&mut self, _frame: &()) -> Result<Vec<EncodedSample>, EncodeError> {
            Ok(Vec::new())
        }

        fn force_keyframe(&mut self) -> Result<(), EncodeError> {
            self.forced += 1;
            if self.fail {
                Err(EncodeError::InvalidState("synthetic force failure"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn a_keyframe_request_is_applied_once_on_the_encode_thread() {
        let counters = AgentCounters::new();
        counters.record_keyframe_request();
        let requests = KeyframeRequest::new();
        requests.request();

        let mut source = FramesThenClose { remaining: 2 };
        let mut encoder = KeyframeRecordingEncoder::default();
        let sink = RecordingSink::default();
        let stop = std::sync::atomic::AtomicBool::new(false);
        let reason = run_pipeline_with_overrides(
            &mut source,
            &mut encoder,
            &sink,
            &counters,
            &stop,
            &SystemClock,
            RateOverrides {
                adaptive: None,
                relay: None,
                relay_bitrate_bps: RELAY_MAX_BITRATE_BPS,
                keyframe: Some(&requests),
            },
        );

        assert!(matches!(reason, ExitReason::SourceClosed));
        assert_eq!(encoder.forced, 1, "one request forces exactly one keyframe");
        let stats = counters.snapshot();
        assert_eq!(stats.keyframes_forced, 1);
        assert_eq!(stats.keyframe_failures, 0);
    }

    #[test]
    fn a_failed_keyframe_force_is_counted_and_does_not_end_the_pipeline() {
        let counters = AgentCounters::new();
        counters.record_keyframe_request();
        let requests = KeyframeRequest::new();
        requests.request();

        let mut source = FramesThenClose { remaining: 3 };
        let mut encoder = KeyframeRecordingEncoder {
            fail: true,
            ..KeyframeRecordingEncoder::default()
        };
        let sink = RecordingSink::default();
        let stop = std::sync::atomic::AtomicBool::new(false);
        let reason = run_pipeline_with_overrides(
            &mut source,
            &mut encoder,
            &sink,
            &counters,
            &stop,
            &SystemClock,
            RateOverrides {
                adaptive: None,
                relay: None,
                relay_bitrate_bps: RELAY_MAX_BITRATE_BPS,
                keyframe: Some(&requests),
            },
        );

        assert!(
            matches!(reason, ExitReason::SourceClosed),
            "a force failure must not panic or stop the encode loop"
        );
        assert_eq!(encoder.forced, 1);
        let stats = counters.snapshot();
        assert_eq!(stats.keyframe_failures, 1);
        assert_eq!(stats.keyframes_forced, 0);
    }

    /// Encoder stub that records the settings requests the loop sends it.
    #[derive(Default)]
    struct RecordingEncoder {
        calls: usize,
        history: Vec<StreamSettings>,
    }

    impl FrameEncoder for RecordingEncoder {
        type Frame = ();

        fn encode(&mut self, _frame: &()) -> Result<Vec<EncodedSample>, EncodeError> {
            Ok(Vec::new())
        }

        fn set_stream_settings(&mut self, settings: StreamSettings) {
            self.calls += 1;
            self.history.push(settings);
        }
    }

    /// Sink stub that keeps the last RTP sample duration the loop set.
    #[derive(Default)]
    struct RecordingSink {
        nanos: AtomicU64,
    }

    impl FrameSink for RecordingSink {
        fn try_send(&self, _sample: EncodedSample) -> bool {
            true
        }

        fn set_frame_duration(&self, duration: Duration) {
            self.nanos.store(
                u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
        }
    }
}

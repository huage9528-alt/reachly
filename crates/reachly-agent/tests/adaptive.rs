//! Pipeline-level adaptive bitrate, driven with fakes and a synthetic clock.
//!
//! No GPU, no desktop, no transport and no sleep: the encode loop is
//! [`reachly_agent::run_pipeline_with_adaptive`] over the [`FrameSource`] / [`FrameEncoder`] /
//! [`FrameSink`] traits. The fake source advances a [`ManualClock`] once per captured frame and
//! plays the session loop's part: it feeds a synthetic `TransportStats` timeline to a real
//! [`AdaptivePolicy`](reachly_agent::AdaptivePolicy) and publishes the resulting rung through the
//! same [`AdaptiveBitrate`] handle the production session loop uses. The loop then applies it to
//! the encoder through the normal rebuild path, so "the encoder is asked for 4 Mbit/s" is asserted
//! on the stage itself, not on the policy's return value.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use reachly_agent::{
    AdaptiveBitrate, AdaptivePolicy, AgentCounters, Clock, ExitReason, FrameEncoder, FrameSink,
    FrameSource, StreamSettings, run_pipeline_with_adaptive,
};
use reachly_capture_win::CaptureError;
use reachly_encode_win::{EncodeError, EncodedSample};
use reachly_transport::TransportStats;

/// 10 frames of synthetic time per second: 40 frames are four seconds.
const FRAME_INTERVAL: Duration = Duration::from_millis(100);
const NORMAL_FPS: u32 = 60;
const NORMAL_BITRATE_BPS: u32 = 8_000_000;

/// A monotonic clock that only moves when the fake source says so.
struct ManualClock {
    base: Instant,
    offset_nanos: AtomicU64,
}

impl ManualClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            base: Instant::now(),
            offset_nanos: AtomicU64::new(0),
        })
    }

    fn instant(&self) -> Instant {
        self.base + Duration::from_nanos(self.offset_nanos.load(Ordering::Relaxed))
    }

    fn advance(&self, duration: Duration) {
        self.offset_nanos
            .fetch_add(duration.as_nanos() as u64, Ordering::Relaxed);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        self.instant()
    }
}

/// A captured frame without a D3D11 texture (the real one owns a GPU resource).
struct FakeFrame {
    index: u64,
}

fn weak_stats() -> TransportStats {
    TransportStats {
        rtt_ms: Some(20.0),
        fraction_lost: Some(0.10),
        ..TransportStats::default()
    }
}

fn good_stats() -> TransportStats {
    TransportStats {
        rtt_ms: Some(20.0),
        fraction_lost: Some(0.001),
        ..TransportStats::default()
    }
}

/// Plays the session loop's adaptive part on top of a scripted stats timeline.
///
/// Frames before `weak_until` report 10% loss, the rest report a healthy link. Every frame feeds the
/// policy at the current synthetic instant and publishes a non-`Keep` action through `request`,
/// exactly like the 1 Hz tick in `main.rs`.
struct AdaptiveSource {
    remaining: u32,
    clock: Arc<ManualClock>,
    base: Instant,
    policy: AdaptivePolicy,
    request: Arc<AdaptiveBitrate>,
    weak_until: Duration,
    index: u64,
}

impl AdaptiveSource {
    fn new(frames: u32, clock: Arc<ManualClock>, request: Arc<AdaptiveBitrate>) -> Self {
        let base = clock.instant();
        Self {
            remaining: frames,
            clock,
            base,
            policy: AdaptivePolicy::new(NORMAL_BITRATE_BPS),
            request,
            // 2.1 s: the sample at exactly 2.0 s is still weak, so the 2 s debounce can fire.
            weak_until: Duration::from_millis(2_100),
            index: 0,
        }
    }
}

impl FrameSource for AdaptiveSource {
    type Frame = FakeFrame;

    fn next_frame(&mut self) -> Result<Option<FakeFrame>, CaptureError> {
        if self.remaining == 0 {
            return Err(CaptureError::ItemClosed);
        }
        let now = self.clock.instant();
        let stats = if now.saturating_duration_since(self.base) < self.weak_until {
            weak_stats()
        } else {
            good_stats()
        };
        if let Some(bitrate_bps) = self.policy.observe(now, Some(stats)).bitrate() {
            self.request.request(bitrate_bps);
        }
        let index = self.index;
        self.index += 1;
        self.remaining -= 1;
        self.clock.advance(FRAME_INTERVAL);
        Ok(Some(FakeFrame { index }))
    }
}

/// Records every settings request the encode loop makes, as the real stage would rebuild for them.
struct RecordingEncoder {
    history: Vec<StreamSettings>,
}

impl RecordingEncoder {
    fn new() -> Self {
        Self {
            history: Vec::new(),
        }
    }
}

impl FrameEncoder for RecordingEncoder {
    type Frame = FakeFrame;

    fn encode(&mut self, frame: &FakeFrame) -> Result<Vec<EncodedSample>, EncodeError> {
        Ok(vec![EncodedSample {
            data: frame.index.to_le_bytes().to_vec(),
            qpc_ticks: frame.index as i64,
        }])
    }

    fn normal_settings(&self) -> Option<StreamSettings> {
        Some(StreamSettings {
            fps: NORMAL_FPS,
            bitrate_bps: NORMAL_BITRATE_BPS,
        })
    }

    fn set_stream_settings(&mut self, settings: StreamSettings) {
        self.history.push(settings);
    }
}

/// Accepts every sample (the capacity-1 channel is covered by its own tests).
struct AcceptAllSink;

impl FrameSink for AcceptAllSink {
    fn try_send(&self, _sample: EncodedSample) -> bool {
        true
    }
}

fn settings(fps: u32, bitrate_bps: u32) -> StreamSettings {
    StreamSettings { fps, bitrate_bps }
}

#[test]
fn a_weak_link_steps_the_encoder_down_and_is_counted() {
    // 40 frames x 100 ms = 4 s: weak until 2.1 s, then healthy; 10 s of recovery never elapses.
    let clock = ManualClock::new();
    let request = Arc::new(AdaptiveBitrate::new());
    let mut source = AdaptiveSource::new(40, Arc::clone(&clock), Arc::clone(&request));
    let mut encoder = RecordingEncoder::new();
    let counters = AgentCounters::new();
    let stop = AtomicBool::new(false);

    let reason = run_pipeline_with_adaptive(
        &mut source,
        &mut encoder,
        &AcceptAllSink,
        &counters,
        &stop,
        clock.as_ref(),
        Some(request.as_ref()),
    );

    assert!(matches!(reason, ExitReason::SourceClosed));
    assert_eq!(
        encoder.history,
        vec![settings(NORMAL_FPS, 4_000_000)],
        "2 s of sustained weakness must ask the encoder for the 4 Mbit/s rung exactly once"
    );
    let stats = counters.snapshot();
    assert_eq!(stats.frames_captured, 40);
    assert_eq!(stats.adaptive_steps_down, 1);
    assert_eq!(stats.adaptive_steps_up, 0);
}

#[test]
fn a_recovered_link_steps_the_encoder_back_up_and_is_counted() {
    // 160 frames = 16 s: weak until 2.1 s, then 10 s of good to t = 12.1 s, then more good.
    let clock = ManualClock::new();
    let request = Arc::new(AdaptiveBitrate::new());
    let mut source = AdaptiveSource::new(160, Arc::clone(&clock), Arc::clone(&request));
    let mut encoder = RecordingEncoder::new();
    let counters = AgentCounters::new();
    let stop = AtomicBool::new(false);

    let reason = run_pipeline_with_adaptive(
        &mut source,
        &mut encoder,
        &AcceptAllSink,
        &counters,
        &stop,
        clock.as_ref(),
        Some(request.as_ref()),
    );

    assert!(matches!(reason, ExitReason::SourceClosed));
    assert_eq!(
        encoder.history,
        vec![
            settings(NORMAL_FPS, 4_000_000),
            settings(NORMAL_FPS, 8_000_000),
        ],
        "the recovery must climb back to the configured ceiling through the same rebuild path"
    );
    let stats = counters.snapshot();
    assert_eq!(stats.adaptive_steps_down, 1);
    assert_eq!(stats.adaptive_steps_up, 1);
}

#[test]
fn a_pipeline_without_an_adaptive_handle_keeps_the_configured_rate() {
    // The same scenario as the step-down test, but without the handle: nothing is ever requested,
    // which is what the generic `run_pipeline` path and fake-only stages must keep doing.
    let clock = ManualClock::new();
    let request = Arc::new(AdaptiveBitrate::new());
    let mut source = AdaptiveSource::new(40, Arc::clone(&clock), Arc::clone(&request));
    let mut encoder = RecordingEncoder::new();
    let counters = AgentCounters::new();
    let stop = AtomicBool::new(false);

    let reason = run_pipeline_with_adaptive(
        &mut source,
        &mut encoder,
        &AcceptAllSink,
        &counters,
        &stop,
        clock.as_ref(),
        None,
    );

    assert!(matches!(reason, ExitReason::SourceClosed));
    assert_eq!(
        encoder.history,
        Vec::new(),
        "a stage without an adaptive handle is never reconfigured by the policy"
    );
    assert_eq!(counters.snapshot().adaptive_steps_down, 0);
    assert_eq!(counters.snapshot().adaptive_steps_up, 0);
}

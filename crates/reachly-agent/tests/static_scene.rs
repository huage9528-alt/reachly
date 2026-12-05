//! Pipeline-level static-scene throttling, driven with fakes and a synthetic clock.
//!
//! No GPU, no desktop and no sleep: the encode loop is [`reachly_agent::run_pipeline_with`] over the
//! [`FrameSource`] / [`FrameEncoder`] / [`FrameSink`] traits, and the fake source advances a
//! [`ManualClock`] once per captured frame. That makes "one second of timestamps" a loop counter
//! rather than wall time, so the 200 ms throttled-frame spacing is deterministic.
//!
//! The GPU-side signature itself is not exercised here (it needs a D3D11 device); the fake encoder
//! returns scripted hashes. `reachly-encode-win` keeps the real readback behind an `#[ignore]`d test.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use reachly_agent::{
    AgentCounters, Clock, ExitReason, FrameEncoder, FrameSink, FrameSource, StreamSettings,
    THROTTLE_FPS, THROTTLE_MAX_BITRATE_BPS, run_pipeline_with,
};
use reachly_capture_win::CaptureError;
use reachly_encode_win::{EncodeError, EncodedSample};

/// 50 fps of synthetic time per frame: 100 frames are two seconds.
const FRAME_INTERVAL: Duration = Duration::from_millis(20);
const NORMAL_FPS: u32 = 60;
const NORMAL_BITRATE_BPS: u32 = 8_000_000;
const STATIC_HASH: u64 = 0x5eed_0000_1234_5678;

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

    fn advance(&self, duration: Duration) {
        self.offset_nanos
            .fetch_add(duration.as_nanos() as u64, Ordering::Relaxed);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        self.base + Duration::from_nanos(self.offset_nanos.load(Ordering::Relaxed))
    }
}

/// A captured frame without a D3D11 texture (the real one owns a GPU resource).
struct FakeFrame {
    index: u64,
}

/// Yields `total` frames, advances the clock before each one, and optionally records one input
/// event in the shared counters at a chosen frame index (like the input bridge would).
struct TimedSource {
    total: u64,
    remaining: u64,
    clock: Arc<ManualClock>,
    counters: Arc<AgentCounters>,
    input_at: Option<u64>,
}

impl TimedSource {
    fn new(total: u64, clock: Arc<ManualClock>, counters: Arc<AgentCounters>) -> Self {
        Self {
            total,
            remaining: total,
            clock,
            counters,
            input_at: None,
        }
    }

    fn with_input_at(mut self, index: u64) -> Self {
        self.input_at = Some(index);
        self
    }
}

impl FrameSource for TimedSource {
    type Frame = FakeFrame;

    fn next_frame(&mut self) -> Result<Option<FakeFrame>, CaptureError> {
        if self.remaining == 0 {
            return Err(CaptureError::ItemClosed);
        }
        let index = self.total - self.remaining;
        if self.input_at == Some(index) {
            // This is what `InputBridge` does for every decoded event (applied or rate-limited).
            self.counters.record_input_applied();
        }
        self.clock.advance(FRAME_INTERVAL);
        self.remaining -= 1;
        Ok(Some(FakeFrame { index }))
    }
}

/// A fake encode stage that opts into static-scene throttling and scripts its content hashes.
struct ScriptedStaticEncoder {
    normal: StreamSettings,
    settings: StreamSettings,
    /// Frame index from which the hash changes (a moving scene); `None` keeps it static.
    change_at: Option<u64>,
    encoded_indices: Vec<u64>,
    settings_history: Vec<StreamSettings>,
}

impl ScriptedStaticEncoder {
    fn new() -> Self {
        let normal = StreamSettings {
            fps: NORMAL_FPS,
            bitrate_bps: NORMAL_BITRATE_BPS,
        };
        Self {
            normal,
            settings: normal,
            change_at: None,
            encoded_indices: Vec::new(),
            settings_history: Vec::new(),
        }
    }

    fn changing_at(mut self, index: u64) -> Self {
        self.change_at = Some(index);
        self
    }

    fn encoded(&self, index: u64) -> bool {
        self.encoded_indices.contains(&index)
    }
}

impl FrameEncoder for ScriptedStaticEncoder {
    type Frame = FakeFrame;

    fn encode(&mut self, frame: &FakeFrame) -> Result<Vec<EncodedSample>, EncodeError> {
        self.encoded_indices.push(frame.index);
        Ok(vec![EncodedSample {
            data: frame.index.to_le_bytes().to_vec(),
            qpc_ticks: frame.index as i64,
        }])
    }

    fn normal_settings(&self) -> Option<StreamSettings> {
        Some(self.normal)
    }

    fn frame_signature(&mut self, frame: &FakeFrame) -> Result<Option<u64>, EncodeError> {
        let moved = self.change_at.is_some_and(|index| frame.index >= index);
        Ok(Some(if moved {
            // A moving scene: every sample differs, so the policy cannot re-throttle during the
            // remainder of the test.
            STATIC_HASH ^ frame.index
        } else {
            STATIC_HASH
        }))
    }

    fn set_stream_settings(&mut self, settings: StreamSettings) {
        self.settings = settings;
        self.settings_history.push(settings);
    }
}

/// Accepts every sample (the capacity-1 channel is covered by its own tests).
struct AcceptAllSink;

impl FrameSink for AcceptAllSink {
    fn try_send(&self, _sample: EncodedSample) -> bool {
        true
    }
}

fn normal_settings() -> StreamSettings {
    StreamSettings {
        fps: NORMAL_FPS,
        bitrate_bps: NORMAL_BITRATE_BPS,
    }
}

fn throttled_settings() -> StreamSettings {
    StreamSettings {
        fps: THROTTLE_FPS,
        bitrate_bps: THROTTLE_MAX_BITRATE_BPS,
    }
}

#[test]
fn a_static_scene_encodes_fewer_frames_than_it_captures() {
    // 100 captured frames at 20 ms = two synthetic seconds; every signature is identical.
    let clock = ManualClock::new();
    let counters = Arc::new(AgentCounters::new());
    let mut source = TimedSource::new(100, Arc::clone(&clock), Arc::clone(&counters));
    let mut encoder = ScriptedStaticEncoder::new();
    let stop = std::sync::atomic::AtomicBool::new(false);

    let reason = run_pipeline_with(
        &mut source,
        &mut encoder,
        &AcceptAllSink,
        &counters,
        &stop,
        clock.as_ref(),
    );

    assert!(matches!(reason, ExitReason::SourceClosed));
    assert_eq!(counters.snapshot().frames_captured, 100);
    assert!(
        encoder.encoded_indices.len() < 70,
        "a throttled 5 fps mode must encode far fewer than the 100 captured frames, got {}",
        encoder.encoded_indices.len()
    );
    assert!(
        encoder.encoded_indices.len() > 20,
        "the stream must keep sending frames while throttled"
    );

    let stats = counters.snapshot();
    assert_eq!(stats.frames_encoded, encoder.encoded_indices.len() as u64);
    assert_eq!(stats.static_throttle_enters, 1);
    assert_eq!(stats.static_throttle_exits, 0);
    assert_eq!(stats.static_mode, reachly_agent::StreamMode::Throttled);
    assert_eq!(
        encoder.settings_history,
        vec![throttled_settings()],
        "one rebuild request, with the 5 fps / 500 kbit/s settings"
    );
}

#[test]
fn an_input_event_restores_the_configured_rate_immediately() {
    // 150 frames (three synthetic seconds) at 50 fps; the controller presses a key at t = 2.0 s.
    let clock = ManualClock::new();
    let counters = Arc::new(AgentCounters::new());
    let mut source =
        TimedSource::new(150, Arc::clone(&clock), Arc::clone(&counters)).with_input_at(100);
    // After the key press the screen starts moving, so the policy cannot throttle again.
    let mut encoder = ScriptedStaticEncoder::new().changing_at(101);
    let stop = std::sync::atomic::AtomicBool::new(false);

    let reason = run_pipeline_with(
        &mut source,
        &mut encoder,
        &AcceptAllSink,
        &counters,
        &stop,
        clock.as_ref(),
    );

    assert!(matches!(reason, ExitReason::SourceClosed));
    let stats = counters.snapshot();
    assert_eq!(stats.static_throttle_enters, 1);
    assert_eq!(stats.static_throttle_exits, 1);
    assert_eq!(stats.static_mode, reachly_agent::StreamMode::Normal);
    assert_eq!(
        encoder.settings_history,
        vec![throttled_settings(), normal_settings()],
        "the restore must return exactly the configured settings"
    );
    assert_eq!(encoder.settings, normal_settings());

    // Frames skipped while static were not encoded.
    assert!(!encoder.encoded(45), "a throttled frame was skipped");
    // From the frame after the input event on, every captured frame is encoded again: the input
    // path restores full rate before the 200 ms throttle tick.
    for index in 101..150 {
        assert!(
            encoder.encoded(index),
            "frame {index} after the input event was not encoded at full rate"
        );
    }
    assert!(
        encoder.encoded_indices.len() < 150,
        "the throttled period still skipped frames"
    );
}

#[test]
fn a_changed_signature_restores_full_rate_without_input() {
    // The whole scene changes at frame 70: no user input, only the hash moves.
    let clock = ManualClock::new();
    let counters = Arc::new(AgentCounters::new());
    let mut source = TimedSource::new(120, Arc::clone(&clock), Arc::clone(&counters));
    let mut encoder = ScriptedStaticEncoder::new().changing_at(70);
    let stop = std::sync::atomic::AtomicBool::new(false);

    let reason = run_pipeline_with(
        &mut source,
        &mut encoder,
        &AcceptAllSink,
        &counters,
        &stop,
        clock.as_ref(),
    );

    assert!(matches!(reason, ExitReason::SourceClosed));
    let stats = counters.snapshot();
    assert_eq!(stats.static_throttle_enters, 1);
    assert_eq!(stats.static_throttle_exits, 1);
    assert_eq!(stats.static_mode, reachly_agent::StreamMode::Normal);
    assert!(
        !encoder.encoded(43),
        "frames before the change were skipped"
    );
    for index in 71..120 {
        assert!(
            encoder.encoded(index),
            "frame {index} after the scene changed was not encoded"
        );
    }
}

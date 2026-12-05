//! Drop/backpressure semantics of the agent pipeline, verified with fakes.
//!
//! Everything here runs without a GPU, a desktop, Media Foundation or a tokio runtime: the encode
//! loop is [`reachly_agent::run_pipeline`] over the [`FrameSource`] / [`FrameEncoder`] /
//! [`FrameSink`] traits. The real wiring (capture → converter/encoder → `VideoSender`) is exercised
//! by the unit tests in the library and, end to end, by Task 8's acceptance run.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::{Duration, Instant};

use reachly_agent::{
    AgentCounters, AgentPipeline, ChannelSink, ExitReason, FrameEncoder, FrameSink, FrameSource,
    run_pipeline,
};
use reachly_capture_win::CaptureError;
use reachly_encode_win::{EncodeError, EncodedSample};

/// A frame that does not require a D3D11 texture (the real `Frame` owns one).
struct FakeFrame {
    index: u64,
}

/// Yields `frames` frames, then reports `ItemClosed` like a closed WGC capture item.
struct ScriptedSource {
    total: u64,
    remaining: u64,
}

impl ScriptedSource {
    fn new(frames: u64) -> Self {
        Self {
            total: frames,
            remaining: frames,
        }
    }
}

impl FrameSource for ScriptedSource {
    type Frame = FakeFrame;

    fn next_frame(&mut self) -> Result<Option<FakeFrame>, CaptureError> {
        if self.remaining == 0 {
            return Err(CaptureError::ItemClosed);
        }
        self.remaining -= 1;
        Ok(Some(FakeFrame {
            index: self.total - self.remaining - 1,
        }))
    }
}

/// Never produces a frame (a static desktop).
struct IdleSource;

impl FrameSource for IdleSource {
    type Frame = FakeFrame;

    fn next_frame(&mut self) -> Result<Option<FakeFrame>, CaptureError> {
        Ok(None)
    }
}

/// Panics if polled; proves `stop` is checked before the source.
struct PanicSource;

impl FrameSource for PanicSource {
    type Frame = FakeFrame;

    fn next_frame(&mut self) -> Result<Option<FakeFrame>, CaptureError> {
        panic!("the source must not be polled after stop is set");
    }
}

/// Always fails, like a capture thread that has gone away.
struct FailingSource;

impl FrameSource for FailingSource {
    type Frame = FakeFrame;

    fn next_frame(&mut self) -> Result<Option<FakeFrame>, CaptureError> {
        Err(CaptureError::CaptureThreadGone)
    }
}

/// Produces `samples_per_frame` samples per frame, and can fail on one selected frame.
struct ScriptedEncoder {
    samples_per_frame: usize,
    fail_at: Option<u64>,
}

impl ScriptedEncoder {
    fn new(samples_per_frame: usize) -> Self {
        Self {
            samples_per_frame,
            fail_at: None,
        }
    }

    fn failing_at(index: u64) -> Self {
        Self {
            samples_per_frame: 1,
            fail_at: Some(index),
        }
    }
}

impl FrameEncoder for ScriptedEncoder {
    type Frame = FakeFrame;

    fn encode(&mut self, frame: &FakeFrame) -> Result<Vec<EncodedSample>, EncodeError> {
        if self.fail_at == Some(frame.index) {
            return Err(EncodeError::InvalidState("synthetic encoder failure"));
        }
        Ok((0..self.samples_per_frame)
            .map(|offset| EncodedSample {
                data: frame.index.to_le_bytes().to_vec(),
                qpc_ticks: frame.index as i64 * 10 + offset as i64,
            })
            .collect())
    }
}

/// Always fails, like a machine with no D3D11-aware H.264 encoder.
struct NoHardwareEncoder;

impl FrameEncoder for NoHardwareEncoder {
    type Frame = FakeFrame;

    fn encode(&mut self, _frame: &FakeFrame) -> Result<Vec<EncodedSample>, EncodeError> {
        Err(EncodeError::NoGpuEncoder {
            software_found: true,
        })
    }
}

/// Reports one failed encoder rebuild after a display switch, like a stage that cannot rebuild for
/// the new capture device. The failure is terminal: the controller was told the new display is
/// active but there is no stream for it.
struct SwitchFailingEncoder {
    reported: bool,
}

impl FrameEncoder for SwitchFailingEncoder {
    type Frame = FakeFrame;

    fn encode(&mut self, _frame: &FakeFrame) -> Result<Vec<EncodedSample>, EncodeError> {
        self.reported = true;
        Ok(Vec::new())
    }

    fn switch_failures(&self) -> u64 {
        u64::from(self.reported)
    }
}

/// Accepts the first `budget` samples and refuses the rest, like a slow network.
struct BudgetSink {
    budget: u64,
    attempts: AtomicU64,
}

impl BudgetSink {
    fn accepting(budget: u64) -> Self {
        Self {
            budget,
            attempts: AtomicU64::new(0),
        }
    }
}

impl FrameSink for BudgetSink {
    fn try_send(&self, _sample: EncodedSample) -> bool {
        let attempt = self.attempts.fetch_add(1, Ordering::Relaxed);
        attempt < self.budget
    }
}

/// Signals when the encode thread drops it, i.e. after the pipeline loop has ended.
///
/// The sink lives inside the encode thread (see [`AgentPipeline::start`]), so its `Drop` runs as
/// the thread unwinds its frame path. That gives the test a bounded event to wait for instead of
/// polling `is_running` with a fixed number of yields, which raced the OS scheduler.
struct ExitNotifier {
    done: SyncSender<()>,
}

impl FrameSink for ExitNotifier {
    fn try_send(&self, _sample: EncodedSample) -> bool {
        true
    }
}

impl Drop for ExitNotifier {
    fn drop(&mut self) {
        // Capacity 1 and only one send: this never blocks the encode thread.
        let _ = self.done.send(());
    }
}

#[test]
fn backpressure_drops_samples_instead_of_blocking() {
    // The brief's numbers: 100 captured frames, a sink that accepts exactly 60.
    let mut source = ScriptedSource::new(100);
    let mut encoder = ScriptedEncoder::new(1);
    let sink = BudgetSink::accepting(60);
    let counters = AgentCounters::default();
    let stop = AtomicBool::new(false);

    let reason = run_pipeline(&mut source, &mut encoder, &sink, &counters, &stop);

    assert!(matches!(reason, ExitReason::SourceClosed));
    let stats = counters.snapshot();
    assert_eq!(stats.frames_captured, 100);
    assert_eq!(stats.frames_encoded, 100);
    assert_eq!(stats.samples_sent, 60);
    assert_eq!(stats.samples_dropped, 40);
    assert_eq!(
        stats.samples_sent + stats.samples_dropped,
        100,
        "every encoded sample is either sent or counted as dropped"
    );
    assert_eq!(stats.encode_errors, 0);
    assert!(stats.encode_p50_ms >= 0.0, "latency was measured");
}

#[test]
fn a_full_capacity_one_channel_drops_the_newer_samples() {
    let (sink, _samples) = ChannelSink::channel();
    let mut source = ScriptedSource::new(100);
    let mut encoder = ScriptedEncoder::new(1);
    let counters = AgentCounters::default();
    let stop = AtomicBool::new(false);

    let started = Instant::now();
    let reason = run_pipeline(&mut source, &mut encoder, &sink, &counters, &stop);
    let elapsed = started.elapsed();

    assert!(matches!(reason, ExitReason::SourceClosed));
    assert!(
        elapsed < Duration::from_secs(1),
        "a full channel must never block the encode thread; took {elapsed:?}"
    );
    let stats = counters.snapshot();
    assert_eq!(stats.samples_sent, 1, "one sample fits in the empty slot");
    assert_eq!(stats.samples_dropped, 99);
}

#[test]
fn a_closed_channel_counts_every_sample_as_dropped() {
    let (sink, samples) = ChannelSink::channel();
    // The send task is gone: the sink must report drops, not block or panic.
    drop(samples);
    let mut source = ScriptedSource::new(10);
    let mut encoder = ScriptedEncoder::new(1);
    let counters = AgentCounters::default();
    let stop = AtomicBool::new(false);

    let reason = run_pipeline(&mut source, &mut encoder, &sink, &counters, &stop);

    assert!(matches!(reason, ExitReason::SourceClosed));
    let stats = counters.snapshot();
    assert_eq!(stats.frames_encoded, 10);
    assert_eq!(stats.samples_sent, 0);
    assert_eq!(stats.samples_dropped, 10);
}

#[test]
fn encode_failures_are_counted_and_do_not_stop_the_pipeline() {
    let mut source = ScriptedSource::new(12);
    let mut encoder = ScriptedEncoder::failing_at(5);
    let sink = BudgetSink::accepting(u64::MAX);
    let counters = AgentCounters::default();
    let stop = AtomicBool::new(false);

    let reason = run_pipeline(&mut source, &mut encoder, &sink, &counters, &stop);

    assert!(
        matches!(reason, ExitReason::SourceClosed),
        "one bad frame must not end the stream"
    );
    let stats = counters.snapshot();
    assert_eq!(stats.frames_captured, 12);
    assert_eq!(stats.frames_encoded, 11);
    assert_eq!(stats.encode_errors, 1);
    assert_eq!(stats.samples_sent, 11);
    assert_eq!(stats.samples_dropped, 0);
}

#[test]
fn stop_is_checked_before_the_source_is_polled() {
    let mut source = PanicSource;
    let mut encoder = ScriptedEncoder::new(1);
    let sink = BudgetSink::accepting(1);
    let counters = AgentCounters::default();
    let stop = AtomicBool::new(true);

    let reason = run_pipeline(&mut source, &mut encoder, &sink, &counters, &stop);

    assert!(matches!(reason, ExitReason::Stopped));
    assert_eq!(counters.snapshot().frames_captured, 0);
}

#[test]
fn a_terminal_capture_error_stops_the_pipeline() {
    let mut source = FailingSource;
    let mut encoder = ScriptedEncoder::new(1);
    let sink = BudgetSink::accepting(1);
    let counters = AgentCounters::default();
    let stop = AtomicBool::new(false);

    let reason = run_pipeline(&mut source, &mut encoder, &sink, &counters, &stop);

    assert!(matches!(
        reason,
        ExitReason::SourceFailed(CaptureError::CaptureThreadGone)
    ));
    assert_eq!(counters.snapshot().frames_captured, 0);
}

#[test]
fn one_captured_frame_can_produce_several_samples() {
    let mut source = ScriptedSource::new(10);
    let mut encoder = ScriptedEncoder::new(2);
    let sink = BudgetSink::accepting(u64::MAX);
    let counters = AgentCounters::default();
    let stop = AtomicBool::new(false);

    let reason = run_pipeline(&mut source, &mut encoder, &sink, &counters, &stop);

    assert!(matches!(reason, ExitReason::SourceClosed));
    let stats = counters.snapshot();
    assert_eq!(stats.frames_encoded, 10);
    assert_eq!(stats.samples_sent, 20, "samples, not frames, are counted");
    assert_eq!(stats.samples_dropped, 0);
}

#[test]
fn a_missing_hardware_encoder_stops_the_pipeline_instead_of_spinning() {
    let mut source = ScriptedSource::new(10);
    let mut encoder = NoHardwareEncoder;
    let sink = BudgetSink::accepting(u64::MAX);
    let counters = AgentCounters::default();
    let stop = AtomicBool::new(false);

    let reason = run_pipeline(&mut source, &mut encoder, &sink, &counters, &stop);

    assert!(
        matches!(reason, ExitReason::EncoderUnavailable),
        "no hardware encoder must be a terminal reason, not a per-frame retry"
    );
    let stats = counters.snapshot();
    assert_eq!(
        stats.frames_captured, 1,
        "the first frame attempts the build"
    );
    assert_eq!(stats.frames_encoded, 0);
    assert_eq!(stats.encode_errors, 1);
}

#[test]
fn is_running_becomes_false_when_the_source_ends() {
    let (done_tx, done_rx) = sync_channel(1);
    let mut pipeline = AgentPipeline::start(
        FailingSource,
        || ScriptedEncoder::new(1),
        ExitNotifier { done: done_tx },
    )
    .expect("start the pipeline");

    // The source fails on its first poll, so the pipeline ends without any caller action. Wait for
    // the encode thread to drop its sink, bounded so a regression fails instead of hanging.
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the pipeline must reach the end of its loop on its own");

    // The thread has reported it is unwinding; `stop` joins the already-finished thread, which
    // makes `is_running`/`exit_reason` deterministic instead of racing its final scheduler slice.
    pipeline.stop();
    assert!(
        !pipeline.is_running(),
        "the bin must be able to observe a pipeline that stopped on its own"
    );
    assert!(matches!(
        pipeline.exit_reason(),
        Some(ExitReason::SourceFailed(CaptureError::CaptureThreadGone))
    ));
}

#[test]
fn a_post_switch_rebuild_failure_ends_the_pipeline_and_is_counted() {
    let mut source = ScriptedSource::new(10);
    let mut encoder = SwitchFailingEncoder { reported: false };
    let sink = BudgetSink::accepting(u64::MAX);
    let counters = AgentCounters::default();
    let stop = AtomicBool::new(false);

    let reason = run_pipeline(&mut source, &mut encoder, &sink, &counters, &stop);

    assert!(
        matches!(reason, ExitReason::DisplaySwitchFailed),
        "a failed rebuild after the switch must end the pipeline, not spin"
    );
    let stats = counters.snapshot();
    assert_eq!(stats.display_switch_failures, 1);
    assert_eq!(stats.frames_captured, 1);
    assert_eq!(
        stats.frames_encoded, 0,
        "the terminal frame produced no encodable stream and must not count as encoded"
    );
    assert_eq!(stats.samples_sent, 0);
}

#[test]
fn stop_joins_the_encode_thread_promptly_and_is_idempotent() {
    let mut pipeline = AgentPipeline::start(
        IdleSource,
        || ScriptedEncoder::new(1),
        BudgetSink::accepting(0),
    )
    .expect("start the pipeline");

    let started = Instant::now();
    pipeline.stop();
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_millis(100),
        "stop must not wait for a frame; took {elapsed:?}"
    );
    assert!(matches!(pipeline.exit_reason(), Some(ExitReason::Stopped)));
    assert_eq!(pipeline.stats().frames_captured, 0);

    // A second stop must not hang or lose the recorded exit reason.
    pipeline.stop();
    assert!(matches!(pipeline.exit_reason(), Some(ExitReason::Stopped)));
}

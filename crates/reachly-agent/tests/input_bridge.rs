//! Behaviour of the agent's ctrl → `SendInput` bridge, verified without a desktop.
//!
//! The bridge reads encoded records from a [`reachly_session::CtrlReceiver`] and hands decoded
//! events to a [`reachly_input_win::Injector`]. Both sides are fakes here:
//!
//! - the receiver is [`CtrlReceiver::new`] over a scripted [`CtrlRecv`] that replays records and
//!   advances a [`FakeClock`], so the rate limit is deterministic without sleeping;
//! - the injector is [`CountingInjector`], which records what would have been injected and how
//!   often `release_all` ran (the real `SendInput` path is exercised only on a desktop).
//!
//! Nothing here needs a winit window, a GPU, Media Foundation or a WebRTC connection.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use reachly_agent::AgentCounters;
use reachly_agent::input::{Clock, DEFAULT_MAX_EVENTS_PER_SEC, InputBridge};
use reachly_input_win::{CountingInjector, Injector, InputError};
use reachly_protocol::input::{self, InputEvent};
use reachly_session::{CtrlReceiver, CtrlRecv};

/// A clock the test moves forward explicitly.
///
/// The bridge only needs a monotonic instant; the fake starts at `Instant::now()` and adds an
/// offset that the scripted receiver advances before delivering a record.
#[derive(Debug)]
struct FakeClock {
    base: Instant,
    offset_nanos: AtomicU64,
}

impl FakeClock {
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

impl Clock for FakeClock {
    fn now(&self) -> Instant {
        self.base + Duration::from_nanos(self.offset_nanos.load(Ordering::Relaxed))
    }
}

/// One scripted delivery: advance the clock, hand over one record, optionally stop the bridge.
struct Step {
    advance: Duration,
    record: Bytes,
    stop_after: bool,
}

impl Step {
    /// Stop the bridge as soon as this record has been handled.
    fn and_stop(mut self) -> Self {
        self.stop_after = true;
        self
    }
}

/// Replays a script of records, then reports the channel closed (`None`).
struct ScriptedReceiver {
    clock: Arc<FakeClock>,
    stop: Arc<AtomicBool>,
    steps: VecDeque<Step>,
}

#[async_trait::async_trait]
impl CtrlRecv for ScriptedReceiver {
    async fn recv(&mut self) -> Option<Bytes> {
        let step = self.steps.pop_front()?;
        self.clock.advance(step.advance);
        if step.stop_after {
            self.stop.store(true, Ordering::Release);
        }
        Some(step.record)
    }
}

/// Encode one event exactly as the controller does (one record per ctrl message).
fn record(event: &InputEvent) -> Bytes {
    let mut buffer = BytesMut::new();
    input::encode(event, &mut buffer);
    buffer.freeze()
}

fn step(event: InputEvent) -> Step {
    Step {
        advance: Duration::ZERO,
        record: record(&event),
        stop_after: false,
    }
}

/// A record delivered `advance` after the previous one.
fn step_after(advance: Duration, event: InputEvent) -> Step {
    Step {
        advance,
        record: record(&event),
        stop_after: false,
    }
}

/// A raw (possibly malformed) record.
fn raw_step(record: Bytes) -> Step {
    Step {
        advance: Duration::ZERO,
        record,
        stop_after: false,
    }
}

/// Build the receiver half of the bridge from a script.
fn scripted(clock: &Arc<FakeClock>, stop: &Arc<AtomicBool>, steps: Vec<Step>) -> CtrlReceiver {
    CtrlReceiver::new(Box::new(ScriptedReceiver {
        clock: Arc::clone(clock),
        stop: Arc::clone(stop),
        steps: steps.into(),
    }))
}

/// An injector that refuses every event, like an injection thread outside the input desktop.
#[derive(Default)]
struct FailingInjector {
    release_calls: usize,
}

impl FailingInjector {
    fn release_calls(&self) -> usize {
        self.release_calls
    }
}

impl Injector for FailingInjector {
    fn inject(&mut self, _event: InputEvent) -> Result<(), InputError> {
        Err(InputError::SendInput {
            expected: 1,
            inserted: 0,
            code: 5,
        })
    }

    fn release_all(&mut self) -> Result<(), InputError> {
        self.release_calls += 1;
        Ok(())
    }
}

fn move_event(x: u16, y: u16) -> InputEvent {
    InputEvent::Move { x, y }
}

fn key_event(scancode: u16, down: bool) -> InputEvent {
    InputEvent::Key {
        scancode,
        extended: false,
        down,
    }
}

#[tokio::test]
async fn every_decoded_event_is_injected_in_order_and_counted() {
    // Three records, no held keys, then the channel closes.
    let clock = FakeClock::new();
    let stop = Arc::new(AtomicBool::new(false));
    let events = [
        move_event(100, 200),
        InputEvent::Wheel {
            delta: -120,
            horizontal: false,
        },
        move_event(300, 400),
    ];
    let receiver = scripted(&clock, &stop, events.iter().copied().map(step).collect());

    let counters = Arc::new(AgentCounters::new());
    let mut bridge = InputBridge::new(CountingInjector::new(), 100)
        .with_clock(clock)
        .with_counters(Arc::clone(&counters));
    bridge
        .run(receiver, Arc::clone(&stop))
        .await
        .expect("a well-formed script must not fail the bridge");

    assert_eq!(bridge.injector().events(), events.as_slice());
    assert_eq!(
        bridge.injector().release_all_calls(),
        1,
        "released once at the end"
    );
    let stats = counters.snapshot();
    assert_eq!(stats.input_events_applied, 3);
    assert_eq!(stats.input_events_dropped, 0);
    assert_eq!(stats.input_events_invalid, 0);
}

#[tokio::test]
async fn events_over_the_rate_limit_are_dropped_and_counted() {
    // Five moves at the same instant, a budget of two per second: the bucket starts full.
    let clock = FakeClock::new();
    let stop = Arc::new(AtomicBool::new(false));
    let steps = (0..5).map(|index| step(move_event(index, index))).collect();
    let receiver = scripted(&clock, &stop, steps);

    let counters = Arc::new(AgentCounters::new());
    let mut bridge = InputBridge::new(CountingInjector::new(), 2)
        .with_clock(clock)
        .with_counters(Arc::clone(&counters));
    bridge
        .run(receiver, Arc::clone(&stop))
        .await
        .expect("dropping input is not an error");

    assert_eq!(bridge.injector().events().len(), 2);
    assert_eq!(
        bridge.injector().events(),
        [move_event(0, 0), move_event(1, 1)].as_slice()
    );
    let stats = counters.snapshot();
    assert_eq!(stats.input_events_applied, 2);
    assert_eq!(stats.input_events_dropped, 3);
}

#[tokio::test]
async fn the_budget_refills_as_time_passes() {
    // Two at t=0 fill the bucket; the third is dropped; one second later two tokens are back.
    let clock = FakeClock::new();
    let stop = Arc::new(AtomicBool::new(false));
    let steps = vec![
        step(move_event(1, 1)),
        step(move_event(2, 2)),
        step(move_event(3, 3)),
        step_after(Duration::from_secs(1), move_event(4, 4)),
        step(move_event(5, 5)),
    ];
    let receiver = scripted(&clock, &stop, steps);

    let counters = Arc::new(AgentCounters::new());
    let mut bridge = InputBridge::new(CountingInjector::new(), 2)
        .with_clock(clock)
        .with_counters(Arc::clone(&counters));
    bridge
        .run(receiver, Arc::clone(&stop))
        .await
        .expect("dropping input is not an error");

    let stats = counters.snapshot();
    assert_eq!(
        stats.input_events_applied, 4,
        "two before the refill, two after"
    );
    assert_eq!(stats.input_events_dropped, 1);
    let applied: Vec<InputEvent> = bridge.injector().events().to_vec();
    assert_eq!(
        applied,
        vec![
            move_event(1, 1),
            move_event(2, 2),
            move_event(4, 4),
            move_event(5, 5)
        ]
    );
}

#[tokio::test]
async fn stopping_releases_every_held_key_exactly_once() {
    let clock = FakeClock::new();
    let stop = Arc::new(AtomicBool::new(false));
    let steps = vec![
        step(key_event(0x1E, true)),
        step(key_event(0x30, true)).and_stop(),
    ];
    let receiver = scripted(&clock, &stop, steps);

    let mut bridge = InputBridge::new(CountingInjector::new(), 100).with_clock(clock);
    bridge
        .run(receiver, Arc::clone(&stop))
        .await
        .expect("a stop is a normal end");

    assert_eq!(
        bridge.injector().release_all_calls(),
        1,
        "exactly one release on stop"
    );
    assert_eq!(
        bridge.injector().events(),
        [
            key_event(0x1E, true),
            key_event(0x30, true),
            key_event(0x1E, false),
            key_event(0x30, false),
        ]
        .as_slice(),
        "both keys must be released when the bridge stops"
    );
}

#[tokio::test]
async fn a_release_all_is_applied_even_when_the_budget_is_exhausted() {
    // Budget 1: the second key press is over budget and dropped, the ReleaseAll must still run.
    let clock = FakeClock::new();
    let stop = Arc::new(AtomicBool::new(false));
    let steps = vec![
        step(key_event(0x1E, true)),
        step(key_event(0x30, true)),
        step(InputEvent::ReleaseAll).and_stop(),
    ];
    let receiver = scripted(&clock, &stop, steps);

    let mut bridge = InputBridge::new(CountingInjector::new(), 1).with_clock(clock);
    bridge
        .run(receiver, Arc::clone(&stop))
        .await
        .expect("dropping input is not an error");

    // The wire ReleaseAll counts once, the bridge's own end-of-run release counts once.
    assert_eq!(
        bridge.injector().release_all_calls(),
        2,
        "a ReleaseAll over budget must not be dropped"
    );
    assert_eq!(
        bridge.injector().events(),
        [key_event(0x1E, true), key_event(0x1E, false)].as_slice(),
        "the over-budget key press must never be injected, the first key must be released"
    );
}

#[tokio::test]
async fn malformed_records_are_counted_and_skipped_without_panicking() {
    let clock = FakeClock::new();
    let stop = Arc::new(AtomicBool::new(false));
    let steps = vec![
        raw_step(Bytes::new()),
        // kind 9 stays unknown: kinds 6..=8 are the M4 control records.
        raw_step(Bytes::from_static(&[9])),
        raw_step(record(&move_event(1, 2)).slice(0..2)),
        step(move_event(7, 8)),
    ];
    let receiver = scripted(&clock, &stop, steps);

    let counters = Arc::new(AgentCounters::new());
    let mut bridge = InputBridge::new(CountingInjector::new(), 100)
        .with_clock(clock)
        .with_counters(Arc::clone(&counters));
    bridge
        .run(receiver, Arc::clone(&stop))
        .await
        .expect("a malformed record is not fatal");

    let stats = counters.snapshot();
    assert_eq!(stats.input_events_invalid, 3);
    assert_eq!(stats.input_events_applied, 1);
    assert_eq!(bridge.injector().events(), [move_event(7, 8)].as_slice());
}

#[tokio::test]
async fn a_stop_that_arrives_before_the_first_record_still_releases_once() {
    // Session teardown can set the flag before the bridge got its first message: nothing must be
    // injected, but the injector must still be told to release (it may hold state from a previous
    // run only in theory; being explicit here keeps the "exactly once" contract total).
    let clock = FakeClock::new();
    let stop = Arc::new(AtomicBool::new(true));
    let receiver = scripted(&clock, &stop, vec![step(move_event(1, 1))]);

    let mut bridge = InputBridge::new(CountingInjector::new(), 100).with_clock(clock);
    bridge
        .run(receiver, Arc::clone(&stop))
        .await
        .expect("a stop is a normal end");

    assert!(bridge.injector().events().is_empty());
    assert_eq!(bridge.injector().release_all_calls(), 1);
}

#[tokio::test]
async fn an_injection_failure_ends_the_bridge_and_still_releases_held_input() {
    let clock = FakeClock::new();
    let stop = Arc::new(AtomicBool::new(false));
    let steps = vec![step(move_event(1, 1)), step(move_event(2, 2))];
    let receiver = scripted(&clock, &stop, steps);

    let mut bridge = InputBridge::new(FailingInjector::default(), 100).with_clock(clock);
    let error = bridge
        .run(receiver, Arc::clone(&stop))
        .await
        .expect_err("an injector failure must surface to the session owner");

    assert!(matches!(error, InputError::SendInput { inserted: 0, .. }));
    assert_eq!(
        bridge.injector().release_calls(),
        1,
        "every exit path releases held input exactly once"
    );
}

#[tokio::test]
async fn the_default_budget_is_the_documented_one() {
    // The decision is documented in the module: 1000 events/s is far above a human's input rate
    // and far below what would overload SendInput on the controlled machine.
    assert_eq!(DEFAULT_MAX_EVENTS_PER_SEC, 1_000);
}

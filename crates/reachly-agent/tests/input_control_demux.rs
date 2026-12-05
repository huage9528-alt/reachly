//! M4 ctrl demultiplexing: input vs session control, out-of-range display indices, peer records.
//!
//! Everything here runs without a desktop: the router is pure, the bridge is driven by a scripted
//! [`CtrlRecv`] and a [`CountingInjector`], and the display list is a fake `Vec<Display>`.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use reachly_agent::control::{ControlAction, ControlSlot, CtrlRoute, CtrlRouter};
use reachly_agent::input::{Clock, InputBridge};
use reachly_agent::{AgentCounters, select_display};
use reachly_capture_win::display::{Display, DisplayId};
use reachly_input_win::CountingInjector;
use reachly_protocol::input::{self, InputEvent};
use reachly_session::{CtrlReceiver, CtrlRecv};

/// A monotonic clock the test advances explicitly (the bridge's rate limiter needs one).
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
}

impl Clock for FakeClock {
    fn now(&self) -> Instant {
        self.base + Duration::from_nanos(self.offset_nanos.load(Ordering::Relaxed))
    }
}

/// Replays a fixed script of records, then reports the channel closed (`None`).
struct ScriptedReceiver {
    records: VecDeque<Bytes>,
}

#[async_trait::async_trait]
impl CtrlRecv for ScriptedReceiver {
    async fn recv(&mut self) -> Option<Bytes> {
        self.records.pop_front()
    }
}

fn encoded(event: &InputEvent) -> Bytes {
    let mut buffer = BytesMut::new();
    input::encode(event, &mut buffer);
    buffer.freeze()
}

fn scripted(records: impl IntoIterator<Item = Bytes>) -> CtrlReceiver {
    CtrlReceiver::new(Box::new(ScriptedReceiver {
        records: records.into_iter().collect(),
    }))
}

fn fake_displays(count: usize) -> Vec<Display> {
    (0..count)
        .map(|index| Display {
            id: DisplayId(index + 1),
            name: format!("fake-display-{index}"),
            width: 1_280,
            height: 720,
            is_primary: index == 0,
            is_virtual: false,
            adapter_luid: 0,
        })
        .collect()
}

#[test]
fn the_router_splits_input_from_control_records() {
    let counters = Arc::new(AgentCounters::new());
    let mut router = CtrlRouter::with_counters(Arc::clone(&counters));

    let moves = InputEvent::Move { x: 10, y: 20 };
    assert_eq!(router.route(&encoded(&moves)), CtrlRoute::Input(moves));
    assert_eq!(
        router.route(&encoded(&InputEvent::SelectDisplay { index: 1 })),
        CtrlRoute::Control(ControlAction::SelectDisplay { index: 1 })
    );
    assert_eq!(
        router.route(&encoded(&InputEvent::RequestKeyframe)),
        CtrlRoute::Control(ControlAction::RequestKeyframe)
    );
    // The agent is the DisplayList sender; a peer-sent one is neither input nor an action.
    assert_eq!(
        router.route(&encoded(&InputEvent::DisplayList {
            active: 1,
            count: 2
        })),
        CtrlRoute::Ignored
    );
    assert_eq!(router.route(&[9]), CtrlRoute::Malformed);

    let stats = counters.snapshot();
    assert_eq!(stats.input_events_invalid, 1);
    assert_eq!(stats.control_records_ignored, 1);
    assert_eq!(stats.input_events_applied, 0);
}

#[test]
fn an_out_of_range_display_index_is_dropped_when_handled() {
    let displays = fake_displays(2);
    let counters = AgentCounters::new();

    // In range: the exact display the index names.
    assert_eq!(
        select_display(&displays, 0).map(|display| display.name),
        Some("fake-display-0".to_owned())
    );
    assert_eq!(
        select_display(&displays, 1).map(|display| display.name),
        Some("fake-display-1".to_owned())
    );

    // Out of range: dropped and counted, never clamped onto another monitor.
    for requested in [2u8, 3, u8::MAX] {
        if select_display(&displays, requested).is_none() {
            counters.record_control_ignored();
        }
    }
    assert_eq!(counters.snapshot().control_records_ignored, 3);

    // A single-display machine rejects index 1 even though that is a valid "second" position.
    assert!(select_display(&fake_displays(1), 1).is_none());
}

#[tokio::test]
async fn the_bridge_injects_input_only_and_forwards_control_actions() {
    let clock = FakeClock::new();
    let stop = Arc::new(AtomicBool::new(false));
    let events = [
        InputEvent::Move { x: 1, y: 1 },
        InputEvent::SelectDisplay { index: 1 },
        InputEvent::RequestKeyframe,
        // A confused peer echoing the agent's own display list: ignored, not forwarded.
        InputEvent::DisplayList {
            active: 0,
            count: 2,
        },
        InputEvent::Move { x: 2, y: 2 },
    ];
    let receiver = scripted(events.iter().map(encoded));
    let counters = Arc::new(AgentCounters::new());
    let control = Arc::new(ControlSlot::new());

    let mut bridge = InputBridge::new(CountingInjector::new(), 100)
        .with_clock(clock)
        .with_counters(Arc::clone(&counters))
        .with_control_slot(Arc::clone(&control));
    bridge
        .run(receiver, Arc::clone(&stop))
        .await
        .expect("control records must not fail the input bridge");

    // The injector saw exactly the two input events, in order — no SelectDisplay/DisplayList ever
    // reaches SendInput.
    assert_eq!(
        bridge.injector().events(),
        [
            InputEvent::Move { x: 1, y: 1 },
            InputEvent::Move { x: 2, y: 2 },
        ]
        .as_slice()
    );

    // The bounded slot holds the newest display request; the later best-effort keyframe request
    // did not discard it (it is dropped and counted as ignored).
    assert_eq!(
        control.try_take(),
        Some(ControlAction::SelectDisplay { index: 1 })
    );
    assert_eq!(control.pending_len(), 0);

    let stats = counters.snapshot();
    assert_eq!(stats.input_events_applied, 2);
    assert_eq!(
        stats.control_records_ignored, 2,
        "the peer-sent DisplayList and the keyframe request dropped behind the display switch"
    );
}

#[tokio::test]
async fn a_control_flood_is_rate_limited_and_the_slot_never_grows() {
    let clock = FakeClock::new();
    let stop = Arc::new(AtomicBool::new(false));
    // 100 rapid SelectDisplay records in one burst; the fake clock does not advance, so the
    // control bucket starts with 10 tokens and the rest are dropped by the rate limit.
    let events: Vec<_> = (0..100u8)
        .map(|index| InputEvent::SelectDisplay { index })
        .collect();
    let receiver = scripted(events.iter().map(encoded));
    let counters = Arc::new(AgentCounters::new());
    let control = Arc::new(ControlSlot::new());
    let mut bridge = InputBridge::new(CountingInjector::new(), 100)
        .with_clock(clock)
        .with_counters(Arc::clone(&counters))
        .with_control_slot(Arc::clone(&control));
    bridge
        .run(receiver, Arc::clone(&stop))
        .await
        .expect("a control flood is not an input failure");

    assert!(
        control.pending_len() <= 1,
        "the bounded slot can never hold more than one action"
    );
    assert_eq!(
        control.replaced(),
        9,
        "the ten accepted records collapse onto the newest accepted index"
    );
    assert_eq!(
        control.try_take(),
        Some(ControlAction::SelectDisplay { index: 9 })
    );
    assert_eq!(
        counters.snapshot().control_records_dropped,
        90,
        "records over the 10/s budget are dropped and counted"
    );
}

#[tokio::test]
async fn a_bridge_without_a_session_counts_control_records_as_ignored() {
    let clock = FakeClock::new();
    let stop = Arc::new(AtomicBool::new(false));
    let events = [
        InputEvent::Move { x: 3, y: 3 },
        InputEvent::SelectDisplay { index: 0 },
        InputEvent::RequestKeyframe,
    ];
    let receiver = scripted(events.iter().map(encoded));
    let counters = Arc::new(AgentCounters::new());

    let mut bridge = InputBridge::new(CountingInjector::new(), 100)
        .with_clock(clock)
        .with_counters(Arc::clone(&counters));
    bridge
        .run(receiver, Arc::clone(&stop))
        .await
        .expect("a missing control sink is not an injection failure");

    assert_eq!(
        bridge.injector().events(),
        [InputEvent::Move { x: 3, y: 3 }].as_slice()
    );
    assert_eq!(counters.snapshot().control_records_ignored, 2);
}

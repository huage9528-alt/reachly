//! Pure semantics tests for the controller's decode-to-present pipeline.
//!
//! These tests must pass on a machine **without a GPU and without a desktop**: they only cover the
//! latest-frame slot (the async receiver / pipeline-thread handoff) and the plain-data statistics
//! snapshot. Anything that touches D3D11, Media Foundation or a window lives behind `#[ignore]` in
//! `src/pipeline.rs` (or in the `render_probe` manual smoke test).

use std::sync::Arc;
use std::sync::mpsc;
use std::time::Instant;

use reachly_controller::pipeline::{ControllerStats, LatestSlot};
use reachly_transport::AccessUnit;

/// The canonical latest-wins contract: the second write replaces the first before anyone reads it.
#[test]
fn storing_twice_keeps_only_the_latest_value() {
    let slot: LatestSlot<&'static str> = LatestSlot::new();
    slot.store("first");
    slot.store("second");

    assert_eq!(
        slot.take(),
        Some("second"),
        "the slot must only ever expose the newest value"
    );
    assert_eq!(slot.take(), None, "a value may not be delivered twice");
}

/// Taking empties the slot: the pipeline thread can only present each frame once.
#[test]
fn taking_a_value_consumes_it() {
    let slot = LatestSlot::new();
    slot.store(7u32);
    assert!(!slot.is_empty());

    assert_eq!(slot.take(), Some(7));
    assert!(slot.is_empty());
    assert_eq!(slot.take(), None);
}

/// Overwriting counts only values that were still waiting: `take`-then-`store` is not a loss.
#[test]
fn overwriting_counts_only_unconsumed_values() {
    let slot = LatestSlot::new();
    slot.store(1u32);
    slot.store(2u32);
    assert_eq!(slot.overwritten(), 1, "the first value was replaced unseen");

    assert_eq!(slot.take(), Some(2));
    slot.store(3u32);
    assert_eq!(
        slot.overwritten(),
        1,
        "a store into an empty slot loses nothing"
    );
    assert_eq!(slot.take(), Some(3));
    assert_eq!(slot.overwritten(), 1);
}

/// The counters answer "how much did the network publish" and "how much did the renderer miss".
#[test]
fn counters_track_stores_takes_and_overwrites() {
    let slot = LatestSlot::new();
    assert_eq!((slot.stored(), slot.taken(), slot.overwritten()), (0, 0, 0));

    slot.store(1u32);
    slot.store(2u32);
    slot.store(3u32);
    assert_eq!(slot.stored(), 3);
    assert_eq!(slot.taken(), 0);
    assert_eq!(slot.overwritten(), 2, "values 1 and 2 were never read");

    assert_eq!(slot.take(), Some(3));
    assert_eq!(slot.taken(), 1);
    assert_eq!(slot.overwritten(), 2);
}

/// The real payload type: `Arc<AccessUnit>` handed over by the tokio receiver task.
#[test]
fn an_access_unit_travels_through_the_slot() {
    let slot: LatestSlot<Arc<AccessUnit>> = LatestSlot::new();
    slot.store(Arc::new(AccessUnit {
        data: vec![0x00, 0x00, 0x00, 0x01, 0x65],
        received_at: Instant::now(),
    }));
    let unit = slot.take().expect("the stored access unit");
    assert_eq!(unit.data, [0x00, 0x00, 0x00, 0x01, 0x65]);
    assert_eq!(slot.taken(), 1);
}

/// The tokio receiver task and the pipeline thread share one `Arc<LatestSlot<..>>`.
#[test]
fn the_slot_can_be_shared_across_threads() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<LatestSlot<Arc<AccessUnit>>>();

    let slot = Arc::new(LatestSlot::new());
    let producer = Arc::clone(&slot);
    let (stored, stored_rx) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        producer.store(42u32);
        // Signals after the store: the channel gives the deterministic ordering the test needs
        // (no sleeps, no polling).
        stored.send(()).expect("signal the store");
    });
    stored_rx.recv().expect("the store happened");
    thread.join().expect("the producer thread");

    assert_eq!(slot.take(), Some(42));
}

/// Task 8 reads `ControllerStats` before the first frame; every field must be well defined then.
#[test]
fn statistics_start_empty() {
    let stats = ControllerStats::default();
    assert_eq!(stats.frames_presented, 0);
    assert_eq!(stats.frames_dropped, 0);
    assert_eq!(stats.frames_decoded, 0);
    assert_eq!(stats.overwritten, 0);
    assert_eq!(stats.decode_p50_ms, 0.0);
    assert_eq!(stats.decode_p95_ms, 0.0);
    assert_eq!(stats.backend, None);
}

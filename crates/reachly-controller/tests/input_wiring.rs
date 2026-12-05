//! GPU-free tests for the controller's input wiring.
//!
//! These tests must pass on a machine **without a GPU and without a desktop**: the window's
//! focus/`ReleaseAll` contract is exercised through [`InputBuffer`] (the pure state machine behind
//! `Window::take_input_events`), and the forwarder tests drive [`InputForwarder`] with a small
//! bounded channel. No window, D3D11 device, decoder or network is involved.

use bytes::Bytes;
use reachly_controller::input::{InputForwarder, MAX_STASHED_RECORDS};
use reachly_controller::window::InputBuffer;
use reachly_controller::{TEST_INPUT_SCRIPT, feed_test_input};
use reachly_protocol::input::{self, Button, InputEvent, MAX_EVENT_SIZE};
use tokio::sync::mpsc;

fn move_event(x: u16, y: u16) -> InputEvent {
    InputEvent::Move { x, y }
}

fn button(button: Button, down: bool) -> InputEvent {
    InputEvent::Button { button, down }
}

fn key(scancode: u16, down: bool) -> InputEvent {
    InputEvent::Key {
        scancode,
        extended: false,
        down,
    }
}

/// Drain everything the writer task would have seen so far.
fn drain_records(receiver: &mut mpsc::Receiver<Bytes>) -> Vec<Bytes> {
    let mut records = Vec::new();
    while let Ok(record) = receiver.try_recv() {
        records.push(record);
    }
    records
}

/// `take_input_events` returns exactly one `ReleaseAll` after a focus loss, exactly once.
#[test]
fn losing_focus_emits_exactly_one_release_all() {
    let mut buffer = InputBuffer::new();
    buffer.on_focus_gained();
    buffer.push(button(Button::Left, true));
    assert_eq!(buffer.take(), vec![button(Button::Left, true)]);

    buffer.on_focus_lost();
    assert_eq!(
        buffer.take(),
        vec![InputEvent::ReleaseAll],
        "a focus loss must release every held key and button"
    );
    assert!(
        buffer.take().is_empty(),
        "the release must not be repeated on the next pump"
    );

    buffer.on_focus_lost();
    assert!(
        buffer.take().is_empty(),
        "a second focus loss while already unfocused is not a new release"
    );
}

/// Events captured before the focus loss are delivered first, then the single `ReleaseAll`.
#[test]
fn pending_events_are_delivered_before_the_release_all() {
    let mut buffer = InputBuffer::new();
    buffer.on_focus_gained();
    buffer.push(move_event(10, 20));
    buffer.push(button(Button::Right, true));

    buffer.on_focus_lost();
    assert_eq!(
        buffer.take(),
        vec![
            move_event(10, 20),
            button(Button::Right, true),
            InputEvent::ReleaseAll,
        ],
        "the release must come after the input it releases"
    );
}

/// A focus loss and regain in the same frame must not move the release behind the new events.
#[test]
fn a_release_stays_before_events_captured_after_focus_returns() {
    let mut buffer = InputBuffer::new();
    buffer.on_focus_gained();
    buffer.push(move_event(1, 1));
    buffer.on_focus_lost();
    buffer.on_focus_gained();
    buffer.push(button(Button::Left, true));

    assert_eq!(
        buffer.take(),
        vec![
            move_event(1, 1),
            InputEvent::ReleaseAll,
            button(Button::Left, true),
        ],
        "the release was enqueued at focus-loss time, so new input is ordered behind it"
    );
    assert!(
        buffer.take().is_empty(),
        "the release must not be repeated after the next take"
    );
}

/// While the window is unfocused nothing is captured and nothing is delivered.
#[test]
fn no_events_are_captured_or_delivered_while_unfocused() {
    let mut buffer = InputBuffer::new();
    buffer.on_focus_gained();
    buffer.on_focus_lost();
    assert_eq!(buffer.take(), vec![InputEvent::ReleaseAll]);

    buffer.push(move_event(1, 2));
    buffer.push(button(Button::Left, true));
    assert!(
        buffer.take().is_empty(),
        "an unfocused window must not forward input to the agent"
    );
    assert_eq!(
        buffer.dropped_unfocused(),
        2,
        "unfocused input is discarded, not buffered for later"
    );
    assert!(!buffer.is_focused());

    buffer.on_focus_gained();
    buffer.push(move_event(3, 4));
    assert_eq!(
        buffer.take(),
        vec![move_event(3, 4)],
        "input flows again once focus returns"
    );
}

/// The coalescer keeps only the latest move and never reorders around non-move events.
#[test]
fn the_forwarder_coalesces_moves_and_preserves_event_order() {
    let (mut forwarder, mut receiver) = InputForwarder::bounded();
    forwarder.on_events(vec![
        move_event(1, 1),
        move_event(2, 2),
        button(Button::Left, true),
        move_event(3, 3),
        key(0x1E, true),
    ]);

    let events: Vec<InputEvent> = drain_records(&mut receiver)
        .iter()
        .map(|record| input::decode(record.as_ref()).expect("exactly one encoded record"))
        .collect();
    assert_eq!(
        events,
        vec![
            move_event(2, 2),
            button(Button::Left, true),
            move_event(3, 3),
            key(0x1E, true),
        ],
        "the move before a click must be the latest one, and nothing may be reordered"
    );
    let stats = forwarder.stats();
    assert_eq!(stats.sent, 4);
    assert_eq!(stats.dropped_moves, 0, "coalescing is not a loss");
    assert_eq!(stats.dropped_events, 0);
}

/// A full queue drops moves (the next one carries the position) but never the `ReleaseAll`.
#[test]
fn a_full_queue_drops_moves_but_still_delivers_the_release_all() {
    let (sender, mut receiver) = mpsc::channel(2);
    sender
        .try_send(Bytes::from_static(&[0]))
        .expect("the first slot");
    sender
        .try_send(Bytes::from_static(&[0]))
        .expect("the second slot");
    let mut forwarder = InputForwarder::new(sender);

    forwarder.on_events(vec![move_event(1, 1), move_event(2, 2)]);
    assert_eq!(forwarder.stats().sent, 0, "the queue is full");
    assert_eq!(
        forwarder.stats().dropped_moves,
        1,
        "the two moves coalesced into one record, and that record was dropped"
    );

    // A click and a release cannot be dropped: they are held until there is room.
    forwarder.on_events(vec![button(Button::Left, true), InputEvent::ReleaseAll]);
    assert_eq!(forwarder.stats().sent, 0);
    assert_eq!(
        forwarder.stats().dropped_events,
        0,
        "a held event is not a dropped event"
    );

    // The writer drains two records; the next forward retries what was held, in order.
    let _ = receiver.try_recv().expect("a slot");
    let _ = receiver.try_recv().expect("a slot");
    forwarder.on_events(Vec::new());
    assert_eq!(forwarder.stats().sent, 2, "the held events were queued");

    let held_button = receiver.try_recv().expect("the click");
    let held_release = receiver.try_recv().expect("the release");
    assert_eq!(
        input::decode(held_button.as_ref()).expect("one record"),
        button(Button::Left, true)
    );
    assert_eq!(
        input::decode(held_release.as_ref()).expect("one record"),
        InputEvent::ReleaseAll
    );
}

/// Beyond the bounded hold queue the forwarder counts the events it cannot keep.
#[test]
fn a_full_queue_counts_events_beyond_the_held_backlog() {
    let (sender, mut receiver) = mpsc::channel(1);
    sender
        .try_send(Bytes::from_static(&[0]))
        .expect("the only slot");
    let mut forwarder = InputForwarder::new(sender);

    let overflow = 4;
    let events: Vec<InputEvent> = (0..MAX_STASHED_RECORDS + overflow)
        .map(|index| key(index as u16, true))
        .collect();
    forwarder.on_events(events);
    assert_eq!(forwarder.stats().sent, 0);
    assert_eq!(
        forwarder.stats().dropped_events as usize,
        overflow,
        "only the backlog overflow is lost"
    );

    // Draining the queue lets the oldest held events go first.
    for _ in 0..MAX_STASHED_RECORDS {
        let _ = receiver.try_recv().expect("a held record");
        forwarder.on_events(Vec::new());
    }
    assert_eq!(forwarder.stats().sent as usize, MAX_STASHED_RECORDS);
}

/// One `encode` call per message: every ctrl record decodes as exactly one event.
#[test]
fn every_ctrl_message_carries_exactly_one_encoded_record() {
    for event in [
        move_event(0, 65_535),
        button(Button::X2, false),
        InputEvent::Wheel {
            delta: -120,
            horizontal: true,
        },
        key(0x48, true),
        InputEvent::ReleaseAll,
    ] {
        let (mut forwarder, mut receiver) = InputForwarder::bounded();
        forwarder.on_events(vec![event]);

        let records = drain_records(&mut receiver);
        assert_eq!(records.len(), 1, "one event must be one ctrl message");
        assert!(records[0].len() <= MAX_EVENT_SIZE);
        assert_eq!(
            input::decode(records[0].as_ref()).expect("exactly one record"),
            event
        );
    }
}

/// The session-end record is a standalone `ReleaseAll`.
#[test]
fn the_session_end_record_is_a_release_all() {
    let record = InputForwarder::release_all_record();
    assert_eq!(
        input::decode(record.as_ref()).expect("one record"),
        InputEvent::ReleaseAll
    );
}

/// The `--test-input` hook feeds every scripted event through the production forwarder in order.
///
/// One `on_events` call per event is what lets the two `Move`s both reach the wire: a single batch
/// would coalesce them into the last move and silently halve the script.
#[test]
fn the_acceptance_script_feeds_every_event_in_order() {
    let (mut forwarder, mut receiver) = InputForwarder::bounded();
    feed_test_input(&mut forwarder);

    let events: Vec<InputEvent> = drain_records(&mut receiver)
        .iter()
        .map(|record| input::decode(record.as_ref()).expect("exactly one encoded record"))
        .collect();
    assert_eq!(
        events,
        TEST_INPUT_SCRIPT.to_vec(),
        "the script must reach the wire unchanged and in order"
    );
    let stats = forwarder.stats();
    assert_eq!(stats.sent, TEST_INPUT_SCRIPT.len() as u64);
    assert_eq!(stats.dropped_moves, 0);
    assert_eq!(stats.dropped_events, 0);
}

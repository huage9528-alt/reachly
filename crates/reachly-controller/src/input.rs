//! Forwarding captured window input to the agent over the `ctrl` DataChannel.
//!
//! The window thread captures raw input ([`crate::window::Window::take_input_events`]) and must
//! never block on the network, so the path is split in two:
//!
//! ```text
//! window thread: InputBuffer -> Coalescer -> encode -> bounded mpsc (32)
//! tokio task   : mpsc -> CtrlSender::send (ordered + reliable DataChannel)
//! ```
//!
//! [`InputForwarder`] owns the window-thread half: it coalesces moves, encodes one record per
//! message and hands the bytes to the bounded queue with `try_send`. A tokio task running
//! [`InputForwarder::drain`] writes the records to the `ctrl` channel in order.
//!
//! # Loss policy
//!
//! The move rate is much higher than the network rate, so a full queue must trade something:
//!
//! - **Mouse moves** are the only lossy class: a full queue drops them and counts
//!   [`ForwardStats::dropped_moves`]. The next move carries the current cursor position, so the
//!   pointer catches up instead of lagging.
//! - **Everything else is kept**: clicks, wheels and keys are moved to an internal bounded backlog
//!   ([`MAX_STASHED_RECORDS`]) and retried at the start of the next [`InputForwarder::on_events`]
//!   call. Only a backlog overflow drops them, counted in [`ForwardStats::dropped_events`]. (An
//!   event that arrives after a held `ReleaseAll` while the queue is still full is dropped the same
//!   way: retrying it later would reorder it before the release.)
//! - **`ReleaseAll` is never dropped**: it is held apart from the backlog and retried until it is
//!   queued. It can only be lost if the `ctrl` channel itself is closed, which means the session is
//!   over anyway (the agent also releases on session loss).
//!
//! # One record per message
//!
//! [`reachly_protocol::input::encode`] overwrites its buffer with exactly one record, and every
//! queued [`bytes::Bytes`] is a fresh copy of one encoding. The ctrl channel therefore carries
//! exactly one input event per message.

use std::collections::VecDeque;

use bytes::{Bytes, BytesMut};
use reachly_input_win::Coalescer;
use reachly_protocol::input::{self, Button, InputEvent, MAX_EVENT_SIZE};
use reachly_session::CtrlSender;
use tokio::sync::mpsc;
use tracing::{debug, warn};

/// Capacity of the bounded hand-off queue between the window thread and the ctrl writer task.
///
/// The window thread never blocks on it: a full queue drops moves and holds the other events (see
/// the [module docs](self)).
pub const INPUT_QUEUE_CAPACITY: usize = 32;

/// How many non-move records the forwarder keeps while the ctrl queue is full.
///
/// Reached only when the writer task is stalled for a long time (dozens of clicks); beyond it the
/// oldest events are still ahead and new ones are dropped and counted.
pub const MAX_STASHED_RECORDS: usize = 64;

/// Input forwarding counters, reported in the controller summary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ForwardStats {
    /// Records handed to the ctrl writer (including events that were held and retried).
    pub sent: u64,
    /// Mouse moves dropped because the queue was full (benign: the next move catches up).
    pub dropped_moves: u64,
    /// Other input events dropped because the internal backlog was full, or because they arrived
    /// after a held `ReleaseAll` while the queue was still full (never a `ReleaseAll` itself).
    pub dropped_events: u64,
}

/// Window-thread half of the input path: coalesce, encode, enqueue without blocking.
///
/// Create it with [`InputForwarder::bounded`], feed it every batch of window events from the
/// pipeline loop, and spawn [`InputForwarder::drain`] on the tokio runtime with the other half of
/// the channel. Dropping the forwarder closes the queue, which lets the writer task finish.
#[derive(Debug)]
pub struct InputForwarder {
    /// Bounded hand-off to the ctrl writer task.
    sender: mpsc::Sender<Bytes>,
    /// Move coalescer: newest move held, flushed before any non-move event.
    coalescer: Coalescer,
    /// Encoding buffer, reused for every event.
    buffer: BytesMut,
    /// Non-move records the full queue could not take yet, oldest first.
    stash: VecDeque<Bytes>,
    /// A `ReleaseAll` could not be queued yet; it must never be dropped.
    release_pending: bool,
    /// Counters.
    stats: ForwardStats,
    /// The ctrl writer is gone; further input cannot be delivered and is discarded.
    closed: bool,
}

impl InputForwarder {
    /// Wrap an existing bounded sender.
    ///
    /// Production callers use [`InputForwarder::bounded`]; tests pass a small channel to exercise
    /// the full-queue policy.
    pub fn new(sender: mpsc::Sender<Bytes>) -> Self {
        Self {
            sender,
            coalescer: Coalescer::new(),
            buffer: BytesMut::with_capacity(MAX_EVENT_SIZE),
            stash: VecDeque::new(),
            release_pending: false,
            stats: ForwardStats::default(),
            closed: false,
        }
    }

    /// Create a forwarder and the receiver half a writer task drains.
    pub fn bounded() -> (Self, mpsc::Receiver<Bytes>) {
        let (sender, receiver) = mpsc::channel(INPUT_QUEUE_CAPACITY);
        (Self::new(sender), receiver)
    }

    /// Forward one batch of window events.
    ///
    /// Called once per pipeline iteration (with an empty batch when nothing happened, which also
    /// retries held records). Moves coalesce to the latest one; everything else keeps its order.
    pub fn on_events(&mut self, events: Vec<InputEvent>) {
        self.retry_held();
        for event in events {
            if let Some(ready) = self.coalescer.push(event) {
                self.deliver(ready);
            }
        }
        // Do not leave the latest move waiting for the next batch: the window thread already paid
        // the capture cost, and the network is the only place where moves may be held back.
        while let Some(ready) = self.coalescer.flush() {
            self.deliver(ready);
        }
    }

    /// The counters of this forwarder.
    pub fn stats(&self) -> ForwardStats {
        self.stats
    }

    /// The wire bytes of a standalone `ReleaseAll`.
    ///
    /// The controller sends this directly once the window closed or the stream ended, after the
    /// writer task has drained the queue, so the final release cannot be lost behind a full queue.
    pub fn release_all_record() -> Bytes {
        let mut buffer = BytesMut::with_capacity(MAX_EVENT_SIZE);
        input::encode(&InputEvent::ReleaseAll, &mut buffer);
        buffer.freeze()
    }

    /// Tokio task: write queued records to the `ctrl` channel in order until the queue is closed.
    ///
    /// A failed send means the channel is unusable; the task stops and the forwarder notices the
    /// closed queue on its next call.
    pub async fn drain(mut receiver: mpsc::Receiver<Bytes>, ctrl: CtrlSender) {
        while let Some(record) = receiver.recv().await {
            if let Err(error) = ctrl.send(record).await {
                warn!(%error, "sending an input record failed; stopping the ctrl writer");
                return;
            }
        }
        debug!("ctrl input writer finished");
    }

    /// Encode one event and hand it to the queue, applying the [loss policy](self).
    fn deliver(&mut self, event: InputEvent) {
        if self.closed {
            return;
        }
        // Check capacity before encoding: a full queue drops moves anyway, so allocating and
        // copying a record for a move that cannot be queued is pure overhead on the window thread.
        if matches!(event, InputEvent::Move { .. }) && self.sender.capacity() == 0 {
            self.stats.dropped_moves += 1;
            if self.stats.dropped_moves == 1 {
                debug!("ctrl input queue is full; dropping mouse moves until it drains");
            }
            return;
        }
        let record = self.encode(&event);
        match self.sender.try_send(record) {
            Ok(()) => self.stats.sent += 1,
            Err(mpsc::error::TrySendError::Full(record)) => self.hold(event, record),
            Err(mpsc::error::TrySendError::Closed(_)) => self.mark_closed(),
        }
    }

    /// Keep what the full queue could not take, or count it if it is droppable.
    fn hold(&mut self, event: InputEvent, record: Bytes) {
        match event {
            InputEvent::Move { .. } => {
                self.stats.dropped_moves += 1;
                if self.stats.dropped_moves == 1 {
                    debug!("ctrl input queue is full; dropping mouse moves until it drains");
                }
            }
            InputEvent::ReleaseAll => {
                // Never dropped: hold it apart from the backlog and retry on the next batch.
                // A flood of ReleaseAll records may all be applied, but only the transition into
                // "held" is logged, so the log cannot be spammed by the flood.
                if !self.release_pending {
                    debug!("ctrl input queue is full; holding the ReleaseAll until there is room");
                }
                self.release_pending = true;
            }
            _ => {
                // Once a ReleaseAll is held, anything that arrives later has to go after it.
                // Retrying the backlog first would reorder the two, so count the event as lost.
                if self.release_pending || self.stash.len() >= MAX_STASHED_RECORDS {
                    self.stats.dropped_events += 1;
                    if self.stats.dropped_events == 1 {
                        warn!(
                            held = self.stash.len(),
                            "ctrl input queue is full; dropped a non-move input event"
                        );
                    }
                    return;
                }
                self.stash.push_back(record);
            }
        }
    }

    /// Retry everything held by a previous full queue, oldest first.
    fn retry_held(&mut self) {
        if self.closed {
            return;
        }
        while let Some(record) = self.stash.pop_front() {
            match self.sender.try_send(record) {
                Ok(()) => self.stats.sent += 1,
                Err(mpsc::error::TrySendError::Full(record)) => {
                    self.stash.push_front(record);
                    return;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.mark_closed();
                    return;
                }
            }
        }
        if self.release_pending {
            match self.sender.try_send(Self::release_all_record()) {
                Ok(()) => {
                    self.release_pending = false;
                    self.stats.sent += 1;
                }
                Err(mpsc::error::TrySendError::Full(_)) => {}
                Err(mpsc::error::TrySendError::Closed(_)) => self.mark_closed(),
            }
        }
    }

    /// The writer task is gone; stop producing input and drop what was held.
    fn mark_closed(&mut self) {
        if !self.closed {
            self.closed = true;
            self.stash.clear();
            self.release_pending = false;
            debug!("the ctrl input writer is gone; dropping further input");
        }
    }

    /// Encode one event into the reusable buffer and copy it out as one message.
    fn encode(&mut self, event: &InputEvent) -> Bytes {
        input::encode(event, &mut self.buffer);
        Bytes::copy_from_slice(&self.buffer)
    }
}

/// The fixed sequence driven by the controller's `--test-input` acceptance hook (M3 Task 8).
///
/// Two absolute moves (25 % / 25 % and 75 % / 60 % of the agent's virtual desktop), a left click,
/// an A keystroke, and a final `ReleaseAll`. `0x1E` is the physical A key's scancode; the agent
/// injects scancodes, so the script does not depend on the agent's keyboard layout.
///
/// This is evidence tooling, not product behaviour: the real path is Raw Input capture, and the
/// script exists so a loopback run can prove the forwarder → ctrl → injector chain without a human
/// at the keyboard. A pointer/move cannot be observed from `GetCursorPos` until the last scripted
/// move is applied, so the record quotes the second (75 % / 60 %) position.
pub const TEST_INPUT_SCRIPT: [InputEvent; 7] = [
    InputEvent::Move {
        x: 16_384,
        y: 16_384,
    }, // 25.0 % of 65535 on both axes
    InputEvent::Move {
        x: 49_151,
        y: 39_321,
    }, // 75.0 %, 60.0 %
    InputEvent::Button {
        button: Button::Left,
        down: true,
    },
    InputEvent::Button {
        button: Button::Left,
        down: false,
    },
    InputEvent::Key {
        scancode: 0x1E,
        extended: false,
        down: true,
    },
    InputEvent::Key {
        scancode: 0x1E,
        extended: false,
        down: false,
    },
    InputEvent::ReleaseAll,
];

/// Feed [`TEST_INPUT_SCRIPT`] through `forwarder` exactly as captured window input would be fed.
///
/// One [`InputForwarder::on_events`] call per event mirrors one window pump batch each, so the
/// move coalescer flushes every move instead of collapsing the two into the last one. Call this
/// only from `--test-input`, after the ctrl channel is open (the real path is `take_input_events`).
pub fn feed_test_input(forwarder: &mut InputForwarder) {
    for event in TEST_INPUT_SCRIPT {
        forwarder.on_events(vec![event]);
    }
}

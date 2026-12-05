//! `ctrl` record demultiplexing and the session-control actions the agent acts on.
//!
//! The controller sends keyboard/mouse input (kinds `1..=5`) and session control (kinds `6..=8`)
//! over the same ordered `ctrl` DataChannel. [`CtrlRouter`] is the single place that decides which
//! half a record belongs to, so the input bridge never feeds a `SelectDisplay` into `SendInput`
//! and the session loop never sees a key press.
//!
//! # What the agent acts on
//!
//! - [`InputEvent::SelectDisplay`] → [`ControlAction::SelectDisplay`]. The index is validated
//!   against the display list **when the action is handled**, not when it is parsed: only the
//!   agent knows the monitors, and a monitor can be hot-plugged during a session.
//! - [`InputEvent::RequestKeyframe`] → [`ControlAction::RequestKeyframe`]. The encode crate has no
//!   forced-IDR API, so the session counts and ignores it (see [`crate::pipeline`]).
//! - [`InputEvent::DisplayList`] → **ignored**: the agent is the sender, never the receiver. A
//!   peer-sent list is counted as a malformed/unexpected control record so a controller bug shows
//!   up in [`AgentStats::control_records_ignored`](crate::AgentStats::control_records_ignored).
//!
//! Decode failures still count in
//! [`AgentStats::input_events_invalid`](crate::AgentStats::input_events_invalid), exactly like the
//! pre-M4 input bridge: network bytes never panic or tear down a session.
//!
//! # Display selection
//!
//! [`select_display`] is the pure index → [`Display`] mapping used at handling time. Tests pass a
//! fake display list; production re-enumerates per request, so a monitor attached after session
//! start is selectable and the index always refers to the current enumeration.

use std::sync::Arc;

use bytes::BytesMut;
use reachly_capture_win::display::Display;
use reachly_protocol::input::{self, InputEvent};
use tracing::debug;

use crate::stats::AgentCounters;

/// A session-control request the agent may act on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlAction {
    /// Switch the capture source to the display at this 0-based index.
    SelectDisplay {
        /// Wire index; validated against the current display list at handling time.
        index: u8,
    },
    /// The controller asked for a keyframe.
    ///
    /// **Inert in M4 (Ruling R7).** The encode crate has no forced-IDR API and this crate does not
    /// fake one by recreating the encoder; the session counts the request in
    /// [`AgentStats::control_records_ignored`](crate::AgentStats::control_records_ignored) and
    /// ignores it. Spec §3.5/§5 must record this limitation until the encoder gains the API.
    RequestKeyframe,
}

/// How [`CtrlRouter::route`] classified one `ctrl` record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CtrlRoute {
    /// A keyboard/mouse event for the input bridge.
    Input(InputEvent),
    /// A session-control request for the session loop.
    Control(ControlAction),
    /// A control record the agent deliberately did not act on (a peer-sent `DisplayList`).
    Ignored,
    /// The record could not be decoded; counted in `input_events_invalid`.
    Malformed,
}

/// Splits `ctrl` records into input events and session-control actions.
///
/// Holds the counters shared with the pipeline snapshot and rate-limits its own log lines: a
/// hostile controller must not be able to flood the log with malformed records.
pub struct CtrlRouter {
    counters: Arc<AgentCounters>,
    /// One malformed record was already logged; later ones are only counted.
    malformed_logged: bool,
    /// One ignored control record was already logged; later ones are only counted.
    ignored_logged: bool,
}

impl CtrlRouter {
    /// A router with private counters (tests and standalone bridges).
    pub fn new() -> Self {
        Self::with_counters(Arc::new(AgentCounters::new()))
    }

    /// A router that records into an existing snapshot (the pipeline's counters).
    pub fn with_counters(counters: Arc<AgentCounters>) -> Self {
        Self {
            counters,
            malformed_logged: false,
            ignored_logged: false,
        }
    }

    /// The counters this router records into.
    pub fn counters(&self) -> Arc<AgentCounters> {
        Arc::clone(&self.counters)
    }

    /// Classify one raw `ctrl` record.
    pub fn route(&mut self, record: &[u8]) -> CtrlRoute {
        let event = match input::decode(record) {
            Ok(event) => event,
            Err(error) => {
                self.counters.record_input_invalid();
                if !self.malformed_logged {
                    self.malformed_logged = true;
                    debug!(
                        %error,
                        "skipping a malformed ctrl record; later malformed records are counted only"
                    );
                }
                return CtrlRoute::Malformed;
            }
        };

        if !event.is_control() {
            return CtrlRoute::Input(event);
        }

        match event {
            InputEvent::SelectDisplay { index } => {
                CtrlRoute::Control(ControlAction::SelectDisplay { index })
            }
            InputEvent::RequestKeyframe => CtrlRoute::Control(ControlAction::RequestKeyframe),
            // `is_control()` is exactly SelectDisplay | RequestKeyframe | DisplayList. A peer-sent
            // DisplayList is the agent's own record direction: not a request, and never forwarded.
            _ => {
                self.counters.record_control_ignored();
                if !self.ignored_logged {
                    self.ignored_logged = true;
                    debug!(
                        record = ?event,
                        "ignoring an unexpected peer-sent DisplayList; later ones are counted only"
                    );
                }
                CtrlRoute::Ignored
            }
        }
    }
}

impl Default for CtrlRouter {
    fn default() -> Self {
        Self::new()
    }
}

/// Resolve a wire display index against the current display list.
///
/// Returns the owned [`Display`] because the switch request is handed to the encode thread. `None`
/// means the index is out of range: the caller drops the request and counts it, never clamps to a
/// different monitor than the controller asked for.
pub fn select_display(displays: &[Display], index: u8) -> Option<Display> {
    displays.get(usize::from(index)).cloned()
}

/// Encode the agent's `DisplayList` control record.
///
/// Fixed-size (3 bytes) like every `ctrl` record; the controller turns `active`/`count` into the
/// `active + 1 / count` label and sends `SelectDisplay` by index.
pub fn display_list_record(active: u8, count: u8) -> BytesMut {
    let mut record = BytesMut::with_capacity(input::MAX_EVENT_SIZE);
    input::encode(&InputEvent::DisplayList { active, count }, &mut record);
    record
}

/// A single pending display-switch slot.
///
/// The session loops over control records and awaits one switch at a time. Requests that arrive
/// while a switch is in flight must not each restart WGC and rebuild the encoder: they are folded
/// into this slot, the newest index wins, and every overwritten request is counted as coalesced.
/// At most the first request plus the latest pending one produce a switch.
#[derive(Debug, Default)]
pub struct DisplaySwitchQueue {
    /// The newest requested index that has not been handled yet.
    pending: Option<u8>,
    /// Requests overwritten by a newer request while still pending.
    coalesced: u64,
}

impl DisplaySwitchQueue {
    /// An empty queue.
    pub fn new() -> Self {
        Self::default()
    }

    /// Offer a requested display index; a newer request replaces a still-pending older one.
    ///
    /// Returns `true` when the slot was empty (this request is the one that will be handled) and
    /// `false` when it overwrote a pending request (counted in [`Self::coalesced`]).
    pub fn offer(&mut self, index: u8) -> bool {
        let first = self.pending.is_none();
        if !first {
            self.coalesced = self.coalesced.saturating_add(1);
        }
        self.pending = Some(index);
        first
    }

    /// Take the pending index (latest wins), if any.
    pub fn take(&mut self) -> Option<u8> {
        self.pending.take()
    }

    /// Requests that were overwritten by a newer one since this queue was created.
    pub fn coalesced(&self) -> u64 {
        self.coalesced
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ControlAction, CtrlRoute, CtrlRouter, DisplaySwitchQueue, display_list_record,
        select_display,
    };
    use crate::stats::AgentCounters;
    use bytes::{Bytes, BytesMut};
    use reachly_capture_win::display::{Display, DisplayId};
    use reachly_protocol::input::{self, InputEvent};
    use std::sync::Arc;

    fn fake_displays(count: usize) -> Vec<Display> {
        (0..count)
            .map(|index| Display {
                id: DisplayId(index + 1),
                name: format!("fake-display-{index}"),
                width: 1_920,
                height: 1_080,
                is_primary: index == 0,
                is_virtual: false,
                adapter_luid: 0,
            })
            .collect()
    }

    fn record(event: &InputEvent) -> Bytes {
        let mut buffer = BytesMut::new();
        input::encode(event, &mut buffer);
        buffer.freeze()
    }

    fn router() -> (CtrlRouter, Arc<AgentCounters>) {
        let counters = Arc::new(AgentCounters::new());
        (CtrlRouter::with_counters(Arc::clone(&counters)), counters)
    }

    #[test]
    fn keyboard_and_mouse_records_are_input_not_control() {
        let (mut router, counters) = router();
        let input_event = InputEvent::Move { x: 12, y: 34 };
        assert_eq!(
            router.route(&record(&input_event)),
            CtrlRoute::Input(input_event)
        );
        assert_eq!(
            router.route(&record(&InputEvent::ReleaseAll)),
            CtrlRoute::Input(InputEvent::ReleaseAll),
            "ReleaseAll is a kind 5 input record, not a control record"
        );
        let stats = counters.snapshot();
        assert_eq!(stats.control_records_ignored, 0);
        assert_eq!(stats.input_events_invalid, 0);
    }

    #[test]
    fn a_select_display_record_becomes_a_control_action_with_its_index() {
        let (mut router, counters) = router();
        assert_eq!(
            router.route(&record(&InputEvent::SelectDisplay { index: 2 })),
            CtrlRoute::Control(ControlAction::SelectDisplay { index: 2 })
        );
        assert_eq!(
            router.route(&record(&InputEvent::RequestKeyframe)),
            CtrlRoute::Control(ControlAction::RequestKeyframe)
        );
        assert_eq!(counters.snapshot().control_records_ignored, 0);
    }

    #[test]
    fn a_peer_sent_display_list_is_ignored_and_counted_as_malformed_direction() {
        let (mut router, counters) = router();
        assert_eq!(
            router.route(&record(&InputEvent::DisplayList {
                active: 1,
                count: 3
            })),
            CtrlRoute::Ignored
        );
        assert_eq!(
            counters.snapshot().control_records_ignored,
            1,
            "the agent is the only DisplayList sender; a peer one is a protocol misuse"
        );

        // A second one is still counted; only the log line is rate limited.
        assert_eq!(
            router.route(&record(&InputEvent::DisplayList {
                active: 0,
                count: 1
            })),
            CtrlRoute::Ignored
        );
        assert_eq!(counters.snapshot().control_records_ignored, 2);
    }

    #[test]
    fn undecodable_records_are_malformed_and_counted_invalid() {
        let (mut router, counters) = router();
        assert_eq!(router.route(&[]), CtrlRoute::Malformed);
        assert_eq!(router.route(&[9]), CtrlRoute::Malformed);
        assert_eq!(
            router.route(&record(&InputEvent::Move { x: 1, y: 2 })[..2]),
            CtrlRoute::Malformed,
            "a truncated record is never guessed into an event"
        );
        assert_eq!(counters.snapshot().input_events_invalid, 3);
        assert_eq!(counters.snapshot().control_records_ignored, 0);
    }

    #[test]
    fn display_selection_rejects_out_of_range_indices_instead_of_clamping() {
        let displays = fake_displays(2);
        assert_eq!(
            select_display(&displays, 0).map(|display| display.name),
            Some("fake-display-0".to_owned())
        );
        assert_eq!(
            select_display(&displays, 1).map(|display| display.name),
            Some("fake-display-1".to_owned())
        );
        assert_eq!(
            select_display(&displays, 2),
            None,
            "the count is exclusive: index 2 is one past the last display"
        );
        assert_eq!(select_display(&displays, u8::MAX), None);
        assert_eq!(select_display(&[], 0), None, "no displays is not index 0");
    }

    #[test]
    fn the_display_list_record_is_a_standard_ctrl_record() {
        let bytes = display_list_record(1, 3);
        assert_eq!(&bytes[..], &[8, 1, 3]);
        assert_eq!(
            input::decode(&bytes).expect("DisplayList decodes"),
            InputEvent::DisplayList {
                active: 1,
                count: 3
            }
        );
    }

    #[test]
    fn five_rapid_switches_produce_at_most_the_first_and_the_latest() {
        let mut queue = DisplaySwitchQueue::new();
        // Request #1 is taken immediately and starts its switch.
        assert!(queue.offer(1));
        assert_eq!(queue.take(), Some(1));

        // Requests #2..#5 arrive while that switch is running; each overwrites the pending one.
        for index in 2..=5 {
            queue.offer(index);
        }
        assert_eq!(
            queue.take(),
            Some(5),
            "only the latest request survives coalescing"
        );
        assert_eq!(queue.coalesced(), 3, "requests #2..#4 were superseded");
        assert_eq!(queue.take(), None);
    }

    #[test]
    fn a_single_pending_slot_keeps_the_newest_request() {
        let mut queue = DisplaySwitchQueue::new();
        assert!(queue.offer(2));
        assert!(!queue.offer(0), "the second offer replaces a pending one");
        assert_eq!(queue.coalesced(), 1);
        assert_eq!(queue.take(), Some(0));
    }
}

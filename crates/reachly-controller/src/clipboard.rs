//! Controller-side clipboard text sync over the `clip` DataChannel.
//!
//! Mirrored with `reachly-agent/src/clipboard.rs`: any change here must be made there too.
//!
//! One [`ClipboardSync`] task runs per controller session, next to the ctrl reader:
//!
//! ```text
//! every 200 ms: sequence() snapshot -> should_send -> read_text -> ClipSender::send
//! ClipReceiver::recv  -> UTF-8 decode -> Clipboard::write_text -> last_applied = returned seq
//! ```
//!
//! # Ordering rule
//!
//! The sequence number is snapshotted **before** [`ClipboardOps::read_text`] and sent with the
//! text. If the user copies again between the snapshot and the read, the next poll sees the newer
//! sequence and sends the newer text; the reverse order would record the second copy as "already
//! sent" and lose it forever. [`ClipboardWorker::mark_sent`] is called only after the transport
//! queued the text, so a send failure is retried on the next poll instead of being swallowed.
//!
//! # No echo loop
//!
//! [`ClipboardOps::write_text`] returns the sequence produced by our own write; it is stored in
//! `last_applied`, so the next poll's [`should_send`] check skips the text we just applied. A
//! `SetClipboardData` failure is logged once as **content loss** (the clipboard was already
//! emptied), not as "nothing changed".
//!
//! # Session start
//!
//! Syncing the clipboard that already exists when the session starts is **intended**: the first
//! poll sends it (if it is text within the limit), so a controller that connects after copying
//! something can paste it on the agent immediately. `own_sequence` starts at `0` precisely so
//! this first observation is not mistaken for "already sent".
//!
//! # Degradation
//!
//! The clipboard is a global, exclusively opened resource. When another process holds it,
//! [`InputError::ClipboardOpen`] is returned immediately; the worker skips that poll, counts it
//! and retries on the next tick. It never blocks the session and never ends it: clipboard sync is
//! a convenience, not a reason to drop the video stream.
//!
//! A read that fails for a transient reason (a delayed-rendering owner, a contended clipboard) is
//! **not** acknowledged: `own_sequence` stays unchanged so the same content is retried on the next
//! poll. Only a genuine "no text/empty" (`Ok(None)`) is acknowledged. One remote text whose local
//! write fails is kept in a single pending slot and retried on the next poll ticks; it is dropped
//! and counted after [`MAX_REMOTE_WRITE_ATTEMPTS`] failures.
//!
//! # Duplication exception (M4)
//!
//! This worker is deliberately duplicated in `reachly-agent` (same file name) because the two bins
//! count into different counter types and moving the shared state machine out would have been an
//! out-of-scope refactor for M4. Any change here must be mirrored there; consolidate in a later
//! milestone (AGENTS.md §2 records the exception).
//!
//! # Test seam
//!
//! All bookkeeping lives in [`ClipboardWorker`], which talks to the OS through the small
//! [`ClipboardOps`] trait. Unit tests drive a fake clipboard (no real clipboard, no sleeping), so
//! the send/apply/echo/oversize/retry rules are verified deterministically.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use reachly_input_win::{Clipboard, ClipboardStage, InputError, MAX_CLIP_BYTES, should_send};
use reachly_session::{ClipReceiver, ClipSender};
use reachly_transport::TransportError;
use tokio::time::MissedTickBehavior;
use tracing::{debug, warn};

use crate::stats::ControllerCounters;

/// How often the local clipboard sequence number is polled (spec §3.5, about 5 Hz).
pub const CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(200);

/// How many times one remote text may be retried after transient `write_text` failures.
///
/// The clipboard is exclusively opened and a busy clipboard fails immediately; five 200 ms polls
/// give an editor or IME time to release it while bounding the time one stale remote text can
/// occupy the single pending slot.
pub const MAX_REMOTE_WRITE_ATTEMPTS: u32 = 5;

/// One remote text waiting for its local write to succeed.
#[derive(Debug)]
struct PendingRemote {
    /// The text is already validated UTF-8 and within [`MAX_CLIP_BYTES`].
    text: String,
    /// Failed `write_text` attempts so far.
    attempts: u32,
}

/// The OS clipboard operations the sync worker needs.
///
/// The production implementation is [`Clipboard`]; tests use an in-memory fake, so no test opens
/// or writes the real clipboard.
pub trait ClipboardOps: Send {
    /// Current clipboard sequence number, read without opening the clipboard.
    fn sequence(&self) -> u32;

    /// Read `CF_UNICODETEXT`; `Ok(None)` means there is no text in the clipboard.
    fn read_text(&mut self) -> Result<Option<String>, InputError>;

    /// Write `CF_UNICODETEXT`, returning the sequence number of the write.
    fn write_text(&mut self, text: &str) -> Result<u32, InputError>;
}

impl ClipboardOps for Clipboard {
    fn sequence(&self) -> u32 {
        Clipboard::sequence(self)
    }

    fn read_text(&mut self) -> Result<Option<String>, InputError> {
        Clipboard::read_text(self)
    }

    fn write_text(&mut self, text: &str) -> Result<u32, InputError> {
        Clipboard::write_text(self, text)
    }
}

/// The decision of one clipboard poll.
#[derive(Debug, PartialEq, Eq)]
pub enum ClipboardPoll {
    /// Nothing to send this poll.
    Idle,
    /// Local text that should be sent on the `clip` channel.
    Send {
        /// Sequence snapshotted *before* the text was read; pass it to
        /// [`ClipboardWorker::mark_sent`] after the transport queued the text.
        snapshot: u32,
        /// The UTF-8 text, already bounded by [`MAX_CLIP_BYTES`].
        text: String,
    },
}

/// One-shot log switches: a held clipboard or a hostile peer must not flood the log.
#[derive(Debug, Default)]
struct LoggedOnce {
    open: bool,
    read: bool,
    oversize: bool,
    remote_oversize: bool,
    invalid_utf8: bool,
    write: bool,
    send: bool,
}

/// The clipboard send/apply state machine, independent of tokio and the OS clipboard.
pub struct ClipboardWorker {
    /// Sequence of the local content the controller has sent (or acknowledged) last.
    own_sequence: u32,
    /// Sequence produced by the last remote text applied locally; skips our own echo.
    last_applied: u32,
    /// One remote text whose `write_text` failed and that is retried on the next polls.
    pending_remote: Option<PendingRemote>,
    counters: Arc<ControllerCounters>,
    logged: LoggedOnce,
}

impl ClipboardWorker {
    /// A worker that records into the shared controller counters.
    pub fn new(counters: Arc<ControllerCounters>) -> Self {
        Self {
            own_sequence: 0,
            last_applied: 0,
            pending_remote: None,
            counters,
            logged: LoggedOnce::default(),
        }
    }

    /// The counters this worker records into.
    pub fn counters(&self) -> Arc<ControllerCounters> {
        Arc::clone(&self.counters)
    }

    /// The last local sequence the controller sent or acknowledged (`0` = none yet).
    pub fn own_sequence(&self) -> u32 {
        self.own_sequence
    }

    /// The sequence produced by the last remote write applied locally (`0` = none yet).
    pub fn last_applied(&self) -> u32 {
        self.last_applied
    }

    /// Check the clipboard once and decide whether its text should be sent.
    ///
    /// Follows the snapshot-before-read rule documented on the module. `ClipboardOpen` and read
    /// failures leave `own_sequence` untouched, so the same change is retried on the next poll;
    /// non-text and oversize content is acknowledged (counted and skipped) because re-reading it
    /// every 200 ms can never succeed. A transient `GetClipboardData` failure is reported as an
    /// error by [`Clipboard::read_text`], never as `Ok(None)`; only genuine empty/non-text content
    /// is acknowledged.
    pub fn poll(&mut self, clipboard: &mut dyn ClipboardOps) -> ClipboardPoll {
        let snapshot = clipboard.sequence();
        if !should_send(self.own_sequence, snapshot, self.last_applied) {
            return ClipboardPoll::Idle;
        }

        match clipboard.read_text() {
            Ok(Some(text)) => {
                if text.len() > MAX_CLIP_BYTES {
                    self.counters.record_clipboard_dropped();
                    self.own_sequence = snapshot;
                    self.log_oversize(text.len());
                    ClipboardPoll::Idle
                } else {
                    ClipboardPoll::Send { snapshot, text }
                }
            }
            Ok(None) => {
                // An image, HTML, or empty clipboard: remember this version so the poll does not
                // re-open the clipboard for unchanged non-text content.
                self.own_sequence = snapshot;
                ClipboardPoll::Idle
            }
            Err(InputError::ClipboardTooLarge { len, .. }) => {
                self.counters.record_clipboard_dropped();
                self.own_sequence = snapshot;
                self.log_oversize(len);
                ClipboardPoll::Idle
            }
            Err(error) => {
                // The clipboard was busy or the read failed: skip this poll and retry the *same*
                // sequence next time. `own_sequence` deliberately stays unchanged.
                self.counters.record_clipboard_dropped();
                self.log_read_error(&error);
                ClipboardPoll::Idle
            }
        }
    }

    /// Record that the change with `snapshot` was queued on the `clip` channel.
    pub fn mark_sent(&mut self, snapshot: u32) {
        self.own_sequence = snapshot;
        self.counters.record_clipboard_sent();
    }

    /// Record that queuing the change failed; the change stays eligible for the next poll.
    pub fn mark_send_failed(&mut self, error: &TransportError) {
        self.counters.record_clipboard_dropped();
        if !self.logged.send {
            self.logged.send = true;
            warn!(
                %error,
                "sending local clipboard text failed; retrying on the next clipboard poll"
            );
        }
    }

    /// Decode one remote `clip` message and keep it until the local clipboard write succeeds.
    ///
    /// Returns `true` when the text was written immediately. Invalid UTF-8 and oversize messages
    /// are counted and dropped; a transient write failure keeps the text in the single pending
    /// slot and returns `false`, and [`Self::retry_pending`] retries it on the next polls. A newer
    /// remote text replaces a still-pending one (latest wins), and the superseded text is counted
    /// as dropped because it was never applied.
    pub fn apply_remote(&mut self, clipboard: &mut dyn ClipboardOps, bytes: &[u8]) -> bool {
        // Check the inbound cap before handing the text to the OS clipboard: the transport cap is
        // 1 MiB by design, but a mismatched peer must not make us write an arbitrarily large
        // global buffer or rely on `write_text` rejecting it after allocation.
        if bytes.len() > MAX_CLIP_BYTES {
            self.counters.record_clipboard_dropped();
            if !self.logged.remote_oversize {
                self.logged.remote_oversize = true;
                debug!(
                    len = bytes.len(),
                    max = MAX_CLIP_BYTES,
                    "dropping a remote clipboard message over the sync limit; later ones are \
                     counted only"
                );
            }
            return false;
        }

        let text = match std::str::from_utf8(bytes) {
            Ok(text) => text,
            Err(error) => {
                self.counters.record_clipboard_dropped();
                if !self.logged.invalid_utf8 {
                    self.logged.invalid_utf8 = true;
                    debug!(
                        %error,
                        len = bytes.len(),
                        "dropping a remote clipboard message that is not valid UTF-8"
                    );
                }
                return false;
            }
        };

        // One pending slot: a newer remote text supersedes an older one that has not been written
        // yet. The replaced text is content the peer sent and we could not apply.
        if self.pending_remote.is_some() {
            self.counters.record_clipboard_dropped();
        }
        self.pending_remote = Some(PendingRemote {
            text: text.to_owned(),
            attempts: 0,
        });
        self.retry_pending(clipboard)
    }

    /// Retry the pending remote text once (if any), returning `true` when it was written.
    ///
    /// Called by [`ClipboardSync::run`] on every poll tick; the attempt budget is
    /// [`MAX_REMOTE_WRITE_ATTEMPTS`], after which the text is dropped and counted. The first
    /// failure is logged once, including whether `SetClipboardData` already emptied the clipboard.
    pub fn retry_pending(&mut self, clipboard: &mut dyn ClipboardOps) -> bool {
        let Some(mut pending) = self.pending_remote.take() else {
            return false;
        };
        pending.attempts = pending.attempts.saturating_add(1);
        match clipboard.write_text(&pending.text) {
            Ok(sequence) => {
                self.last_applied = sequence;
                self.counters.record_clipboard_received();
                true
            }
            Err(error) => {
                if pending.attempts >= MAX_REMOTE_WRITE_ATTEMPTS {
                    self.counters.record_clipboard_dropped();
                    debug!(
                        %error,
                        attempts = pending.attempts,
                        "giving up on a remote clipboard text after repeated write failures; the content is lost"
                    );
                } else {
                    self.log_write_error(&error);
                    self.pending_remote = Some(pending);
                }
                false
            }
        }
    }

    /// Log one failed remote write; the caller keeps the text and retries.
    fn log_write_error(&mut self, error: &InputError) {
        if self.logged.write {
            return;
        }
        self.logged.write = true;
        if matches!(
            error,
            InputError::ClipboardWrite {
                stage: ClipboardStage::SetData,
                ..
            }
        ) {
            // `write_text` already emptied the clipboard; the text is retried next poll, but the
            // local content is gone until a retry succeeds.
            warn!(
                %error,
                "writing remote clipboard text failed after the clipboard was emptied; retrying"
            );
        } else {
            warn!(
                %error,
                "writing remote clipboard text failed; keeping the local clipboard and retrying"
            );
        }
    }

    /// Log one oversize drop (never the text itself, which may be huge).
    fn log_oversize(&mut self, len: usize) {
        if !self.logged.oversize {
            self.logged.oversize = true;
            debug!(
                len,
                max = MAX_CLIP_BYTES,
                "dropping clipboard text over the sync limit; later oversize text is counted only"
            );
        }
    }

    /// Log one read/open failure; the caller retries on the next poll.
    fn log_read_error(&mut self, error: &InputError) {
        if matches!(error, InputError::ClipboardOpen { .. }) {
            if !self.logged.open {
                self.logged.open = true;
                debug!(
                    %error,
                    "the clipboard is held by another process; retrying on the next poll"
                );
            }
        } else if !self.logged.read {
            self.logged.read = true;
            debug!(%error, "reading the clipboard failed; retrying on the next poll");
        }
    }
}

/// The production clipboard loop of one controller session.
///
/// Owns the real [`Clipboard`] and the [`ClipboardWorker`]; [`Self::run`] drives both until the
/// session's stop flag is set or the `clip` channel closes. Clipboard failures degrade the
/// feature only; they never end the session.
pub struct ClipboardSync {
    clipboard: Clipboard,
    worker: ClipboardWorker,
    interval: Duration,
}

impl ClipboardSync {
    /// A sync task polling every [`CLIPBOARD_POLL_INTERVAL`].
    pub fn new(counters: Arc<ControllerCounters>) -> Self {
        Self {
            clipboard: Clipboard::new(),
            worker: ClipboardWorker::new(counters),
            interval: CLIPBOARD_POLL_INTERVAL,
        }
    }

    /// Replace the poll interval (tests use it to keep runs short; production keeps 200 ms).
    pub fn with_interval(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self
    }

    /// The bookkeeping state, for diagnostics/tests.
    pub fn worker(&self) -> &ClipboardWorker {
        &self.worker
    }

    /// Poll the local clipboard and apply remote text until `stop` is set or the channel closes.
    ///
    /// The stop flag is checked on every poll tick, so teardown waits at most one
    /// [`CLIPBOARD_POLL_INTERVAL`]; the loop holds no OS resource between ticks, which is what
    /// makes aborting a wedged task during shutdown safe.
    pub async fn run(
        mut self,
        sender: ClipSender,
        mut receiver: ClipReceiver,
        stop: Arc<AtomicBool>,
    ) {
        let mut ticker = tokio::time::interval(self.interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        debug!(interval = ?self.interval, "controller clipboard sync loop started");

        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    if stop.load(Ordering::Acquire) {
                        debug!("controller clipboard sync is stopping");
                        break;
                    }
                    // A remote text whose local write failed is retried before polling local
                    // content: it is newer knowledge from the peer, and a successful retry
                    // updates `last_applied` so the poll does not echo it back.
                    self.worker.retry_pending(&mut self.clipboard);
                    if let ClipboardPoll::Send { snapshot, text } =
                        self.worker.poll(&mut self.clipboard)
                    {
                        match sender.send(Bytes::from(text)).await {
                            Ok(()) => self.worker.mark_sent(snapshot),
                            Err(error) => self.worker.mark_send_failed(&error),
                        }
                    }
                }
                received = receiver.recv() => {
                    match received {
                        Some(bytes) => {
                            self.worker.apply_remote(&mut self.clipboard, &bytes);
                        }
                        None => {
                            debug!("the clip channel closed; controller clipboard sync stops");
                            break;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ClipboardOps, ClipboardPoll, ClipboardWorker, MAX_CLIP_BYTES, MAX_REMOTE_WRITE_ATTEMPTS,
    };
    use crate::stats::ControllerCounters;
    use reachly_input_win::{ClipboardStage, InputError};
    use std::sync::Arc;

    /// In-memory clipboard: no Win32 call, no real clipboard.
    #[derive(Default)]
    struct FakeClipboard {
        sequence: u32,
        text: Option<String>,
        /// When set, the next read returns the current text but the sequence advances to a newer
        /// copy (a user copying between the snapshot and the read).
        copy_during_read: Option<String>,
        /// How many reads fail with `ClipboardOpen` before succeeding.
        fail_reads: u32,
        /// How many of the next writes fail with `InputError::ClipboardWrite`.
        fail_writes: u32,
        /// Stage reported by a failing write (defaults to `SetData`).
        fail_write_stage: Option<ClipboardStage>,
        writes: Vec<String>,
        reads: usize,
    }

    impl FakeClipboard {
        fn with_text(sequence: u32, text: &str) -> Self {
            Self {
                sequence,
                text: Some(text.to_owned()),
                ..Self::default()
            }
        }

        /// Simulate a user copying new text: the sequence advances.
        fn copy(&mut self, text: &str) {
            self.sequence = self.sequence.saturating_add(1);
            self.text = Some(text.to_owned());
        }
    }

    impl ClipboardOps for FakeClipboard {
        fn sequence(&self) -> u32 {
            self.sequence
        }

        fn read_text(&mut self) -> Result<Option<String>, InputError> {
            self.reads += 1;
            if self.fail_reads > 0 {
                self.fail_reads -= 1;
                return Err(InputError::ClipboardOpen { code: 5 });
            }
            let text = self.text.clone();
            if let Some(newer) = self.copy_during_read.take() {
                self.sequence = self.sequence.saturating_add(1);
                self.text = Some(newer);
            }
            Ok(text)
        }

        fn write_text(&mut self, text: &str) -> Result<u32, InputError> {
            if self.fail_writes > 0 {
                self.fail_writes -= 1;
                return Err(InputError::ClipboardWrite {
                    stage: self.fail_write_stage.unwrap_or(ClipboardStage::SetData),
                    code: 5,
                });
            }
            self.writes.push(text.to_owned());
            self.sequence = self.sequence.saturating_add(1);
            self.text = Some(text.to_owned());
            Ok(self.sequence)
        }
    }

    fn worker() -> (ClipboardWorker, Arc<ControllerCounters>) {
        let counters = Arc::new(ControllerCounters::new());
        (ClipboardWorker::new(Arc::clone(&counters)), counters)
    }

    #[test]
    fn a_local_change_is_sent_once_and_not_again_until_it_changes() {
        let (mut worker, counters) = worker();
        let mut clipboard = FakeClipboard::with_text(7, "hello");

        let ClipboardPoll::Send { snapshot, text } = worker.poll(&mut clipboard) else {
            panic!("a new local text must be sent");
        };
        assert_eq!(snapshot, 7);
        assert_eq!(text, "hello");
        worker.mark_sent(snapshot);

        assert_eq!(worker.poll(&mut clipboard), ClipboardPoll::Idle);
        let counts = counters.snapshot();
        assert_eq!(counts.clipboard_sent, 1);
        assert_eq!(counts.clipboard_dropped, 0);
    }

    #[test]
    fn a_copy_racing_the_read_is_sent_on_the_next_poll_instead_of_being_lost() {
        let (mut worker, _counters) = worker();
        let mut clipboard = FakeClipboard::with_text(9, "before");
        clipboard.copy_during_read = Some("after".to_owned());

        let ClipboardPoll::Send { snapshot, text } = worker.poll(&mut clipboard) else {
            panic!("the first change must be sent");
        };
        assert_eq!((snapshot, text.as_str()), (9, "before"));
        worker.mark_sent(snapshot);

        // The snapshot (9) was taken before the read; the racing copy advanced the clipboard to
        // 10, so the next poll sees a different sequence and sends the newer text. Taking the
        // sequence *after* the read would have stored 10 and lost the racing copy.
        let ClipboardPoll::Send { snapshot, text } = worker.poll(&mut clipboard) else {
            panic!("the racing copy must not be lost");
        };
        assert_eq!((snapshot, text.as_str()), (10, "after"));
        worker.mark_sent(snapshot);
        assert_eq!(worker.poll(&mut clipboard), ClipboardPoll::Idle);
    }

    #[test]
    fn our_own_send_does_not_echo_and_a_later_local_copy_is_sent() {
        let (mut worker, counters) = worker();
        let mut clipboard = FakeClipboard::with_text(1, "first");
        let ClipboardPoll::Send { snapshot, .. } = worker.poll(&mut clipboard) else {
            panic!("the first copy is sent");
        };
        worker.mark_sent(snapshot);

        clipboard.copy("second");
        let ClipboardPoll::Send { snapshot, text } = worker.poll(&mut clipboard) else {
            panic!("a new local copy must be sent");
        };
        assert_eq!(text, "second");
        worker.mark_sent(snapshot);
        assert_eq!(counters.snapshot().clipboard_sent, 2);
    }

    #[test]
    fn applying_remote_text_does_not_echo_it_back() {
        let (mut worker, counters) = worker();
        let mut clipboard = FakeClipboard::default();

        assert!(worker.apply_remote(&mut clipboard, "remote text".as_bytes()));
        let applied = worker.last_applied();
        assert_ne!(applied, 0);
        assert_eq!(
            clipboard.sequence(),
            applied,
            "the write's sequence is stored"
        );

        assert_eq!(
            worker.poll(&mut clipboard),
            ClipboardPoll::Idle,
            "a poll right after applying remote text must not send it back"
        );
        assert_eq!(counters.snapshot().clipboard_received, 1);
        assert_eq!(counters.snapshot().clipboard_sent, 0);
    }

    #[test]
    fn oversize_local_text_is_dropped_once_and_acknowledged() {
        let (mut worker, counters) = worker();
        let oversize = "x".repeat(MAX_CLIP_BYTES + 1);
        let mut clipboard = FakeClipboard::with_text(3, &oversize);

        assert_eq!(worker.poll(&mut clipboard), ClipboardPoll::Idle);
        assert_eq!(counters.snapshot().clipboard_dropped, 1);
        assert_eq!(worker.own_sequence(), 3, "oversize content is acknowledged");

        // Same content: acknowledged, so it is not read (and not re-counted) every tick.
        assert_eq!(worker.poll(&mut clipboard), ClipboardPoll::Idle);
        assert_eq!(clipboard.reads, 1);
        assert_eq!(counters.snapshot().clipboard_dropped, 1);
    }

    #[test]
    fn a_transient_read_failure_is_retried_instead_of_being_acked() {
        let (mut worker, counters) = worker();
        let mut clipboard = FakeClipboard::with_text(4, "keep me");
        clipboard.fail_reads = 1;

        assert_eq!(worker.poll(&mut clipboard), ClipboardPoll::Idle);
        assert_eq!(counters.snapshot().clipboard_dropped, 1);
        assert_eq!(worker.own_sequence(), 0, "the failed change stays eligible");

        let ClipboardPoll::Send { snapshot, text } = worker.poll(&mut clipboard) else {
            panic!("the change must be retried on the next poll");
        };
        assert_eq!((snapshot, text.as_str()), (4, "keep me"));
        worker.mark_sent(snapshot);
        assert_eq!(counters.snapshot().clipboard_sent, 1);
    }

    #[test]
    fn non_text_clipboard_content_is_acknowledged_without_sending() {
        let (mut worker, counters) = worker();
        let mut clipboard = FakeClipboard {
            sequence: 5,
            text: None,
            ..FakeClipboard::default()
        };
        assert_eq!(worker.poll(&mut clipboard), ClipboardPoll::Idle);
        assert_eq!(worker.own_sequence(), 5);
        assert_eq!(worker.poll(&mut clipboard), ClipboardPoll::Idle);
        assert_eq!(
            clipboard.reads, 1,
            "unchanged non-text content is not re-read"
        );
        assert_eq!(counters.snapshot().clipboard_dropped, 0);
    }

    #[test]
    fn a_transient_remote_write_is_retried_instead_of_dropped() {
        let (mut worker, counters) = worker();
        let mut clipboard = FakeClipboard {
            fail_writes: 1,
            fail_write_stage: Some(ClipboardStage::SetData),
            ..FakeClipboard::default()
        };

        assert!(!worker.apply_remote(&mut clipboard, "retry me".as_bytes()));
        assert_eq!(worker.last_applied(), 0, "a failed write has no sequence");
        assert_eq!(
            counters.snapshot().clipboard_dropped,
            0,
            "a retryable failure is not content loss yet"
        );
        assert_eq!(counters.snapshot().clipboard_received, 0);

        assert!(
            worker.retry_pending(&mut clipboard),
            "the same text is written on the next poll"
        );
        assert_eq!(clipboard.writes, ["retry me"]);
        assert_eq!(counters.snapshot().clipboard_received, 1);
        assert_eq!(counters.snapshot().clipboard_dropped, 0);
        assert_eq!(
            worker.last_applied(),
            clipboard.sequence(),
            "a successful retry records the write sequence and does not echo"
        );
        assert!(
            !worker.retry_pending(&mut clipboard),
            "there is nothing left"
        );
    }

    #[test]
    fn a_remote_write_that_keeps_failing_is_dropped_after_the_retry_budget() {
        let (mut worker, counters) = worker();
        let mut clipboard = FakeClipboard {
            fail_writes: MAX_REMOTE_WRITE_ATTEMPTS,
            fail_write_stage: Some(ClipboardStage::Allocate),
            ..FakeClipboard::default()
        };

        // The first attempt happens inside `apply_remote`; the remaining budget is spent on polls.
        assert!(!worker.apply_remote(&mut clipboard, "never lands".as_bytes()));
        for _ in 1..MAX_REMOTE_WRITE_ATTEMPTS {
            assert!(!worker.retry_pending(&mut clipboard));
        }
        assert_eq!(
            counters.snapshot().clipboard_dropped,
            1,
            "the text is counted once, when the retry budget is exhausted"
        );
        assert_eq!(counters.snapshot().clipboard_received, 0);
        assert!(
            !worker.retry_pending(&mut clipboard),
            "the pending slot is empty after giving up"
        );
        assert!(clipboard.writes.is_empty());
    }

    #[test]
    fn a_new_remote_text_supersedes_a_pending_one() {
        let (mut worker, counters) = worker();
        let mut clipboard = FakeClipboard {
            fail_writes: 1,
            fail_write_stage: Some(ClipboardStage::Allocate),
            ..FakeClipboard::default()
        };
        assert!(!worker.apply_remote(&mut clipboard, "older".as_bytes()));
        assert!(
            worker.apply_remote(&mut clipboard, "newer".as_bytes()),
            "the newer text replaces the pending one and succeeds immediately"
        );
        assert_eq!(clipboard.writes, ["newer"]);
        assert_eq!(
            counters.snapshot().clipboard_dropped,
            1,
            "the superseded pending text was never applied"
        );
        assert_eq!(counters.snapshot().clipboard_received, 1);
    }

    #[test]
    fn invalid_utf8_is_counted_and_dropped() {
        let (mut worker, counters) = worker();
        let mut clipboard = FakeClipboard::default();
        assert!(!worker.apply_remote(&mut clipboard, &[0xFF, 0xFE]));
        assert!(clipboard.writes.is_empty());
        assert_eq!(counters.snapshot().clipboard_dropped, 1);
        assert_eq!(counters.snapshot().clipboard_received, 0);
    }

    #[test]
    fn oversize_remote_text_is_dropped_before_the_clipboard_write() {
        let (mut worker, counters) = worker();
        let mut clipboard = FakeClipboard::default();
        let oversize = vec![b'x'; MAX_CLIP_BYTES + 1];

        assert!(!worker.apply_remote(&mut clipboard, &oversize));
        assert!(
            clipboard.writes.is_empty(),
            "an oversize message must never reach write_text"
        );
        assert_eq!(counters.snapshot().clipboard_dropped, 1);
        assert_eq!(counters.snapshot().clipboard_received, 0);
    }

    #[test]
    fn a_failed_send_keeps_the_change_eligible_for_the_next_poll() {
        let (mut worker, counters) = worker();
        let mut clipboard = FakeClipboard::with_text(8, "retry me");
        let ClipboardPoll::Send { .. } = worker.poll(&mut clipboard) else {
            panic!("the text must be offered");
        };
        worker.mark_send_failed(&reachly_transport::TransportError::Closed(
            "the fake clip channel is closed".to_owned(),
        ));
        assert_eq!(worker.own_sequence(), 0);
        assert_eq!(counters.snapshot().clipboard_dropped, 1);

        assert!(matches!(
            worker.poll(&mut clipboard),
            ClipboardPoll::Send { .. }
        ));
    }
}

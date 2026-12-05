//! The agent-side input bridge: ctrl records → [`Injector`].
//!
//! The controller captures raw input and sends one [`reachly_protocol::input::InputEvent`] per
//! `ctrl` DataChannel message (Task 6). This module owns the other half:
//!
//! ```text
//! CtrlReceiver::recv (tokio)  ->  CtrlRouter  ->  Input(InputEvent) -> rate limit -> Injector
//!                                      `-> Control(ControlAction) -> bounded ControlSlot -> session loop
//!                                      `-> Malformed / Ignored: counted and skipped
//!                                      `-> stop/session end: release_all()
//! ```
//!
//! M4 control records (`SelectDisplay`, `RequestKeyframe`, peer `DisplayList`) share the channel;
//! [`crate::control::CtrlRouter`] splits them before they can reach the injector, and forwards the
//! actionable ones to the session loop. The bridge itself never switches a display: it owns no
//! pipeline and runs on its own task.
//!
//! The bridge runs as its own tokio task, so `SendInput` never blocks the session select loop that
//! drives the video pipeline. It stops when the ctrl channel closes, when the session sets the
//! stop flag, or when the injector returns an error; **every** exit path calls
//! [`Injector::release_all`] exactly once, so no key or mouse button stays pressed after a
//! controller disconnects (spec §3.7, plan ruling R3).
//!
//! # Rate limit
//!
//! A broken or malicious controller could send input faster than the controlled machine can
//! process it (plan risk 4). The bridge therefore applies a token bucket of `max_events_per_sec`
//! events per second, with a bucket capacity of one second's worth (so a burst of that size is
//! accepted and then the rate is smoothed):
//!
//! - The default is [`DEFAULT_MAX_EVENTS_PER_SEC`] (= 1000), chosen as an order of magnitude above
//!   what a human can produce (~100 events/s while typing or dragging) and below the point where
//!   `SendInput` calls would saturate the input thread. It is a safety ceiling, not a latency
//!   budget: a normal session never reaches it.
//! - Excess events are **dropped and counted** in
//!   [`AgentStats::input_events_dropped`](crate::AgentStats::input_events_dropped); the
//!   batch is never queued, so a flood cannot grow memory either. Moves are the intended lossy
//!   class (the next move carries the current position), but the limit is applied uniformly —
//!   dropping a click is reported by the counter instead of silently slowing every event down.
//! - Two kinds of records bypass the bucket: [`InputEvent::ReleaseAll`] is **always** applied even
//!   when over budget (a stuck modifier key is worse than one extra injection) and does not
//!   consume a token, and a malformed record is counted as invalid without consuming a token.
//! - A `max_events_per_sec` of zero is clamped to 1 rather than making the bridge permanently deaf.
//!
//! # Control records
//!
//! `SelectDisplay`/`RequestKeyframe` never reach the injector and never consume the input budget.
//! They have their own, much smaller budget ([`MAX_CONTROL_PER_SEC`] = 10/s); excess records are
//! dropped and counted in `control_records_dropped`. Accepted actions go into a single
//! [`ControlSlot`]: the newest display request wins and memory stays constant, so a hotkey burst
//! cannot queue a second switch while one is already in flight.
//!
//! # Failure policy
//!
//! A malformed record (unknown kind, truncated, trailing bytes) is counted in
//! [`AgentStats::input_events_invalid`](crate::AgentStats::input_events_invalid) and skipped:
//! bytes from the network are never a reason to panic or to tear down a video session. An
//! [`Injector::inject`] failure is different — it means the controlled machine refuses injected
//! input (UIPI, secure desktop, ...), which will not recover for this session — so
//! [`InputBridge::run`] returns the error, the session owner logs it once and the session keeps
//! streaming video. Held input is released on that path too.
//!
//! # Test seams
//!
//! [`InputBridge::run`] takes a [`reachly_session::CtrlReceiver`], which the session facade builds
//! from any [`reachly_session::CtrlRecv`], so the bridge tests replay scripts through the exact
//! production type. The clock is a [`Clock`] seam ([`SystemClock`] in production), which lets the
//! rate limiter be tested with a controllable instant instead of sleeping. The injector is the
//! [`Injector`] trait, so `reachly-input-win`'s `CountingInjector` verifies the applied sequence
//! and the `release_all` calls without a desktop.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use reachly_input_win::{Injector, InputError};
use reachly_protocol::input::InputEvent;
use reachly_session::CtrlReceiver;
use tokio::time::timeout;
use tracing::debug;

use crate::control::{ControlOffer, ControlSlot, CtrlRoute, CtrlRouter, MAX_CONTROL_PER_SEC};
use crate::stats::AgentCounters;

/// Default input budget: events per second accepted from one controller.
///
/// One order of magnitude above a human's input rate and far below the rate at which `SendInput`
/// calls would start to matter on the controlled machine; see the [module docs](self).
pub const DEFAULT_MAX_EVENTS_PER_SEC: u32 = 1_000;

/// How long [`InputBridge::run`] waits on the ctrl channel before re-checking the stop flag.
///
/// The stop flag is an [`AtomicBool`], not a channel, so the wait on `CtrlReceiver::recv` must be
/// bounded: this is the upper bound on how long a stopped bridge can take to notice, and therefore
/// on how long session teardown waits for the final `release_all`. 50 ms is far below a frame and
/// costs nothing while input flows, because the timeout only elapses when nothing arrives.
pub const STOP_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Monotonic clock seam for the rate limiter.
///
/// Production uses [`SystemClock`]; tests inject a clock they advance by hand, so the token bucket
/// is deterministic and no test has to sleep (AGENTS.md §4).
pub trait Clock: Send + Sync {
    /// The current monotonic instant.
    fn now(&self) -> Instant;
}

/// The real monotonic clock.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// Token bucket over a [`Clock`].
///
/// Starts full (one second of budget), refills continuously at `max_events_per_sec` and caps at
/// the same value, so a burst of one second's worth is accepted after an idle period but a
/// sustained flood is limited to the configured rate.
struct RateLimiter {
    /// Refill rate and bucket capacity, events per second.
    max_events_per_sec: f64,
    /// Tokens currently available (fractional between events).
    tokens: f64,
    /// Instant of the last refill.
    last_refill: Instant,
}

impl RateLimiter {
    fn new(max_events_per_sec: u32, now: Instant) -> Self {
        // A zero budget would make the bridge permanently deaf; clamp to the strictest useful rate.
        let max_events_per_sec = f64::from(max_events_per_sec.max(1));
        Self {
            max_events_per_sec,
            tokens: max_events_per_sec,
            last_refill: now,
        }
    }

    /// Take one token if the budget allows it.
    fn try_acquire(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.last_refill);
        self.last_refill = now;
        self.tokens = (self.tokens + elapsed.as_secs_f64() * self.max_events_per_sec)
            .min(self.max_events_per_sec);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Bridges the controller's `ctrl` channel to a keyboard/mouse injector.
///
/// Create one per accepted session (it owns the injector's held-key state), share the pipeline's
/// [`AgentCounters`] with [`InputBridge::with_counters`] so the 1 Hz summary reports input counts,
/// then [`InputBridge::run`] on its own task until the session ends.
pub struct InputBridge<I: Injector> {
    /// The injector this bridge drives. Owned, because `release_all` must see the state left by
    /// every earlier `inject` on the same session.
    injector: I,
    /// Input budget, events per second.
    max_events_per_sec: u32,
    /// Clock used by the rate limiter.
    clock: Arc<dyn Clock>,
    /// Counters shared with the pipeline snapshot (input events applied/dropped/invalid, plus the
    /// control records the router ignores).
    counters: Arc<AgentCounters>,
    /// Decides which half of the `ctrl` channel a record belongs to.
    router: CtrlRouter,
    /// Where session-control records go (the session loop). `None` counts them as ignored: a
    /// bridge without a session cannot act on a switch request.
    control: Option<Arc<ControlSlot>>,
}

impl<I: Injector> InputBridge<I> {
    /// Create a bridge that injects at most `max_events_per_sec` events per second.
    ///
    /// The counters are private to the bridge until [`Self::with_counters`] shares the pipeline's
    /// snapshot; the clock is [`SystemClock`] until [`Self::with_clock`] replaces it (tests only).
    pub fn new(injector: I, max_events_per_sec: u32) -> Self {
        let counters = Arc::new(AgentCounters::new());
        Self {
            injector,
            max_events_per_sec,
            clock: Arc::new(SystemClock),
            router: CtrlRouter::with_counters(Arc::clone(&counters)),
            counters,
            control: None,
        }
    }

    /// Record input counters into an existing snapshot (the pipeline's [`AgentCounters`]).
    pub fn with_counters(mut self, counters: Arc<AgentCounters>) -> Self {
        self.router = CtrlRouter::with_counters(Arc::clone(&counters));
        self.counters = counters;
        self
    }

    /// Forward session-control records (display switch, keyframe request) to the session loop.
    ///
    /// The bridge owns the only `ctrl` receiver, so it is also the only place the two halves can be
    /// split. The slot is bounded and latest-wins; see [`ControlSlot`]. Without one, control
    /// records are counted in
    /// [`AgentStats::control_records_ignored`](crate::AgentStats::control_records_ignored).
    pub fn with_control_slot(mut self, control: Arc<ControlSlot>) -> Self {
        self.control = Some(control);
        self
    }

    /// Replace the rate-limit clock (tests use a hand-advanced clock).
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// The counters this bridge updates.
    pub fn counters(&self) -> Arc<AgentCounters> {
        Arc::clone(&self.counters)
    }

    /// The injector, for tests that assert what was injected after [`Self::run`] returned.
    pub fn injector(&self) -> &I {
        &self.injector
    }

    /// Inject records until the ctrl channel closes, `stop` is set, or the injector fails.
    ///
    /// Returns `Ok(())` for the two normal ends (channel closed, stop requested) and the
    /// injector's [`InputError`] if the controlled machine refused an event. `release_all` runs
    /// exactly once on every path, including that error, before this returns.
    pub async fn run(
        &mut self,
        mut receiver: CtrlReceiver,
        stop: Arc<AtomicBool>,
    ) -> Result<(), InputError> {
        let result = self.pump(&mut receiver, &stop).await;
        // The session loop must stop waiting on the slot once the bridge is gone, exactly like a
        // closed ctrl channel did before the bounded slot existed.
        if let Some(control) = &self.control {
            control.close();
        }
        // Exactly one release per run: a controller that disconnects mid-chord must not leave the
        // controlled machine with a key held (spec §3.7, plan ruling R3). `release_all` is
        // idempotent when nothing is held.
        let released = self.injector.release_all();
        if let Err(error) = &released {
            debug!(%error, "releasing held input at the end of the input bridge failed");
        }
        result.and(released)
    }

    /// The receive loop; split out so [`Self::run`] can guarantee the release on every path.
    async fn pump(
        &mut self,
        receiver: &mut CtrlReceiver,
        stop: &AtomicBool,
    ) -> Result<(), InputError> {
        let mut limiter = RateLimiter::new(self.max_events_per_sec, self.clock.now());
        // Control records have their own, much smaller budget: they are user actions, not a
        // pointer stream, and a burst must not keep the session loop busy with display switches.
        let mut control_limiter = RateLimiter::new(MAX_CONTROL_PER_SEC, self.clock.now());
        loop {
            if stop.load(Ordering::Acquire) {
                debug!("the input bridge is stopping");
                return Ok(());
            }
            let record = match timeout(STOP_POLL_INTERVAL, receiver.recv()).await {
                Ok(Some(record)) => record,
                // The ctrl channel closed: the controller is gone (or the session is tearing down).
                Ok(None) => {
                    debug!("the ctrl channel closed; the input bridge stops");
                    return Ok(());
                }
                // Nothing arrived within the poll interval: re-check the stop flag.
                Err(_) => continue,
            };
            self.handle(&record, &mut limiter, &mut control_limiter)?;
        }
    }

    /// Decode, classify, rate-limit and inject one ctrl message.
    fn handle(
        &mut self,
        record: &[u8],
        limiter: &mut RateLimiter,
        control_limiter: &mut RateLimiter,
    ) -> Result<(), InputError> {
        let event = match self.router.route(record) {
            CtrlRoute::Input(event) => event,
            CtrlRoute::Control(action) => {
                // Session control never consumes the input budget and is never injected, but it
                // has a small budget of its own: an excess `SelectDisplay` must not grow the
                // session's queue or thrash WGC.
                let Some(control) = &self.control else {
                    self.counters.record_control_ignored();
                    return Ok(());
                };
                if !control_limiter.try_acquire(self.clock.now()) {
                    self.counters.record_control_dropped();
                    return Ok(());
                }
                match control.offer(action) {
                    ControlOffer::Queued => {}
                    ControlOffer::Replaced => self.counters.record_display_switch_coalesced(1),
                    ControlOffer::Dropped => self.counters.record_control_ignored(),
                }
                return Ok(());
            }
            // The router already counted the malformed record / ignored control record.
            CtrlRoute::Malformed | CtrlRoute::Ignored => return Ok(()),
        };

        // `ReleaseAll` never consumes budget and is never dropped, even in a flood.
        if !matches!(event, InputEvent::ReleaseAll) && !limiter.try_acquire(self.clock.now()) {
            self.counters.record_input_dropped();
            return Ok(());
        }

        self.injector.inject(event)?;
        self.counters.record_input_applied();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use super::{Clock, RateLimiter, STOP_POLL_INTERVAL};

    /// A clock that only moves when the test says so.
    struct FixedClock {
        base: Instant,
        offset_nanos: AtomicU64,
    }

    impl FixedClock {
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

    impl Clock for FixedClock {
        fn now(&self) -> Instant {
            self.base + Duration::from_nanos(self.offset_nanos.load(Ordering::Relaxed))
        }
    }

    #[test]
    fn the_bucket_starts_full_and_then_limits_to_the_rate() {
        let clock = FixedClock::new();
        let now = clock.now();
        let mut limiter = RateLimiter::new(3, now);

        assert!(limiter.try_acquire(now));
        assert!(limiter.try_acquire(now));
        assert!(limiter.try_acquire(now));
        assert!(
            !limiter.try_acquire(now),
            "the bucket holds exactly one second of budget"
        );
    }

    #[test]
    fn the_bucket_refills_continuously() {
        let clock = FixedClock::new();
        let mut limiter = RateLimiter::new(2, clock.now());
        assert!(limiter.try_acquire(clock.now()));
        assert!(limiter.try_acquire(clock.now()));
        assert!(!limiter.try_acquire(clock.now()));

        // Half a second refills one of the two tokens.
        clock.advance(Duration::from_millis(500));
        assert!(limiter.try_acquire(clock.now()));
        assert!(
            !limiter.try_acquire(clock.now()),
            "only one token was refilled"
        );

        // A long idle period does not accumulate more than one second of budget.
        clock.advance(Duration::from_secs(60));
        assert!(limiter.try_acquire(clock.now()));
        assert!(limiter.try_acquire(clock.now()));
        assert!(!limiter.try_acquire(clock.now()));
    }

    #[test]
    fn a_zero_budget_is_clamped_instead_of_disabling_input_forever() {
        let clock = FixedClock::new();
        let mut limiter = RateLimiter::new(0, clock.now());
        assert!(limiter.try_acquire(clock.now()));
        clock.advance(Duration::from_secs(1));
        assert!(limiter.try_acquire(clock.now()));
    }

    #[test]
    fn the_stop_poll_interval_is_short_enough_for_teardown() {
        // Session teardown waits for the bridge; 50 ms keeps that wait imperceptible.
        assert_eq!(STOP_POLL_INTERVAL, Duration::from_millis(50));
    }
}

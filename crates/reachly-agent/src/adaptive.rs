//! Adaptive-bitrate policy: a pure state machine that lowers the encoder's bitrate on a weak link
//! and raises it again after a sustained recovery (spec §5, M4 = the bitrate rung only).
//!
//! The policy is fed one [`TransportStats`] snapshot and the monotonic [`Instant`] it was read at;
//! it answers with an [`Action`]:
//!
//! ```text
//! loss > 5% or RTT > 150 ms for 2 s   -> StepDown { next rung } (8 -> 4 -> 2 Mbit/s)
//! no weak sample for 10 s at the tier -> StepUp { previous rung }
//! minimum 5 s between two steps       -> Keep otherwise
//! ```
//!
//! # Why this module is pure
//!
//! It owns no clock, no transport and no encoder: the caller passes `now` and the stats snapshot, so
//! the hysteresis rules are unit-tested by advancing a synthetic timeline, never by sleeping
//! (AGENTS.md §4). The policy only *decides*; the session loop hands the new rung to the pipeline,
//! which rebuilds the encoder through the same `EncodeState` path as a resolution change.
//!
//! # Timers and missing measurements
//!
//! `TransportStats` reports RTT and loss as `Option`: on this stack each side genuinely cannot
//! measure some directions (the controller has no outbound RTP stream, so the agent may never see a
//! real RTT). A `None` field is "unknown", never "zero", and an unknown field does not make the
//! link weak. A whole `None` snapshot (the session could not read stats this tick) is **skipped**:
//! it neither starts nor resets the weak/good timers, so a read hiccup cannot fake a recovery or a
//! weakness.
//!
//! # The ladder
//!
//! [`LADDER_BPS`] is 8 / 4 / 2 Mbit/s. The configured bitrate is the ceiling **and the top rung**:
//! a session configured for 12 Mbit/s starts at 12 Mbit/s and steps 12 -> 8 -> 4 -> 2, so the
//! ladder never silently starts below what the encoder is actually using (the previous behaviour
//! clamped a >8 Mbit/s session to 8 Mbit/s without ever asking the pipeline to lower it). A session
//! configured for 5 Mbit/s starts at 5 Mbit/s and steps 5 -> 4 -> 2, never above 5. A ceiling below
//! [`MIN_BITRATE_BPS`] has no rungs at all and the policy always answers [`Action::Keep`]
//! (adaptation must not raise a deliberately small bitrate). The initial tier is the session's
//! configured one and is exempt from the dwell; the 5 s dwell bounds the interval *between* steps,
//! so a link that is weak from the first second can still step down after the 2 s debounce.

use std::time::{Duration, Instant};

use reachly_transport::TransportStats;

/// The M4 bitrate ladder (spec §5): 8, 4 and 2 Mbit/s, highest first.
pub const LADDER_BPS: [u32; 3] = [8_000_000, 4_000_000, 2_000_000];

/// Lowest bitrate the policy may ever select; a step must never go below it (spec §5).
pub const MIN_BITRATE_BPS: u32 = 2_000_000;

/// Loss fraction strictly above which the link counts as weak (spec §5: `> 5%`).
pub const MAX_WEAK_LOSS: f64 = 0.05;

/// RTT in milliseconds strictly above which the link counts as weak (spec §5: `> 150ms`).
pub const MAX_WEAK_RTT_MS: f64 = 150.0;

/// How long the weak condition must be continuously true before the policy steps down.
pub const MIN_WEAK_DURATION: Duration = Duration::from_secs(2);

/// How long the link must be continuously good at the current tier before the policy steps up.
pub const MIN_GOOD_DURATION: Duration = Duration::from_secs(10);

/// Minimum time to stay in a tier after a step (spec §5: every rung is held for at least 5 s).
pub const MIN_DWELL: Duration = Duration::from_secs(5);

/// One decision of [`AdaptivePolicy`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Keep the current bitrate.
    Keep,
    /// Lower the bitrate to the next rung.
    StepDown {
        /// The rung's bitrate in bits per second.
        bitrate: u32,
    },
    /// Raise the bitrate to the previous rung.
    StepUp {
        /// The rung's bitrate in bits per second.
        bitrate: u32,
    },
}

impl Action {
    /// The bitrate this action asks for, or `None` for [`Action::Keep`].
    pub fn bitrate(self) -> Option<u32> {
        match self {
            Self::Keep => None,
            Self::StepDown { bitrate } | Self::StepUp { bitrate } => Some(bitrate),
        }
    }

    /// Short label used by diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Keep => "keep",
            Self::StepDown { .. } => "step-down",
            Self::StepUp { .. } => "step-up",
        }
    }
}

/// The bitrate rungs available for a configured ceiling, highest first.
///
/// The configured bitrate is itself the top rung — otherwise a >8 Mbit/s session would start the
/// encoder at 12 Mbit/s while the policy reported (and stepped down from) 8 Mbit/s, skipping the
/// 8 Mbit/s rung entirely. The fixed ladder rungs are added while they are strictly below the
/// ceiling. A ceiling below [`MIN_BITRATE_BPS`] yields no rungs and disables adaptation.
fn rungs_for(ceiling_bps: u32) -> Vec<u32> {
    let mut rungs = Vec::new();
    if ceiling_bps >= MIN_BITRATE_BPS {
        rungs.push(ceiling_bps);
        for rung in LADDER_BPS {
            if rung < ceiling_bps {
                rungs.push(rung);
            }
        }
    }
    rungs
}

/// Decides when the stream's bitrate moves along the ladder.
///
/// Create one per session with the configured bitrate as the ceiling; feed it every
/// [`TransportStats`] snapshot the session loop reads (including the `None` of a failed read) and
/// the monotonic instant of that read. The policy is deterministic: the same sequence of
/// observations always produces the same actions.
#[derive(Debug)]
pub struct AdaptivePolicy {
    /// Bitrate rungs available for the configured ceiling, highest first (empty = disabled).
    rungs: Vec<u32>,
    /// Configured ceiling, reported by [`Self::bitrate_bps`] when the ladder is disabled.
    configured_bps: u32,
    /// Index into [`Self::rungs`] of the current tier.
    tier: usize,
    /// When the link most recently became weak, if it is weak right now.
    weak_since: Option<Instant>,
    /// When the link most recently became continuously good, if it is good right now.
    good_since: Option<Instant>,
    /// When the last tier change happened; `None` until the first step (the configured tier is
    /// the session's starting point and exempt from the dwell).
    last_step_at: Option<Instant>,
}

impl AdaptivePolicy {
    /// Create a policy whose ceiling is the session's configured bitrate.
    pub fn new(configured_bps: u32) -> Self {
        Self {
            rungs: rungs_for(configured_bps),
            configured_bps,
            tier: 0,
            weak_since: None,
            good_since: None,
            last_step_at: None,
        }
    }

    /// Whether the configured bitrate leaves at least two rungs to move between.
    pub fn is_enabled(&self) -> bool {
        self.rungs.len() > 1
    }

    /// The bitrate of the current tier (the configured ceiling when adaptation is disabled).
    pub fn bitrate_bps(&self) -> u32 {
        self.rungs
            .get(self.tier)
            .copied()
            .unwrap_or(self.configured_bps)
    }

    /// How long the link has been continuously weak, or `None` when it is not weak now.
    ///
    /// This is the debounce timer the 1 Hz summary line reports, so an operator can see a link
    /// that is degrading before it reaches [`MIN_WEAK_DURATION`].
    pub fn weak_for(&self, now: Instant) -> Option<Duration> {
        self.weak_since
            .map(|since| now.saturating_duration_since(since))
    }

    /// Feed one stats snapshot read at `now` and return the resulting action.
    ///
    /// - `None` (the read failed) is skipped: it changes no timer and answers
    ///   [`Action::Keep`].
    /// - A weak sample starts the weak timer (if it was not running) and clears the good timer;
    ///   after [`MIN_WEAK_DURATION`] of continuous weakness, [`MIN_DWELL`] since the previous
    ///   step and a rung below, the policy answers [`Action::StepDown`].
    /// - A good sample starts the good timer (if it was not running) and clears the weak timer;
    ///   after [`MIN_GOOD_DURATION`] at the current tier, [`MIN_DWELL`] since the previous step and
    ///   a rung above, it answers [`Action::StepUp`].
    ///
    /// Every action resets the dwell, so two steps are always at least [`MIN_DWELL`] apart.
    pub fn observe(&mut self, now: Instant, stats: Option<TransportStats>) -> Action {
        let Some(stats) = stats else {
            return Action::Keep;
        };

        if is_weak(&stats) {
            self.good_since = None;
            let weak_since = *self.weak_since.get_or_insert(now);
            let weak_for = now.saturating_duration_since(weak_since);
            if weak_for >= MIN_WEAK_DURATION
                && self.dwell_elapsed(now)
                && self.tier + 1 < self.rungs.len()
            {
                self.tier += 1;
                self.last_step_at = Some(now);
                return Action::StepDown {
                    bitrate: self.rungs[self.tier],
                };
            }
            return Action::Keep;
        }

        self.weak_since = None;
        let good_since = *self.good_since.get_or_insert(now);
        let good_for = now.saturating_duration_since(good_since);
        if good_for >= MIN_GOOD_DURATION && self.dwell_elapsed(now) && self.tier > 0 {
            self.tier -= 1;
            self.last_step_at = Some(now);
            // The up-step needs a fresh 10 s of "good at the current (new) tier"; otherwise a good
            // link would climb every rung on consecutive samples.
            self.good_since = Some(now);
            return Action::StepUp {
                bitrate: self.rungs[self.tier],
            };
        }
        Action::Keep
    }

    /// Whether [`MIN_DWELL`] has passed since the previous step (or no step happened yet).
    fn dwell_elapsed(&self, now: Instant) -> bool {
        self.last_step_at
            .is_none_or(|last| now.saturating_duration_since(last) >= MIN_DWELL)
    }
}

/// Whether one snapshot describes a weak link.
///
/// The thresholds are strict (`> 5%`, `> 150 ms`). A field that is `None`, not finite or outside its
/// domain is treated as "no measurement" and does not make the link weak: [the transport
/// docs](reachly_transport::TransportStats) define `None` as absent, never as zero.
fn is_weak(stats: &TransportStats) -> bool {
    let loss = stats
        .fraction_lost
        .filter(|value| value.is_finite() && (0.0..=1.0).contains(value));
    let rtt = stats
        .rtt_ms
        .filter(|value| value.is_finite() && *value >= 0.0);
    loss.is_some_and(|value| value > MAX_WEAK_LOSS)
        || rtt.is_some_and(|value| value > MAX_WEAK_RTT_MS)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use reachly_transport::TransportStats;

    use super::{
        Action, AdaptivePolicy, LADDER_BPS, MAX_WEAK_LOSS, MAX_WEAK_RTT_MS, MIN_BITRATE_BPS,
        MIN_GOOD_DURATION, MIN_WEAK_DURATION,
    };

    const TOP: u32 = 8_000_000;
    const STEP: Duration = Duration::from_millis(100);

    fn good() -> TransportStats {
        TransportStats {
            rtt_ms: Some(20.0),
            fraction_lost: Some(0.001),
            ..TransportStats::default()
        }
    }

    fn weak() -> TransportStats {
        TransportStats {
            rtt_ms: Some(20.0),
            fraction_lost: Some(0.10),
            ..TransportStats::default()
        }
    }

    fn at(base: Instant, millis: u64) -> Instant {
        base + Duration::from_millis(millis)
    }

    fn step_down(bitrate: u32) -> Action {
        Action::StepDown { bitrate }
    }

    fn step_up(bitrate: u32) -> Action {
        Action::StepUp { bitrate }
    }

    /// Feed weak samples at a 100 ms cadence from `from` to `to` (exclusive), returning the first
    /// action that is not `Keep` (or `Keep` if none was).
    fn feed_weak_until(policy: &mut AdaptivePolicy, base: Instant, from: u64, to: u64) -> Action {
        let mut action = Action::Keep;
        let mut millis = from;
        while millis < to {
            action = policy.observe(at(base, millis), Some(weak()));
            if action != Action::Keep {
                return action;
            }
            millis += STEP.as_millis() as u64;
        }
        action
    }

    #[test]
    fn weak_for_1_9_s_keeps_and_2_0_s_steps_down() {
        let base = Instant::now();
        let mut policy = AdaptivePolicy::new(TOP);
        // Weak starts at the first sample (t = 0), so the debounce is anchored at 0.
        assert_eq!(
            feed_weak_until(&mut policy, base, 0, 1_900),
            Action::Keep,
            "1.9 s of a continuous weak condition must not step down yet"
        );
        assert_eq!(
            policy.observe(at(base, 2_000), Some(weak())),
            step_down(4_000_000),
            "2.0 s of a continuous weak condition must step down exactly one rung"
        );
        assert_eq!(policy.bitrate_bps(), 4_000_000);
    }

    #[test]
    fn a_single_bad_sample_does_not_step_down() {
        let base = Instant::now();
        let mut policy = AdaptivePolicy::new(TOP);
        for millis in (0..5_000).step_by(100) {
            assert_eq!(policy.observe(at(base, millis), Some(good())), Action::Keep);
        }
        // One weak sample is noise: the weak timer must not reach 2 s.
        assert_eq!(policy.observe(at(base, 5_000), Some(weak())), Action::Keep);
        for millis in (5_100..10_000).step_by(100) {
            assert_eq!(policy.observe(at(base, millis), Some(good())), Action::Keep);
        }
        // The single weak sample must have been reset: a fresh weak run needs its own 2 s, even
        // though the first weak sample was more than 2 s earlier.
        assert_eq!(policy.observe(at(base, 10_000), Some(weak())), Action::Keep);
        assert_eq!(
            policy.observe(at(base, 11_000), Some(good())),
            Action::Keep,
            "a good sample ends the fresh weak run"
        );
        assert_eq!(policy.observe(at(base, 12_000), Some(weak())), Action::Keep);
        assert_eq!(
            policy.observe(at(base, 13_900), Some(weak())),
            Action::Keep,
            "1.9 s into the fresh run must not step"
        );
        assert_eq!(policy.bitrate_bps(), TOP);
        assert_eq!(
            policy.observe(at(base, 14_000), Some(weak())),
            step_down(4_000_000),
            "2.0 s into the fresh run steps down"
        );
    }

    #[test]
    fn good_for_9_9_s_keeps_and_10_s_steps_up() {
        let base = Instant::now();
        let mut policy = AdaptivePolicy::new(TOP);
        assert_eq!(
            feed_weak_until(&mut policy, base, 0, 2_100),
            step_down(4_000_000),
            "the test needs a lower tier first"
        );
        // The link recovers on the next sample, at t = 2.1 s.
        assert_eq!(policy.observe(at(base, 2_100), Some(good())), Action::Keep);
        let recovered_at = 2_100;
        assert_eq!(
            policy.observe(at(base, recovered_at + 9_900), Some(good())),
            Action::Keep,
            "9.9 s of continuous good must not step up yet"
        );
        assert_eq!(
            policy.observe(
                at(base, recovered_at + MIN_GOOD_DURATION.as_millis() as u64),
                Some(good())
            ),
            step_up(TOP),
            "10 s of continuous good at the tier must step up exactly one rung"
        );
        assert_eq!(policy.bitrate_bps(), TOP);
        // The up-step restarted the timer: another good sample immediately after is not another
        // step (and the ladder has no rung above the configured ceiling anyway).
        assert_eq!(policy.observe(at(base, 12_200), Some(good())), Action::Keep);
    }

    #[test]
    fn a_second_step_down_waits_for_the_five_second_dwell() {
        let base = Instant::now();
        let mut policy = AdaptivePolicy::new(TOP);
        assert_eq!(
            feed_weak_until(&mut policy, base, 0, 2_100),
            step_down(4_000_000)
        );
        // The weak condition is still continuous, but the tier must be held for 5 s.
        assert_eq!(
            feed_weak_until(&mut policy, base, 2_100, 7_000),
            Action::Keep,
            "a second step down before the 5 s dwell elapsed must be blocked"
        );
        assert_eq!(
            policy.observe(at(base, 7_000), Some(weak())),
            step_down(MIN_BITRATE_BPS),
            "5 s after the first step, a still-weak link steps down again"
        );
        assert_eq!(policy.bitrate_bps(), MIN_BITRATE_BPS);
    }

    #[test]
    fn sustained_weakness_steps_to_the_floor_and_no_further() {
        let base = Instant::now();
        let mut policy = AdaptivePolicy::new(TOP);
        assert_eq!(
            feed_weak_until(&mut policy, base, 0, 2_100),
            step_down(4_000_000)
        );
        assert_eq!(
            feed_weak_until(&mut policy, base, 2_100, 7_100),
            step_down(MIN_BITRATE_BPS)
        );
        // Already at 2 Mbit/s: even a much worse link must keep (no rung below the floor).
        let harsher = TransportStats {
            rtt_ms: Some(5_000.0),
            fraction_lost: Some(1.0),
            ..TransportStats::default()
        };
        for millis in (7_100..120_000).step_by(1_000) {
            assert_eq!(
                policy.observe(at(base, millis), Some(harsher)),
                Action::Keep,
                "the ladder floor is {MIN_BITRATE_BPS} bit/s"
            );
        }
        assert_eq!(policy.bitrate_bps(), MIN_BITRATE_BPS);
    }

    #[test]
    fn the_ladder_never_goes_above_the_configured_ceiling() {
        // Configured for 4 Mbit/s: the ladder is 4 -> 2 and the step up returns to 4, never 8.
        let base = Instant::now();
        let mut policy = AdaptivePolicy::new(4_000_000);
        assert_eq!(policy.bitrate_bps(), 4_000_000);
        assert_eq!(
            feed_weak_until(&mut policy, base, 0, 2_100),
            step_down(MIN_BITRATE_BPS)
        );
        assert_eq!(policy.observe(at(base, 2_100), Some(good())), Action::Keep);
        assert_eq!(
            policy.observe(
                at(base, 2_100 + MIN_GOOD_DURATION.as_millis() as u64),
                Some(good())
            ),
            step_up(4_000_000),
            "the step up must stop at the configured ceiling, not at the ladder top"
        );
        assert_eq!(policy.bitrate_bps(), 4_000_000);

        // A configured ceiling above the ladder top is itself the top rung, so the ladder is
        // 12 -> 8 -> 4 -> 2 and the 8 Mbit/s rung is not skipped.
        let mut policy = AdaptivePolicy::new(12_000_000);
        assert_eq!(policy.bitrate_bps(), 12_000_000);
        assert_eq!(
            feed_weak_until(&mut policy, base, 0, 2_100),
            step_down(8_000_000),
            "a 12 Mbit/s stream first steps to the 8 Mbit/s rung"
        );
        assert_eq!(
            feed_weak_until(&mut policy, base, 2_100, 7_100),
            step_down(4_000_000)
        );
        assert_eq!(
            feed_weak_until(&mut policy, base, 7_100, 12_100),
            step_down(MIN_BITRATE_BPS)
        );
        // A ceiling between two ladder rungs is itself the top rung, and the next step down is the
        // ladder rung below it.
        let mut policy = AdaptivePolicy::new(5_000_000);
        assert_eq!(policy.bitrate_bps(), 5_000_000);
        assert_eq!(
            feed_weak_until(&mut policy, base, 0, 2_100),
            step_down(4_000_000)
        );
        assert_eq!(
            AdaptivePolicy::new(1_000_000).bitrate_bps(),
            1_000_000,
            "a ceiling below the floor is reported as configured and never adapted"
        );
        assert!(!AdaptivePolicy::new(1_000_000).is_enabled());
    }

    #[test]
    fn missing_stats_are_skipped_without_resetting_the_timers() {
        let base = Instant::now();
        let mut policy = AdaptivePolicy::new(TOP);
        // Unknown samples alone never step (and never start a timer).
        for millis in (0..10_000).step_by(1_000) {
            assert_eq!(policy.observe(at(base, millis), None), Action::Keep);
        }
        // A weak sample at 0, then a failed read, then weak again at 2.0 s: the unknown sample did
        // not reset `weak_since`, so the condition has been continuous for 2 s.
        assert_eq!(policy.observe(at(base, 10_000), Some(weak())), Action::Keep);
        assert_eq!(policy.observe(at(base, 11_000), None), Action::Keep);
        assert_eq!(
            policy.observe(at(base, 12_000), Some(weak())),
            step_down(4_000_000),
            "a missing read must not reset the weak timer"
        );
        // Same for the good timer: it starts at 12.1 s, a failed read at 22.0 s does not reset it,
        // and the good sample at 22.1 s completes the 10 s.
        assert_eq!(policy.observe(at(base, 12_100), Some(good())), Action::Keep);
        assert_eq!(policy.observe(at(base, 22_000), None), Action::Keep);
        assert_eq!(
            policy.observe(at(base, 22_100), Some(good())),
            step_up(TOP),
            "a missing read must not reset the good timer"
        );
    }

    #[test]
    fn the_weak_thresholds_are_strict_and_unknown_fields_are_not_weak() {
        let base = Instant::now();
        // Exactly at the threshold is not weak: 10 s at the boundary keeps the top tier.
        let boundary = TransportStats {
            rtt_ms: Some(MAX_WEAK_RTT_MS),
            fraction_lost: Some(MAX_WEAK_LOSS),
            ..TransportStats::default()
        };
        let mut policy = AdaptivePolicy::new(TOP);
        for millis in (0..10_000).step_by(100) {
            assert_eq!(
                policy.observe(at(base, millis), Some(boundary)),
                Action::Keep,
                "5% loss and 150 ms RTT are the boundary, not a weak link"
            );
        }
        // Unknown measurements are not weak either.
        let unknown = TransportStats {
            rtt_ms: None,
            fraction_lost: None,
            ..TransportStats::default()
        };
        for millis in (10_000..20_000).step_by(100) {
            assert_eq!(
                policy.observe(at(base, millis), Some(unknown)),
                Action::Keep
            );
        }
        assert_eq!(policy.bitrate_bps(), TOP);

        // One field just above its threshold is enough.
        let lossy = TransportStats {
            rtt_ms: Some(0.0),
            fraction_lost: Some(MAX_WEAK_LOSS + 0.001),
            ..TransportStats::default()
        };
        let mut policy = AdaptivePolicy::new(TOP);
        assert_eq!(policy.observe(at(base, 0), Some(lossy)), Action::Keep);
        assert_eq!(
            policy.observe(at(base, 2_000), Some(lossy)),
            step_down(4_000_000),
            "loss just above 5% is weak"
        );

        let slow = TransportStats {
            rtt_ms: Some(MAX_WEAK_RTT_MS + 0.1),
            fraction_lost: Some(0.0),
            ..TransportStats::default()
        };
        let mut policy = AdaptivePolicy::new(TOP);
        assert_eq!(policy.observe(at(base, 0), Some(slow)), Action::Keep);
        assert_eq!(
            policy.observe(at(base, 2_000), Some(slow)),
            step_down(4_000_000),
            "RTT just above 150 ms is weak"
        );
    }

    #[test]
    fn weak_for_reports_the_running_debounce_timer() {
        let base = Instant::now();
        let mut policy = AdaptivePolicy::new(TOP);
        assert_eq!(policy.weak_for(at(base, 0)), None);
        assert_eq!(policy.observe(at(base, 0), Some(weak())), Action::Keep);
        assert_eq!(
            policy.weak_for(at(base, 1_500)),
            Some(Duration::from_millis(1_500))
        );
        assert_eq!(policy.observe(at(base, 1_600), Some(good())), Action::Keep);
        assert_eq!(
            policy.weak_for(at(base, 1_700)),
            None,
            "a good sample clears the weak timer"
        );
    }

    #[test]
    fn the_debounce_constants_match_the_spec() {
        assert_eq!(MIN_WEAK_DURATION, Duration::from_secs(2));
        assert_eq!(MIN_GOOD_DURATION, Duration::from_secs(10));
        assert_eq!(LADDER_BPS, [8_000_000, 4_000_000, 2_000_000]);
    }
}

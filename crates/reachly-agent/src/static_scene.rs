//! Static-scene policy: a pure, injectable state machine that decides when the encoder may drop
//! from the configured frame rate to a low-rate mode (spec §5).
//!
//! The pipeline samples a cheap GPU-side content hash of the captured frame (16×16 downsample, see
//! [`reachly_encode_win::frame_signature`]) at a bounded rate and feeds it to
//! [`StaticScenePolicy::on_sample`]. Ten consecutive **identical** samples mean the scene has not
//! changed, so the stream can be throttled; the first different sample, or any input event, restores
//! the configured rate immediately:
//!
//! ```text
//! 10 × same hash         -> Throttled { fps: 5, max_bitrate: 500 kbit/s }
//! different hash / input -> Normal    { fps: configured, bitrate: configured }
//! ```
//!
//! # Why this module is pure
//!
//! It owns no clock, no texture and no encoder: callers pass the hash and the elapsed-time gating
//! lives in the pipeline. That keeps the hysteresis rules unit-testable without a GPU (AGENTS.md §4)
//! and makes the decisions idempotent — a repeated `Throttled`/`Normal` decision is reported as
//! [`Decision::Unchanged`], so the pipeline only rebuilds the encoder when the mode actually changes.
//! Ten identical samples are counted after the *first* sample of a run, so the first ten samples of a
//! still scene throttle on the tenth call.
//!
//! # What a "change" means
//!
//! The signature is a 16×16 downsample, so small content changes (a caret, a one-pixel cursor
//! movement) can average away. That is deliberate: the spec asks for a coarse "is the desktop still
//! moving" signal, and the input path is the authoritative escape hatch — any injected event
//! restores the full rate before the next sample is even needed.

use crate::stats::StreamMode;

/// Frame rate the encoder drops to while the scene is static (spec §5).
pub const THROTTLE_FPS: u32 = 5;
/// Bitrate ceiling in the throttled mode: ≤ 500 kbit/s (spec §5).
pub const THROTTLE_MAX_BITRATE_BPS: u32 = 500_000;
/// Number of consecutive identical samples required before throttling starts.
pub const STATIC_FRAMES_BEFORE_THROTTLE: u32 = 10;

/// The encoder settings a decision asks for.
///
/// The pipeline maps a [`Decision`] onto [`StreamSettings`] and hands it to the encode stage; the
/// stage rebuilds the encoder lazily with the new rate/bitrate (the same rebuild path used for a
/// resolution change).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamSettings {
    /// Frame rate written to the H.264 SPS and used for sample durations.
    pub fps: u32,
    /// Target H.264 bitrate in bits per second.
    pub bitrate_bps: u32,
}

/// One transition produced by [`StaticScenePolicy`].
///
/// `Unchanged` covers both "still normal" and "still throttled": repeating a decision never asks the
/// caller to rebuild the encoder again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Keep the current encoder settings.
    Unchanged,
    /// Restore the configured (unthrottled) stream settings.
    Normal {
        /// Configured frame rate.
        fps: u32,
        /// Configured bitrate in bits per second.
        bitrate: u32,
    },
    /// Throttle the stream for a static scene.
    Throttled {
        /// Reduced frame rate.
        fps: u32,
        /// Bitrate ceiling while throttled, in bits per second.
        max_bitrate: u32,
    },
}

impl Decision {
    /// The stream settings this decision asks for, or `None` for [`Decision::Unchanged`].
    pub fn settings(self) -> Option<StreamSettings> {
        match self {
            Self::Unchanged => None,
            Self::Normal { fps, bitrate } => Some(StreamSettings {
                fps,
                bitrate_bps: bitrate,
            }),
            Self::Throttled { fps, max_bitrate } => Some(StreamSettings {
                fps,
                bitrate_bps: max_bitrate,
            }),
        }
    }
}

/// Decides when a still scene may drop to [`THROTTLE_FPS`] and when it must be restored.
///
/// Create one per session from the negotiated [`StreamSettings`]; feed it sampled frame hashes and
/// input notifications in the order the pipeline observes them. All methods are idempotent: they
/// return [`Decision::Unchanged`] when the mode does not change.
#[derive(Clone, Debug)]
pub struct StaticScenePolicy {
    /// Frame rate to restore on a change / input.
    configured_fps: u32,
    /// Bitrate to restore on a change / input.
    configured_bitrate_bps: u32,
    /// Hash of the previous sample, or `None` before the first one.
    last_hash: Option<u64>,
    /// Consecutive samples equal to `last_hash`.
    identical: u32,
    /// Current mode.
    mode: StreamMode,
}

impl StaticScenePolicy {
    /// Create a policy that restores `fps`/`bitrate_bps` when the scene changes or input arrives.
    ///
    /// The values are clamped to at least 1 so a caller bug cannot produce a zero-rate encoder
    /// configuration; the pipeline only creates a policy from a validated [`crate::AgentConfig`].
    pub fn new(fps: u32, bitrate_bps: u32) -> Self {
        Self {
            configured_fps: fps.max(1),
            configured_bitrate_bps: bitrate_bps.max(1),
            last_hash: None,
            identical: 0,
            mode: StreamMode::Normal,
        }
    }

    /// Current mode (what the encoder is expected to be running at).
    pub fn mode(&self) -> StreamMode {
        self.mode
    }

    /// Observe one sampled frame hash.
    ///
    /// - ten consecutive identical hashes (the tenth call of a run) → [`Decision::Throttled`];
    /// - a different hash while throttled → [`Decision::Normal`] immediately;
    /// - a different hash while normal → the run restarts and the decision is unchanged;
    /// - any sample that does not change the mode → [`Decision::Unchanged`].
    pub fn on_sample(&mut self, hash: u64) -> Decision {
        if self.last_hash != Some(hash) {
            self.last_hash = Some(hash);
            self.identical = 1;
            if self.mode == StreamMode::Throttled {
                self.mode = StreamMode::Normal;
                return self.normal_decision();
            }
            return Decision::Unchanged;
        }

        self.identical = self.identical.saturating_add(1);
        if self.mode == StreamMode::Normal && self.identical >= STATIC_FRAMES_BEFORE_THROTTLE {
            self.mode = StreamMode::Throttled;
            return Decision::Throttled {
                fps: THROTTLE_FPS.min(self.configured_fps),
                // Never raise the bitrate above what the session negotiated.
                max_bitrate: THROTTLE_MAX_BITRATE_BPS.min(self.configured_bitrate_bps),
            };
        }
        Decision::Unchanged
    }

    /// Observe an input event (any decoded keyboard/mouse event, including one dropped by the
    /// input bridge's rate limit).
    ///
    /// While throttled this restores the configured settings immediately and restarts the identical
    /// counter; while normal it only resets the counter so stale samples cannot count towards a
    /// throttle that started before the event.
    pub fn on_input(&mut self) -> Decision {
        self.identical = 0;
        if self.mode == StreamMode::Throttled {
            self.mode = StreamMode::Normal;
            return self.normal_decision();
        }
        Decision::Unchanged
    }

    fn normal_decision(&self) -> Decision {
        Decision::Normal {
            fps: self.configured_fps,
            bitrate: self.configured_bitrate_bps,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Decision, STATIC_FRAMES_BEFORE_THROTTLE, StaticScenePolicy, THROTTLE_FPS,
        THROTTLE_MAX_BITRATE_BPS,
    };
    use crate::stats::StreamMode;

    const NORMAL_FPS: u32 = 60;
    const NORMAL_BITRATE: u32 = 8_000_000;
    const HASH: u64 = 0x1234_5678_9abc_def0;

    fn policy() -> StaticScenePolicy {
        StaticScenePolicy::new(NORMAL_FPS, NORMAL_BITRATE)
    }

    fn normal_decision() -> Decision {
        Decision::Normal {
            fps: NORMAL_FPS,
            bitrate: NORMAL_BITRATE,
        }
    }

    fn throttled_decision() -> Decision {
        Decision::Throttled {
            fps: THROTTLE_FPS,
            max_bitrate: THROTTLE_MAX_BITRATE_BPS,
        }
    }

    #[test]
    fn nine_identical_samples_stay_normal_and_the_tenth_throttles() {
        let mut policy = policy();
        for sample in 1..STATIC_FRAMES_BEFORE_THROTTLE {
            assert_eq!(
                policy.on_sample(HASH),
                Decision::Unchanged,
                "sample {sample} of a still scene must not throttle yet"
            );
            assert_eq!(policy.mode(), StreamMode::Normal);
        }
        assert_eq!(policy.on_sample(HASH), throttled_decision());
        assert_eq!(policy.mode(), StreamMode::Throttled);
        assert_eq!(throttled_decision().settings().map(|s| s.fps), Some(5));
    }

    #[test]
    fn a_changed_hash_resets_the_run_and_restores_a_throttled_stream() {
        let mut policy = policy();
        for _ in 0..STATIC_FRAMES_BEFORE_THROTTLE {
            let _ = policy.on_sample(HASH);
        }
        assert_eq!(policy.mode(), StreamMode::Throttled);

        let changed = HASH ^ 1;
        assert_eq!(policy.on_sample(changed), normal_decision());
        assert_eq!(policy.mode(), StreamMode::Normal);

        // The run restarted with the new hash: eight more samples are still below the threshold,
        // and the tenth identical sample throttles again.
        for _ in 0..STATIC_FRAMES_BEFORE_THROTTLE - 2 {
            assert_eq!(policy.on_sample(changed), Decision::Unchanged);
        }
        assert_eq!(policy.on_sample(changed), throttled_decision());
    }

    #[test]
    fn a_changed_hash_while_normal_does_not_throttle() {
        let mut policy = policy();
        for _ in 0..STATIC_FRAMES_BEFORE_THROTTLE - 1 {
            let _ = policy.on_sample(HASH);
        }
        // One different sample breaks the run; the count must restart from one.
        assert_eq!(policy.on_sample(HASH ^ 1), Decision::Unchanged);
        for _ in 0..STATIC_FRAMES_BEFORE_THROTTLE - 2 {
            assert_eq!(policy.on_sample(HASH ^ 1), Decision::Unchanged);
        }
        assert_eq!(policy.on_sample(HASH ^ 1), throttled_decision());
    }

    #[test]
    fn input_while_throttled_restores_immediately() {
        let mut policy = policy();
        for _ in 0..STATIC_FRAMES_BEFORE_THROTTLE {
            let _ = policy.on_sample(HASH);
        }
        assert_eq!(policy.mode(), StreamMode::Throttled);

        assert_eq!(policy.on_input(), normal_decision());
        assert_eq!(policy.mode(), StreamMode::Normal);

        // The counter restarted: the tenth identical sample after the input throttles again.
        for sample in 1..STATIC_FRAMES_BEFORE_THROTTLE {
            assert_eq!(
                policy.on_sample(HASH),
                Decision::Unchanged,
                "sample {sample} after an input must stay normal"
            );
        }
        assert_eq!(policy.on_sample(HASH), throttled_decision());
        assert_eq!(policy.mode(), StreamMode::Throttled);
    }

    #[test]
    fn input_while_normal_is_idempotent_and_resets_the_run() {
        let mut policy = policy();
        for _ in 0..STATIC_FRAMES_BEFORE_THROTTLE - 1 {
            let _ = policy.on_sample(HASH);
        }
        assert_eq!(policy.on_input(), Decision::Unchanged);
        // Nine samples after the event still do not reach ten; the tenth does.
        for _ in 0..STATIC_FRAMES_BEFORE_THROTTLE - 1 {
            assert_eq!(policy.on_sample(HASH), Decision::Unchanged);
        }
        assert_eq!(policy.on_sample(HASH), throttled_decision());
    }

    #[test]
    fn repeating_a_decision_is_a_no_op() {
        let mut policy = policy();
        for _ in 0..STATIC_FRAMES_BEFORE_THROTTLE {
            let _ = policy.on_sample(HASH);
        }
        assert_eq!(policy.mode(), StreamMode::Throttled);
        // Further identical samples must not ask for another rebuild.
        for _ in 0..100 {
            assert_eq!(policy.on_sample(HASH), Decision::Unchanged);
        }
        assert_eq!(policy.mode(), StreamMode::Throttled);
    }

    #[test]
    fn alternating_hash_noise_never_throttles() {
        let mut policy = policy();
        for sample in 0..1_000 {
            let hash = if sample % 2 == 0 { HASH } else { HASH ^ 0x5555 };
            assert_eq!(
                policy.on_sample(hash),
                Decision::Unchanged,
                "alternating content is motion, not a static scene"
            );
        }
        assert_eq!(policy.mode(), StreamMode::Normal);
    }

    #[test]
    fn the_throttled_bitrate_never_exceeds_the_negotiated_one() {
        let mut policy = StaticScenePolicy::new(60, 300_000);
        let mut decision = Decision::Unchanged;
        for _ in 0..STATIC_FRAMES_BEFORE_THROTTLE {
            decision = policy.on_sample(HASH);
        }
        assert_eq!(
            decision,
            Decision::Throttled {
                fps: THROTTLE_FPS,
                max_bitrate: 300_000,
            },
            "a negotiated bitrate below the cap must not be raised by throttling"
        );
    }
}

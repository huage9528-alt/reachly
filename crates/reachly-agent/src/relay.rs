//! Relay-mode policy: detect a TURN-relayed media path and cap the stream quality.
//!
//! When the selected ICE candidate pair has a `relay` candidate on either side, the media crosses
//! a TURN server that pays for the traffic twice. The session loop therefore locks the stream to a
//! bounded quality ([`RELAY_MAX_FPS`] plus a configurable bitrate ceiling, defaulting to
//! [`RELAY_MAX_BITRATE_BPS`]) and the controller is told to show the degraded mode in its title.
//!
//! # Where the decision lives
//!
//! Detection is a pure function of one [`TransportStats`] sample: [`RelayPolicy::observe`] reports
//! the transition ([`RelayTransition::Entered`] / [`RelayTransition::Exited`]) exactly once, and
//! the session loop publishes the resulting mode to the encode thread through the pipeline's
//! lock-free handle. The cap itself ([`relay_cap`]) is applied by the encode loop **last**, on top
//! of the static-scene and adaptive settings, so it is an upper bound neither of those can exceed.
//!
//! A missing or failed stats read (`None`) and `relay == None` are *unknown*: they neither enter
//! nor exit relay mode. A one-tick read hiccup must not restore full quality while the media is
//! still being relayed; the next successful sample settles the state.

use reachly_transport::TransportStats;

/// Frame-rate ceiling while the media path is relayed (spec §5, M5).
pub const RELAY_MAX_FPS: u32 = 30;

/// Default bitrate ceiling while the media path is relayed: 8 Mbit/s (spec §5, M5).
///
/// The session can lower it with `--relay-bitrate`; the configured value is itself clamped by
/// `--max-bitrate`, so this constant is only the default and the upper bound of that default.
pub const RELAY_MAX_BITRATE_BPS: u32 = 8_000_000;

/// The relay ceiling after applying the session's hard `--max-bitrate` ceiling.
///
/// Both inputs are configured by the operator; the result is the one the encode thread uses, so a
/// relay ceiling can never exceed the stream's hard ceiling.
pub fn relay_bitrate_cap(relay_bitrate_bps: u32, max_bitrate_bps: u32) -> u32 {
    relay_bitrate_bps.min(max_bitrate_bps)
}

/// Apply the relay ceiling to a base frame rate and bitrate.
///
/// The cap only lowers: a stream already below either ceiling is returned unchanged, so a static
/// scene at 5 fps / 500 kbit/s stays there and a negotiated 6 Mbit/s stream is never raised to the
/// configured 8 Mbit/s relay ceiling. `relay == false` is the direct (or unknown-but-not-confirmed)
/// path and changes nothing.
pub fn relay_cap(
    fps: u32,
    bitrate_bps: u32,
    relay: bool,
    relay_max_bitrate_bps: u32,
) -> (u32, u32) {
    if relay {
        (
            fps.min(RELAY_MAX_FPS),
            bitrate_bps.min(relay_max_bitrate_bps),
        )
    } else {
        (fps, bitrate_bps)
    }
}

/// One relay-mode transition observed by [`RelayPolicy`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelayTransition {
    /// The mode did not change (including every unknown sample).
    Unchanged,
    /// The selected pair became relayed: the session must apply the cap.
    Entered,
    /// The selected pair is no longer relayed: the session must restore the configured quality.
    Exited,
}

/// Tracks whether the current media path is relayed.
///
/// One instance per session, fed the same 1 Hz [`TransportStats`] sample the adaptive policy sees.
/// `observe` is idempotent: a repeated `relay == Some(true)` sample answers
/// [`RelayTransition::Unchanged`], so the caller logs and counts each transition exactly once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RelayPolicy {
    /// Whether relay mode is currently active.
    active: bool,
}

impl RelayPolicy {
    /// A policy that starts in direct mode.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the session should currently be running with the relay cap.
    pub fn active(self) -> bool {
        self.active
    }

    /// Feed one stats sample and report a transition, if any.
    ///
    /// Unknown samples — a failed read, or a report without a selected candidate pair — leave the
    /// state untouched: `None` is not `Some(false)`.
    pub fn observe(&mut self, stats: Option<TransportStats>) -> RelayTransition {
        match stats.and_then(|stats| stats.relay) {
            Some(true) if !self.active => {
                self.active = true;
                RelayTransition::Entered
            }
            Some(false) if self.active => {
                self.active = false;
                RelayTransition::Exited
            }
            _ => RelayTransition::Unchanged,
        }
    }
}

/// The `relay=` field of the 1 Hz summary line: `true`, `false` or `unknown`.
///
/// This reports the *sample*, not the applied mode: a failed read is genuinely unknown and must
/// not be printed as `false`.
pub fn relay_label(relay: Option<bool>) -> &'static str {
    match relay {
        Some(true) => "true",
        Some(false) => "false",
        None => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use reachly_transport::TransportStats;

    use super::{
        RELAY_MAX_BITRATE_BPS, RELAY_MAX_FPS, RelayPolicy, RelayTransition, relay_bitrate_cap,
        relay_cap, relay_label,
    };

    fn relayed() -> TransportStats {
        TransportStats {
            relay: Some(true),
            ..TransportStats::default()
        }
    }

    fn direct() -> TransportStats {
        TransportStats {
            relay: Some(false),
            ..TransportStats::default()
        }
    }

    fn unknown() -> TransportStats {
        TransportStats::default()
    }

    #[test]
    fn the_cap_table_is_an_upper_bound_only() {
        let cap = RELAY_MAX_BITRATE_BPS;
        assert_eq!(
            relay_cap(60, 12_000_000, true, cap),
            (RELAY_MAX_FPS, cap),
            "a relayed 1080p60/12 Mbit/s stream is capped to 30 fps / the configured 8 Mbit/s"
        );
        assert_eq!(
            relay_cap(60, 8_000_000, true, cap),
            (RELAY_MAX_FPS, 8_000_000),
            "exactly the default cap applies only the frame-rate ceiling"
        );
        assert_eq!(
            relay_cap(60, 8_000_000, false, cap),
            (60, 8_000_000),
            "a direct link keeps the configured quality"
        );
        assert_eq!(
            relay_cap(5, 500_000, true, cap),
            (5, 500_000),
            "the static-scene tier is already below both caps"
        );
        assert_eq!(
            relay_cap(30, 8_000_000, true, cap),
            (30, 8_000_000),
            "exactly at the ceilings is allowed"
        );
        assert_eq!(
            relay_cap(60, 2_000_000, true, cap),
            (30, 2_000_000),
            "the cap never raises the adaptive rung back to the ceiling"
        );
    }

    #[test]
    fn a_configured_relay_ceiling_is_an_upper_bound_of_its_own() {
        assert_eq!(
            relay_cap(60, 12_000_000, true, 6_000_000),
            (RELAY_MAX_FPS, 6_000_000),
            "a lower --relay-bitrate lowers the relay cap"
        );
        assert_eq!(
            relay_cap(60, 4_000_000, true, 6_000_000),
            (RELAY_MAX_FPS, 4_000_000),
            "a relay ceiling never raises a stream that is already lower"
        );
        assert_eq!(
            relay_cap(60, 12_000_000, true, 2_000_000),
            (RELAY_MAX_FPS, 2_000_000),
            "the relay ceiling can go below the adaptive ladder floor if configured so"
        );
    }

    #[test]
    fn the_relay_ceiling_is_clamped_by_the_hard_max_bitrate() {
        assert_eq!(
            relay_bitrate_cap(8_000_000, 6_000_000),
            6_000_000,
            "the relay ceiling can never exceed --max-bitrate"
        );
        assert_eq!(
            relay_bitrate_cap(4_000_000, 6_000_000),
            4_000_000,
            "a relay ceiling below the hard ceiling is kept"
        );
        assert_eq!(
            relay_bitrate_cap(8_000_000, 8_000_000),
            8_000_000,
            "equal ceilings are allowed"
        );
    }

    #[test]
    fn entering_and_leaving_relay_is_reported_once() {
        let mut policy = RelayPolicy::new();
        assert!(!policy.active());
        assert_eq!(policy.observe(Some(relayed())), RelayTransition::Entered);
        assert!(policy.active());
        assert_eq!(
            policy.observe(Some(relayed())),
            RelayTransition::Unchanged,
            "a repeated relay sample must not log or count again"
        );
        assert_eq!(policy.observe(Some(direct())), RelayTransition::Exited);
        assert!(!policy.active());
        assert_eq!(policy.observe(Some(direct())), RelayTransition::Unchanged);
    }

    #[test]
    fn unknown_samples_do_not_flap_the_mode() {
        let mut policy = RelayPolicy::new();
        assert_eq!(policy.observe(None), RelayTransition::Unchanged);
        assert_eq!(policy.observe(Some(unknown())), RelayTransition::Unchanged);
        assert!(!policy.active());

        assert_eq!(policy.observe(Some(relayed())), RelayTransition::Entered);
        assert_eq!(
            policy.observe(None),
            RelayTransition::Unchanged,
            "a failed read must not restore full quality while still relayed"
        );
        assert_eq!(
            policy.observe(Some(unknown())),
            RelayTransition::Unchanged,
            "a report without a selected pair is unknown, not direct"
        );
        assert!(policy.active());

        assert_eq!(policy.observe(Some(direct())), RelayTransition::Exited);
    }

    #[test]
    fn a_relay_sample_lowers_the_effective_settings_and_leaving_restores_them() {
        // The session loop's part: turn a relay stats sample into the applied cap, then undo it.
        let base = (60, 12_000_000);
        let mut policy = RelayPolicy::new();
        let mut applied = base;
        assert_eq!(policy.observe(Some(direct())), RelayTransition::Unchanged);
        assert_eq!(applied, base);

        assert_eq!(policy.observe(Some(relayed())), RelayTransition::Entered);
        applied = relay_cap(applied.0, applied.1, policy.active(), 8_000_000);
        assert_eq!(applied, (30, 8_000_000));

        assert_eq!(policy.observe(Some(direct())), RelayTransition::Exited);
        applied = relay_cap(base.0, base.1, policy.active(), 8_000_000);
        assert_eq!(
            applied, base,
            "leaving relay restores the configured quality"
        );
    }

    #[test]
    fn the_summary_label_distinguishes_unknown_from_false() {
        assert_eq!(relay_label(Some(true)), "true");
        assert_eq!(relay_label(Some(false)), "false");
        assert_eq!(relay_label(None), "unknown");
    }
}

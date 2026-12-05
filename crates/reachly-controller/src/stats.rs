//! Render/decode statistics primitives for the controller.
//!
//! The controller UI displays decode-latency percentiles (spec §3.6 / §4.2), and the pipeline
//! (Task 6) needs a fixed-memory window of recent samples: a frame's latency is only interesting
//! for the last few hundred frames, and an unbounded `Vec` on a 60 fps path is a slow leak. The
//! frame path itself only calls [`RollingStats::push`]; the percentile computation happens when
//! the UI asks for stats, not per frame.
//!
//! The same module holds the M4 session-side statistics: [`ControllerCounters`] (hotkey and
//! clipboard counters shared with the tokio tasks), [`LinkSampler`] (RTT/loss kept from the
//! transport and the inbound bitrate derived from consecutive byte counters) and the formatting
//! functions for the 1 Hz summary line. A missing measurement is `None` and renders as `unknown`,
//! never as a made-up 0.
//!
//! This module is pure (no Win32), so its behaviour is unit-tested on any machine.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use reachly_transport::TransportStats;

/// A fixed-capacity window over the most recent samples.
///
/// Percentiles use the nearest-rank method over a sorted snapshot (the same convention as the
/// M1 capture benchmark): `rank = round((len - 1) * p)`. With a single sample, p50 and p95 are
/// that sample. Non-finite samples (NaN/inf) are ignored: they would poison the sort and are
/// always a bug in the caller, not a latency.
#[derive(Clone, Debug)]
pub struct RollingStats {
    /// Maximum number of retained samples (at least 1).
    capacity: usize,
    /// Most recent samples, oldest first.
    samples: VecDeque<f32>,
}

impl RollingStats {
    /// Create a window that keeps at most `capacity` samples (clamped to at least 1).
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            capacity,
            samples: VecDeque::with_capacity(capacity.min(4096)),
        }
    }

    /// Push one sample, evicting the oldest when the window is full.
    pub fn push(&mut self, sample: f32) {
        if !sample.is_finite() {
            return;
        }
        if self.samples.len() == self.capacity {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
    }

    /// Median (p50) of the retained samples, or `None` when empty.
    pub fn p50(&self) -> Option<f32> {
        self.percentile(0.50)
    }

    /// p95 of the retained samples, or `None` when empty.
    pub fn p95(&self) -> Option<f32> {
        self.percentile(0.95)
    }

    /// Number of retained samples.
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    /// Whether no samples are retained.
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// Drop every retained sample (e.g. after a stream or resolution change).
    pub fn clear(&mut self) {
        self.samples.clear();
    }

    /// Nearest-rank percentile over a sorted copy of the window.
    fn percentile(&self, percent: f64) -> Option<f32> {
        if self.samples.is_empty() {
            return None;
        }
        let mut sorted: Vec<f32> = self.samples.iter().copied().collect();
        sorted.sort_unstable_by(f32::total_cmp);
        let last = sorted.len() - 1;
        let rank = (last as f64 * percent.clamp(0.0, 1.0)).round() as usize;
        sorted.get(rank.min(last)).copied()
    }
}

/// Counters recorded by the controller's session tasks (hotkeys, clipboard, display list).
///
/// Shared behind an `Arc` between the tokio tasks (clipboard loop, control writer, ctrl reader)
/// and the window thread that emits the 1 Hz line, so one snapshot covers the whole session
/// without blocking any of them. Every increment is a relaxed atomic: these are diagnostics, not
/// synchronisation.
#[derive(Debug, Default)]
pub struct ControllerCounters {
    display_switches_sent: AtomicU64,
    display_switch_dropped: AtomicU64,
    clipboard_sent: AtomicU64,
    clipboard_received: AtomicU64,
    clipboard_dropped: AtomicU64,
}

/// Snapshot of [`ControllerCounters`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ControllerCounts {
    /// `SelectDisplay` records the dedicated control writer actually queued on the `ctrl` channel.
    pub display_switches_sent: u64,
    /// `SelectDisplay` records dropped because the bounded hotkey queue was full.
    pub display_switch_dropped: u64,
    /// Local clipboard texts queued on the `clip` channel.
    pub clipboard_sent: u64,
    /// Remote clipboard texts applied to the local clipboard.
    pub clipboard_received: u64,
    /// Clipboard work skipped: oversize text, invalid UTF-8, a held/busy clipboard or a failed
    /// read/write. A busy clipboard counts once per skipped poll (about five per second), which is
    /// a poll counter, not a "distinct content" counter.
    pub clipboard_dropped: u64,
}

impl ControllerCounters {
    /// Zeroed counters.
    pub fn new() -> Self {
        Self::default()
    }

    /// Count one display switch queued on the `ctrl` channel.
    pub fn record_display_switch_sent(&self) {
        self.display_switches_sent.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one display switch dropped because the bounded hotkey queue was full.
    pub fn record_display_switch_dropped(&self) {
        self.display_switch_dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one local clipboard text queued on the `clip` channel.
    pub fn record_clipboard_sent(&self) {
        self.clipboard_sent.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one remote clipboard text applied to the local clipboard.
    pub fn record_clipboard_received(&self) {
        self.clipboard_received.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one skipped or dropped clipboard unit of work.
    pub fn record_clipboard_dropped(&self) {
        self.clipboard_dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Read all counters at once.
    pub fn snapshot(&self) -> ControllerCounts {
        ControllerCounts {
            display_switches_sent: self.display_switches_sent.load(Ordering::Relaxed),
            display_switch_dropped: self.display_switch_dropped.load(Ordering::Relaxed),
            clipboard_sent: self.clipboard_sent.load(Ordering::Relaxed),
            clipboard_received: self.clipboard_received.load(Ordering::Relaxed),
            clipboard_dropped: self.clipboard_dropped.load(Ordering::Relaxed),
        }
    }
}

/// The link sample derived from one `TransportStats` snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LinkSample {
    /// Round-trip time in milliseconds; `None` until a real RTCP measurement exists.
    pub rtt_ms: Option<f64>,
    /// Loss fraction (`0.0..=1.0`); `None` until the transport can measure it.
    pub fraction_lost: Option<f64>,
    /// Inbound RTP payload bitrate in bits per second, derived from consecutive byte counters.
    pub bitrate_bps: Option<f64>,
    /// Whether the media path is relayed (`None` until a selected candidate pair is reported).
    pub relay: Option<bool>,
}

/// One 1 Hz snapshot of everything the controller summary line reports beyond the frame counters.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SessionSummary {
    /// RTT in milliseconds (`None` = no measurement yet).
    pub rtt_ms: Option<f64>,
    /// Loss fraction (`None` = no measurement yet).
    pub fraction_lost: Option<f64>,
    /// Measured inbound payload bitrate (`None` = fewer than two samples).
    pub bitrate_bps: Option<f64>,
    /// Whether the media path is relayed (`None` = no selected pair reported yet).
    pub relay: Option<bool>,
    /// Hotkey/clipboard counters.
    pub counts: ControllerCounts,
}

impl SessionSummary {
    /// The RTT summary field; a missing measurement renders as `unknown`, never as 0.
    pub fn rtt_field(&self) -> String {
        format_rtt(self.rtt_ms)
    }

    /// The loss summary field; a missing measurement renders as `unknown`.
    pub fn loss_field(&self) -> String {
        format_loss(self.fraction_lost)
    }

    /// The bitrate-tier summary field (nearest M4 ladder rung), or `unknown`.
    pub fn bitrate_tier_field(&self) -> String {
        format_bitrate_tier(self.bitrate_bps)
    }

    /// The raw measured inbound bitrate, or `unknown`.
    pub fn inbound_field(&self) -> String {
        format_mbps(self.bitrate_bps)
    }

    /// The relay summary field: `true`, `false` or `unknown` (never invented).
    pub fn relay_field(&self) -> &'static str {
        format_relay(self.relay)
    }
}

/// Format an optional RTT in milliseconds: `unknown` when there is no measurement yet.
///
/// A measurement is never invented from a missing one: the controller has no outbound RTP stream,
/// so its RTT can legitimately stay `None` for a whole session.
pub fn format_rtt(rtt_ms: Option<f64>) -> String {
    match rtt_ms.filter(|value| value.is_finite() && *value >= 0.0) {
        Some(ms) => format!("{ms:.1} ms"),
        None => "unknown".to_owned(),
    }
}

/// Format an optional loss fraction as a percentage: `unknown` when there is no measurement yet.
pub fn format_loss(fraction_lost: Option<f64>) -> String {
    match fraction_lost.filter(|value| value.is_finite() && (0.0..=1.0).contains(value)) {
        Some(fraction) => format!("{:.1}%", fraction * 100.0),
        None => "unknown".to_owned(),
    }
}

/// Format an optional inbound bitrate in Mbps: `unknown` when there is no measurement yet.
pub fn format_mbps(bitrate_bps: Option<f64>) -> String {
    match bitrate_bps.filter(|value| value.is_finite() && *value >= 0.0) {
        Some(bps) => format!("{:.1} Mbps", bps / 1_000_000.0),
        None => "unknown".to_owned(),
    }
}

/// Format the relay mode for the summary line: `true`, `false` or `unknown`.
///
/// `None` is "no selected candidate pair reported yet" (or a failed read), which is not the same
/// claim as "the media is direct"; it must never be printed as `false`.
pub fn format_relay(relay: Option<bool>) -> &'static str {
    match relay {
        Some(true) => "true",
        Some(false) => "false",
        None => "unknown",
    }
}

/// The M4 adaptive bitrate ladder (spec §5): 8, 4 and 2 Mbit/s.
pub const BITRATE_TIERS_BPS: [u32; 3] = [8_000_000, 4_000_000, 2_000_000];

/// The ladder rung nearest to a measured inbound bitrate, or `None` before a measurement.
///
/// The controller never receives the agent's configured target, so this is a measurement-derived
/// approximation for the summary line (the raw Mbps is printed next to it). Ties go to the higher
/// rung, and a rate below the ladder still reports the lowest rung rather than "unknown": a
/// 0.5 Mbit/s static scene is clearly far below 2 Mbit/s, but hiding the tier entirely would be
/// less informative than naming the nearest configured rung.
pub fn bitrate_tier(bitrate_bps: Option<f64>) -> Option<u32> {
    let bps = bitrate_bps.filter(|value| value.is_finite() && *value >= 0.0)?;
    BITRATE_TIERS_BPS.iter().copied().min_by(|left, right| {
        (bps - f64::from(*left))
            .abs()
            .total_cmp(&(bps - f64::from(*right)).abs())
    })
}

/// Format the bitrate tier for the summary line: `8 Mbps` / `4 Mbps` / `2 Mbps`, or `unknown`.
pub fn format_bitrate_tier(bitrate_bps: Option<f64>) -> String {
    match bitrate_tier(bitrate_bps) {
        Some(tier) => format!("{} Mbps", tier / 1_000_000),
        None => "unknown".to_owned(),
    }
}

/// Turns successive [`TransportStats`] snapshots into the link fields of a [`SessionSummary`].
///
/// The inbound bitrate uses the difference between two `bytes_received` counters over the
/// monotonic time between observations; it is `None` until two samples share a counter epoch. A
/// counter that goes backwards is treated as a new epoch (the rate is unknown again). A failed
/// read (`None`) clears the RTT/loss measurements: keeping them would show a value that may be
/// minutes old as if it were current, and the summary cannot tell the difference.
#[derive(Debug, Default)]
pub struct LinkSampler {
    /// The latest measured values.
    last: LinkSample,
    /// Previous observation: when it happened and the byte counter at that point.
    previous: Option<(Instant, u64)>,
}

impl LinkSampler {
    /// A sampler with no measurement yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one stats snapshot (or `None` when the read failed) and return the current sample.
    pub fn observe(&mut self, stats: Option<TransportStats>, now: Instant) -> LinkSample {
        let Some(stats) = stats else {
            // A failed read is "no measurement", not "the same as last time": clear the link
            // fields so a stale RTT/loss is never reported as current.
            self.last.rtt_ms = None;
            self.last.fraction_lost = None;
            self.last.bitrate_bps = None;
            self.last.relay = None;
            self.previous = None;
            return self.last;
        };
        // Keep the latest real measurement: a snapshot without one does not erase it.
        if stats.rtt_ms.is_some() {
            self.last.rtt_ms = stats.rtt_ms;
        }
        if stats.fraction_lost.is_some() {
            self.last.fraction_lost = stats.fraction_lost;
        }
        // Relay is part of the snapshot itself: `Some(true/false)` replaces the previous sample,
        // `None` is "the report has no selected pair", which is reported as unknown.
        self.last.relay = stats.relay;

        let bytes = stats.bytes_received;
        self.last.bitrate_bps = match self.previous {
            Some((previous_at, previous_bytes)) => {
                let elapsed = now.saturating_duration_since(previous_at).as_secs_f64();
                if bytes < previous_bytes {
                    // Counter reset (new counter epoch): the old rate no longer applies.
                    None
                } else if elapsed > 0.0 {
                    Some((bytes - previous_bytes) as f64 * 8.0 / elapsed)
                } else {
                    self.last.bitrate_bps
                }
            }
            None => None,
        };
        self.previous = Some((now, bytes));
        self.last
    }

    /// The latest sample (all `None` before the first successful observation).
    pub fn latest(&self) -> LinkSample {
        self.last
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ControllerCounters, LinkSampler, RollingStats, bitrate_tier, format_bitrate_tier,
        format_loss, format_mbps, format_relay, format_rtt,
    };
    use reachly_transport::TransportStats;
    use std::time::{Duration, Instant};

    #[test]
    fn nearest_rank_matches_the_capture_benchmark_convention() {
        let mut stats = RollingStats::new(100);
        for sample in 1..=100 {
            stats.push(sample as f32);
        }
        assert_eq!(stats.p50(), Some(51.0));
        assert_eq!(stats.p95(), Some(95.0));
    }

    #[test]
    fn negative_and_zero_samples_are_kept() {
        let mut stats = RollingStats::new(4);
        stats.push(-1.0);
        stats.push(0.0);
        stats.push(1.0);
        assert_eq!(stats.p50(), Some(0.0));
    }

    #[test]
    fn total_order_handles_equal_samples() {
        let mut stats = RollingStats::new(4);
        for _ in 0..4 {
            stats.push(2.5);
        }
        assert_eq!(stats.p95(), Some(2.5));
    }

    #[test]
    fn a_missing_measurement_renders_as_unknown_not_zero() {
        assert_eq!(format_rtt(None), "unknown");
        assert_eq!(format_loss(None), "unknown");
        assert_eq!(format_mbps(None), "unknown");
        assert_eq!(format_bitrate_tier(None), "unknown");
        assert_eq!(format_relay(None), "unknown");
        // Invalid measurements are treated like missing ones, never silently as 0.
        assert_eq!(format_rtt(Some(f64::NAN)), "unknown");
        assert_eq!(format_loss(Some(1.5)), "unknown");
        assert_eq!(format_mbps(Some(-1.0)), "unknown");
    }

    #[test]
    fn the_relay_field_prints_the_three_documented_values() {
        assert_eq!(format_relay(Some(true)), "true");
        assert_eq!(format_relay(Some(false)), "false");
        assert_eq!(format_relay(None), "unknown");
    }

    #[test]
    fn the_link_sampler_keeps_the_relay_state_with_the_sample() {
        let start = Instant::now();
        let mut sampler = LinkSampler::new();
        assert_eq!(sampler.latest().relay, None);

        let relayed = sampler.observe(
            Some(TransportStats {
                relay: Some(true),
                ..TransportStats::default()
            }),
            start,
        );
        assert_eq!(relayed.relay, Some(true));
        assert_eq!(sampler.latest().relay, Some(true));

        let direct = sampler.observe(
            Some(TransportStats {
                relay: Some(false),
                ..TransportStats::default()
            }),
            start + Duration::from_secs(1),
        );
        assert_eq!(direct.relay, Some(false));

        // A failed read is unknown, not the stale value: the summary must not claim a mode the
        // transport could not report.
        assert_eq!(
            sampler.observe(None, start + Duration::from_secs(2)).relay,
            None
        );
    }

    #[test]
    fn measured_values_are_formatted_with_their_units() {
        assert_eq!(format_rtt(Some(31.25)), "31.2 ms");
        assert_eq!(format_loss(Some(0.0125)), "1.2%");
        assert_eq!(format_loss(Some(0.0)), "0.0%");
        assert_eq!(format_mbps(Some(7_400_000.0)), "7.4 Mbps");
    }

    #[test]
    fn the_bitrate_tier_is_the_nearest_ladder_rung() {
        assert_eq!(bitrate_tier(Some(7_500_000.0)), Some(8_000_000));
        assert_eq!(bitrate_tier(Some(4_000_000.0)), Some(4_000_000));
        assert_eq!(bitrate_tier(Some(1_900_000.0)), Some(2_000_000));
        assert_eq!(
            bitrate_tier(Some(6_000_000.0)),
            Some(8_000_000),
            "a tie goes to the higher rung"
        );
        assert_eq!(format_bitrate_tier(Some(3_900_000.0)), "4 Mbps");
    }

    #[test]
    fn the_link_sampler_derives_the_inbound_bitrate_from_byte_counters() {
        let start = Instant::now();
        let mut sampler = LinkSampler::new();
        let first = sampler.observe(
            Some(TransportStats {
                bytes_received: 1_000,
                ..TransportStats::default()
            }),
            start,
        );
        assert_eq!(first.bitrate_bps, None, "one sample cannot give a rate");

        // 1 MiB more in one second = 8 Mbit/s.
        let second = sampler.observe(
            Some(TransportStats {
                rtt_ms: Some(12.0),
                fraction_lost: Some(0.01),
                bytes_received: 1_000 + 1_048_576,
                ..TransportStats::default()
            }),
            start + Duration::from_secs(1),
        );
        assert_eq!(second.rtt_ms, Some(12.0));
        assert_eq!(second.fraction_lost, Some(0.01));
        assert_eq!(second.bitrate_bps, Some(8_388_608.0));
    }

    #[test]
    fn a_failed_stats_read_clears_the_stale_measurements() {
        let start = Instant::now();
        let mut sampler = LinkSampler::new();
        sampler.observe(
            Some(TransportStats {
                rtt_ms: Some(20.0),
                fraction_lost: Some(0.1),
                bytes_received: 10,
                ..TransportStats::default()
            }),
            start,
        );
        sampler.observe(
            Some(TransportStats {
                bytes_received: 1_000,
                ..TransportStats::default()
            }),
            start + Duration::from_secs(1),
        );
        assert!(sampler.latest().bitrate_bps.is_some());

        let after_failure = sampler.observe(None, start + Duration::from_secs(2));
        assert_eq!(
            after_failure.rtt_ms, None,
            "a failed read must not report a stale RTT as current"
        );
        assert_eq!(after_failure.fraction_lost, None);
        assert_eq!(after_failure.bitrate_bps, None);
        assert_eq!(sampler.latest().rtt_ms, None);
    }

    #[test]
    fn a_counter_reset_clears_the_derived_bitrate_instead_of_underflowing() {
        let start = Instant::now();
        let mut sampler = LinkSampler::new();
        sampler.observe(
            Some(TransportStats {
                bytes_received: 1_000,
                ..TransportStats::default()
            }),
            start,
        );
        sampler.observe(
            Some(TransportStats {
                bytes_received: 2_000,
                ..TransportStats::default()
            }),
            start + Duration::from_secs(1),
        );
        assert!(sampler.latest().bitrate_bps.is_some());

        let reset = sampler.observe(
            Some(TransportStats {
                bytes_received: 10,
                ..TransportStats::default()
            }),
            start + Duration::from_secs(2),
        );
        assert_eq!(reset.bitrate_bps, None, "a new epoch has no rate yet");
        assert_eq!(sampler.latest().rtt_ms, None);
    }

    #[test]
    fn controller_counters_start_at_zero_and_surface_recorded_work() {
        let counters = ControllerCounters::new();
        assert_eq!(counters.snapshot(), super::ControllerCounts::default());
        counters.record_display_switch_sent();
        counters.record_display_switch_dropped();
        counters.record_clipboard_sent();
        counters.record_clipboard_received();
        counters.record_clipboard_dropped();
        let counts = counters.snapshot();
        assert_eq!(counts.display_switches_sent, 1);
        assert_eq!(counts.display_switch_dropped, 1);
        assert_eq!(counts.clipboard_sent, 1);
        assert_eq!(counts.clipboard_received, 1);
        assert_eq!(counts.clipboard_dropped, 1);
    }
}

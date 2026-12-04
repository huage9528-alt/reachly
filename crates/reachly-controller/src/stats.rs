//! Render/decode statistics primitives for the controller.
//!
//! The controller UI displays decode-latency percentiles (spec §3.6 / §4.2), and the pipeline
//! (Task 6) needs a fixed-memory window of recent samples: a frame's latency is only interesting
//! for the last few hundred frames, and an unbounded `Vec` on a 60 fps path is a slow leak. The
//! frame path itself only calls [`RollingStats::push`]; the percentile computation happens when
//! the UI asks for stats, not per frame.
//!
//! This module is pure (no Win32), so its behaviour is unit-tested on any machine.

use std::collections::VecDeque;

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

#[cfg(test)]
mod tests {
    use super::RollingStats;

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
}

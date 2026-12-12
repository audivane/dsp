//! The hard cap on a lane's solver work (module docs, "Bounded work and the
//! floor"), whatever the drive. Work is counted in device evaluations; a
//! class AB solve on its near-rail steps counts [`FEEDBACK_CLIP_UNITS`]
//! more, as its evaluations cost about twice an ordinary one's.
//!
//! Two limits, both read from the sequence of solver samples alone (never
//! the callbacks), so these limits do not depend on the block size. (The
//! near-rail borrowing allowance, outside this cap, resets per callback.)
//!
//! - **Span:** at most a share per solver sample over any [`CAP_SAMPLES`]
//!   consecutive samples. A sample may solve while the samples before it
//!   in the span left room, and its solve is admitted whole, so a span holds
//!   its share plus one sample's work. A callback of a multiple of
//!   [`CAP_SAMPLES`] solver samples (128 frames at 176.4 kHz, or at 48 kHz on
//!   the Standard tier's 192 kHz) has the same allowance per span.
//! - **Sustained** (the class AB amp): a bucket that refills
//!   [`FEEDBACK_SUSTAINED`] units per solver sample and holds at most
//!   [`FEEDBACK_DEPTH`], so steady work stays at that rate and music bursts
//!   draw on the bucket up to the span's share.
//!
//! Sizing (owner 2026-12-03): the reference machine is a current laptop
//! core (Ryzen AI 7 350), and a worst-case callback may need up to about
//! 1.3 to 1.5 times its period there (current desktop cores are about 30%
//! faster single core), while typical music keeps a margin. The earlier
//! limits (a span share of 6 and a sustained rate of 3.75, sized to keep
//! the laptop within its period) skipped solves on a steady tone at the
//! clip point and left H4 about 16 dB over the ngspice reference. At 1.5
//! times those limits, the clip-point H4 is within 0.2 dB of the reference
//! at 48 kHz/128 and 44.1 kHz/1,024 frames; at 1.25 times it still falls
//! back. Paced laptop timing at 48 kHz/128 frames (performance profile):
//! stress p99 1.23 and maximum 1.50 periods, typical program p99 0.85.
//! Research round `2026-12-03-classab-history`. The amp needs about 3.5 per
//! sample on quiet music already.

use audivane_protocol::ipc::ClassAbWorkCap;

/// Solver samples one span covers.
pub const CAP_SAMPLES: usize = 128;
/// Evaluations per solver sample a span allows for every circuit but the
/// class AB amp: every other stock circuit stays under 6 at any drive.
pub const CAP_EVALS: u32 = 8;
/// The class AB amp's span share, units per solver sample (in quarters): 9.
/// At 4.75 music crests 2 dB over the clip fall back on nearly every track
/// of the corpus; at 6 a steady tone at the clip point still falls back.
pub const FEEDBACK_SPAN_QUARTERS: u32 = 36;
/// The class AB amp's sustained rate, units per solver sample. At 3.5 quiet
/// music already skips; at 3.75 a steady tone at the clip point does.
pub const FEEDBACK_SUSTAINED: f64 = 5.625;
/// The class AB amp's bucket, units: a burst at the span's share for about
/// 1100 solver samples (6 ms).
pub const FEEDBACK_DEPTH: f64 = 3_840.0;
/// Extra units for a class AB solve at the clip.
pub const FEEDBACK_CLIP_UNITS: usize = 2;

#[derive(Clone, Debug, PartialEq)]
pub(in crate::harmonics::circuit) struct WorkCap {
    /// Units of the last [`CAP_SAMPLES`] samples (a ring).
    spent: [u16; CAP_SAMPLES],
    sum: u32,
    pos: usize,
    pub(in crate::harmonics::circuit) denials: u64,
    limit: u32,
    /// The sustained bucket (infinite: none).
    level: f64,
    rate: f64,
    depth: f64,
    #[cfg(any(test, feature = "classab-research"))]
    pub(in crate::harmonics::circuit) total: u64,
    /// Near-rail solves charged like ordinary ones (research).
    #[cfg(feature = "classab-research-solver")]
    unweighted: bool,
}

impl WorkCap {
    /// The same admission state, ignoring the cumulative denial count.
    pub(in crate::harmonics::circuit) fn same_state(&self, other: &Self) -> bool {
        self.spent == other.spent
            && self.sum == other.sum
            && self.pos == other.pos
            && self.limit == other.limit
            && self.level == other.level
            && self.rate == other.rate
            && self.depth == other.depth
    }

    /// The span alone, at [`CAP_EVALS`].
    pub(in crate::harmonics::circuit) fn new() -> Self {
        Self {
            spent: [0; CAP_SAMPLES],
            sum: 0,
            pos: 0,
            denials: 0,
            limit: CAP_EVALS * CAP_SAMPLES as u32,
            level: f64::INFINITY,
            rate: f64::INFINITY,
            depth: f64::INFINITY,
            #[cfg(any(test, feature = "classab-research"))]
            total: 0,
            #[cfg(feature = "classab-research-solver")]
            unweighted: false,
        }
    }

    /// The class AB amp's span and sustained bucket.
    pub(in crate::harmonics::circuit) fn feedback() -> Self {
        Self {
            limit: FEEDBACK_SPAN_QUARTERS * CAP_SAMPLES as u32 / 4,
            level: FEEDBACK_DEPTH,
            rate: FEEDBACK_SUSTAINED,
            depth: FEEDBACK_DEPTH,
            ..Self::new()
        }
    }

    pub(in crate::harmonics::circuit) fn set_feedback_level(&mut self, level: ClassAbWorkCap) {
        let (span, rate, depth) = match level {
            ClassAbWorkCap::Extended => {
                (FEEDBACK_SPAN_QUARTERS, FEEDBACK_SUSTAINED, FEEDBACK_DEPTH)
            }
            ClassAbWorkCap::Reduced => (24, 3.75, 2_560.0),
        };
        let limit = span * CAP_SAMPLES as u32 / 4;
        if self.limit != limit && self.depth.is_finite() {
            self.limit = limit;
            self.rate = rate;
            self.depth = depth;
            self.level = self.level.min(depth);
        }
    }

    /// Use the old work history with this lane's own limits.
    pub(in crate::harmonics::circuit) fn inherit_history(&mut self, old: &Self) {
        self.spent = old.spent;
        self.sum = old.sum;
        self.pos = old.pos;
        self.level = old.level.min(self.depth);
    }

    #[inline]
    pub(in crate::harmonics::circuit) fn admit_feedback(&mut self) -> bool {
        let admits = self.admits();
        self.denials += u64::from(!admits);
        admits
    }

    /// Has the class AB sustained bucket.
    #[cfg(feature = "classab-research")]
    pub(in crate::harmonics::circuit) fn is_feedback(&self) -> bool {
        self.depth.is_finite()
    }

    /// The base cap's span share, sustained rate and bucket times `factor`.
    #[cfg(feature = "classab-research")]
    pub(in crate::harmonics::circuit) fn research_scale(&mut self, factor: f64) {
        if self.is_feedback() {
            self.limit = (6.0 * factor * CAP_SAMPLES as f64).round() as u32;
            self.rate = 3.75 * factor;
            self.depth = 2_560.0 * factor;
            self.level = self.depth;
        }
    }

    /// The span's limit in units (`u32::MAX`: no span gate).
    #[cfg(feature = "classab-research")]
    pub(in crate::harmonics::circuit) fn research_span(&mut self, limit: u32) {
        self.limit = limit;
    }

    /// No sustained bucket.
    #[cfg(feature = "classab-research")]
    pub(in crate::harmonics::circuit) fn research_bucket_off(&mut self) {
        self.level = f64::INFINITY;
        self.rate = f64::INFINITY;
        self.depth = f64::INFINITY;
    }

    #[cfg(feature = "classab-research-solver")]
    pub(in crate::harmonics::circuit) fn research_set_unweighted(&mut self) {
        self.unweighted = true;
    }

    #[cfg(feature = "classab-research-solver")]
    pub(in crate::harmonics::circuit) fn research_unweighted(&self) -> bool {
        self.unweighted
    }

    /// No cap (build-time simulations that are not playback's).
    pub(in crate::harmonics::circuit) fn unlimited(&mut self) {
        self.limit = u32::MAX;
        self.level = f64::INFINITY;
        self.rate = f64::INFINITY;
        self.depth = f64::INFINITY;
    }

    /// Back to a fresh lane's state (no recent work, a full bucket).
    pub(in crate::harmonics::circuit) fn clear(&mut self) {
        self.spent = [0; CAP_SAMPLES];
        self.sum = 0;
        self.pos = 0;
        self.level = self.depth;
        #[cfg(any(test, feature = "classab-research"))]
        {
            self.total = 0;
        }
    }

    /// Whether this sample may solve: the span's other samples left room
    /// and the bucket holds some.
    #[inline]
    pub(in crate::harmonics::circuit) fn admits(&self) -> bool {
        self.sum - u32::from(self.spent[self.pos]) < self.limit && self.level > 0.0
    }

    /// This sample's units (0 when skipped); then the next sample.
    #[inline]
    pub(in crate::harmonics::circuit) fn record(&mut self, units: usize) {
        #[cfg(any(test, feature = "classab-research"))]
        {
            self.total += units as u64;
        }
        let units = u16::try_from(units).unwrap_or(u16::MAX);
        self.sum = self.sum - u32::from(self.spent[self.pos]) + u32::from(units);
        self.spent[self.pos] = units;
        self.pos = (self.pos + 1) % CAP_SAMPLES;
        self.level = (self.level + self.rate).min(self.depth) - f64::from(units);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_span_holds_its_share_plus_one_sample() {
        let mut cap = WorkCap::new();
        let mut ring = std::collections::VecDeque::new();
        for n in 0..10 * CAP_SAMPLES {
            let want = [2, 40, 9, 0, 17][n % 5];
            let used = if cap.admits() { want } else { 0 };
            cap.record(used);
            ring.push_back(used);
            if ring.len() > CAP_SAMPLES {
                ring.pop_front();
            }
            let span: usize = ring.iter().sum();
            assert!(span <= CAP_EVALS as usize * CAP_SAMPLES + 40, "{n}: {span}");
        }
        // The heavy demand (13.6 per sample) is cut to the share.
        assert!(ring.iter().sum::<usize>() >= CAP_EVALS as usize * CAP_SAMPLES - 40);
    }

    #[test]
    fn changing_the_feedback_cap_keeps_span_history_and_bucket_debt() {
        let mut cap = WorkCap::feedback();
        for _ in 0..CAP_SAMPLES {
            cap.record(8);
        }
        let spent = cap.spent;
        let sum = cap.sum;
        cap.set_feedback_level(ClassAbWorkCap::Reduced);
        assert_eq!(cap.spent, spent);
        assert_eq!(cap.sum, sum);
        assert_eq!(cap.level, 2_560.0);
        assert!(!cap.admit_feedback());
        assert_eq!(cap.denials, 1);
        cap.level = -3.0;
        let pos = cap.pos;
        cap.set_feedback_level(ClassAbWorkCap::Extended);
        assert_eq!(cap.pos, pos);
        assert_eq!(cap.sum, sum);
        assert_eq!(cap.level, -3.0);
        assert!(!cap.admit_feedback());
        cap.record(0);
        assert!(cap.admits());
        assert_eq!(cap.depth, FEEDBACK_DEPTH);
    }

    #[test]
    fn the_feedback_bucket_holds_the_sustained_rate() {
        let mut cap = WorkCap::feedback();
        let samples = 100 * CAP_SAMPLES;
        let mut total = 0;
        for n in 0..samples {
            // 8.5 a sample on average: over the sustained rate, under the span.
            let want = [9, 6, 12, 7][n % 4];
            let used = if cap.admits() { want } else { 0 };
            cap.record(used);
            total += used;
        }
        // At most the rate, the bucket and one sample's overrun.
        let bound = FEEDBACK_SUSTAINED * samples as f64 + FEEDBACK_DEPTH + 12.0;
        assert!((total as f64) <= bound, "{total} > {bound}");
        assert!(total as f64 >= FEEDBACK_SUSTAINED * samples as f64 - 12.0);
    }
}

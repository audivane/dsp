//! Frames written against the device: the underrun count and the live
//! delay of an exclusive event-driven stream. Pure arithmetic, so it runs
//! (and is tested) without a device.
//!
//! # Underruns: the queue running dry between writes
//!
//! WASAPI reports no render underruns. After each write, the device's
//! queue runs dry at a time fixed then; the next write later than that by
//! more than [`DRY_TOLERANCE_NS`] left the device without data: one
//! underrun for that gap. Each gap is judged on its own, so two stalls
//! with timely writes between count twice, a stall of several periods
//! counts once, and a late wakeup is caught the same as a slow fill (the
//! dry time was fixed at the write before).
//!
//! The dry time does not come from the device clock. In exclusive event
//! mode the device signals the stream event once per period, when it
//! takes the next buffer, and the write answering event `e` must be in
//! within the headroom `H` after it: the buffer plus the stream latency
//! (`GetStreamLatency`). So after the write answering event `e`, the queue
//! runs dry at `e + P + H` (the next event plus the headroom), counted
//! from the latest event when the write came periods late.
//!
//! The event times come from the wakeups: a wakeup is never before its
//! event, and the events keep a fixed grid (the device clock), also
//! through a starvation, which inserts silence and leaves the grid alone.
//! Each wakeup's event is the latest grid point not after it, moved
//! toward the wakeup by at most [`GRID_DRIFT_PPM`] of a period: that
//! follows a device clock slower than QPC, while a run of late wakeups
//! moves it little. A wakeup earlier than the grid resets it there, and
//! events the device merged (several periods without a wakeup) skip grid
//! points. Until the stream is steady (below) each wakeup is its own
//! event, as the events right after `Start` come unevenly. A located
//! event is never before the true one (a wakeup never is), so the
//! deadlines it gives are never early.
//!
//! A write is due at the earlier of the dry time and `H` after the event
//! its wakeup located, so an event earlier than the grid foresaw (after
//! late wakeups moved it) is judged by its own deadline.
//!
//! Measured on the inbox USB driver at 10 ms periods (stream latency one
//! period, so `H` = 20 ms): a stall of 19 ms or less after the wakeup
//! never starved the device and 20 ms or more always did, whatever its
//! clock reported: its real headroom is about 0.5 ms short of `H`, and
//! stalls ending in that last half millisecond starve uncounted.
//!
//! # Delay: the clock estimate and its credit
//!
//! The delay is `written + credited - position`, from `IAudioClock`. The
//! same driver reports a lead that changes by a whole period within a run
//! (2P + 50 or P + 61 frames at 10 ms periods) and, after a starvation,
//! sometimes counts the starved time into its position and sometimes not.
//! When it counts it, every later frame of ours plays that much later and
//! the delay would read short for good, so the tracker follows the steady
//! lead and credits such a drop:
//!
//! 1. Settling: right after `Start` the position stands still for a few
//!    periods and then jumps (the driver fills its USB pipeline). Nothing
//!    is followed until the position has advanced about one period (half
//!    to one and a half) on two wakeups in a row.
//! 2. Then the steady lead is the largest lead of the last [`WINDOW`]
//!    wakeups, so a one-off late wakeup never moves it.
//! 3. An underrun restarts the window. When it is full again (within
//!    [`WINDOW`] + 2 wakeups of the underrun), a lead that settled more
//!    than the tolerance (1 ms of frames, at most half a period) below the
//!    reference is credited: the driver counted the starved time.
//! 4. Otherwise a lead that settles elsewhere is the driver re-syncing its
//!    position: the new lead becomes the reference, counted as a resync.
//!
//! Readings report the raw device position (never less than the last
//! one); the credit lives only in the delay.

/// Wakeups the steady lead is taken over.
pub const WINDOW: usize = 8;

/// How far past the dry time a write may come before it counts: QPC
/// granularity. The event estimate itself only errs late (a wakeup is
/// never before its event), so this needs no room for it.
pub const DRY_TOLERANCE_NS: u64 = 250_000;

/// How much the device clock may run slow against QPC, in parts per
/// million: the most one wakeup moves the event estimate later, as a
/// share of a period.
pub const GRID_DRIFT_PPM: i128 = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Wakeups in a row with a position step of about one period.
    Settling(u8),
    /// Filling the first window.
    Filling,
    Steady,
}

#[derive(Clone, Debug)]
pub struct DacTracker {
    period: i64,
    rate: u32,
    latency: u32,
    period_ns: i128,
    /// `H`: the time a write may take after its event.
    headroom_ns: i128,
    /// The most one wakeup moves the event estimate later.
    drift_ns: i128,
    tolerance: i64,
    written: u64,
    /// Frames the device counted while starved (credited to the delay).
    credited: u64,
    last_position: u64,
    phase: Phase,
    window: [i64; WINDOW],
    filled: usize,
    next: usize,
    lead_ref: i64,
    underruns: u64,
    resyncs: u64,
    /// The event estimate of the last wakeup (QPC ns).
    event_ns: Option<i128>,
    /// That wakeup was not written for yet.
    woke: bool,
    /// When the queue runs dry (QPC ns), from the last write.
    dry_at: Option<i128>,
    /// Wakeups left in which a lead drop is credited (after an underrun).
    settle_left: u32,
}

/// One reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lead {
    /// The raw device position (never less than the last one).
    pub position: u64,
    /// Frames written (with credits) and not yet played.
    pub delay: i64,
}

impl DacTracker {
    /// A stream of `period_frames` per period (the buffer) at `rate`, with
    /// `latency_frames` of stream latency (`GetStreamLatency`; 0 when
    /// unknown reads as one period).
    pub fn new(period_frames: u32, rate: u32, latency_frames: u32) -> Self {
        let period = i64::from(period_frames.max(1));
        let rate = rate.max(1);
        let latency = if latency_frames == 0 {
            period_frames.max(1)
        } else {
            latency_frames
        };
        let ns = |frames: i64| i128::from(frames) * 1_000_000_000 / i128::from(rate);
        Self {
            period,
            rate,
            latency,
            period_ns: ns(period),
            headroom_ns: ns(period + i64::from(latency)),
            drift_ns: (ns(period) * GRID_DRIFT_PPM / 1_000_000).max(1),
            tolerance: (i64::from(rate) / 1000).clamp(1, (period / 2).max(1)),
            written: 0,
            credited: 0,
            last_position: 0,
            phase: Phase::Settling(0),
            window: [0; WINDOW],
            filled: 0,
            next: 0,
            lead_ref: 0,
            underruns: 0,
            resyncs: 0,
            event_ns: None,
            woke: false,
            dry_at: None,
            settle_left: 0,
        }
    }

    /// Back to a stream that has written nothing (after a reset). The
    /// underrun and resync counts stay.
    pub fn reset(&mut self) {
        *self = Self {
            underruns: self.underruns,
            resyncs: self.resyncs,
            ..Self::new(self.period as u32, self.rate, self.latency)
        };
    }

    /// `frames` more were handed to the device at `now_ns` (QPC). Returns
    /// whether this write came after the queue ran dry (an underrun).
    #[inline]
    pub fn wrote(&mut self, frames: u32, now_ns: u64) -> bool {
        let now = i128::from(now_ns);
        self.written += u64::from(frames);
        // The write answering the event just located is due `H` after it,
        // also when that event came earlier than the dry time foresaw.
        let due = match (self.dry_at, self.event_ns, self.woke) {
            (Some(dry), Some(e), true) => Some(dry.min(e + self.headroom_ns)),
            (dry, ..) => dry,
        };
        let underrun = due.is_some_and(|due| now - due > i128::from(DRY_TOLERANCE_NS));
        if underrun {
            self.underruns += 1;
            self.settle_left = WINDOW as u32 + 2;
            // The lead is judged again from readings after the underrun.
            self.filled = 0;
            self.next = 0;
        }
        self.dry_at = match (self.event_ns, self.woke) {
            // Due a period after the latest event by now (a write after a
            // long stall answers the latest one), plus the headroom.
            (Some(e), true) => {
                let behind = ((now - e) / self.period_ns).max(0);
                Some(e + (behind + 1) * self.period_ns + self.headroom_ns)
            }
            // Another write for the same wakeup, or none yet (before
            // `Start`): one period more.
            _ => self.dry_at.map(|dry| dry + self.period_ns),
        };
        self.woke = false;
        underrun
    }

    /// A wakeup at `now_ns` (QPC, taken as the wait returned), with the
    /// device position (frames since start) read then, before this
    /// wakeup's write. A position that went backwards (a device reset
    /// under us) reads as the last one.
    #[inline]
    pub fn at_wakeup(&mut self, position: u64, now_ns: u64) -> Lead {
        self.locate_event(i128::from(now_ns));
        let position = position.max(self.last_position);
        let step = (position - self.last_position) as i64;
        self.last_position = position;
        let settling = self.settle_left > 0;
        self.settle_left = self.settle_left.saturating_sub(1);
        let lead = self.lead(position);
        let delay = match self.phase {
            Phase::Settling(n) => {
                let even = position > 0 && (self.period / 2..=self.period * 3 / 2).contains(&step);
                let n = if even { n + 1 } else { 0 };
                self.phase = if n >= 2 {
                    Phase::Filling
                } else {
                    Phase::Settling(n)
                };
                lead
            }
            Phase::Filling => {
                self.push(lead);
                if self.filled == WINDOW {
                    self.lead_ref = self.max();
                    self.phase = Phase::Steady;
                }
                lead
            }
            Phase::Steady => {
                self.push(lead);
                if self.filled < WINDOW {
                    lead
                } else {
                    lead + self.follow(settling)
                }
            }
        };
        Lead { position, delay }
    }

    /// The event a wakeup at `wake` answers, on the grid.
    fn locate_event(&mut self, wake: i128) {
        let e = match self.event_ns {
            // Until the stream is steady its events come unevenly: each
            // wakeup is its own event.
            Some(prev) if self.phase == Phase::Steady => {
                let periods = ((wake - prev) / self.period_ns).max(1);
                let grid = prev + periods * self.period_ns;
                if grid >= wake {
                    wake
                } else {
                    grid + (wake - grid).min(self.drift_ns)
                }
            }
            _ => wake,
        };
        self.event_ns = Some(e);
        self.woke = true;
    }

    /// Follow the steady lead; returns the credit added.
    fn follow(&mut self, settling: bool) -> i64 {
        let (top, low) = (self.max(), self.min());
        if top < self.lead_ref - self.tolerance {
            if settling {
                // The driver counted the starved time.
                let drop = self.lead_ref - top;
                self.credited += drop as u64;
                for v in &mut self.window {
                    *v += drop;
                }
                return drop;
            }
            self.lead_ref = top;
            self.resyncs += 1;
        } else if low > self.lead_ref + self.tolerance {
            self.lead_ref = low;
            self.resyncs += 1;
        }
        0
    }

    fn push(&mut self, lead: i64) {
        self.window[self.next] = lead;
        self.next = (self.next + 1) % WINDOW;
        self.filled = (self.filled + 1).min(WINDOW);
    }

    fn max(&self) -> i64 {
        self.window[..self.filled]
            .iter()
            .copied()
            .max()
            .unwrap_or(0)
    }

    fn min(&self) -> i64 {
        self.window[..self.filled]
            .iter()
            .copied()
            .min()
            .unwrap_or(0)
    }

    /// A reading between wakeups, counting nothing: the position (never
    /// less than the last one) and the delay there.
    #[inline]
    pub fn reading_at(&self, position: u64) -> Lead {
        let position = position.max(self.last_position);
        Lead {
            position,
            delay: self.lead(position),
        }
    }

    /// Delay at `position` without counting anything.
    #[inline]
    pub fn delay_at(&self, position: u64) -> i64 {
        self.reading_at(position).delay
    }

    fn lead(&self, position: u64) -> i64 {
        (self.written + self.credited) as i64 - position as i64
    }

    pub fn written(&self) -> u64 {
        self.written
    }

    /// Frames the device played that nobody wrote, as far as its position
    /// shows them.
    pub fn credited(&self) -> u64 {
        self.credited
    }

    pub fn underruns(&self) -> u64 {
        self.underruns
    }

    /// Times the steady lead moved with no underrun to explain it (the
    /// driver re-synced its position).
    pub fn resyncs(&self) -> u64 {
        self.resyncs
    }

    /// Whether the startup transient is over and the lead is followed.
    pub fn is_steady(&self) -> bool {
        self.phase == Phase::Steady
    }

    /// The steady lead (0 until [`Self::is_steady`]).
    pub fn steady_lead(&self) -> i64 {
        self.lead_ref
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: u32 = 480;
    const RATE: u32 = 48_000;
    /// 10 ms per period.
    const PERIOD_NS: u64 = 10_000_000;
    const MS: u64 = 1_000_000;
    /// Wakeup latency after the event.
    const WAKE_NS: u64 = 50_000;
    /// Fill and pack time between the wakeup and the write.
    const WORK_NS: u64 = 100_000;
    /// The lead at a steady wakeup on the measured driver.
    const LEAD: i64 = 2 * P as i64 + 50;

    /// A device like the one measured: a stream latency of one period
    /// (a headroom of 20 ms), events on a fixed grid, and a position that
    /// stands still for three wakeups after `Start`, then moves with the
    /// data.
    struct Sim {
        t: DacTracker,
        /// The device's event grid.
        event: u64,
        pos: u64,
        now: u64,
    }

    impl Sim {
        fn start() -> Self {
            let mut s = Self {
                t: DacTracker::new(P, RATE, P),
                event: 5 * MS,
                pos: 0,
                now: 0,
            };
            assert!(!s.t.wrote(P, 1));
            // Two events at once after `Start`, then an irregular one.
            for (at, pos) in [(5 * MS, 0), (5 * MS + 20_000, 0), (18 * MS, 0)] {
                s.now = at;
                s.t.at_wakeup(pos, at);
                assert!(!s.t.wrote(P, at + WORK_NS));
            }
            s.event = 25 * MS;
            s.pos = 2 * u64::from(P) - 50;
            s.next(0, 0);
            s.write(0);
            assert_eq!(s.run(3, 0), 0);
            s
        }

        /// The wakeup for the next event, `late_ns` after it; the position
        /// `extra` frames past the data.
        fn next(&mut self, late_ns: u64, extra: u64) -> Lead {
            self.event += PERIOD_NS;
            self.now = self.event + WAKE_NS + late_ns;
            self.pos = self.t.written() + extra - LEAD as u64;
            self.t.at_wakeup(self.pos, self.now)
        }

        /// The write for that wakeup, `stall_ns` late.
        fn write(&mut self, stall_ns: u64) -> bool {
            self.now += stall_ns + WORK_NS;
            self.t.wrote(P, self.now)
        }

        /// `n` periods with the wakeups `late_ns` after their events.
        fn run(&mut self, n: usize, late_ns: u64) -> u64 {
            let before = self.t.underruns();
            for _ in 0..n {
                self.next(late_ns, 0);
                self.write(0);
            }
            self.t.underruns() - before
        }

        /// A stall of `stall_ns` after a wakeup, then the wakeups the
        /// device's events cause meanwhile (merged into one, at once).
        fn stall(&mut self, stall_ns: u64) -> bool {
            self.next(0, 0);
            let counted = self.write(stall_ns);
            let missed = (self.now - self.event) / PERIOD_NS;
            if missed > 0 {
                self.event += (missed - 1) * PERIOD_NS;
                self.next(self.now - self.event - PERIOD_NS, 0);
                assert!(!self.write(0));
            }
            counted
        }
    }

    #[test]
    fn the_startup_transient_is_not_an_underrun() {
        let mut s = Sim::start();
        assert_eq!(s.run(1000, 0), 0);
        assert!(s.t.is_steady());
        assert_eq!(s.t.credited(), 0);
        assert_eq!(s.t.resyncs(), 0);
        assert_eq!(s.t.steady_lead(), LEAD);
    }

    #[test]
    fn steady_playback_with_wakeup_jitter_counts_nothing() {
        let mut s = Sim::start();
        let jitter_us = [0, 300, 1200, 100, 2500, 0, 800, 4000, 50, 1500, 6000, 200];
        for i in 0..5000 {
            s.next(jitter_us[i % jitter_us.len()] * 1000, 0);
            assert!(!s.write(0), "wakeup {i}");
        }
        assert_eq!(s.t.underruns(), 0);
    }

    /// The reviewer's sequence: eight wakeups 2 ms late move the grid
    /// estimate later; then a prompt event whose write lands 21.1 ms after
    /// it, past its real deadline. Every repeat counts.
    #[test]
    fn a_late_write_after_a_run_of_late_wakeups_counts() {
        let mut s = Sim::start();
        s.run(50, 0);
        for _ in 0..10 {
            for _ in 0..8 {
                s.next(2 * MS, 0);
                assert!(!s.write(0));
            }
            assert!(s.stall(21_100_000 - WAKE_NS - WORK_NS));
            assert_eq!(s.run(5, 0), 0);
        }
        assert_eq!(s.t.underruns(), 10);
    }

    #[test]
    fn steady_playback_with_late_wakeups_under_the_headroom_counts_nothing() {
        let mut s = Sim::start();
        for late in [0, 3, 9, 1, 15, 0, 18, 2] {
            assert_eq!(s.run(50, late * MS), 0);
            s.run(1, 0);
        }
    }

    #[test]
    fn a_stall_under_the_headroom_is_not_an_underrun() {
        let mut s = Sim::start();
        s.run(50, 0);
        for ms in [5, 10, 15, 19] {
            assert!(!s.stall(ms * MS), "{ms} ms");
            assert_eq!(s.run(20, 0), 0);
        }
    }

    #[test]
    fn a_slow_fill_past_the_headroom_counts() {
        let mut s = Sim::start();
        s.run(50, 0);
        assert!(s.stall(25 * MS));
        assert_eq!(s.run(20, 0), 0);
        assert_eq!(s.t.underruns(), 1);
    }

    #[test]
    fn a_late_wakeup_past_the_headroom_counts() {
        let mut s = Sim::start();
        s.run(50, 0);
        // The wakeup itself comes 23 ms after its event; the write is
        // prompt. The events meanwhile merge into the next wakeup.
        s.next(23 * MS, 0);
        assert!(s.write(0));
        s.event += 2 * PERIOD_NS;
        assert_eq!(s.run(20, 0), 0);
        assert_eq!(s.t.underruns(), 1);
    }

    #[test]
    fn a_multi_period_stall_counts_once() {
        let mut s = Sim::start();
        s.run(50, 0);
        assert!(s.stall(55 * MS));
        assert_eq!(s.run(100, 0), 0);
        assert_eq!(s.t.underruns(), 1);
    }

    /// The measured case: stalls every third period, events merging after
    /// each. Every stall past the headroom counts, and the merged events do
    /// not shift the grid (a stall under the headroom after them is fine).
    #[test]
    fn stalls_every_third_period_each_count() {
        let mut s = Sim::start();
        s.run(50, 0);
        for _ in 0..30 {
            assert!(s.stall(25 * MS));
            s.run(1, 0);
        }
        assert_eq!(s.t.underruns(), 30);
        for _ in 0..30 {
            assert!(!s.stall(18 * MS));
            s.run(1, 0);
        }
        assert_eq!(s.t.underruns(), 30);
    }

    #[test]
    fn separate_stalls_each_count() {
        let mut s = Sim::start();
        s.run(50, 0);
        for _ in 0..5 {
            assert!(s.stall(25 * MS));
            assert_eq!(s.run(4, 0), 0);
        }
        assert_eq!(s.t.underruns(), 5);
    }

    /// The device clock 500 ppm slower than QPC: the grid follows, so
    /// nothing counts on time and a stall still does.
    #[test]
    fn the_grid_follows_clock_drift() {
        let mut s = Sim::start();
        for _ in 0..20_000 {
            s.event += PERIOD_NS / 2000;
            assert_eq!(s.run(1, 0), 0);
        }
        assert!(s.stall(25 * MS));
        assert!(!s.stall(18 * MS));
    }

    /// The driver counts the starved time into its position: the delay
    /// reads short until the clock credits it; counting does not care.
    #[test]
    fn a_position_that_counts_the_starved_time_is_credited() {
        let mut s = Sim::start();
        s.run(50, 0);
        assert!(s.stall(25 * MS));
        for _ in 0..2 * WINDOW {
            s.next(0, 715);
            assert!(!s.write(0));
        }
        assert!((s.t.credited() as i64 - 715).abs() <= 1);
        let r = s.next(0, 715);
        assert_eq!(r.delay, LEAD);
        assert_eq!(r.position, s.pos);
        assert_eq!(s.t.reading_at(s.pos), r);
        assert_eq!(s.t.underruns(), 1);
    }

    #[test]
    fn a_drop_with_every_write_on_time_is_a_resync() {
        let mut s = Sim::start();
        s.run(50, 0);
        // The position jumps 300 frames ahead with every write on time:
        // the driver re-synced, nothing starved.
        for _ in 0..3 * WINDOW {
            s.next(0, 300);
            s.write(0);
        }
        assert_eq!(s.t.underruns(), 0);
        assert_eq!(s.t.credited(), 0);
        assert_eq!(s.t.resyncs(), 1);
        assert_eq!(s.t.steady_lead(), LEAD - 300);
    }

    #[test]
    fn a_position_that_goes_back_reads_as_the_last_one() {
        let mut s = Sim::start();
        s.run(10, 0);
        let last = s.pos;
        let r = s.t.reading_at(last - 300);
        assert_eq!(r.position, last);
        assert_eq!(r.delay, s.t.delay_at(last));
        let lead = s.t.at_wakeup(last - 300, s.now + PERIOD_NS);
        assert_eq!(lead.position, last);
    }

    #[test]
    fn reset_starts_over_and_keeps_the_count() {
        let mut s = Sim::start();
        s.run(50, 0);
        assert!(s.stall(40 * MS));
        s.t.reset();
        assert_eq!(s.t.underruns(), 1);
        assert_eq!(s.t.written(), 0);
        assert_eq!(s.t.credited(), 0);
        assert!(!s.t.is_steady());
        // A write with no dry time checks nothing.
        assert!(!s.t.wrote(P, u64::MAX));
    }
}

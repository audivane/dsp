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

    /// A follower can use the position once startup settles and the
    /// tracker no longer expects to credit a recent underrun.
    pub fn position_stable(&self) -> bool {
        self.is_steady() && self.filled == WINDOW && self.settle_left == 0
    }

    /// The steady lead (0 until [`Self::is_steady`]).
    pub fn steady_lead(&self) -> i64 {
        self.lead_ref
    }
}

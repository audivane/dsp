//! A coherent line through a DAC's `IAudioClock` readings against QPC, for
//! the multi-device position only. Pure arithmetic, so it runs (and is
//! tested) without a device.
//!
//! # Why
//!
//! A USB driver measured at 48 kHz and 1024-frame periods pairs its
//! position with a QPC time from a reference it moves every 5120 frames
//! (about 107 ms). Between two moves the readings lie on one line to a
//! third of a frame. Each move lands on the driver's 1 ms packet grid, so
//! the line's offset steps between about three levels, -19 to +19 frames,
//! as the reference's phase walks across the packets. Over a second the
//! mean holds within about 3 frames, but a single reading is off by up to
//! about 25 frames (a standard deviation of 12.6). There is no grid in the
//! position steps between readings to recognise, so a follower that places
//! itself from a fraction of a second of readings lands on whichever level
//! was current. The next move puts it outside its floor, and it
//! mutes and places itself again.
//!
//! # What
//!
//! The line is a least-squares fit of the position less the nominal rate
//! against time. Its offset is the mean over the newest
//! [`FIT_OFFSET_S`], projected to now along the slope (the device clock
//! against QPC) of a longer [`FIT_SLOPE_S`] fit. Both windows grow with
//! the stream from its first reading. The slope is taken in between
//! [`SLOPE_FROM_S`] and [`SLOPE_FULL_S`] (before that it is the nominal
//! rate): a fit to part of a 0.3 s pattern takes the pattern for the
//! clock's slope. On the measured readings the fitted time is within
//! ±2.2 frames of the run's line (0.64 standard deviation) from 5 s, and
//! within ±4 frames from [`FIT_READY_S`], against ±25 raw; for a clock
//! 100 ppm off QPC, ±5.6 frames while its slope is taken in.
//!
//! # Discontinuities
//!
//! A reading further than [`FIT_JUMP_S`] from the line is ignored for
//! synchronization and left out of the fit. [`FIT_JUMP_READINGS`] of them in a row are a step of the
//! device's clock: the fit starts again from there, not ready until it has
//! run [`FIT_READY_S`] again, so the step is never smoothed into a slope.
//!
//! The caller restarts it at every gap in the position it knows of (a
//! start, a reset, an underrun: while the tracker's position is not
//! settled), through [`ClockFit::sync_time`]. A resync of the tracker's
//! steady lead is no gap: measured in playback, the lead moved 37 times
//! in 758 wakeups while the position held its line against QPC within
//! ±25 frames. It is the queue's depth that moves; a real jump of the
//! position is a step above.
//!
//! Fixed-size and allocation-free.

/// The window the line's offset is the mean over, seconds: many cycles of
/// a reference walking across 1 ms packets (0.32 s measured).
pub const FIT_OFFSET_S: f64 = 4.0;
/// The window the line's slope is fit over, seconds.
pub const FIT_SLOPE_S: f64 = 30.0;
/// The shortest window either fit forgets over (seconds): a young fit is
/// a plain mean of its readings.
const FIT_MIN_WINDOW_S: f64 = 0.5;
/// The fitted slope is taken in linearly between these ages (seconds),
/// the nominal rate before.
pub const SLOPE_FROM_S: f64 = 1.0;
pub const SLOPE_FULL_S: f64 = 3.0;
/// The most the device clock may run off QPC, as a share of the rate (the
/// event grid's own allowance, [`crate::tracker::GRID_DRIFT_PPM`]).
const FIT_MAX_SLOPE: f64 = 1e-3;
/// Seconds of readings before the line is used: more than a whole cycle
/// of the measured pattern (0.32 s).
pub const FIT_READY_S: f64 = 0.5;
/// A reading further than this from the line (seconds) is off it: past a
/// 1 ms packet grid's whole spread.
pub const FIT_JUMP_S: f64 = 1.5e-3;
/// Readings off the line in a row that are a step: the fit starts again.
pub const FIT_JUMP_READINGS: u32 = 3;

/// The coherent line through one stream's readings ([`Self::push`]).
#[derive(Clone, Debug, Default)]
pub struct ClockFit {
    /// Frames per second (the stream's rate).
    rate: f64,
    /// The first reading: position and QPC ns.
    origin: Option<(u64, u64)>,
    /// Seconds from the first reading to the last.
    last_t: f64,
    /// Exponentially weighted least-squares sums for the slope, times
    /// relative to the last reading.
    s0: f64,
    st: f64,
    stt: f64,
    sy: f64,
    sty: f64,
    /// The same for the offset's mean (a shorter window).
    i0: f64,
    it: f64,
    iy: f64,
    /// Frames per second the position runs ahead of the nominal rate.
    slope: f64,
    /// Readings off the line in a row.
    off: u32,
}

impl ClockFit {
    /// A fit for a stream at `rate` frames per second.
    pub fn new(rate: u32) -> Self {
        Self {
            rate: f64::from(rate.max(1)),
            ..Self::default()
        }
    }

    /// A new stream, or a gap in this one: nothing before it is on the
    /// line.
    pub fn reset(&mut self) {
        *self = Self::new(self.rate as u32);
    }

    /// The line has run [`FIT_READY_S`] since its first reading.
    pub fn ready(&self) -> bool {
        self.origin.is_some() && self.last_t >= FIT_READY_S
    }

    /// The line's offset from the nominal rate at the last reading, frames
    /// (with the sums' times relative to it).
    fn offset(&self) -> f64 {
        (self.iy - self.slope * self.it) / self.i0
    }

    /// Time on the line for this device position, in QPC ns. Outliers
    /// and older readings return `None`. An unchanged timestamp is valid.
    /// Check [`Self::ready`] after pushing before steering either clock.
    pub fn push(&mut self, position: u64, qpc_ns: u64) -> Option<u64> {
        let (p0, t0) = *self.origin.get_or_insert((position, qpc_ns));
        if qpc_ns < t0 || position < p0 {
            return None;
        }
        let t = (qpc_ns - t0) as f64 * 1e-9;
        let dt = t - self.last_t;
        if dt < 0.0 {
            return None;
        }
        let y = (position - p0) as f64 - t * self.rate;
        // Move the origin to now, then forget: windows growing to theirs.
        self.stt += -2.0 * dt * self.st + dt * dt * self.s0;
        self.sty -= dt * self.sy;
        self.st -= dt * self.s0;
        self.it -= dt * self.i0;
        let decay = (-dt / t.clamp(FIT_MIN_WINDOW_S, FIT_SLOPE_S)).exp();
        self.s0 *= decay;
        self.st *= decay;
        self.stt *= decay;
        self.sy *= decay;
        self.sty *= decay;
        let decay = (-dt / t.clamp(FIT_MIN_WINDOW_S, FIT_OFFSET_S)).exp();
        self.i0 *= decay;
        self.it *= decay;
        self.iy *= decay;
        self.last_t = t;
        if self.i0 > 2.0 && (y - self.offset()).abs() > FIT_JUMP_S * self.rate {
            self.off += 1;
            if self.off >= FIT_JUMP_READINGS {
                // A step: the line starts again here.
                self.reset();
                return self.push(position, qpc_ns);
            }
            return None;
        }
        self.off = 0;
        self.s0 += 1.0;
        self.sy += y;
        self.i0 += 1.0;
        self.iy += y;
        let det = self.s0 * self.stt - self.st * self.st;
        if self.s0 > 2.0 && det > 0.0 {
            let w = ((t - SLOPE_FROM_S) / (SLOPE_FULL_S - SLOPE_FROM_S)).clamp(0.0, 1.0);
            let max = FIT_MAX_SLOPE * self.rate;
            self.slope = w * ((self.s0 * self.sty - self.st * self.sy) / det).clamp(-max, max);
        }
        // Ahead of the line: the frame plays that much later.
        let ahead = y - self.offset();
        Some(qpc_ns.saturating_add_signed((ahead / self.rate * 1e9).round() as i64))
    }

    /// A wakeup's reading: its time on a ready line, to sync to. `settled`
    /// is the tracker's position past a start, reset or underrun
    /// ([`crate::DacTracker::position_stable`]); an unsettled one is a gap
    /// and the line starts again. `None` also for an outlier, and until
    /// the line is [`Self::ready`].
    #[inline]
    pub fn sync_time(&mut self, settled: bool, position: u64, qpc_ns: u64) -> Option<u64> {
        if !settled {
            self.reset();
            return None;
        }
        self.push(position, qpc_ns).filter(|_| self.ready())
    }
}

#[cfg(test)]
mod tests;

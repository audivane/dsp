//! One device's reading bias against its own clock and what a short window strays from it.

/// The fit a [`BiasTracker`] holds a device's readings against, seconds:
/// longer than any reading pattern, shorter than a clock's wander.
pub const BIAS_FIT_S: f64 = 30.0;
/// The window the line's slope (the device's clock against the system's)
/// is fit over, seconds.
const BIAS_SLOPE_S: f64 = 120.0;
/// The window a reading bias is judged over (what a placement averages),
/// seconds, and how long its RMS is averaged over.
const BIAS_WINDOW_S: f64 = 0.25;
const BIAS_RMS_S: f64 = 60.0;

/// One device's position readings against its own smooth clock: how far
/// each reading is from the long-run line through them (its reading bias
/// now less its long-run mean: the packet grid's phase, the wakeup's
/// latency), and how far a short window's mean of that strays (its RMS).
///
/// A device whose readings step on a coarse grid that sweeps slowly
/// against its wakeups (a USB pointer on 125 µs microframes or 1 ms
/// packets) gives short-window means that stray from the long-run one: a
/// placement from a fraction of a second of readings carries that. Once
/// the fit has run [`BIAS_FIT_S`] that RMS is measured, and once it has run
/// twice that each reading's deviation is taken out of the phase error
/// (the loop then sees the long-run mean); until then the RMS bounds what
/// the placement may be off. A bias that never moves (a
/// fixed wakeup phase) is a constant: no loop can see it (the trim).
///
/// Fixed-size and allocation-free.
#[derive(Clone, Debug, Default)]
pub struct BiasTracker {
    started: bool,
    t0: f64,
    p0: f64,
    /// Exponentially weighted least-squares sums, times relative to the
    /// last reading.
    s0: f64,
    st: f64,
    stt: f64,
    sy: f64,
    sty: f64,
    /// The same for the offset's mean (a shorter window).
    i0: f64,
    it: f64,
    iy: f64,
    last_t: f64,
    /// Seconds since the first reading.
    age: f64,
    /// Mean absolute residual, seconds (the outlier clip).
    noise: f64,
    /// The short-window mean of the deviations, and the mean square of
    /// that, seconds (the RMS is kept over a reset: a property of the
    /// device as it is read).
    win: f64,
    ms: f64,
    /// Seconds of that measured (a remembered RMS counts as
    /// [`BIAS_RMS_KNOWN_S`]).
    ms_age: f64,
    /// Outliers in a row: a run of them is a jump, and the fit starts
    /// again.
    outliers: u32,
    /// The last position, and how often the steps between readings fall
    /// on a whole number of 1 ms packets (a coarse pointer grid), with the
    /// steps counted.
    last_pos: f64,
    on_grid: f64,
    steps: u32,
    /// A finer pointer than the packet grid has been seen (a 125 µs
    /// microframe's wrap: steps off the grid often). A device whose
    /// wakeups fall on whole packets for a while steps on them while its
    /// pointer's phase holds; it is not a coarse reader for that.
    fine: bool,
    /// The line's slope (the device's clock against the system's), kept
    /// over a new stream: the line's offset is learnt again from there
    /// ([`Self::rebase`]), for `base_age` seconds until a whole fit has run
    /// again.
    slope: f64,
    kept_slope: bool,
    base_age: f64,
    /// On a coarse grid: the last reading's `y`, and where its phase
    /// wrapped (the readings either side of a packet's edge: their mean is
    /// on the long-run line, to a reading's step), `(t, y)` in this
    /// stream's frame, a ring (readings dithering across an edge are one
    /// wrap, their crossings averaged), the last crossing's time; and the
    /// line's slope from an earlier stream's wraps.
    last_y: f64,
    wraps: [(f64, f64); WRAP_LEN],
    wrap_last_t: f64,
    /// The crossings of the wrap being seen: their times and midpoints
    /// summed, their count, and the reading before them `(t, y)` (a wrap
    /// once the level has moved by a packet, along the clock's slope; an
    /// outlier and the reading back is not one).
    wrap_open: Option<(f64, f64, f64, (f64, f64))>,
    wrap_n: usize,
    wrap_head: usize,
    coarse_slope: Option<f64>,
}

/// Wraps of a coarse grid's phase a [`BiasTracker`] keeps, and how far
/// apart (seconds) the oldest and the newest must be for a line through
/// them: a whole sweep, not a reading dithering about one edge.
const WRAP_LEN: usize = 16;
const WRAP_SPAN_S: f64 = 2.0;
/// Crossings closer than this (seconds) are one wrap.
const WRAP_MERGE_S: f64 = 1.0;

/// The coarse pointer grid a [`BiasTracker`] looks for, seconds: a USB
/// packet (a reader stamped there reads up to that much behind).
const BIAS_GRID_S: f64 = 1e-3;
/// Steps between readings a [`BiasTracker`] looks at before it tells a
/// fine grid (twice that before a coarse one).
const BIAS_GRID_STEPS: u32 = 8;

/// Outliers in a row a [`BiasTracker`] takes for a jump, and the seconds
/// at its start that learn the readings' spread.
const BIAS_JUMP_READINGS: u32 = 5;
const BIAS_WARMUP_S: f64 = 2.0;
/// Seconds of short-window bias measured before its RMS bounds anything.
const BIAS_RMS_KNOWN_S: f64 = 10.0;

impl BiasTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// A new device or clock: the fit starts again (what was measured of
    /// how the device reads is kept).
    pub fn reset(&mut self) {
        *self = Self {
            ms: self.ms,
            ms_age: self.ms_age,
            on_grid: self.on_grid,
            fine: self.fine,
            steps: self.steps,
            ..Self::default()
        };
    }

    /// A new stream on the same clock (a restart, a step, a jump): the
    /// positions start again, the clock's rate does not. A fit that has run
    /// half a window keeps its slope and spread and learns its offset
    /// again (once established, its deviations are taken out from the
    /// third reading, and [`Self::left_s`] says what the offset may still
    /// be off); a younger one starts again. On a coarse grid the slope of
    /// the line through its wraps is kept, and the next wrap places it.
    pub fn rebase(&mut self) {
        if self.coarse_grid_s().is_some() {
            let coarse_slope = self.wrap_line().map(|(b, _, _)| b).or(self.coarse_slope);
            *self = Self {
                age: self.age,
                noise: self.noise,
                ms: self.ms,
                ms_age: self.ms_age,
                on_grid: self.on_grid,
                fine: self.fine,
                steps: self.steps,
                coarse_slope,
                ..Self::default()
            };
            return;
        }
        if !(self.started && self.age >= 0.5 * BIAS_FIT_S) {
            self.reset();
            return;
        }
        *self = Self {
            age: self.age,
            noise: self.noise,
            ms: self.ms,
            ms_age: self.ms_age,
            on_grid: self.on_grid,
            fine: self.fine,
            steps: self.steps,
            slope: self.slope,
            kept_slope: true,
            ..Self::default()
        };
    }

    /// What the line's offset may be off by after a [`Self::rebase`]
    /// (the RMS of the mean over the readings since, seconds); 0 once a
    /// whole fit has run.
    pub fn left_s(&self) -> f64 {
        if self.coarse_grid_s().is_some() {
            // (Through the wraps: to a reading's step.)
            0.0
        } else if self.kept_slope {
            self.rms_s() * (BIAS_WINDOW_S / self.base_age.max(BIAS_WINDOW_S)).sqrt()
        } else {
            0.0
        }
    }

    /// The readings step on a coarse grid (whole 1 ms packets): its step,
    /// seconds. A device on such a grid whose bias has not been measured
    /// may read anywhere within a step.
    pub fn coarse_grid_s(&self) -> Option<f64> {
        (self.steps >= 2 * BIAS_GRID_STEPS && self.on_grid > 0.9 && !self.fine)
            .then_some(BIAS_GRID_S)
    }

    /// Enough steps seen to tell a coarse grid ([`Self::coarse_grid_s`]):
    /// a fine step or a step off the grid within them, or twice as many on
    /// it (a fine pointer whose wakeups fall on whole packets for a while
    /// is not taken for a coarse one).
    pub fn grid_known(&self) -> bool {
        self.steps >= 2 * BIAS_GRID_STEPS
            || (self.steps >= BIAS_GRID_STEPS && (self.fine || self.on_grid <= 0.9))
    }

    /// The fit has run a whole window: its slope holds over a new stream,
    /// and the short-window bias against it is measured. On a coarse grid:
    /// its line through the wraps is known.
    pub fn measuring(&self) -> bool {
        if self.coarse_grid_s().is_some() {
            return self.started && self.wrap_line().is_some();
        }
        self.started && self.age >= BIAS_FIT_S && self.s0 > 2.0
    }

    /// The fit has run two windows (a younger one can be off by frames
    /// where the readings sweep, and the loop would follow it as it
    /// settles): its deviations are taken out. On a coarse grid, once its
    /// phase has wrapped a whole sweep apart (a fit to part of a slow
    /// sweep takes the sawtooth for the clock's slope, and the loop would
    /// run off with it): the line through the wraps.
    pub fn established(&self) -> bool {
        if self.coarse_grid_s().is_some() {
            return self.measuring();
        }
        self.measuring() && self.age >= 2.0 * BIAS_FIT_S
    }

    /// The short-window bias's RMS has been measured long enough to bound
    /// a placement (or was remembered). Never on a coarse grid before its
    /// line is known (what it would say is part of a sweep).
    pub fn rms_known(&self) -> bool {
        if self.coarse_grid_s().is_some() && !self.established() {
            return false;
        }
        self.ms_age >= BIAS_RMS_KNOWN_S
    }

    /// The long-run line through a coarse grid's wraps: its slope, and a
    /// point on it `(t, y)` (this stream's frame). With wraps a whole sweep
    /// apart, their own line; with one since a rebase, the kept slope.
    fn wrap_line(&self) -> Option<(f64, f64, f64)> {
        let n = self.wrap_n;
        if n == 0 {
            return None;
        }
        let at = |i: usize| self.wraps[(self.wrap_head + WRAP_LEN - n + i) % WRAP_LEN];
        let (mut st, mut sy) = (0.0, 0.0);
        for i in 0..n {
            st += at(i).0;
            sy += at(i).1;
        }
        let (tm, ym) = (st / n as f64, sy / n as f64);
        let span = at(n - 1).0 - at(0).0;
        if n >= 2 && span >= WRAP_SPAN_S {
            let (mut stt, mut sty) = (0.0, 0.0);
            for i in 0..n {
                let (t, y) = at(i);
                stt += (t - tm) * (t - tm);
                sty += (t - tm) * (y - ym);
            }
            return Some((sty / stt, tm, ym));
        }
        self.coarse_slope.map(|b| (b, tm, ym))
    }

    /// The RMS of a short window's mean bias against the long-run one,
    /// seconds.
    pub fn rms_s(&self) -> f64 {
        self.ms.sqrt()
    }

    /// A remembered RMS (seconds) for a device not measured yet this run.
    pub fn remember_rms_s(&mut self, s: f64) {
        if s.is_finite() && s > 0.0 {
            self.ms = self.ms.max(s * s);
            self.ms_age = self.ms_age.max(BIAS_RMS_KNOWN_S);
        }
    }

    /// A reading: position `pos` (frames at `rate` per second) at `t`
    /// seconds. Returns the reading's deviation from the long-run line,
    /// frames (negative: it reads a position behind the line, late), once
    /// established and when it is not an outlier; `None` otherwise (a
    /// repeated time included).
    pub fn push(&mut self, pos: f64, t: f64, rate: f64) -> Option<f64> {
        if !(pos.is_finite() && t.is_finite() && rate.is_finite() && rate > 0.0) {
            return None;
        }
        if !self.started {
            self.started = true;
            self.t0 = t;
            self.p0 = pos;
            self.last_t = t;
            self.last_pos = pos;
        }
        let dt = t - self.last_t;
        if dt < 0.0 || (dt == 0.0 && self.i0 > 0.0) {
            return None;
        }
        // Move the origin to now, then forget: windows growing to theirs.
        self.stt += -2.0 * dt * self.st + dt * dt * self.s0;
        self.sty -= dt * self.sy;
        self.st -= dt * self.s0;
        self.it -= dt * self.i0;
        let decay = (-dt / self.base_age.clamp(1.0, BIAS_SLOPE_S)).exp();
        self.s0 *= decay;
        self.st *= decay;
        self.stt *= decay;
        self.sy *= decay;
        self.sty *= decay;
        let decay = (-dt / self.base_age.clamp(1.0, BIAS_FIT_S)).exp();
        self.i0 *= decay;
        self.it *= decay;
        self.iy *= decay;
        let y = (pos - self.p0) / rate - (t - self.t0);
        if self.coarse_grid_s().is_some() && self.last_y.is_finite() && dt > 0.0 && dt < 0.2 {
            // A wrap: the phase crossed a packet's edge between this reading
            // and the last (they straddle it).
            let d = (y - self.last_y).abs();
            let tc = t - self.t0 - 0.5 * dt;
            if let Some((ts, ys, k, (tb, yb))) = self.wrap_open
                && tc - self.wrap_last_t >= WRAP_MERGE_S
            {
                // The crossings are over: a wrap if the level moved by a
                // packet across them (along the clock's slope: a slow
                // sweep's crossings can last many seconds).
                self.wrap_open = None;
                let last_t = self.last_t - self.t0;
                let slope = self.wrap_line().map_or(self.slope, |(b, _, _)| b);
                let net = self.last_y - yb - slope * (last_t - tb);
                if (0.5 * BIAS_GRID_S..=1.5 * BIAS_GRID_S).contains(&net.abs()) {
                    self.wraps[self.wrap_head] = (ts / k, ys / k);
                    self.wrap_head = (self.wrap_head + 1) % WRAP_LEN;
                    self.wrap_n = (self.wrap_n + 1).min(WRAP_LEN);
                }
            }
            if (d - BIAS_GRID_S).abs() <= 0.2 * BIAS_GRID_S {
                let yc = 0.5 * (y + self.last_y);
                self.wrap_open = Some(match self.wrap_open {
                    Some((ts, ys, k, before)) => (ts + tc, ys + yc, k + 1.0, before),
                    None => (tc, yc, 1.0, (self.last_t - self.t0, self.last_y)),
                });
                self.wrap_last_t = tc;
            }
        }
        self.last_y = y;
        let det = self.s0 * self.stt - self.st * self.st;
        if !self.kept_slope && self.s0 > 2.0 && det > 0.0 {
            self.slope = (self.s0 * self.sty - self.st * self.sy) / det;
        }
        // The slope (kept, or the long fit's) through the mean of the
        // window's readings: a mean damps a slow sweep several times more
        // than a line's newest end does.
        let fit = match self.wrap_line() {
            Some((b, tm, ym)) if self.coarse_grid_s().is_some() => {
                Some(ym + b * (t - self.t0 - tm))
            }
            _ => (self.i0 > 2.0 && (self.kept_slope || det > 0.0))
                .then(|| (self.iy - self.slope * self.it) / self.i0),
        };
        let r = fit.map_or(0.0, |f| y - f);
        // (On a coarse grid a wrap of its phase is a packet's step, not a
        // jump.)
        let grid = if self.coarse_grid_s().is_some() {
            1.5 * BIAS_GRID_S
        } else {
            0.0
        };
        let clip = (4.0 * self.noise).max(2.0 / rate).max(grid);
        // (The first seconds learn the spread, unclipped.)
        let warm = self.age < BIAS_WARMUP_S;
        let outlier = fit.is_some() && !warm && r.abs() > clip;
        if outlier {
            self.outliers += 1;
            if self.outliers >= BIAS_JUMP_READINGS {
                // A step the caller did not flag: start again from here.
                self.rebase();
                return self.push(pos, t, rate);
            }
        } else {
            self.outliers = 0;
        }
        let used = if outlier {
            y - r + r.clamp(-clip, clip)
        } else {
            y
        };
        if !outlier && dt > 0.0 {
            // On whole packets, give or take an async packet's frame.
            let q = BIAS_GRID_S * rate;
            let step = pos - self.last_pos;
            let off = step - q * (step / q).round();
            let hit = if off.abs() <= (0.1 * q).max(1.0) {
                1.0
            } else {
                0.0
            };
            self.on_grid += (hit - self.on_grid) / f64::from(self.steps.min(63) + 1);
            self.steps = self.steps.saturating_add(1);
            // (Off the grid often, over enough steps to have seen it: a
            // finer pointer, for good. A coarse reader's late reading, off
            // and back, is now and then.)
            self.fine |= self.steps >= 2 * BIAS_GRID_STEPS && self.on_grid <= 0.9;
        }
        self.last_pos = pos;
        self.s0 += 1.0;
        self.sy += used;
        self.i0 += 1.0;
        self.iy += used;
        if warm {
            let a = 1.0 - (-dt / (self.age + dt).max(0.05)).exp();
            self.noise += a * (r.abs() - self.noise);
        } else {
            let a = 1.0 - (-dt / 5.0).exp();
            self.noise += a * (r.abs().min(clip) - self.noise);
        }
        self.age += dt;
        self.base_age += dt;
        if self.kept_slope && self.base_age >= BIAS_FIT_S {
            // A whole fit since: its own slope again.
            self.kept_slope = false;
        }
        self.last_t = t;
        if !self.measuring() || outlier {
            return None;
        }
        self.win += (1.0 - (-dt / BIAS_WINDOW_S).exp()) * (r - self.win);
        // (A mean over what was measured, up to the last BIAS_RMS_S.)
        self.ms_age += dt;
        let a = (dt / self.ms_age.min(BIAS_RMS_S)).min(1.0);
        self.ms += a * (self.win * self.win - self.ms);
        self.established().then_some(r * rate)
    }
}

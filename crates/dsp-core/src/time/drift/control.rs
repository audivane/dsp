//! The drift loop: its state, the control law of one update, and the model's propagation.

use super::{Correction, LoopConfig, LoopError, MAX_POLES, NOMINAL_JUMPS, PLACE_LEN};
use std::f64::consts::PI;

mod place;
#[cfg(test)]
mod tests;

/// The drift loop (module docs). One [`DriftLoop::update`] per follower
/// period, with the phase error measured at the period's wakeup.
#[derive(Clone, Debug)]
pub struct DriftLoop {
    cfg: LoopConfig,
    /// Plant gain: source frames per second per unit ε.
    gain: f64,
    /// The loop's own delay, seconds.
    delay_s: f64,
    /// Current bandwidth, Hz.
    bw: f64,
    /// Low-pass stage outputs, frames.
    x: [f64; MAX_POLES],
    /// The input held over the last interval, frames.
    input: f64,
    /// The PI's integral, ε units.
    integ: f64,
    /// Gains at the current bandwidth.
    kp: f64,
    ki: f64,
    /// Pole rate, 1/s.
    a: f64,
    started: bool,
    /// Mean absolute deviation of the error from the filtered error.
    noise: f64,
    /// Readings in a row beyond the skip threshold, and their sum.
    over: usize,
    over_sum: f64,
    /// The gear has run since the alignment (the gate is armed), and the
    /// readings in a row beyond the gate.
    geared: bool,
    gated: usize,
    /// Readings the gate replaced, in all.
    gated_total: u64,
    locked: bool,
    /// Seconds the lock condition has held.
    lock_run: f64,
    /// The rate state is good (a lock, or a seed): a phase jump places
    /// the follower rather than acquiring again.
    trusted: bool,
    /// Locked by a placement: heard, the error checked against the floor
    /// until the lock condition has held (then the usual lock).
    placed: bool,
    /// Placements in a row that did not hold.
    place_fails: u32,
    /// The newest readings since the last placement or skip (frames), a
    /// ring of `place_n` of them.
    place: [f64; PLACE_LEN],
    /// When each was taken (the loop's own time, seconds).
    place_t: [f64; PLACE_LEN],
    /// The loop's own correction played by each (`played` then).
    place_p: [f64; PLACE_LEN],
    /// The correction ε has played since the readings were cleared
    /// (frames): what a reading's error would have grown by more without
    /// it.
    played: f64,
    place_n: usize,
    place_head: usize,
    /// The loop's time (the update intervals summed), seconds.
    now: f64,
    /// What the readings' bias may still be off from its long-run mean
    /// (frames, [`Self::set_bias_bound`]): placement, the lock and the
    /// out-of-floor check count it.
    bias: f64,
    /// How far the readings may stray from the follower's place without it
    /// being out of it (frames, [`Self::set_spread`]): a coarse grid not
    /// yet measured.
    spread: f64,
    /// Seeded at the nominal rate: jumps to the readings' slope left (the
    /// rate taken from them at once rather than through the integral),
    /// and the loop's time of the last (the next looks at readings since).
    nominal: u32,
    nominal_since: f64,
    /// Since it was armed, the slope has been looked at once (a jump, or
    /// known within its precision and nothing to jump): placed from here.
    nominal_looked: bool,
    /// Seeded for a pair never seen (a first start): until its rate is
    /// taken (or looked at) and its error is within the placement floor and
    /// not drifting out of it, or the loop has locked, heard within
    /// `FIRST_FLOOR_S` rather than the floor.
    first_start: bool,
}

impl DriftLoop {
    /// A loop for a follower playing `rate` source frames per second, with
    /// a loop delay of `delay_s` (the device buffer plus a period).
    pub fn new(cfg: LoopConfig, rate: f64, delay_s: f64) -> Result<Self, LoopError> {
        let pos = |v: f64| v.is_finite() && v > 0.0;
        let nonneg = |v: f64| v.is_finite() && v >= 0.0;
        if !pos(cfg.acquire_hz) || !pos(cfg.track_hz) || cfg.track_hz > cfg.acquire_hz {
            return Err(LoopError::Config("bandwidths"));
        }
        if !pos(cfg.reacquire_hz) || !nonneg(cfg.gear_k) {
            return Err(LoopError::Config("gear"));
        }
        if !pos(cfg.zero_ratio) || !pos(cfg.pole_ratio) || !(1..=MAX_POLES).contains(&cfg.poles) {
            return Err(LoopError::Config("loop shape"));
        }
        if !pos(cfg.max_delay_phase) || !pos(rate) || !nonneg(delay_s) {
            return Err(LoopError::Config("rate or delay"));
        }
        if !pos(cfg.eps_max)
            || cfg.eps_max > 0.01
            || !pos(cfg.skip_s)
            || !pos(cfg.acquire_skip_s)
            || !nonneg(cfg.skip_noise_ratio)
            || cfg.skip_readings == 0
            || !nonneg(cfg.gate_s)
        {
            return Err(LoopError::Config("limits"));
        }
        if !pos(cfg.lock_error_s) || !nonneg(cfg.lock_s) || !pos(cfg.lock_hz) {
            return Err(LoopError::Config("lock"));
        }
        if !nonneg(cfg.unlock_error_s - cfg.lock_error_s) {
            return Err(LoopError::Config("unlock"));
        }
        if !pos(cfg.place_error_s)
            || !(4..=PLACE_LEN).contains(&cfg.place_readings)
            || !nonneg(cfg.place_sigmas)
            || !pos(cfg.place_noise_s)
        {
            return Err(LoopError::Config("placement"));
        }
        let mut l = Self {
            cfg,
            gain: rate,
            delay_s,
            bw: 0.0,
            x: [0.0; MAX_POLES],
            input: 0.0,
            integ: 0.0,
            kp: 0.0,
            ki: 0.0,
            a: 0.0,
            started: false,
            noise: 0.0,
            over: 0,
            over_sum: 0.0,
            geared: false,
            gated: 0,
            gated_total: 0,
            locked: false,
            lock_run: 0.0,
            trusted: false,
            placed: false,
            place_fails: 0,
            place: [0.0; PLACE_LEN],
            place_t: [0.0; PLACE_LEN],
            place_p: [0.0; PLACE_LEN],
            played: 0.0,
            place_n: 0,
            place_head: 0,
            now: 0.0,
            bias: 0.0,
            spread: 0.0,
            nominal: 0,
            nominal_since: f64::NEG_INFINITY,
            nominal_looked: true,
            first_start: false,
        };
        l.set_gains(l.max_bandwidth(cfg.acquire_hz));
        Ok(l)
    }

    /// `hz`, held to what the loop delay allows.
    fn max_bandwidth(&self, hz: f64) -> f64 {
        let cap = if self.delay_s > 0.0 {
            self.cfg.max_delay_phase / (2.0 * PI * self.delay_s)
        } else {
            f64::INFINITY
        };
        hz.min(cap).max(self.cfg.track_hz)
    }

    /// Move to bandwidth `hz` without a jump in ε: the integral takes up
    /// the proportional term's change, so the correction the loop is making
    /// carries over into the narrower loop (without it, every narrowing step
    /// drops part of the correction and the narrow loop has to win it back
    /// slowly). Not while ε is clamped: the integral would wind up.
    fn set_bandwidth(&mut self, hz: f64) {
        let eps = self.eps();
        self.set_gains(hz);
        if eps.abs() <= self.cfg.eps_max {
            self.integ = eps - self.kp * self.x[self.cfg.poles - 1];
        }
    }

    /// The gains for bandwidth `hz`, the states left as they are.
    pub(crate) fn set_gains(&mut self, hz: f64) {
        let wc = 2.0 * PI * hz;
        self.bw = hz;
        self.kp = wc / self.gain;
        self.ki = self.kp * wc / self.cfg.zero_ratio;
        self.a = wc * self.cfg.pole_ratio;
    }

    /// The follower's source rate changed (a speed change): the plant gain.
    /// ε stays where it is.
    pub fn set_rate(&mut self, rate: f64) {
        if rate.is_finite() && rate > 0.0 {
            self.gain = rate;
            self.set_bandwidth(self.bw);
        }
    }

    /// Back to the state of [`Self::new`] (a new follower stream on another
    /// device). Keep the loop across xruns: [`Self::update`] skips.
    pub fn reset(&mut self) {
        self.x = [0.0; MAX_POLES];
        self.input = 0.0;
        self.integ = 0.0;
        self.kp = 0.0;
        self.started = false;
        self.noise = 0.0;
        self.over = 0;
        self.over_sum = 0.0;
        self.geared = false;
        self.gated = 0;
        self.locked = false;
        self.lock_run = 0.0;
        self.trusted = false;
        self.placed = false;
        self.place_fails = 0;
        self.nominal = 0;
        self.first_start = false;
        self.place_clear();
        self.set_gains(self.max_bandwidth(self.cfg.acquire_hz));
    }

    /// A fresh loop with a remembered rate state (`eps`, the follower's
    /// last locked ε on this device): its first readings place it, at the
    /// lock bandwidth, without an acquisition. A rate out of range is not
    /// taken.
    pub fn seed(&mut self, eps: f64) {
        if !eps.is_finite() || eps.abs() > self.cfg.eps_max {
            return;
        }
        self.reset();
        self.integ = eps;
        self.trusted = true;
        self.set_gains(self.max_bandwidth(self.cfg.lock_hz.min(self.cfg.acquire_hz)));
    }

    /// A fresh loop for a pair never seen before: placed from its first
    /// readings at the nominal rate (ε 0), heard at once, at the
    /// acquisition bandwidth so it pulls the real rate in while heard.
    /// Until its rate is taken and its error is within the placement floor
    /// (or it has locked), heard within `FIRST_FLOOR_S` rather than that
    /// floor: an unknown
    /// clock drifts it meanwhile (±100 ppm: 4.8 frames a second at 48 kHz),
    /// and the sub is heard from the first second. Repeated failed
    /// placements fall back to an acquisition.
    pub fn seed_nominal(&mut self) {
        self.reset();
        self.trusted = true;
        self.nominal = NOMINAL_JUMPS;
        self.nominal_since = f64::NEG_INFINITY;
        self.nominal_looked = false;
        self.first_start = true;
        // Twice the acquisition's bandwidth (the loop delay allowing): an
        // unknown rate pulled in while heard stays nearer its place.
        self.set_gains(self.max_bandwidth(2.0 * self.cfg.acquire_hz));
    }

    /// `s` seconds of playback in source frames at the loop's rate.
    fn frames(&self, s: f64) -> f64 {
        s * self.gain
    }

    /// Readings the outlier gate replaced since the loop was built.
    pub fn gated(&self) -> u64 {
        self.gated_total
    }

    /// ε now (the model's value at the last update's end).
    pub fn eps(&self) -> f64 {
        self.kp * self.x[self.cfg.poles - 1] + self.integ
    }

    /// The loop's rate estimate: the follower's clock offset relative to
    /// the master, ppm (`−ε` to first order).
    pub fn ppm(&self) -> f64 {
        -self.integ * 1e6
    }

    /// The filtered phase error, frames.
    pub fn filtered_error(&self) -> f64 {
        self.x[self.cfg.poles - 1]
    }

    /// The current bandwidth, Hz.
    pub fn bandwidth(&self) -> f64 {
        self.bw
    }

    pub fn locked(&self) -> bool {
        self.locked
    }

    /// The first readings have aligned the follower (its first skip).
    pub fn aligned(&self) -> bool {
        self.started
    }

    /// Readings beyond the skip threshold are counting towards a skip (the
    /// follower may be far from where it should be).
    pub fn skip_pending(&self) -> bool {
        self.started && self.over > 0
    }

    /// Unlock (the follower is muted from here): a phase step that is
    /// coming (the master's alignment changed) is then skipped at the
    /// acquisition threshold rather than slewed. The rate state is kept.
    pub fn unlock(&mut self) {
        self.locked = false;
        self.lock_run = 0.0;
    }

    /// One update: `error` (source frames, from [`PhaseDetector`](super::PhaseDetector)) was
    /// measured now; the coming period lasts `h` seconds. Returns ε and its
    /// slope at that period's end, and any skip. A non-finite error or `h`
    /// holds ε where it is.
    pub fn update(&mut self, error: f64, h: f64) -> Correction {
        if h.is_finite() && h > 0.0 {
            self.now += h;
            // (What ε moved the follower by over the period just played.)
            self.played += self.frames(h) * self.eps().clamp(-self.cfg.eps_max, self.cfg.eps_max);
        }
        if !error.is_finite() || !(h.is_finite() && h > 0.0) {
            return self.hold();
        }
        let m = self.cfg.poles;
        let mut u = error;
        let mut skip = 0;
        if !self.started && self.trusted {
            // Placement: skip by the readings' estimate as soon as the
            // follower is then within the floor with confidence (heard at
            // once), or, with the readings held full, skip by it muted.
            self.place_push(u);
            if self.nominal_rate() {
                return self.hold();
            }
            let Some((mean, se)) = self.place_estimate(PLACE_LEN) else {
                return self.hold();
            };
            let k = mean.round();
            let floor = self.place_floor();
            // (Not drifting out either: the readings' line past the loop's
            // delay.)
            let sure = !self.rate_pending()
                && (mean - k).abs() + (self.cfg.place_sigmas * se).hypot(self.bias) <= floor
                && self
                    .place_predict(self.ahead(), self.cfg.place_readings)
                    .is_some_and(|(p, pse)| (p - k).abs() + pse.hypot(self.bias) <= floor);
            if !sure && self.place_n < PLACE_LEN {
                return self.hold();
            }
            skip = k as i64;
            u = mean - k;
            self.x[..m].fill(u);
            self.place_clear();
            self.over = 0;
            self.over_sum = 0.0;
            self.started = true;
            self.locked = sure;
            self.placed = sure;
            self.lock_run = 0.0;
            return Correction {
                eps: self.eps().clamp(-self.cfg.eps_max, self.cfg.eps_max),
                eps_slope: 0.0,
                skip,
                locked: self.locked,
            };
        } else if !self.started {
            // Alignment: average the first readings, skip by their mean,
            // and start the filters at the residual (no step through them).
            self.over += 1;
            self.over_sum += u;
            if self.over < self.cfg.skip_readings {
                return self.hold();
            }
            let mean = self.over_sum / self.over as f64;
            skip = mean.round() as i64;
            u = mean - skip as f64;
            self.x[..m].fill(u);
            self.over = 0;
            self.over_sum = 0.0;
            self.started = true;
        } else {
            // The outlier gate: a reading far from the filtered
            // error is replaced by it, a few in a row at most. (The
            // readings' bias may spread them by twice its bound: a sweep
            // across a coarse grid is averaged, not gated or skipped.)
            let spread = if self.wide().is_finite() {
                3.0 * self.wide()
            } else {
                0.0
            };
            let gate = self.frames(self.cfg.gate_s).max(spread);
            if self.geared && gate > 0.0 && (u - self.x[m - 1]).abs() > gate {
                self.gated += 1;
                if self.gated <= self.cfg.gate_readings {
                    u = self.x[m - 1];
                    self.gated_total += 1;
                }
            } else {
                self.gated = 0;
            }
            if self.trusted {
                self.place_push(error);
                let ahead = self.place_predict(self.delay_s, 2 * self.cfg.place_readings);
                if self.nominal_rate()
                    && let Some((p, _)) = ahead
                {
                    // Placed, the rate taken: the phase error the old rate
                    // left skipped out (faded; a delay-bound loop pulls it
                    // in over seconds, past the floor and back), as it
                    // stands once what is queued has played.
                    skip = p.round() as i64;
                    u = p - skip as f64;
                    self.x[..m].fill(u);
                    self.place_clear();
                    self.lock_run = 0.0;
                }
            }
            let limit = self
                .frames(if self.locked && !self.placed {
                    self.cfg.skip_s
                } else {
                    self.cfg.acquire_skip_s
                })
                .max(self.cfg.skip_noise_ratio * self.noise)
                .max(spread);
            // The noise, from deviations short of the threshold (a real
            // offset is not noise), over about a second.
            let dev = (u - self.x[m - 1]).abs().min(limit);
            self.noise += (1.0 - (-h).exp()) * (dev - self.noise);
            if u.abs() > limit {
                self.over += 1;
                self.over_sum += u;
            } else {
                self.over = 0;
                self.over_sum = 0.0;
            }
            if self.over >= self.cfg.skip_readings && self.trusted {
                // A phase jump with a good rate state: placed anew from the
                // readings that follow (muted), at most a few times in a
                // row; then an acquisition.
                let fails = self.place_fails;
                self.realign();
                self.place_fails = fails;
                self.place_failed();
                return self.hold();
            }
            if self.over >= self.cfg.skip_readings {
                skip = (self.over_sum / self.over as f64).round() as i64;
                self.over = 0;
                self.over_sum = 0.0;
                u -= skip as f64;
                // The filters restart at the residual; the integral (the
                // rate state) is kept, so ε drops back to the rate
                // estimate.
                self.x[..m].fill(u);
                self.locked = false;
                self.lock_run = 0.0;
                self.set_gains(self.bw.max(self.max_bandwidth(self.cfg.reacquire_hz)));
            } else if self.over > 0 {
                // A reading that may start a skip does not move the loop.
                return self.hold();
            }
        }

        // The gear: 1/b grows by 2πk per second.
        if self.bw > self.cfg.track_hz {
            let next = 1.0 / (1.0 / self.bw + 2.0 * PI * self.cfg.gear_k * h);
            self.set_bandwidth(next.max(self.cfg.track_hz));
        }

        let integ = self.integ;
        self.propagate(u, h);
        self.geared = true;

        // Clamp; the integral does not move while clamped (no windup).
        let mut eps = self.eps();
        let mut slope = self.slope();
        if eps.abs() > self.cfg.eps_max {
            self.integ = integ;
            eps = eps.clamp(-self.cfg.eps_max, self.cfg.eps_max);
            slope = 0.0;
        }

        // Lock: the filtered error small for long enough, the bandwidth
        // down to `lock_hz`.
        let fe = self.x[m - 1].abs();
        // (A first start's wider floor until its rate is taken.)
        let floor = self.heard_floor();
        // (Not while the readings' bias may put the follower outside the
        // floor.)
        let regular = fe < self.frames(self.cfg.lock_error_s)
            && self.bw <= self.cfg.lock_hz
            && self.bias <= self.frames(self.cfg.place_error_s);
        if self.locked && self.placed {
            // Heard by a placement: muted when the error is surely outside
            // the floor (the newest readings' estimate beyond three
            // standard errors: a drift shows within about half a second;
            // fewer readings or a narrower margin muted a follower in place
            // on noise; or the filtered error); the usual lock once its
            // condition has held.
            // A drift is caught before it crosses: the readings' line, past
            // the loop's delay. (A coarse grid's spread is allowed for.)
            let wide = self.wide();
            let out = fe > floor + self.spread
                || self
                    .place_estimate(2 * self.cfg.place_readings)
                    .is_some_and(|(e, se)| e.abs() - (3.0 * se).hypot(wide) > floor)
                || self
                    .place_predict(self.ahead(), 2 * self.cfg.place_readings)
                    .is_some_and(|(e, se)| e.abs() - (3.0 * se).hypot(wide) > floor);
            let place = self.frames(self.cfg.place_error_s);
            if self.first_start
                && !out
                && (self.nominal == 0 || self.nominal_looked)
                && fe <= place
                && self
                    .place_estimate(2 * self.cfg.place_readings)
                    .is_some_and(|(e, se)| e.abs() + (3.0 * se).hypot(wide) <= place)
                && self
                    .place_predict(self.ahead(), 2 * self.cfg.place_readings)
                    .is_some_and(|(e, se)| e.abs() + (3.0 * se).hypot(wide) <= place)
            {
                // A first start's rate is taken (or looked at), its error
                // within the placement floor and not drifting out of it:
                // the placement floor from here.
                self.first_start = false;
            }
            if out {
                self.locked = false;
                self.placed = false;
                self.lock_run = 0.0;
                self.place_failed();
            } else if regular {
                self.lock_run += h;
                if self.lock_run >= self.cfg.lock_s {
                    self.placed = false;
                    self.place_fails = 0;
                    self.nominal = 0;
                    self.first_start = false;
                }
            } else {
                self.lock_run = 0.0;
            }
        } else if self.locked {
            if fe > self.frames(self.cfg.unlock_error_s).max(3.0 * self.spread) {
                self.locked = false;
                self.lock_run = 0.0;
            }
        } else if self.trusted
            && !self.rate_pending()
            && let Some((e, se)) = self.place_estimate(PLACE_LEN)
            && e.abs() + (self.cfg.place_sigmas * se).hypot(self.bias) <= self.place_floor()
            && fe <= self.place_floor()
            && self
                .place_predict(self.ahead(), self.cfg.place_readings)
                .is_some_and(|(p, pse)| p.abs() + pse.hypot(self.bias) <= self.place_floor())
        {
            // Placed (muted) and now within the floor with confidence, and
            // not drifting out of it (the readings' line past the loop's
            // delay).
            self.locked = true;
            self.placed = true;
            self.lock_run = 0.0;
        } else if self.trusted
            && self.wide() <= floor
            && let Some((e, se)) = self.place_estimate(PLACE_LEN)
            && e.abs() - (self.cfg.place_sigmas * se).hypot(self.bias) > floor
        {
            // Muted and surely outside the floor: placed again from the
            // readings that follow. (Not while their bias is too wide to
            // place by: a placement would follow a sweep's phase; the loop
            // averages it.)
            let fails = self.place_fails;
            self.realign();
            self.place_fails = fails;
            self.place_failed();
        } else if regular {
            self.lock_run += h;
            if self.lock_run >= self.cfg.lock_s {
                self.locked = true;
                self.trusted = true;
                self.placed = false;
                self.place_fails = 0;
                self.nominal = 0;
                self.first_start = false;
            }
        } else {
            self.lock_run = 0.0;
        }
        Correction {
            eps,
            eps_slope: slope,
            skip,
            locked: self.locked,
        }
    }

    /// Hold ε where the model is, for a reading not used (the model does
    /// not advance; the next piece flattens out to it).
    fn hold(&self) -> Correction {
        Correction {
            eps: self.eps().clamp(-self.cfg.eps_max, self.cfg.eps_max),
            eps_slope: 0.0,
            skip: 0,
            locked: self.locked,
        }
    }

    /// dε/dt of the model now.
    fn slope(&self) -> f64 {
        let m = self.cfg.poles;
        let xm = self.x[m - 1];
        let before = if m >= 2 { self.x[m - 2] } else { self.input };
        let d = self.a * (before - xm);
        self.kp * d + self.ki * xm
    }

    /// Advance the model `h` seconds with the input held at `u`: exact for
    /// a cascade of identical one-poles and the PI's integral.
    fn propagate(&mut self, u: f64, h: f64) {
        self.input = u;
        let m = self.cfg.poles;
        let x = self.a * h;
        let decay = (-x).exp();
        let mut z = [0.0; MAX_POLES];
        for (zi, xi) in z.iter_mut().zip(&self.x[..m]) {
            *zi = xi - u;
        }
        // ∫ z_m over the interval: Σ_j z_j P(m − j + 1, x) / a.
        let mut area = 0.0;
        for (j, zj) in z[..m].iter().enumerate() {
            area += zj * lower_gamma_p(m - j, x);
        }
        area /= self.a;
        // z_i(h) = e^{−x} Σ_{j ≤ i} z_j x^{i−j} / (i−j)!.
        let mut out = [0.0; MAX_POLES];
        for i in 0..m {
            let mut acc = 0.0;
            let mut term = 1.0;
            for k in 0..=i {
                // term = x^k / k!, applied to z_{i−k}.
                acc += z[i - k] * term;
                term *= x / (k + 1) as f64;
            }
            out[i] = decay * acc;
        }
        self.integ += self.ki * (u * h + area);
        for (xi, oi) in self.x[..m].iter_mut().zip(&out[..m]) {
            *xi = u + oi;
        }
    }
}

/// The regularised lower incomplete gamma function `P(n, x)` for a whole
/// `n ≥ 1`: `1 − e^{−x} Σ_{k<n} x^k / k!`, by its series where that
/// difference would cancel.
pub fn lower_gamma_p(n: usize, x: f64) -> f64 {
    if x <= 0.0 {
        return 0.0;
    }
    if x < n as f64 + 1.0 {
        // e^{−x} Σ_{k ≥ n} x^k / k!
        let mut term = 1.0;
        for k in 1..=n {
            term *= x / k as f64;
        }
        let mut sum = 0.0;
        let mut k = n;
        while term > sum * 1e-17 && k < n + 200 {
            sum += term;
            k += 1;
            term *= x / k as f64;
        }
        (-x).exp() * sum
    } else {
        let mut term = 1.0;
        let mut sum = 0.0;
        for k in 0..n {
            sum += term;
            term *= x / (k + 1) as f64;
        }
        1.0 - (-x).exp() * sum
    }
}

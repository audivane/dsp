//! Placement: which readings place the follower, by how much it skips and when it is heard.

use super::super::{
    FIRST_FLOOR_S, MAX_POLES, NOMINAL_JUMPS, NOMINAL_SE, NOMINAL_SIGMAS, NOMINAL_SPAN_S,
    PLACE_AHEAD_S, PLACE_LEN,
};
use super::DriftLoop;

impl DriftLoop {
    /// What the readings' bias may still be off from its long-run mean,
    /// frames (the devices' short-window reading bias, where it is not
    /// taken out of the readings): placement waits for the floor less it,
    /// and so does the lock.
    pub fn set_bias_bound(&mut self, frames: f64) {
        // (Infinite: not known, nothing is placed.)
        self.bias = if frames.is_nan() {
            0.0
        } else {
            frames.max(0.0)
        };
    }

    /// How far the readings may stray from the follower's place (frames): a
    /// device reading on a coarse grid whose bias is not measured yet. The
    /// follower is placed and heard regardless (it may sit that far off
    /// until the bias is measured), and the gate, the skip threshold and
    /// the out-of-floor checks allow for it, so the loop averages the
    /// readings' sweep rather than chasing it or muting on it.
    pub fn set_spread(&mut self, frames: f64) {
        let spread = if frames.is_finite() {
            frames.max(0.0)
        } else {
            0.0
        };
        if self.spread > 0.0 && spread == 0.0 && self.trusted {
            // The bias is known now. The readings move by what it was
            // (up to half a packet): placed again from them (a skip, not a
            // step through the filters). The rate state followed their
            // sweep until here: taken from their slope again, the rest
            // pulled in at the lock bandwidth (as a seeded loop's).
            self.realign();
            self.nominal = NOMINAL_JUMPS;
            self.nominal_since = self.now;
            self.nominal_looked = false;
            // (A first start is long over: placed by the floor.)
            self.first_start = false;
            let lock = self.max_bandwidth(self.cfg.lock_hz);
            if self.bw < lock {
                self.set_gains(lock);
            }
        }
        self.spread = spread;
    }

    /// What may move the readings away from the follower's place (frames):
    /// the bias bound or the spread, the wider.
    pub(super) fn wide(&self) -> f64 {
        self.bias.max(self.spread)
    }

    /// The floor the follower is heard within (frames): the placement
    /// floor, or `FIRST_FLOOR_S` in a first start.
    pub(super) fn heard_floor(&self) -> f64 {
        self.frames(if self.first_start {
            FIRST_FLOOR_S
        } else {
            self.cfg.place_error_s
        })
    }

    /// The floor a placement is judged against (frames): the readings'
    /// spread on top (a coarse grid not yet measured is heard regardless).
    pub(super) fn place_floor(&self) -> f64 {
        self.heard_floor() + self.spread
    }

    /// A rate taken from the readings is armed and has not been looked at
    /// yet: not placed before it has (the rate state may be far off).
    /// (Not while a coarse grid's sweep keeps the slope from it; a first
    /// start is placed within its wider floor meanwhile.)
    pub(super) fn rate_pending(&self) -> bool {
        self.nominal > 0 && !self.nominal_looked && self.spread == 0.0 && !self.first_start
    }

    /// How far ahead the readings' line is checked (seconds): what the
    /// loop does now reaches the device after its delay.
    pub(super) fn ahead(&self) -> f64 {
        PLACE_AHEAD_S + self.delay_s
    }

    /// A loop seeded at the nominal rate takes its rate from the readings'
    /// slope once it is clear of their noise (an unknown rate pulled in by
    /// the integral drifts the follower out of its floor first). Returns
    /// whether it moved.
    pub(super) fn nominal_rate(&mut self) -> bool {
        // (A coarse grid's sweep is in the readings' slope until its bias
        // is known: not the rate.)
        if self.nominal == 0 || self.spread > 0.0 || self.place_n < 2 * self.cfg.place_readings {
            return false;
        }
        let least = 2 * self.cfg.place_readings;
        // The readings with the loop's own correction added back grow by
        // the follower's rate against the master's (frames per second; ε
        // in rate units): a placed loop's correction moves meanwhile.
        let (Some(l), Some(c)) = (
            self.place_line_since(least, self.nominal_since, false),
            self.place_line_since(least, self.nominal_since, true),
        ) else {
            return false;
        };
        let slope_se = (c.s2 / c.stt).sqrt();
        // (Or a full set of readings since the last look over half a second
        // at least: some of the oldest have no correction history for the
        // line, and a short period's set spans a fraction of a second,
        // its slope too rough to take.)
        let at = |i: usize| (self.place_head + PLACE_LEN - self.place_n + i) % PLACE_LEN;
        let full = self.place_t[at(0)] > self.nominal_since
            && self.place_n >= PLACE_LEN
            && self.place_t[at(self.place_n - 1)] - self.place_t[at(0)] >= NOMINAL_SPAN_S;
        let known = slope_se <= NOMINAL_SE * self.gain || full;
        if !known {
            return false;
        }
        self.nominal_looked = true;
        let eps = c.slope / self.gain;
        if ((eps - self.integ) * self.gain).abs() > NOMINAL_SIGMAS * slope_se {
            if eps.abs() <= self.cfg.eps_max {
                self.integ = eps;
            }
            self.nominal -= 1;
            self.nominal_since = self.now;
            if !self.started {
                // The held readings as at the new rate (their line flat
                // from here): they still count for the placement and the
                // next look. (A placed loop's readings are its own.)
                for i in 0..self.place_n {
                    let at = (self.place_head + PLACE_LEN - self.place_n + i) % PLACE_LEN;
                    self.place[at] -= l.slope * (self.place_t[at] - self.now);
                }
            }
            true
        } else {
            // As near as the readings tell: the loop's from here.
            self.nominal = 0;
            false
        }
    }

    /// The follower's phase may have jumped (the master's stream
    /// restarted): readings from here place it anew. With a good rate state
    /// (locked, or seeded), muted until the placement, the rate state and
    /// the bandwidth kept; otherwise nothing changes (an acquisition skips
    /// a jump by itself). Returns whether it places.
    pub fn realign(&mut self) -> bool {
        if self.locked && !self.placed {
            self.trusted = true;
        }
        if !self.trusted {
            return false;
        }
        self.started = false;
        self.locked = false;
        self.placed = false;
        self.lock_run = 0.0;
        self.over = 0;
        self.over_sum = 0.0;
        self.gated = 0;
        self.place_clear();
        self.place_fails = 0;
        // ε holds the rate state until the placement (the filters held the
        // old phase's error: its proportional part would drift the
        // follower meanwhile, and a rate taken from the readings then
        // would count that drift).
        self.x = [0.0; MAX_POLES];
        self.input = 0.0;
        true
    }

    /// The readings held for a placement no longer compare with the next
    /// ones (a device's reading bias is taken out of them now, or no
    /// longer): they go.
    pub fn forget_readings(&mut self) {
        self.place_clear();
    }

    /// The rate state is good: a phase jump places the follower.
    pub fn trusted(&self) -> bool {
        self.trusted
    }

    /// Locked by a placement, not yet by the lock condition.
    pub fn placed(&self) -> bool {
        self.placed
    }

    /// The rate state, ε units (what [`Self::seed`] takes).
    pub fn rate_eps(&self) -> f64 {
        self.integ
    }

    /// A placement failed (muted again, or a jump while placing): after a
    /// few in a row the rate state is not trusted, and the loop acquires
    /// (at the reacquisition bandwidth, as after a skip).
    pub(super) fn place_failed(&mut self) {
        // (Not the rate's fault while the readings' bias alone keeps it
        // from the floor.)
        if self.wide() > self.frames(self.cfg.place_error_s) {
            return;
        }
        self.place_fails += 1;
        if self.place_fails > 3 {
            self.trusted = false;
            self.placed = false;
            self.set_gains(self.bw.max(self.max_bandwidth(self.cfg.reacquire_hz)));
        }
    }

    pub(super) fn place_clear(&mut self) {
        self.place_n = 0;
        self.place_head = 0;
        self.played = 0.0;
    }

    pub(super) fn place_push(&mut self, e: f64) {
        self.place_t[self.place_head] = self.now;
        self.place[self.place_head] = e;
        self.place_p[self.place_head] = self.played;
        self.place_head = (self.place_head + 1) % PLACE_LEN;
        self.place_n = (self.place_n + 1).min(PLACE_LEN);
    }

    /// The placement estimate from the newest `newest` held readings (at
    /// most): their interquartile mean and its standard error (frames),
    /// `None` with too few.
    pub(super) fn place_estimate(&self, newest: usize) -> Option<(f64, f64)> {
        let n = self.place_n.min(newest);
        if n < self.cfg.place_readings {
            return None;
        }
        let mut v = [0.0; PLACE_LEN];
        for (i, x) in v[..n].iter_mut().enumerate() {
            *x = self.place[(self.place_head + PLACE_LEN - n + i) % PLACE_LEN];
        }
        let v = &mut v[..n];
        v.sort_unstable_by(f64::total_cmp);
        let (lo, hi) = (n / 4, n - n / 4);
        let mid = &v[lo..hi];
        let mean = mid.iter().sum::<f64>() / mid.len() as f64;
        // σ from the interquartile range (as for a normal spread; a
        // uniform one is narrower), at least the floor's noise.
        let iqr = v[(3 * n) / 4 - 1] - v[n / 4];
        let sigma = (iqr / 1.349).max(self.frames(self.cfg.place_noise_s));
        // The interquartile mean's efficiency is about 0.83 of the mean's.
        let se = 1.1 * sigma / (n as f64).sqrt();
        Some((mean, se))
    }

    /// The error `ahead` seconds from now, from a straight line through the
    /// held readings (those within 4 σ of their median: an outlier does not
    /// tip it), and its standard error (frames). `None` with fewer than
    /// `least`.
    pub(super) fn place_predict(&self, ahead: f64, least: usize) -> Option<(f64, f64)> {
        let l = self.place_line(least)?;
        let dt = ahead - l.tm;
        let pred = l.ym + l.slope * dt;
        let se = (l.s2 * (1.0 / l.k + dt * dt / l.stt)).sqrt();
        Some((pred, se))
    }

    /// The straight line through the held readings (those within 4 σ of
    /// their median), `None` with fewer than `least`.
    fn place_line(&self, least: usize) -> Option<PlaceLine> {
        self.place_line_since(least, f64::NEG_INFINITY, false)
    }

    /// [`Self::place_line`] through the readings taken after `since` (the
    /// loop's time) only; with `played`, each with the loop's correction
    /// since added back (the line of the follower's rate against the
    /// master's).
    fn place_line_since(&self, least: usize, since: f64, played: bool) -> Option<PlaceLine> {
        let n = self.place_n;
        if n < least.max(3) {
            return None;
        }
        let at = |i: usize| (self.place_head + PLACE_LEN - n + i) % PLACE_LEN;
        let mut v = [0.0; PLACE_LEN];
        for (i, x) in v[..n].iter_mut().enumerate() {
            *x = self.place[at(i)];
        }
        v[..n].sort_unstable_by(f64::total_cmp);
        let med = v[n / 2];
        let sigma =
            ((v[(3 * n) / 4 - 1] - v[n / 4]) / 1.349).max(self.frames(self.cfg.place_noise_s));
        // The readings used (outliers told from the readings themselves)
        // and their values: with `played`, the correction played by a
        // loop's delay before each (what has reached it), interpolated
        // between the readings' times; one without that much history is
        // not used.
        let mut y = [0.0; PLACE_LEN];
        let mut used = [false; PLACE_LEN];
        let mut j = 0;
        for i in 0..n {
            let a = at(i);
            used[i] = self.place_t[a] > since && (self.place[a] - med).abs() <= 4.0 * sigma;
            y[i] = self.place[a];
            if played && used[i] {
                let back = self.place_t[a] - self.delay_s;
                while j + 1 < n && self.place_t[at(j + 1)] <= back {
                    j += 1;
                }
                let (t0, p0) = (self.place_t[at(j)], self.place_p[at(j)]);
                if t0 > back {
                    used[i] = false;
                } else if j + 1 < n && self.place_t[at(j + 1)] > t0 {
                    let (t1, p1) = (self.place_t[at(j + 1)], self.place_p[at(j + 1)]);
                    y[i] += p0 + (p1 - p0) * ((back - t0) / (t1 - t0)).min(1.0);
                } else {
                    y[i] += p0;
                }
            }
        }
        let (mut k, mut st, mut sy) = (0.0, 0.0, 0.0);
        for i in 0..n {
            if used[i] {
                k += 1.0;
                st += self.place_t[at(i)] - self.now;
                sy += y[i];
            }
        }
        if k < least.max(3) as f64 {
            return None;
        }
        let (tm, ym) = (st / k, sy / k);
        let (mut stt, mut sty) = (0.0, 0.0);
        for i in 0..n {
            if used[i] {
                let t = self.place_t[at(i)] - self.now;
                stt += (t - tm) * (t - tm);
                sty += (t - tm) * (y[i] - ym);
            }
        }
        if stt <= 0.0 {
            return None;
        }
        let slope = sty / stt;
        let mut ss = 0.0;
        for i in 0..n {
            if used[i] {
                let t = self.place_t[at(i)] - self.now;
                let r = y[i] - ym - slope * (t - tm);
                ss += r * r;
            }
        }
        let s2 = (ss / (k - 2.0).max(1.0)).max(self.frames(self.cfg.place_noise_s).powi(2));
        Some(PlaceLine {
            ym,
            tm,
            slope,
            s2,
            k,
            stt,
        })
    }
}

/// A straight line through the held readings: their mean `ym` at time
/// `tm` (seconds from now), its `slope` (frames per second), the residuals'
/// variance `s2`, their count `k` and the times' spread `stt`.
#[derive(Clone, Copy, Debug)]
struct PlaceLine {
    ym: f64,
    tm: f64,
    slope: f64,
    s2: f64,
    k: f64,
    stt: f64,
}

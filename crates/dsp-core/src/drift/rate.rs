//! An open-loop rate estimate from the raw phase readings.

use super::RATE_LEN;

/// An open-loop rate estimate: the least-squares slope of the raw phase
/// (the error plus `g ∫ ε dt`, which removes the loop's own correction)
/// over the last [`RATE_LEN`] updates.
#[derive(Clone, Debug)]
pub struct RateEstimator {
    t: [f64; RATE_LEN],
    y: [f64; RATE_LEN],
    len: usize,
    head: usize,
    /// `∫ ε dt` so far, seconds.
    eps_integral: f64,
    /// Seconds since the first reading.
    now: f64,
}

impl Default for RateEstimator {
    fn default() -> Self {
        Self::new()
    }
}

impl RateEstimator {
    pub fn new() -> Self {
        Self {
            t: [0.0; RATE_LEN],
            y: [0.0; RATE_LEN],
            len: 0,
            head: 0,
            eps_integral: 0.0,
            now: 0.0,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// One reading: the phase error `error` (frames) now, with `rate` the
    /// source frames per second.
    pub fn push(&mut self, error: f64, rate: f64) {
        if !error.is_finite() {
            return;
        }
        self.t[self.head] = self.now;
        self.y[self.head] = error + rate * self.eps_integral;
        self.head = (self.head + 1) % RATE_LEN;
        self.len = (self.len + 1).min(RATE_LEN);
    }

    /// ε was applied for `h` seconds from `(e0, e0')` to `(e1, e1')` (a
    /// cubic Hermite: its exact integral).
    pub fn advance(&mut self, h: f64, from: (f64, f64), to: (f64, f64)) {
        if h.is_finite() && h > 0.0 {
            self.eps_integral += h * (from.0 + to.0) / 2.0 + h * h * (from.1 - to.1) / 12.0;
            self.now += h;
        }
    }

    /// A skip of `frames` source frames moved the follower: the raw phase
    /// carries it.
    pub fn skipped(&mut self, frames: f64) {
        for y in &mut self.y[..self.len] {
            *y -= frames;
        }
    }

    /// The follower's clock offset relative to the master, ppm, and its
    /// standard error from the fit's residuals; `None` with fewer than 8
    /// readings.
    pub fn ppm(&self, rate: f64) -> Option<(f64, f64)> {
        let n = self.len;
        if n < 8 {
            return None;
        }
        let nf = n as f64;
        let tm = self.t[..n].iter().sum::<f64>() / nf;
        let ym = self.y[..n].iter().sum::<f64>() / nf;
        let (mut stt, mut sty) = (0.0, 0.0);
        for i in 0..n {
            let dt = self.t[i] - tm;
            stt += dt * dt;
            sty += dt * (self.y[i] - ym);
        }
        if stt <= 0.0 {
            return None;
        }
        let slope = sty / stt;
        let mut ss = 0.0;
        for i in 0..n {
            let r = self.y[i] - ym - slope * (self.t[i] - tm);
            ss += r * r;
        }
        let se = (ss / (nf - 2.0) / stt).sqrt();
        // d(raw)/dt = −g δ.
        Some((-slope / rate * 1e6, se / rate * 1e6))
    }
}

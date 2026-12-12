use super::{FIT_TOL_DB, FIT_TOL_DEG, MAX_POLES, OutputFilter, Pair, Response, TAPS};
use crate::Complex64;
use crate::math::vector_fit::{OMEGA_REF, Rational, fit_basis, vector_fit};
use audivane_protocol::ipc::OutputPhaseReference;
use std::f64::consts::{PI, TAU};

/// The audio band the fit is held to, Hz.
const BAND_LO_HZ: f64 = 20.0;
const BAND_HI_HZ: f64 = 20_000.0;
/// Highest pole frequency matched at a rate, × the rate.
const MATCH_MAX: f64 = 0.45;
/// A realised pole's tail past the taps, relative to its residue, under
/// which a network that blocks DC leaves it to the taps ([`digital`]).
const FAST_POLE: f64 = 1e-9;
/// The ceiling above the band: the circuit's gain there, and the largest
/// in the band, plus this, dB.
const CEILING_DB: f64 = 1.0;
/// The minimum-phase target's continuation above the band: its soft cap
/// over the largest in-band gain, dB, and the cap's knee, nepers.
const CAP_DB: f64 = 0.5;
const KNEE: f64 = 0.03;
/// The lowest rate the circuit's own phase is fitted at, Hz.
const CIRCUIT_FROM_HZ: f64 = 88_200.0;

/// The analog model's candidates (increasing order) for a response.
#[derive(Debug)]
pub(super) struct Analog {
    pub(super) models: Vec<Rational>,
}

/// Where the circuit fit samples: `(f, weight)` in the band (and below it,
/// lightly).
fn band_grid() -> Vec<(f64, f64)> {
    const N: usize = 400;
    let (lo, hi) = (2.0f64, BAND_HI_HZ);
    (0..N)
        .map(|i| {
            let f = lo * (hi / lo).powf(i as f64 / (N - 1) as f64);
            (f, if f >= BAND_LO_HZ { 1.0 } else { 0.1 })
        })
        .collect()
}

/// The check grid over 20 Hz to 20 kHz.
fn check_grid() -> Vec<f64> {
    const N: usize = 600;
    (0..N)
        .map(|i| BAND_LO_HZ * (BAND_HI_HZ / BAND_LO_HZ).powf(i as f64 / (N - 1) as f64))
        .collect()
}

/// `(dB, degrees)`: the largest error of `fit` against `target` on the
/// check grid.
fn errors(target: &[Complex64], fit: impl Fn(f64) -> Complex64) -> (f64, f64) {
    let (mut e_db, mut e_deg) = (0.0f64, 0.0f64);
    for (&f, &t) in check_grid().iter().zip(target) {
        let r = fit(f) / t;
        let db = (20.0 * r.norm().log10()).abs();
        let deg = r.arg().to_degrees().abs();
        e_db = e_db.max(if db.is_finite() { db } else { f64::INFINITY });
        e_deg = e_deg.max(if deg.is_finite() { deg } else { f64::INFINITY });
    }
    (e_db, e_deg)
}

/// What a realised filter is held to at one rate (module docs,
/// "Realisation"): the circuit's response in the band, and the ceiling
/// above it.
struct Check {
    /// The circuit on the check grid.
    circuit: Vec<Complex64>,
    /// 20 kHz to Nyquist, and the ceiling there, dB.
    above: Vec<f64>,
    ceiling_db: Vec<f64>,
    /// The circuit's largest gain over 20 Hz to 20 kHz, dB.
    inband_max_db: f64,
}

/// A realised filter's errors: magnitude against the circuit and phase
/// against its reference through the band, and the most it passes the
/// ceiling above the band (all dB or degrees).
#[derive(Clone, Copy, Debug)]
struct Errors {
    db: f64,
    deg: f64,
    over_db: f64,
}

impl Errors {
    fn meets(&self) -> bool {
        self.db <= FIT_TOL_DB && self.deg <= FIT_TOL_DEG && self.over_db <= 0.0
    }

    /// For choosing between fits that miss: the largest error in
    /// tolerances, a pass of the ceiling counted per quarter dB.
    fn score(&self) -> f64 {
        let s = (self.db / FIT_TOL_DB).max(self.deg / FIT_TOL_DEG);
        let s = if self.over_db > 0.0 {
            s.max(1.0 + self.over_db / 0.25)
        } else {
            s
        };
        if s.is_finite() { s } else { f64::INFINITY }
    }
}

fn db_of(c: Complex64) -> f64 {
    20.0 * c.norm().log10()
}

impl Check {
    fn new(target: &dyn Fn(f64) -> Complex64, rate: f64) -> Self {
        const N: usize = 1000;
        let circuit: Vec<Complex64> = check_grid().iter().map(|&f| target(f)).collect();
        let inband_max_db = circuit
            .iter()
            .map(|&t| db_of(t))
            .fold(f64::NEG_INFINITY, f64::max);
        let top = 0.9999 * 0.5 * rate;
        let above: Vec<f64> = if top > BAND_HI_HZ {
            (0..N)
                .map(|i| BAND_HI_HZ + (top - BAND_HI_HZ) * i as f64 / (N - 1) as f64)
                .collect()
        } else {
            Vec::new()
        };
        let ceiling_db = above
            .iter()
            .map(|&f| db_of(target(f)).min(inband_max_db) + CEILING_DB)
            .collect();
        Self {
            circuit,
            above,
            ceiling_db,
            inband_max_db,
        }
    }

    /// `fit`'s errors, its phase against `phase` on the check grid.
    fn measure(&self, filter: &OutputFilter, phase: &[Complex64]) -> Errors {
        let (mut db, mut deg) = (0.0f64, 0.0f64);
        for ((&f, &c), &p) in check_grid().iter().zip(&self.circuit).zip(phase) {
            let h = filter.response(f);
            let e_db = (db_of(h) - db_of(c)).abs();
            let e_deg = (h / p).arg().to_degrees().abs();
            db = db.max(if e_db.is_finite() {
                e_db
            } else {
                f64::INFINITY
            });
            deg = deg.max(if e_deg.is_finite() {
                e_deg
            } else {
                f64::INFINITY
            });
        }
        let over_db = self
            .above
            .iter()
            .zip(&self.ceiling_db)
            .map(|(&f, &c)| {
                let v = db_of(filter.response(f)) - c;
                if v.is_nan() { f64::INFINITY } else { v }
            })
            .fold(f64::NEG_INFINITY, f64::max);
        Errors {
            db,
            deg,
            // No grid above the band (a rate at or below 40 kHz): nothing passes.
            over_db: if self.above.is_empty() { 0.0 } else { over_db },
        }
    }
}

/// The digital minimum-phase target at one rate (module docs,
/// "Realisation"): on bins of at most half a hertz to Nyquist.
struct MinPhase {
    step: f64,
    h: Vec<Complex64>,
}

impl MinPhase {
    fn new(target: &dyn Fn(f64) -> Complex64, rate: f64, inband_max_db: f64) -> Self {
        use realfft::RealFftPlanner;
        let n = 1usize << (rate / 0.5).log2().ceil() as u32;
        let step = rate / n as f64;
        let cap = (inband_max_db + CAP_DB) / 20.0 * std::f64::consts::LN_10;
        let floor = 1e-6f64.ln();
        let softplus = |x: f64| if x > 30.0 { x } else { x.exp().ln_1p() };
        let log_mag = |f: f64| {
            let a = target(f).norm().ln();
            let a = if f <= BAND_HI_HZ {
                a
            } else {
                a - KNEE * softplus((a - cap) / KNEE)
            };
            if a.is_nan() { floor } else { a.max(floor) }
        };
        let mut planner = RealFftPlanner::<f64>::new();
        let inv = planner.plan_fft_inverse(n);
        let fwd = planner.plan_fft_forward(n);
        let mut spec: Vec<Complex64> = (0..=n / 2)
            .map(|k| {
                let f = if k == 0 { 0.5 * step } else { k as f64 * step };
                Complex64::new(log_mag(f), 0.0)
            })
            .collect();
        let mut c = inv.make_output_vec();
        inv.process(&mut spec, &mut c)
            .expect("FFT lengths match the plan");
        // The real cepstrum folded onto positive quefrency.
        let scale = 1.0 / n as f64;
        c[0] *= scale;
        for v in &mut c[1..n / 2] {
            *v *= 2.0 * scale;
        }
        c[n / 2] *= scale;
        c[n / 2 + 1..].fill(0.0);
        fwd.process(&mut c, &mut spec)
            .expect("FFT lengths match the plan");
        for v in &mut spec {
            *v = v.exp();
        }
        Self { step, h: spec }
    }

    fn at(&self, f: f64) -> Complex64 {
        let x = (f / self.step).max(0.0);
        let i = (x.floor() as usize).min(self.h.len() - 2);
        let t = (x - i as f64).min(1.0);
        self.h[i] * (1.0 - t) + self.h[i + 1] * t
    }
}

impl Analog {
    /// Vector fits of `resp` at increasing order until one is a hundredth
    /// of the tolerance from it.
    pub(super) fn fit(resp: &Response) -> Self {
        const N: usize = 320;
        let (lo, hi) = (1.0f64, 300_000.0f64);
        let f: Vec<f64> = (0..N)
            .map(|i| lo * (hi / lo).powf(i as f64 / (N - 1) as f64))
            .collect();
        let s: Vec<Complex64> = f
            .iter()
            .map(|&f| Complex64::new(0.0, TAU * f / OMEGA_REF))
            .collect();
        let t: Vec<Complex64> = f.iter().map(|&f| resp.target(f)).collect();
        let w: Vec<f64> = t.iter().map(|t| 1.0 / t.norm().max(1e-300)).collect();
        let band = (TAU * 2.0 / OMEGA_REF, TAU * 200_000.0 / OMEGA_REF);
        let check: Vec<Complex64> = check_grid().iter().map(|&f| resp.target(f)).collect();
        let mut models = Vec::new();
        let orders = [0usize, 1, 2, 3, 4, 6, 8, 10, 12, 14, 16, 18, 20, 22, 24];
        for &n in orders.iter().filter(|&&n| n <= MAX_POLES) {
            let Some(model) = vector_fit(&s, &t, &w, n, band, 12) else {
                continue;
            };
            if !(model.d.is_finite() && model.coef.iter().all(|c| c.is_finite())) {
                continue;
            }
            let (db, deg) = errors(&check, |f| {
                model.eval(Complex64::new(0.0, TAU * f / OMEGA_REF))
            });
            models.push(model);
            if db <= 0.01 * FIT_TOL_DB && deg <= 0.01 * FIT_TOL_DEG {
                break;
            }
        }
        Self { models }
    }

    /// The digital filter at `rate` (module docs, "Realisation").
    pub(super) fn realise(&self, resp: &Response, rate: f64) -> Result<OutputFilter, String> {
        let target = |f: f64| resp.target(f);
        let check = Check::new(&target, rate);
        // The circuit's phase where the rate allows it, else (or if no
        // circuit fit meets every check) the minimum phase; the best
        // candidate of all if none meets.
        let mut best: Option<(f64, OutputFilter)> = None;
        let mut keep = |e: Errors, filter: OutputFilter| {
            let score = e.score();
            if score.is_finite() && best.as_ref().is_none_or(|(b, _)| score < *b) {
                best = Some((score, filter));
            }
        };
        if !(rate >= CIRCUIT_FROM_HZ && self.realise_circuit(resp, rate, &check, &mut keep)) {
            realise_min_phase(&target, rate, &check, resp.blocks_dc(), &mut keep);
        }
        let (_, mut filter) = best.ok_or("the response could not be fitted")?;
        filter.certify_l1();
        if !(filter.l1.is_finite() && filter.l1 > 0.0) {
            return Err(format!(
                "its filter could not be bounded (L1 {})",
                filter.l1
            ));
        }
        Ok(filter)
    }

    /// The circuit-phase fits at `rate`, smallest model first, each passed
    /// to `keep`; true once one meets every check.
    fn realise_circuit(
        &self,
        resp: &Response,
        rate: f64,
        check: &Check,
        mut keep: impl FnMut(Errors, OutputFilter),
    ) -> bool {
        const M: usize = 60;
        let nyq = 0.5 * rate;
        let mut grid = band_grid();
        let top = 0.999 * nyq;
        for i in 1..=M {
            let f = BAND_HI_HZ * (top / BAND_HI_HZ).powf(i as f64 / M as f64);
            grid.push((f, 0.003));
        }
        let freqs: Vec<f64> = grid.iter().map(|&(f, _)| f).collect();
        let t: Vec<Complex64> = freqs.iter().map(|&f| resp.target(f)).collect();
        let w: Vec<f64> = grid
            .iter()
            .zip(&t)
            .map(|(&(_, w), t)| w / t.norm().max(1e-300))
            .collect();
        let k = OMEGA_REF / rate;
        for model in &self.models {
            let real = model.poles.real.iter().map(|&a| (a * k).exp()).collect();
            let pairs = model
                .poles
                .pairs
                .iter()
                .filter(|a| a.im * OMEGA_REF < MATCH_MAX * TAU * rate)
                .map(|&a| (a * k).exp())
                .collect();
            let mut filter = digital(real, pairs, rate, &freqs, &t, &w, resp.blocks_dc());
            let e = check.measure(&filter, &check.circuit);
            filter.set_errors(e, OutputPhaseReference::Circuit);
            keep(e, filter);
            if e.meets() {
                return true;
            }
        }
        false
    }
}

/// `f` Hz on the bilinear transform's analog axis at `rate`, rad/s.
fn warp(f: f64, rate: f64) -> f64 {
    2.0 * rate * (PI * f / rate).tan()
}

/// The minimum-phase fits at `rate` (module docs, "Realisation"), smallest
/// first, each passed to `keep`, until one meets every check.
fn realise_min_phase(
    target: &dyn Fn(f64) -> Complex64,
    rate: f64,
    check: &Check,
    dc_zero: bool,
    mut keep: impl FnMut(Errors, OutputFilter),
) {
    const N: usize = 500;
    let mp = MinPhase::new(target, rate, check.inband_max_db);
    let nyq = 0.5 * rate;
    let (lo, hi) = (warp(2.0, rate), warp(0.999 * nyq, rate));
    let omega: Vec<f64> = (0..N)
        .map(|i| lo * (hi / lo).powf(i as f64 / (N - 1) as f64))
        .collect();
    let freqs: Vec<f64> = omega
        .iter()
        .map(|&o| (o / (2.0 * rate)).atan() * rate / PI)
        .collect();
    let s: Vec<Complex64> = omega
        .iter()
        .map(|&o| Complex64::new(0.0, o / OMEGA_REF))
        .collect();
    let t: Vec<Complex64> = freqs.iter().map(|&f| mp.at(f)).collect();
    let w: Vec<f64> = freqs
        .iter()
        .zip(&t)
        .map(|(&f, t)| {
            let w = if f > BAND_HI_HZ {
                0.3
            } else if f >= BAND_LO_HZ {
                1.0
            } else {
                0.1
            };
            w / t.norm().max(1e-300)
        })
        .collect();
    let phase: Vec<Complex64> = check_grid().iter().map(|&f| mp.at(f)).collect();
    let band = (
        warp(10.0, rate) / OMEGA_REF,
        warp(0.9 * nyq, rate) / OMEGA_REF,
    );
    let k = 2.0 * rate / OMEGA_REF;
    for n in 0..=MAX_POLES {
        let Some(model) = vector_fit(&s, &t, &w, n, band, 20) else {
            continue;
        };
        let real = model
            .poles
            .real
            .iter()
            .map(|&a| (k + a) / (k - a))
            .collect();
        let pairs = model
            .poles
            .pairs
            .iter()
            .map(|&a| (k + a) / (k - a))
            .collect();
        let mut filter = digital(real, pairs, rate, &freqs, &t, &w, dc_zero);
        let e = check.measure(&filter, &phase);
        filter.set_errors(e, OutputPhaseReference::MinimumPhase);
        keep(e, filter);
        if e.meets() {
            return;
        }
    }
}

/// A minimum-phase filter at `rate` with the magnitude of `target` (Hz to
/// response; only its magnitude is read), held to the output stage's
/// checks ([`FIT_TOL_DB`] through 20 Hz to 20 kHz, the phase within
/// [`FIT_TOL_DEG`] of the target's minimum phase, the ceiling above the
/// band) at the smallest order that meets them, else the closest; its L1
/// norm certified. Off the audio thread.
pub(in crate::harmonics) fn fit_min_phase(
    target: &dyn Fn(f64) -> Complex64,
    rate: f64,
) -> Result<OutputFilter, String> {
    let check = Check::new(target, rate);
    let mut best: Option<(f64, OutputFilter)> = None;
    realise_min_phase(target, rate, &check, false, |e, filter| {
        let score = e.score();
        if score.is_finite() && best.as_ref().is_none_or(|(b, _)| score < *b) {
            best = Some((score, filter));
        }
    });
    let (_, mut filter) = best.ok_or("the response could not be fitted")?;
    filter.certify_l1();
    if !(filter.l1.is_finite() && filter.l1 > 0.0) {
        return Err(format!(
            "its filter could not be bounded (L1 {})",
            filter.l1
        ));
    }
    Ok(filter)
}

/// The filter on digital poles `real` and `pairs` (upper half) at `rate`:
/// residues and taps by least squares on `t` at `freqs` Hz, weights `w`.
#[allow(clippy::too_many_arguments)]
fn digital(
    real: Vec<f64>,
    pairs: Vec<Complex64>,
    rate: f64,
    freqs: &[f64],
    t: &[Complex64],
    w: &[f64],
    dc_zero: bool,
) -> OutputFilter {
    // With DC pinned, a pole so fast that the taps hold its response (its
    // tail past them under [`FAST_POLE`] of its residue) is dropped: its
    // column is the taps' own to rounding, and the least squares would
    // trade huge cancelling coefficients between them (rounding noise
    // tens of dB up at 192 kHz). The taps take its place.
    let (real, pairs) = if dc_zero {
        let slow = |m: f64| m.powi(TAPS as i32) >= FAST_POLE;
        (
            real.into_iter().filter(|p| slow(p.abs())).collect(),
            pairs.into_iter().filter(|p| slow(p.norm())).collect(),
        )
    } else {
        (real, pairs)
    };
    let cols = real.len() + 2 * pairs.len() + TAPS;
    let j = Complex64::new(0.0, 1.0);
    let basis = |zi: Complex64, row: &mut [Complex64]| {
        let mut c = 0;
        for &p in &real {
            row[c] = 1.0 / (1.0 - p * zi);
            c += 1;
        }
        for &p in &pairs {
            let (u, v) = (1.0 / (1.0 - p * zi), 1.0 / (1.0 - p.conj() * zi));
            row[c] = u + v;
            row[c + 1] = j * u - j * v;
            c += 2;
        }
        let mut zk = Complex64::new(1.0, 0.0);
        for slot in &mut row[c..] {
            *slot = zk;
            zk *= zi;
        }
    };
    let at = |i: usize| Complex64::from_polar(1.0, -TAU * freqs[i] / rate);
    let first_tap = cols - TAPS;
    let coef = if dc_zero {
        // `H(1) = 0`: the first tap is minus every other term at `z = 1`,
        // so each other column is its basis less its value there.
        let mut at_one = vec![Complex64::new(0.0, 0.0); cols];
        basis(Complex64::new(1.0, 0.0), &mut at_one);
        let reduced = fit_basis(t, w, cols - 1, |i, row| {
            let mut full = vec![Complex64::new(0.0, 0.0); cols];
            basis(at(i), &mut full);
            let others = full.iter().zip(&at_one).enumerate();
            for (slot, (_, (v, one))) in row.iter_mut().zip(others.filter(|(k, _)| *k != first_tap))
            {
                *slot = v - one;
            }
        });
        let mut coef = reduced;
        let tap0 = -coef
            .iter()
            .zip(at_one.iter().enumerate().filter(|(k, _)| *k != first_tap))
            .map(|(c, (_, one))| c * one.re)
            .sum::<f64>();
        coef.insert(first_tap, tap0);
        coef
    } else {
        fit_basis(t, w, cols, |i, row| basis(at(i), row))
    };
    let mut c = 0;
    let real_sections: Vec<(f64, f64)> = real
        .iter()
        .map(|&p| {
            let r = coef[c];
            c += 1;
            (r, p)
        })
        .collect();
    let pair_sections: Vec<Pair> = pairs
        .iter()
        .map(|&p| {
            let r = Complex64::new(coef[c], coef[c + 1]);
            c += 2;
            Pair {
                b0: 2.0 * r.re,
                b1: -2.0 * (r * p.conj()).re,
                a1: -2.0 * p.re,
                a2: p.norm_sqr(),
                p,
                r,
            }
        })
        .collect();
    let mut taps = [0.0; TAPS];
    taps.copy_from_slice(&coef[c..c + TAPS]);
    OutputFilter {
        rate,
        taps,
        real: real_sections,
        pairs: pair_sections,
        l1: 1.0,
        err_db: 0.0,
        err_deg: 0.0,
        over_db: 0.0,
        phase: OutputPhaseReference::Circuit,
    }
}

impl OutputFilter {
    fn set_errors(&mut self, e: Errors, phase: OutputPhaseReference) {
        self.err_db = e.db;
        self.err_deg = e.deg;
        self.over_db = e.over_db;
        self.phase = phase;
    }

    /// The certified L1 norm of the realised impulse response.
    fn certify_l1(&mut self) {
        let mut st = vec![0.0; self.stride()];
        let mut buf = vec![0.0; 4096];
        buf[0] = 1.0;
        let mut sum = 0.0;
        let mut n = 0usize;
        // Each section's tail past `n` samples.
        let tail = |n: usize| -> f64 {
            let real: f64 = self
                .real
                .iter()
                .map(|&(r, p)| r.abs() * p.abs().powi(n as i32) / (1.0 - p.abs()))
                .sum();
            let pairs: f64 = self
                .pairs
                .iter()
                .map(|q| {
                    let rho = q.p.norm();
                    2.0 * q.r.norm() * rho.powi(n as i32) / (1.0 - rho)
                })
                .sum();
            real + pairs
        };
        loop {
            self.run(&mut st, &mut buf);
            sum += buf.iter().map(|v| v.abs()).sum::<f64>();
            n += buf.len();
            buf.fill(0.0);
            let t = tail(n);
            if t <= 1e-6 * sum || n >= 1 << 22 {
                self.l1 = (sum + t) * (1.0 + 1e-9);
                return;
            }
        }
    }
}

//! The output stage of the harmonics stage: the amp's output network
//! driving its load ([`audivane_protocol::OutputStage`]), a linear filter
//! after the layers. It changes the response the way a real amp's output
//! does into a real load and adds no harmonics.
//!
//! # Load
//!
//! The load's impedance `Z(f)` comes from a curve (a built-in archetype or
//! an imported one): `ln |Z|` and the phase interpolated on log frequency
//! (a cubic through the points, its slope at each the parabola's through it
//! and its neighbours; the phase held within ±90°). A curve without phase gets its minimum phase (a
//! passive driving-point impedance is minimum phase): Bode's gain-phase
//! integral on log frequency,
//!
//! ```text
//! φ(u₀) = (1/π) ∫ (d ln|Z| / du) ln coth(|u − u₀| / 2) du,   u = ln f,
//! ```
//!
//! exact for `ln |Z|` piecewise linear on a dense grid (24 points per
//! octave), with `|Z|` flat below the curve and keeping its last octave's
//! slope above it (at most ±1). Past the curve's ends the
//! impedance continues as a constant-phase element would, so it stays
//! passive (`Re Z >= 0`, `|φ| <= 90°`) and grows no faster than an
//! inductor: above the top, the top's phase `φ_hi` held and `|Z|` rising as
//! `f^(φ_hi / 90°)`; below the bottom, the phase falling to 0 as `f` does
//! (toward resistive) and `ln |Z|` following it (`d ln|Z| / du = φ / 90°`).
//!
//! # Network
//!
//! The circuit (protocol docs): `V_s` through `R_s` into `L_p` (to ground),
//! then `L_s` into `C ∥ Z`. With `Z_B = Z ∥ C`, `Z_A = (sL_s + Z_B) ∥ sL_p`,
//!
//! ```text
//! H(f) = V_load / V_s = Z_A / (R_s + Z_A) · Z_B / (sL_s + Z_B).
//! ```
//!
//! With feedback around the transformer (protocol `feedback`), `L_p` is
//! the winding's physical inductance and `H` also carries the loop's own
//! first-order bass roll-off (`loop_hp_hz`), so the closed-loop corner
//! stays `low_hz` while the core and the load law see the real `L_p`.
//!
//! The divider's midband level is not applied: `H` is normalised by its
//! log mean over 200 Hz to 5 kHz (`reference_db`, reported), so the stage
//! shows the response change and the level stays where the layers put it.
//! The amp's output impedance as the load sees it is
//! `Z_out = (R_s ∥ sL_p + sL_s) ∥ 1/(sC)`.
//!
//! # Realisation
//!
//! At each output rate the filter is
//!
//! ```text
//! H_d(z) = Σ_real r_i / (1 − p_i z⁻¹) + Σ_pairs 2 Re(R_i / (1 − p_i z⁻¹)) + Σ_{m<5} c_m z⁻ᵐ
//! ```
//!
//! with its residues and taps by linear least squares on its target. Where
//! the network blocks DC (a transformer's primary, a feedback loop's bass
//! roll-off) the least squares is held to `H_d(1) = 0`: the first tap is
//! minus every other term at `z = 1`, so DC is blocked however the fit
//! spends its freedom below the 2 Hz the target starts at (to rounding).
//! A pole so fast that the taps already hold its response (a circuit
//! pole far above Nyquist, matched at 192 kHz) is then left to the taps:
//! its column and theirs are the same to rounding, and with DC pinned the
//! least squares would trade huge cancelling coefficients. Every
//! realisation is held to three checks: its magnitude within [`FIT_TOL_DB`]
//! of the circuit's over 20 Hz to 20 kHz, its phase within [`FIT_TOL_DEG`]
//! of its reference there, and from 20 kHz to Nyquist a ceiling: at most
//! the circuit's gain there plus 1 dB, and never above the largest in-band
//! gain plus 1 dB (a fit is free to rise between its grid points, so the
//! ceiling is checked on a dense grid to Nyquist). The smallest that meets
//! all three is kept, else the one closest.
//!
//! **Circuit phase** (88.2 kHz and up). The response is fitted once,
//! independent of the rate, as an analog rational model (vector fitting on
//! 1 Hz to 300 kHz, [`crate::output_fit`]), at the smallest order (up to
//! [`MAX_POLES`] poles) whose error is below a hundredth of the tolerance.
//! Each pole below 0.45 × the rate maps to `e^{aT}` (matched z: the decay
//! and the resonance kept, no warping), and the target is the circuit
//! itself (2 Hz to 20 kHz, and lightly to Nyquist). The FIR taps carry
//! what poles above Nyquist leave in the band.
//!
//! **Minimum phase** (below 88.2 kHz, or where no circuit fit meets the
//! checks). A digital response must turn real at Nyquist, so at 44.1 and
//! 48 kHz the phase of a network still moving at 20 kHz cannot be followed,
//! and a network whose response peaks above the band (a transformer's
//! leakage resonance) cannot keep its in-band phase under the ceiling. The
//! target is then a digital magnitude, the circuit's through 20 kHz and
//! above it `a − k ln(1 + e^{(a − L)/k})` on `a = ln |H|` (a soft cap at
//! `L`, the largest in-band gain plus 0.5 dB, knee `k` 0.03 neper), with
//! its minimum phase on the digital axis: the folded real cepstrum of that
//! log magnitude on bins of at most half a hertz to Nyquist. It is
//! vector fitted on the bilinear transform's prewarped axis
//! (`Ω = 2 f_s tan(π f / f_s)`, 2 Hz to 0.999 × Nyquist) at the smallest
//! order that meets the checks, its poles mapped by the bilinear
//! transform; the phase is held to that target's.
//!
//! Per sample (allocation-free, f64 state) the filter is one first-order
//! section per real pole and one biquad per pair (transposed direct form
//! II), summed with the taps.
//!
//! # Bound
//!
//! The filter's peak gain for any input within `±1` is its L1 norm
//! `Σ |h[n]|`: the realised impulse response summed until its certified
//! tail (each section `m |R| |p|^N / (1 − |p|)` past `N`) is below a
//! millionth of the sum, plus that tail, plus `1e-9` relative for
//! rounding.

use crate::Complex64;
use crate::harmonics_sim::Lru;
use crate::output_fit::{OMEGA_REF, Rational, fit_basis, vector_fit};
use audivane_protocol::ipc::{OutputPhaseReference, OutputStageReadout};
use audivane_protocol::output_stage::{
    DEFAULT_LOAD, ImpedanceCurve, LoadRef, OutputElements, OutputStage, load_preset,
};
use std::f64::consts::{FRAC_PI_2, PI, TAU};
use std::sync::{Arc, Mutex, MutexGuard};

/// The fit's tolerance over 20 Hz to 20 kHz: magnitude, dB.
pub const FIT_TOL_DB: f64 = 0.05;
/// The fit's tolerance over 20 Hz to 20 kHz: phase, degrees.
pub const FIT_TOL_DEG: f64 = 1.0;
/// Most poles of the analog model.
pub const MAX_POLES: usize = 24;
/// FIR taps after the poles.
const TAPS: usize = 5;
/// States below this are flushed to 0 at the end of a block (2^-100), so a
/// tail decaying after silence never enters subnormals.
const FLUSH_BELOW: f64 = 7.888_609_052_210_118e-31;
/// The audio band the fit is held to, Hz.
const BAND_LO_HZ: f64 = 20.0;
const BAND_HI_HZ: f64 = 20_000.0;
/// The band the normalisation averages over, Hz.
const NORM_LO_HZ: f64 = 200.0;
const NORM_HI_HZ: f64 = 5_000.0;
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
/// Readout grid: points, and its ends, Hz.
pub const READOUT_POINTS: usize = 200;
const READOUT_LO_HZ: f64 = 10.0;
const READOUT_HI_HZ: f64 = 40_000.0;

// ------------------------------------------------------------------ load

/// A load's impedance on log frequency (module docs, "Load").
#[derive(Clone, Debug)]
pub struct Load {
    /// `ln f`, rising.
    u: Vec<f64>,
    /// `ln |Z|`.
    m: Vec<f64>,
    /// Phase, rad (within ±π/2).
    ph: Vec<f64>,
    /// Cubic Hermite slopes of `m` and `ph` against `u`.
    dm: Vec<f64>,
    dph: Vec<f64>,
}

/// Slopes of `y` against `x` for a cubic Hermite interpolant: at each
/// inner point the slope of the parabola through it and its neighbours
/// (exact for quadratics, so peaks between the points keep their height),
/// one-sided at the ends.
fn hermite_slopes(x: &[f64], y: &[f64]) -> Vec<f64> {
    let n = x.len();
    if n < 2 {
        return vec![0.0; n];
    }
    let h: Vec<f64> = x.windows(2).map(|w| w[1] - w[0]).collect();
    let d: Vec<f64> = (0..n - 1).map(|i| (y[i + 1] - y[i]) / h[i]).collect();
    let mut m = vec![0.0; n];
    m[0] = d[0];
    m[n - 1] = d[n - 2];
    for i in 1..n - 1 {
        m[i] = (h[i - 1] * d[i] + h[i] * d[i - 1]) / (h[i - 1] + h[i]);
    }
    m
}

/// The cubic Hermite interpolant on interval `i` at `x`.
fn hermite(x: &[f64], y: &[f64], dy: &[f64], i: usize, t: f64) -> f64 {
    let h = x[i + 1] - x[i];
    let s = (t - x[i]) / h;
    let (s2, s3) = (s * s, s * s * s);
    (2.0 * s3 - 3.0 * s2 + 1.0) * y[i]
        + (s3 - 2.0 * s2 + s) * h * dy[i]
        + (-2.0 * s3 + 3.0 * s2) * y[i + 1]
        + (s3 - s2) * h * dy[i + 1]
}

/// `∫₀ᵗ ln coth(v/2) dv` for `t >= 0` (odd extension for `t < 0`).
fn bode_kernel_integral(t: f64) -> f64 {
    let a = t.abs();
    let v = if a < 0.25 {
        if a == 0.0 {
            0.0
        } else {
            // ln coth(v/2) = −ln(v/2) + v²/12 − 7v⁴/1440 + 31v⁶/90720 …
            a - a * (a / 2.0).ln() + a.powi(3) / 36.0 - 7.0 * a.powi(5) / 7200.0
                + 31.0 * a.powi(7) / 635_040.0
        }
    } else {
        // 2 Σ_{k odd} (1 − e^{−k t}) / k² = π²/4 − 2 Σ_{k odd} e^{−k t} / k².
        let e = (-a).exp();
        let e2 = e * e;
        let mut ek = e;
        let mut sum = 0.0;
        let mut k = 1.0;
        while ek > 1e-18 * k * k {
            sum += ek / (k * k);
            ek *= e2;
            k += 2.0;
        }
        PI * PI / 4.0 - 2.0 * sum
    };
    v.copysign(t)
}

/// The minimum phase of `ln |Z|` = `m` (piecewise linear on `u`, flat
/// below the first point, rising at `top_slope` past the last), at each
/// point.
fn min_phase(u: &[f64], m: &[f64], top_slope: f64) -> Vec<f64> {
    let n = u.len();
    let slopes: Vec<f64> = (0..n - 1)
        .map(|i| (m[i + 1] - m[i]) / (u[i + 1] - u[i]))
        .collect();
    let all = PI * PI / 4.0;
    (0..n)
        .map(|k| {
            let u0 = u[k];
            let inside: f64 = (0..n - 1)
                .map(|i| {
                    slopes[i]
                        * (bode_kernel_integral(u[i + 1] - u0) - bode_kernel_integral(u[i] - u0))
                })
                .sum();
            let above = top_slope * (all - bode_kernel_integral(u[n - 1] - u0));
            ((inside + above) / PI).clamp(-FRAC_PI_2, FRAC_PI_2)
        })
        .collect()
}

impl Load {
    /// The load of `curve` (validated).
    pub fn new(curve: &ImpedanceCurve) -> Self {
        let u: Vec<f64> = curve.points.iter().map(|p| p.hz.ln()).collect();
        let m: Vec<f64> = curve.points.iter().map(|p| p.ohm.ln()).collect();
        let with_phase = curve.points.iter().all(|p| p.deg.is_some());
        if with_phase {
            let ph = curve
                .points
                .iter()
                .map(|p| {
                    p.deg
                        .unwrap_or(0.0)
                        .to_radians()
                        .clamp(-FRAC_PI_2, FRAC_PI_2)
                })
                .collect();
            return Self::from_parts(u, m, ph);
        }
        // Magnitude only: resample densely, then the minimum phase.
        let dm = hermite_slopes(&u, &m);
        let (lo, hi) = (u[0], u[u.len() - 1]);
        let n = (((hi - lo) / std::f64::consts::LN_2) * 24.0)
            .ceil()
            .max(2.0) as usize
            + 1;
        let du: Vec<f64> = (0..n)
            .map(|i| lo + (hi - lo) * i as f64 / (n - 1) as f64)
            .collect();
        let dmag: Vec<f64> = du
            .iter()
            .map(|&t| {
                let i = interval(&u, t);
                hermite(&u, &m, &dm, i, t)
            })
            .collect();
        // Past the top the magnitude keeps the slope of its last octave
        // (at most an inductor's or a capacitor's).
        let span = std::f64::consts::LN_2.min(hi - lo);
        let at = |t: f64| hermite(&u, &m, &dm, interval(&u, t), t);
        let top_slope = ((at(hi) - at(hi - span)) / span).clamp(-1.0, 1.0);
        let ph = min_phase(&du, &dmag, top_slope);
        Self::from_parts(du, dmag, ph)
    }

    fn from_parts(u: Vec<f64>, m: Vec<f64>, ph: Vec<f64>) -> Self {
        let dm = hermite_slopes(&u, &m);
        let dph = hermite_slopes(&u, &ph);
        Self { u, m, ph, dm, dph }
    }

    /// The load `load` names: a curve, or a built-in archetype (a missing
    /// one, even the default, is an error naming it).
    pub fn from_ref(load: &LoadRef) -> Result<Self, String> {
        match load {
            LoadRef::Resistor { ohm } => {
                load.validate()?;
                Ok(Self::from_parts(
                    vec![1.0_f64.ln(), 200_000.0_f64.ln()],
                    vec![ohm.ln(); 2],
                    vec![0.0; 2],
                ))
            }
            LoadRef::Curve(c) => {
                c.validate().map_err(|e| format!("load: {e}"))?;
                Ok(Self::new(c))
            }
            LoadRef::Archetype { id } => match load_preset(id) {
                Some(p) => Ok(Self::new(&p.curve)),
                None if id == DEFAULT_LOAD => Err(format!(
                    "load: the default load archetype {id:?} is not among the built-in loads"
                )),
                None => Err(format!("load: unknown load archetype {id:?}")),
            },
        }
    }

    /// `(ln |Z|, phase)` at `u = ln f`.
    fn at(&self, u: f64) -> (f64, f64) {
        let n = self.u.len();
        let (lo, hi) = (self.u[0], self.u[n - 1]);
        if u < lo {
            // Toward resistive: φ = φ_lo f / f_lo, d ln|Z|/du = φ / (π/2).
            let r = (u - lo).exp();
            let p = self.ph[0];
            (self.m[0] + p / FRAC_PI_2 * (r - 1.0), p * r)
        } else if u > hi {
            let p = self.ph[n - 1];
            (self.m[n - 1] + p / FRAC_PI_2 * (u - hi), p)
        } else {
            let i = interval(&self.u, u);
            let m = hermite(&self.u, &self.m, &self.dm, i, u);
            let p = hermite(&self.u, &self.ph, &self.dph, i, u).clamp(-FRAC_PI_2, FRAC_PI_2);
            (m, p)
        }
    }

    /// `Z(f)`, ohms.
    pub fn z(&self, f: f64) -> Complex64 {
        let (m, p) = self.at(f.ln());
        Complex64::from_polar(m.exp(), p)
    }
}

/// The interval `i` with `x[i] <= t <= x[i + 1]` (clamped to the ends).
fn interval(x: &[f64], t: f64) -> usize {
    let n = x.len();
    match x.binary_search_by(|v| v.total_cmp(&t)) {
        Ok(i) => i.min(n - 2),
        Err(i) => i.saturating_sub(1).min(n - 2),
    }
}

// --------------------------------------------------------------- network

/// The output network into its load, normalised (module docs, "Network").
#[derive(Clone, Debug)]
pub struct Response {
    el: OutputElements,
    load: Load,
    /// `1 / ref`: the normalisation.
    norm: f64,
    /// The midband level the divider costs, dB (`20 log10 ref`).
    pub reference_db: f64,
    nominal_ohm: f64,
}

impl Response {
    /// The response of `stage` (validated here).
    pub fn new(stage: &OutputStage) -> Result<Self, String> {
        stage.validate()?;
        let load = Load::from_ref(&stage.load_ref())?;
        let mut r = Self {
            el: stage.elements(),
            load,
            norm: 1.0,
            reference_db: 0.0,
            nominal_ohm: stage.nominal_ohm,
        };
        const N: usize = 256;
        let mean_ln = (0..N)
            .map(|i| {
                let f = NORM_LO_HZ * (NORM_HI_HZ / NORM_LO_HZ).powf(i as f64 / (N - 1) as f64);
                r.raw(f).norm().ln()
            })
            .sum::<f64>()
            / N as f64;
        if !mean_ln.is_finite() {
            return Err("its response has no midband level (the load shorts the output)".into());
        }
        r.norm = (-mean_ln).exp();
        r.reference_db = 20.0 * mean_ln / std::f64::consts::LN_10;
        Ok(r)
    }

    /// `V_load / V_s` at `f` Hz, not normalised.
    pub fn raw(&self, f: f64) -> Complex64 {
        let s = Complex64::new(0.0, TAU * f);
        let zl = self.load.z(f);
        let e = &self.el;
        let zb = if e.shunt_f > 0.0 {
            zl / (1.0 + s * e.shunt_f * zl)
        } else {
            zl
        };
        let zar = s * e.series_h + zb;
        let za = match e.primary_h {
            Some(lp) => {
                let zp = s * lp;
                zp * zar / (zp + zar)
            }
            None => zar,
        };
        let h = za / (e.source_ohm + za) * zb / zar;
        // With feedback, the loop's own bass roll-off.
        match e.loop_hp_hz {
            Some(hp) if hp > 0.0 => h * s / (s + TAU * hp),
            _ => h,
        }
    }

    /// The network blocks DC: a transformer's primary inductance shunts
    /// it, or a feedback loop's own bass roll-off does. Its realisation
    /// then has an exact zero at DC (module docs, "Realisation").
    pub fn blocks_dc(&self) -> bool {
        self.el.primary_h.is_some() || self.el.loop_hp_hz.is_some_and(|hp| hp > 0.0)
    }

    /// The normalised response at `f` Hz: what the stage applies.
    pub fn target(&self, f: f64) -> Complex64 {
        self.raw(f) * self.norm
    }

    /// The load's impedance at `f` Hz.
    pub fn load_impedance(&self, f: f64) -> Complex64 {
        self.load.z(f)
    }

    /// The impedance the source `R_s` drives at `f` Hz: the transformer's
    /// network into the load, `Z_A = (sL_s + Z ∥ 1/(sC)) ∥ sL_p` (module
    /// docs, "Network"); the load itself without a transformer or filter.
    pub fn driven_impedance(&self, f: f64) -> Complex64 {
        let s = Complex64::new(0.0, TAU * f);
        let zl = self.load.z(f);
        let e = &self.el;
        let zb = if e.shunt_f > 0.0 {
            zl / (1.0 + s * e.shunt_f * zl)
        } else {
            zl
        };
        let zar = s * e.series_h + zb;
        match e.primary_h {
            Some(lp) => {
                let zp = s * lp;
                zp * zar / (zp + zar)
            }
            None => zar,
        }
    }

    /// The nominal load the stage is quoted into, ohms.
    pub fn nominal_ohm(&self) -> f64 {
        self.nominal_ohm
    }

    /// The amp's output impedance as the load sees it at `f` Hz.
    pub fn source_impedance(&self, f: f64) -> Complex64 {
        let s = Complex64::new(0.0, TAU * f);
        let e = &self.el;
        let rs = Complex64::new(e.source_ohm, 0.0);
        let src = match e.primary_h {
            Some(lp) if e.source_ohm > 0.0 => rs * s * lp / (rs + s * lp),
            _ => rs,
        };
        let series = src + s * e.series_h;
        if e.shunt_f > 0.0 {
            series / (1.0 + s * e.shunt_f * series)
        } else {
            series
        }
    }

    /// The damping factor at 1 kHz, `nominal_ohm / |Z_out(1 kHz)|` (`None`:
    /// no output impedance, unbounded).
    pub fn damping_factor(&self) -> Option<f64> {
        let z = self.source_impedance(1_000.0).norm();
        (z > 1e-12 * self.nominal_ohm).then(|| self.nominal_ohm / z)
    }
}

// ------------------------------------------------------------ the filter

/// One biquad of a pole pair: `(b0 + b1 z⁻¹) / (1 + a1 z⁻¹ + a2 z⁻²)`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Pair {
    b0: f64,
    b1: f64,
    a1: f64,
    a2: f64,
    /// Its pole and residue (for the tail bound).
    p: Complex64,
    r: Complex64,
}

/// The realised output filter at one rate (module docs, "Realisation").
#[derive(Clone, Debug)]
pub struct OutputFilter {
    rate: f64,
    /// FIR taps `c_0 …`.
    taps: [f64; TAPS],
    /// First-order sections `(residue, pole)`.
    real: Vec<(f64, f64)>,
    pairs: Vec<Pair>,
    /// Certified L1 norm of the impulse response (module docs, "Bound").
    l1: f64,
    /// Fit error over 20 Hz to 20 kHz: dB against the circuit, degrees
    /// against `phase`.
    err_db: f64,
    err_deg: f64,
    /// The most the response passes its ceiling above the band, dB.
    over_db: f64,
    phase: OutputPhaseReference,
}

impl OutputFilter {
    /// States per channel: the taps' history, one per real section, two
    /// per pair.
    pub(crate) fn stride(&self) -> usize {
        (TAPS - 1) + self.real.len() + 2 * self.pairs.len()
    }

    /// Poles of the realised filter.
    pub fn poles(&self) -> usize {
        self.real.len() + 2 * self.pairs.len()
    }

    /// Every coefficient: taps, residues and section coefficients.
    #[cfg(test)]
    pub(crate) fn coefficients(&self) -> impl Iterator<Item = f64> + '_ {
        self.taps
            .iter()
            .copied()
            .chain(self.real.iter().map(|&(r, _)| r))
            .chain(self.pairs.iter().flat_map(|q| [q.b0, q.b1]))
    }

    /// The realised response at `f` Hz.
    pub fn response(&self, f: f64) -> Complex64 {
        let zi = Complex64::from_polar(1.0, -TAU * f / self.rate);
        let mut y = Complex64::new(0.0, 0.0);
        let mut zk = Complex64::new(1.0, 0.0);
        for &c in &self.taps {
            y += c * zk;
            zk *= zi;
        }
        for &(r, p) in &self.real {
            y += r / (1.0 - p * zi);
        }
        for q in &self.pairs {
            y += (q.b0 + q.b1 * zi) / (1.0 + q.a1 * zi + q.a2 * zi * zi);
        }
        y
    }

    /// Its certified peak gain for inputs within `±1` (the L1 norm).
    pub fn l1(&self) -> f64 {
        self.l1
    }

    /// Fit error over 20 Hz to 20 kHz, `(dB, degrees)`: the magnitude
    /// against the circuit, the phase against [`Self::phase_reference`].
    pub fn error(&self) -> (f64, f64) {
        (self.err_db, self.err_deg)
    }

    /// What the phase is held to.
    pub fn phase_reference(&self) -> OutputPhaseReference {
        self.phase
    }

    /// The most the response passes its ceiling from 20 kHz to Nyquist,
    /// dB (0 or below: within it; module docs, "Realisation").
    pub fn above_band_db(&self) -> f64 {
        self.over_db
    }

    fn set_errors(&mut self, e: Errors, phase: OutputPhaseReference) {
        self.err_db = e.db;
        self.err_deg = e.deg;
        self.over_db = e.over_db;
        self.phase = phase;
    }

    /// One block of one channel in place, from its states `st`: per
    /// sample, every section in turn (their recurrences are independent, so
    /// they overlap in the pipeline).
    #[inline]
    fn run(&self, st: &mut [f64], chan: &mut [f64]) {
        let (hist, rest) = st.split_at_mut(TAPS - 1);
        let (rst, pst) = rest.split_at_mut(self.real.len());
        let c = self.taps;
        let mut h = [hist[0], hist[1], hist[2], hist[3]];
        let real = &self.real[..rst.len().min(self.real.len())];
        let pairs = &self.pairs[..(pst.len() / 2).min(self.pairs.len())];
        for v in chan.iter_mut() {
            let x = *v;
            let mut y = c[0] * x + c[1] * h[0] + c[2] * h[1] + c[3] * h[2] + c[4] * h[3];
            h = [x, h[0], h[1], h[2]];
            for (z, &(r, p)) in rst.iter_mut().zip(real) {
                let o = r * x + *z;
                *z = p * o;
                y += o;
            }
            for (z, q) in pst.as_chunks_mut::<2>().0.iter_mut().zip(pairs) {
                let o = q.b0 * x + z[0];
                z[0] = q.b1 * x - q.a1 * o + z[1];
                z[1] = -q.a2 * o;
                y += o;
            }
            *v = y;
        }
        hist.copy_from_slice(&h);
        for s in rst.iter_mut().chain(pst.iter_mut()) {
            if s.abs() < FLUSH_BELOW {
                *s = 0.0;
            }
        }
    }

    /// One sample from the states `st` ([`Self::stride`] of them), as
    /// [`Self::run`] computes it, without the flush (call [`Self::flush`]
    /// once per block).
    #[inline(always)]
    pub(crate) fn tick(&self, st: &mut [f64], x: f64) -> f64 {
        let (hist, rest) = st.split_at_mut(TAPS - 1);
        let (rst, pst) = rest.split_at_mut(self.real.len());
        let c = self.taps;
        let mut y = c[0] * x + c[1] * hist[0] + c[2] * hist[1] + c[3] * hist[2] + c[4] * hist[3];
        hist.copy_within(0..TAPS - 2, 1);
        hist[0] = x;
        for (z, &(r, p)) in rst.iter_mut().zip(&self.real) {
            let o = r * x + *z;
            *z = p * o;
            y += o;
        }
        for (z, q) in pst.as_chunks_mut::<2>().0.iter_mut().zip(&self.pairs) {
            let o = q.b0 * x + z[0];
            z[0] = q.b1 * x - q.a1 * o + z[1];
            z[1] = -q.a2 * o;
            y += o;
        }
        y
    }

    /// The impulse response's first sample `h[0]`: what the current input
    /// adds to the current output.
    pub(crate) fn direct(&self) -> f64 {
        self.taps[0]
            + self.real.iter().map(|&(r, _)| r).sum::<f64>()
            + self.pairs.iter().map(|q| q.b0).sum::<f64>()
    }

    /// The output the state `st` alone makes this sample: [`Self::tick`]
    /// is `direct() · x + pending(st)`.
    #[inline(always)]
    pub(crate) fn pending(&self, st: &[f64]) -> f64 {
        let (hist, rest) = st.split_at(TAPS - 1);
        let (rst, pst) = rest.split_at(self.real.len());
        let c = self.taps;
        let mut y = c[1] * hist[0] + c[2] * hist[1] + c[3] * hist[2] + c[4] * hist[3];
        for z in rst {
            y += z;
        }
        for z in pst.as_chunks::<2>().0.iter().take(self.pairs.len()) {
            y += z[0];
        }
        y
    }

    /// Flush the section states of `st` below 2^-100 to 0 (as [`Self::run`]
    /// does at the end of a block).
    #[inline]
    pub(crate) fn flush(&self, st: &mut [f64]) {
        for s in st.iter_mut().skip(TAPS - 1) {
            if s.abs() < FLUSH_BELOW {
                *s = 0.0;
            }
        }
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

/// The analog model's candidates (increasing order) for a response.
#[derive(Debug)]
struct Analog {
    models: Vec<Rational>,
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
    fn fit(resp: &Response) -> Self {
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
    fn realise(&self, resp: &Response, rate: f64) -> Result<OutputFilter, String> {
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
pub(crate) fn fit_min_phase(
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

// ---------------------------------------------------------------- caches

/// Analog models by stage (the response does not depend on the rate).
static MODELS: Mutex<Lru<String, Arc<Analog>>> = Mutex::new(Lru::new(16));
/// Realised filters by stage and rate.
static FILTERS: Mutex<Lru<(String, u64), Arc<OutputFilter>>> = Mutex::new(Lru::new(32));

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A stage's cache key: every field that changes its response.
pub(crate) fn stage_key(stage: &OutputStage) -> String {
    let s = OutputStage {
        enabled: true,
        preset: None,
        load: Some(stage.load_ref()),
        ..stage.clone()
    };
    format!("{s:?}")
}

/// The output network or physical load used by the Harmonics model.
pub(crate) fn config_key(config: &crate::harmonics::HarmonicsAnalysisConfig) -> String {
    match config.output_stage.as_ref().filter(|o| o.enabled) {
        Some(o) => stage_key(o),
        None if config.active_rectified_set().is_some() => {
            format!("{:?}", crate::harmonics_circuit::load_ref(config))
        }
        None => "none".into(),
    }
}

fn analog(resp: &Response, key: &str) -> Arc<Analog> {
    if let Some(a) = lock(&MODELS).get_mut(&key.to_string()) {
        return a.clone();
    }
    let a = Arc::new(Analog::fit(resp));
    lock(&MODELS)
        .get_or_insert_with(key.to_string(), || a.clone())
        .clone()
}

/// The realised filter of `stage` at `rate` (cached). Off the audio thread.
pub fn filter(stage: &OutputStage, rate: f64) -> Result<Arc<OutputFilter>, String> {
    let key = (stage_key(stage), rate.to_bits());
    if let Some(f) = lock(&FILTERS).get_mut(&key) {
        return Ok(f.clone());
    }
    let resp = Response::new(stage)?;
    let f = Arc::new(analog(&resp, &key.0).realise(&resp, rate)?);
    Ok(lock(&FILTERS).get_or_insert_with(key, || f.clone()).clone())
}

/// Check `stage` the way the engine builds it: its fields and load
/// (protocol validation, the load archetype present), a response with a
/// midband level, and a model that fits. Errors name the field. Off the
/// audio thread (milliseconds; the model is cached for the build).
pub fn validate(stage: &OutputStage) -> Result<(), String> {
    let resp = Response::new(stage)?;
    let model = analog(&resp, &stage_key(stage));
    if model.models.is_empty() {
        return Err("load: its response could not be fitted".into());
    }
    Ok(())
}

/// Empty the caches.
pub(crate) fn clear_cache() {
    lock(&MODELS).clear();
    lock(&FILTERS).clear();
}

// ------------------------------------------------------------ the runtime

/// The output filter with per-channel state, as the harmonics stage runs
/// it.
#[derive(Clone, Debug)]
pub(crate) struct OutputRun {
    filter: Arc<OutputFilter>,
    channels: usize,
    state: Vec<f64>,
}

impl OutputRun {
    pub fn new(filter: Arc<OutputFilter>, channels: usize) -> Self {
        let state = vec![0.0; channels * filter.stride()];
        Self {
            filter,
            channels,
            state,
        }
    }

    pub fn filter(&self) -> &OutputFilter {
        &self.filter
    }

    /// Every channel in place (allocation-free).
    #[inline]
    pub fn process(&mut self, chans: &mut [&mut [f64]]) {
        let stride = self.filter.stride();
        for (c, chan) in chans.iter_mut().enumerate().take(self.channels) {
            if let Some(st) = self.state.get_mut(c * stride..(c + 1) * stride) {
                self.filter.run(st, chan);
            }
        }
    }

    pub fn reset(&mut self) {
        self.state.fill(0.0);
    }

    /// One single-channel run per channel, from this one's state.
    pub fn split_channels(&self) -> Vec<OutputRun> {
        let stride = self.filter.stride();
        (0..self.channels)
            .map(|c| OutputRun {
                filter: self.filter.clone(),
                channels: 1,
                state: self.state[c * stride..(c + 1) * stride].to_vec(),
            })
            .collect()
    }

    /// `x` (one channel) through a fresh copy of the filter (off the audio
    /// thread).
    pub fn apply_fresh(&self, x: &mut [f64]) {
        let mut st = vec![0.0; self.filter.stride()];
        self.filter.run(&mut st, x);
    }
}

/// The readout of `stage` realised as `filter` (module docs; protocol
/// [`OutputStageReadout`]).
pub fn readout(stage: &OutputStage, filter: &OutputFilter) -> Result<OutputStageReadout, String> {
    let resp = Response::new(stage)?;
    let hi = READOUT_HI_HZ.min(0.5 * filter.rate);
    let freqs: Vec<f64> = (0..READOUT_POINTS)
        .map(|i| READOUT_LO_HZ * (hi / READOUT_LO_HZ).powf(i as f64 / (READOUT_POINTS - 1) as f64))
        .collect();
    let db = |c: Complex64| {
        let v = 20.0 * c.norm().log10();
        (if v.is_finite() { v.max(-200.0) } else { -200.0 }) as f32
    };
    let finite = |v: f64| if v.is_finite() { v } else { 0.0 };
    Ok(OutputStageReadout {
        freqs_hz: freqs.iter().map(|&f| f as f32).collect(),
        response_db: freqs.iter().map(|&f| db(filter.response(f))).collect(),
        target_db: freqs.iter().map(|&f| db(resp.target(f))).collect(),
        load_ohm: freqs
            .iter()
            .map(|&f| resp.load_impedance(f).norm() as f32)
            .collect(),
        load_deg: freqs
            .iter()
            .map(|&f| resp.load_impedance(f).arg().to_degrees() as f32)
            .collect(),
        source_ohm: freqs
            .iter()
            .map(|&f| resp.source_impedance(f).norm() as f32)
            .collect(),
        reference_db: finite(resp.reference_db),
        fit_error_db: finite(filter.err_db),
        fit_error_deg: finite(filter.err_deg),
        phase_reference: filter.phase,
        above_band_db: finite(filter.over_db),
        poles: filter.poles() as u32,
        damping_factor: resp.damping_factor(),
        peak_gain_db: finite(20.0 * filter.l1.log10()),
    })
}

#[cfg(test)]
#[path = "output_stage_tests.rs"]
mod tests;

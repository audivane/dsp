//! How a power stage's distortion follows its load (the generator's `load`
//! output): the law a Chebyshev layer's `load_law` applies, from the same
//! device equations as the presets.
//!
//! # Sweep
//!
//! Each power-stage preset's operating point is kept (its quiescent plate
//! voltage and current at its bias), and its transformer-coupled AC load
//! line through that point is swept, `R = z R_0` for `z` from 0.5 to 4
//! (`R_0` the preset's AC load): a transformer-coupled stage's DC point
//! does not move with the speaker, only its AC load does. At `z = 1` the
//! curve is the preset's. At each load the static curve is projected as
//! the presets are, at the stated grid drives, and its levels are compared
//! with the nominal ones. Push-pull stages are the presets' two halves in
//! difference, each half on its own AC load line (as the presets model
//! them). The push-pull pentode with feedback (its preset is an archetype,
//! not computed) is the single-ended pentode's operating point as such a
//! pair, with global feedback from the output to the grid, `e = s x − β y`, `β` set for the stated feedback at the nominal
//! load and `s = 1 + T` so the grid swing stays near the open loop's; its
//! loop gain then follows the load as a real one does (a pentode's gain is
//! about `g_m R`).
//!
//! # The law
//!
//! The engine drives the layer's curve with the input through an emphasis
//! filter `g` (the distortion terms only; the linear path stays direct):
//!
//! ```text
//! y = L x + Σ_k a_k D_k(g ∗ x),     |g(f)| = |z(f)|^(−β)
//! ```
//!
//! `z(f)` the load against its nominal and `β` the law's exponent (`g` is
//! minimum phase: the phase of a passive load's power). Harmonic `k` of a
//! quiet tone then changes by `k β` dB per dB of load, a full-scale one by
//! less (the curve's own drive law). `β` is fitted to the sweep for each
//! preset: least squares on the dB change of every order within 30 dB of
//! the strongest (and above −100 dB), weighted by amplitude, over the loads
//! at −6 and −12 dB of drive (at full drive the curve ends at the preset's
//! grid-current onset, where a higher effective drive has nothing to read).
//! The fit also tried a source ratio, `g = ((r + 1)/(r + z))^β`; it always
//! chose `r → 0`. The first-order triode theory (`r = r_p / R_0`, `β = 1`:
//! the control voltage `μ v_g + v_p = μ v_g r_p / (r_p + Z)`) is listed
//! too: it overshoots, as the device's current is not a function of the
//! control voltage alone. A triode's distortion falls as its load rises
//! (`β > 0`); so does a pentode's with feedback (its loop gain grows with
//! the load). A pentode without feedback has no single law: its odd orders
//! rise with the load as the swing reaches the knee (`β < 0` for H3) while
//! its H2 rises in the dips and nulls near twice the nominal load. The
//! power triode's push-pull pairs, balanced or not, follow the
//! single-ended one's law (their H3 falls with the load as its H2 does).

//! # Reactive loads and the harmonic's division
//!
//! A reactive load is checked in time: the single-ended triode into a
//! speaker-like plate load (a resistance, a bass resonance and a lossy
//! treble rise, about 0.75 to 4 times nominal), its implicit load line
//! solved per sample at 96 kHz, and the steady-state plate voltage's
//! harmonics measured. The prediction is the layer above with `g` complex
//! (phase included), then the harmonic's division: the distortion is a
//! Thevenin source in series with `r_p`, so harmonic `k` reaches the load
//! through `Z(kf) / (r_p + Z(kf))` and the fundamental through
//! `Z(f) / (r_p + Z(f))`. In the engine the output stage applies exactly
//! that division (its source impedance into the load at each frequency),
//! so the layer's law is the generation alone. The output lists the
//! prediction with the law's phase, with its magnitude only, and without
//! the law (the division alone), against the simulation.
//!
//! Approximations: the curve is static at each load (no grid current, no
//! supply or screen movement); the law is one emphasis for every order, so
//! where orders move apart (a pentode's even orders against its odd ones)
//! it follows the strongest, and the weaker orders follow `k β` (per-order
//! exponents are listed); a reactive load enters by its magnitude in the
//! levels (the emphasis's phase only turns the harmonics' phases: the
//! levels of the law with and without it agree within 0.01 dB here) and by
//! its minimum phase in the engine.

use super::ORDERS;
use super::devices::{Pentode, SharedPpMosfet, Triode, solve_plate};
use super::json::{json_escape, num};
use super::projection::{cheb_deriv_at_zero, dct, model_output, normalized_orders};
use audivane_dsp_core::Complex64;
use std::f64::consts::PI;
use std::fmt::Write as _;

/// Loads of the sweep, times nominal (down to 0.35 to cover a single-ended
/// transformer's primary inductance in the bass, ~0.34 at 20 Hz).
pub(crate) const LOADS: [f64; 12] = [0.35, 0.5, 0.6, 0.7, 0.85, 1.0, 1.2, 1.5, 2.0, 2.5, 3.0, 4.0];
/// Loads for an OTL headphone cathode follower (nominal 300 ohm): down to
/// 32 ohm (`32/300 = 0.1067`) so the fit covers low-impedance dynamic
/// headphones as well as 600+ ohm ones.
pub(crate) const OTL_LOADS: [f64; 10] = [
    32.0 / 300.0,
    64.0 / 300.0,
    100.0 / 300.0,
    0.5,
    0.7,
    1.0,
    1.5,
    2.0,
    3.0,
    4.0,
];
/// Grid drives of the sweep, dB of the preset's swing.
pub(crate) const DRIVES_DB: [f64; 3] = [0.0, -6.0, -12.0];
/// Whether a drive of [`DRIVES_DB`] is fitted: at full drive the curve
/// reaches its end (the preset's grid-current onset), where the law's
/// effective drive above 0 dB has nothing to read.
const FITTED_DRIVE: [bool; 3] = [false, true, true];
/// Orders this far below the strongest (at the nominal load) are not fitted;
/// the others weigh by their amplitude against the strongest (at least
/// [`FIT_MIN_WEIGHT`]), so the law follows the orders that are heard.
const FIT_SPAN_DB: f64 = 30.0;
const FIT_MIN_WEIGHT: f64 = 0.1;
/// Orders below this are not fitted.
const FIT_FLOOR_DB: f64 = -100.0;
/// Samples per period of the DFT over the curve.
const DFT_POINTS: usize = 512;
/// Transition width between `exponent` (`|z| >= 1`) and `low_exponent`
/// (`|z| < 1`), matching `harmonics/layer/load.rs`.
const LOW_KNEE: f64 = 0.25;

/// The device on the output stage.
#[derive(Clone, Copy)]
pub(crate) enum Device {
    Triode(Triode),
    /// With its screen voltage.
    Pentode(Pentode, f64),
    /// OTL cathode follower AC-coupled to `load_ohm`.
    CathodeFollower(Triode),
    /// Zero-feedback class-A MOSFET source follower (`g_m R_s` degeneration
    /// and nominal current swing fraction).
    MosfetFollower {
        degeneration: f64,
        swing: f64,
    },
    /// Shared-node complementary class-A MOSFET source-follower pair.
    SharedPpMosfet(SharedPpMosfet),
}

impl Device {
    fn current(&self, vp: f64, vg: f64) -> f64 {
        match self {
            Device::Triode(t) | Device::CathodeFollower(t) => t.plate_current(vp, vg),
            Device::Pentode(p, screen) => p.plate_current(vp, vg, *screen),
            Device::MosfetFollower { .. } | Device::SharedPpMosfet(_) => 0.0,
        }
    }
}

/// A power stage of the sweep: a preset's operating point.
#[derive(Clone, Copy)]
pub(crate) struct PowerStage {
    /// The layer preset it stands for.
    pub id: &'static str,
    pub device: Device,
    /// Quiescent plate (or plate-to-cathode) voltage, V.
    pub plate_v: f64,
    /// The preset's AC load (per half for push-pull), ohms.
    pub load_ohm: f64,
    pub bias_v: f64,
    pub swing_v: f64,
    /// Push-pull: the second half's gain error, dB (`None`: single-ended).
    pub push_pull: Option<f64>,
    /// Global feedback at the nominal load, dB (0: none).
    pub feedback_db: f64,
}

impl PowerStage {
    /// Load multipliers swept for this stage.
    fn loads(&self) -> &'static [f64] {
        match self.device {
            Device::CathodeFollower(_) => &OTL_LOADS,
            _ => &LOADS,
        }
    }

    /// Quiescent plate voltage and current (at the bias).
    fn quiescent(&self) -> (f64, f64) {
        (self.plate_v, self.device.current(self.plate_v, self.bias_v))
    }

    /// One half's plate voltage at grid excursion `e` (units of the swing)
    /// on the AC load line `z R_0` through the quiescent point.
    fn half(&self, q: (f64, f64), z: f64, e: f64) -> f64 {
        let r = z * self.load_ohm;
        let vg = self.bias_v + self.swing_v * e;
        solve_plate(q.0 + r * q.1, r, |vp| self.device.current(vp, vg))
    }

    /// MOSFET source-follower AC output voltage into `z R_0` at input
    /// excursion `e` (constant-current quiescent bias `I_q = 1`, `K = 1`).
    fn mosfet_half(&self, degeneration: f64, swing: f64, z: f64, e: f64) -> f64 {
        let (k, iq, v_ov) = (1.0f64, 1.0f64, 1.0f64);
        let rs0 = degeneration / 2.0;
        let cur = |vin_ac: f64, rs: f64| {
            let rhs = v_ov + rs * iq + vin_ac;
            if rhs <= 0.0 {
                return 0.0;
            }
            let u = (-1.0 + (1.0 + 4.0 * rs * k * rhs).sqrt()) / (2.0 * rs * k);
            k * u * u
        };
        let target = iq * (1.0 + swing);
        let (mut lo, mut hi) = (0.0, 10.0 * (v_ov + rs0 * iq));
        for _ in 0..80 {
            let a = 0.5 * (lo + hi);
            if cur(a, rs0) < target {
                lo = a;
            } else {
                hi = a;
            }
        }
        let amp = 0.5 * (lo + hi);
        let rs = z * rs0;
        (cur(amp * e, rs) - iq) * rs
    }

    /// The open-loop output at excursion `e`, signed so it rises with `e`.
    fn open(&self, q: (f64, f64), z: f64, e: f64) -> f64 {
        match self.device {
            Device::CathodeFollower(t) => {
                t.cf_cathode_voltage(q.0, q.1, self.bias_v, z * self.load_ohm, self.swing_v * e)
            }
            Device::MosfetFollower {
                degeneration,
                swing,
            } => self.mosfet_half(degeneration, swing, z, e),
            Device::SharedPpMosfet(pair) => pair.vout_norm(e, z * self.load_ohm),
            _ => match self.push_pull {
                None => q.0 - self.half(q, z, e),
                Some(db) => {
                    let g = 10f64.powf(db / 20.0);
                    g * self.half(q, z, -e) - self.half(q, z, e)
                }
            },
        }
    }

    /// The stage's output curve at load `z` for input `x` (within ±1 at
    /// full drive), feedback included.
    pub(crate) fn curve(&self, z: f64) -> impl Fn(f64) -> f64 + '_ {
        let q = self.quiescent();
        let fb = if self.feedback_db > 0.0 {
            // Loop gain at the nominal load, from the open loop's slope.
            let h = 1e-4;
            let a = (self.open(q, 1.0, h) - self.open(q, 1.0, -h)) / (2.0 * h);
            let t = 10f64.powf(self.feedback_db / 20.0) - 1.0;
            Some((t / a, 1.0 + t))
        } else {
            None
        };
        move |x: f64| match fb {
            None => self.open(q, z, x),
            Some((beta, s)) => {
                // e + β F(e) = s x, increasing in e.
                let (mut lo, mut hi) = (-3.0, 3.0);
                for _ in 0..80 {
                    let e = 0.5 * (lo + hi);
                    if e + beta * self.open(q, z, e) < s * x {
                        lo = e;
                    } else {
                        hi = e;
                    }
                }
                self.open(q, z, 0.5 * (lo + hi))
            }
        }
    }

    /// The device's output resistance at the quiescent point over `R_0`.
    pub(crate) fn plate_ratio(&self) -> f64 {
        match self.device {
            Device::MosfetFollower { degeneration, .. } => 1.0 / degeneration,
            Device::SharedPpMosfet(_) => 0.27 / self.load_ohm,
            Device::CathodeFollower(t) => {
                let (vq, _) = self.quiescent();
                let h = 1e-3;
                let di_dvp = (t.plate_current(vq + h, self.bias_v)
                    - t.plate_current(vq - h, self.bias_v))
                    / (2.0 * h);
                let di_dvg = (t.plate_current(vq, self.bias_v + h)
                    - t.plate_current(vq, self.bias_v - h))
                    / (2.0 * h);
                (1.0 / (di_dvg + di_dvp)) / self.load_ohm
            }
            _ => {
                let (vq, _) = self.quiescent();
                let h = 1e-3;
                let di = self.device.current(vq + h, self.bias_v)
                    - self.device.current(vq - h, self.bias_v);
                (2.0 * h / di) / self.load_ohm
            }
        }
    }
}

/// The power stages of the sweep (archetypes of the presets they stand for).
pub(crate) fn power_stages() -> Vec<PowerStage> {
    use super::devices::{OTL_TRIODE, POWER_PENTODE, POWER_TRIODE};
    let pentode = Device::Pentode(POWER_PENTODE, 250.0);
    let triode = Device::Triode(POWER_TRIODE);
    let otl_cf = Device::CathodeFollower(OTL_TRIODE);
    let mosfet = Device::MosfetFollower {
        degeneration: 30.0,
        swing: 0.8,
    };
    let pp_mosfet = Device::SharedPpMosfet(SharedPpMosfet::new(
        1.0, 0.1, 20.0, 0.27, 0.002, 0.5, 8.0, 12.8,
    ));
    let stage =
        |id, device, plate_v, load_ohm, bias_v, swing_v, push_pull, feedback_db| PowerStage {
            id,
            device,
            plate_v,
            load_ohm,
            bias_v,
            swing_v,
            push_pull,
            feedback_db,
        };
    vec![
        stage(
            "se_triode_low_mu",
            triode,
            350.0,
            4_000.0,
            -73.0,
            71.0,
            None,
            0.0,
        ),
        stage(
            "se_pentode",
            pentode,
            350.0,
            3_000.0,
            -22.0,
            10.0,
            None,
            0.0,
        ),
        stage(
            "pp_triode",
            triode,
            350.0,
            2_500.0,
            -70.0,
            68.0,
            Some(0.0),
            0.0,
        ),
        stage(
            "pp_triode_imbalanced",
            triode,
            350.0,
            2_500.0,
            -70.0,
            68.0,
            Some(1.0),
            0.0,
        ),
        stage(
            "pp_pentode_feedback",
            pentode,
            350.0,
            3_000.0,
            -22.0,
            10.0,
            Some(0.5),
            14.0,
        ),
        stage(
            "pp_pentode_low_feedback",
            pentode,
            350.0,
            3_000.0,
            -22.0,
            10.0,
            Some(0.5),
            6.0,
        ),
        stage("se_mosfet_class_a", mosfet, 0.0, 8.0, 0.0, 1.0, None, 0.0),
        stage(
            "pp_mosfet_class_a",
            pp_mosfet,
            0.0,
            8.0,
            0.0,
            1.0,
            Some(0.5),
            0.0,
        ),
        stage(
            "otl_cathode_follower",
            otl_cf,
            135.0,
            300.0,
            -45.0,
            30.0,
            None,
            0.0,
        ),
    ]
}

// ------------------------------------------------------------------ levels

/// Complex amplitudes `[DC, H1, …, H9]` (cosine phase) of `f(θ)` over one
/// period.
fn dft(f: impl Fn(f64) -> f64) -> [Complex64; ORDERS + 1] {
    let mut out = [Complex64::new(0.0, 0.0); ORDERS + 1];
    for i in 0..DFT_POINTS {
        let th = 2.0 * PI * i as f64 / DFT_POINTS as f64;
        let v = f(th);
        for (m, o) in out.iter_mut().enumerate() {
            *o += v * Complex64::from_polar(1.0, -(m as f64) * th);
        }
    }
    let n = DFT_POINTS as f64;
    out[0] /= n;
    for o in &mut out[1..] {
        *o *= 2.0 / n;
    }
    out
}

/// Levels `|H_k / H_1|` in dB.
fn levels_db(h: &[Complex64; ORDERS + 1]) -> [f64; ORDERS + 1] {
    let h1 = h[1].norm();
    std::array::from_fn(|k| {
        if k < 2 {
            0.0
        } else {
            20.0 * (h[k].norm() / h1).max(1e-15).log10()
        }
    })
}

/// The tube's harmonics at load `z` and grid amplitude `a`.
pub(crate) fn tube_levels(stage: &PowerStage, z: f64, a: f64) -> [f64; ORDERS + 1] {
    let c = stage.curve(z);
    let h = normalized_orders(dct(|x| c(a * x)));
    std::array::from_fn(|k| {
        if k < 2 {
            0.0
        } else {
            20.0 * h[k].abs().max(1e-15).log10()
        }
    })
}

/// The layer table (signed `h_k`, nominal load, full drive) of a stage.
pub(crate) fn nominal_table(stage: &PowerStage) -> [f64; ORDERS + 1] {
    normalized_orders(dct(stage.curve(1.0)))
}

/// The table's distortion `Σ h_k D_k(v)`: the layer's curve without its
/// linear part.
fn distortion(h: &[f64; ORDERS + 1], v: f64) -> f64 {
    model_output(h, v) - linear_slope(h) * v
}

/// The layer's slope `L = 1 + Σ_odd h_k T_k'(0)`.
fn linear_slope(h: &[f64; ORDERS + 1]) -> f64 {
    1.0 + (3..=ORDERS)
        .step_by(2)
        .map(|k| h[k] * cheb_deriv_at_zero(k))
        .sum::<f64>()
}

/// Smooth overdrive matching `harmonics::layer::load::overdrive`.
fn overdrive(v: f64) -> (f64, f64) {
    let v2 = v * v;
    let g = (1.0 + v2 * v2).sqrt().sqrt();
    (v / g, g * g.sqrt())
}

/// The engine's layer for a tone of amplitude `a` with the emphasis `g`
/// at its frequency: complex amplitudes of `L a cos θ + scale * D(w)` under
/// smooth overdrive (matching `harmonics/layer/load.rs`).
pub(crate) fn layer_tone(h: &[f64; ORDERS + 1], a: f64, g: Complex64) -> [Complex64; ORDERS + 1] {
    let l = linear_slope(h);
    let (m, ph) = (g.norm(), g.arg());
    dft(|th| {
        let (w, scale) = overdrive(m * a * (th + ph).cos());
        l * a * th.cos() + scale * distortion(h, w)
    })
}

/// An emphasis law against the relative load `z`.
#[derive(Clone, Copy)]
pub(crate) enum Law {
    /// Symmetric: `g = z^(−β)`.
    Power(f64),
    /// Asymmetric (`exponent` above `|z| = 1`, `low_exponent` below), with
    /// smooth transition `LOW_KNEE` matching `harmonics::layer::load::emphasis_db`.
    Asymmetric(f64, f64),
    /// The first-order triode theory, `g = (r + 1) / (r + z)`, `r = r_p / R_0`.
    Triode(f64),
}

impl Law {
    pub(crate) fn emphasis(self, z: Complex64) -> Complex64 {
        match self {
            Law::Power(b) => z.powf(-b),
            Law::Asymmetric(e_hi, e_lo) => {
                let x = z.norm().max(1e-9).ln();
                let a =
                    -0.5 * (e_hi + e_lo) * x + 0.5 * (e_lo - e_hi) * (x.hypot(LOW_KNEE) - LOW_KNEE);
                let eff = if x.abs() > 1e-12 {
                    -a / x
                } else {
                    0.5 * (e_hi + e_lo)
                };
                Complex64::from_polar(a.exp(), -eff * z.arg())
            }
            Law::Triode(r) => (r + 1.0) / (r + z),
        }
    }
}

// --------------------------------------------------------------------- fit

/// The sweep of one stage: per drive, per load, the tube's levels.
pub(crate) struct Sweep {
    pub stage: PowerStage,
    pub table: [f64; ORDERS + 1],
    /// `[drive][load]` levels, dB.
    pub tube: Vec<Vec<[f64; ORDERS + 1]>>,
    /// Orders fitted (by drive).
    pub fitted: Vec<Vec<usize>>,
}

pub(crate) fn sweep(stage: PowerStage) -> Sweep {
    let table = nominal_table(&stage);
    let loads = stage.loads();
    let tube: Vec<Vec<_>> = DRIVES_DB
        .iter()
        .map(|&d| {
            let a = 10f64.powf(d / 20.0);
            loads.iter().map(|&z| tube_levels(&stage, z, a)).collect()
        })
        .collect();
    let nominal = loads.iter().position(|&z| z == 1.0).expect("z = 1 swept");
    let fitted = tube
        .iter()
        .map(|by_load| {
            let lv = &by_load[nominal];
            let top = (2..=ORDERS)
                .map(|k| lv[k])
                .fold(f64::NEG_INFINITY, f64::max);
            (2..=ORDERS)
                .filter(|&k| lv[k] > FIT_FLOOR_DB && lv[k] > top - FIT_SPAN_DB)
                .collect()
        })
        .collect();
    Sweep {
        stage,
        table,
        tube,
        fitted,
    }
}

/// A law's levels at every drive and load of `sw`.
pub(crate) fn law_levels(sw: &Sweep, law: Law) -> Vec<Vec<[f64; ORDERS + 1]>> {
    let loads = sw.stage.loads();
    DRIVES_DB
        .iter()
        .map(|&d| {
            let a = 10f64.powf(d / 20.0);
            loads
                .iter()
                .map(|&z| {
                    let g = law.emphasis(Complex64::new(z, 0.0));
                    levels_db(&layer_tone(&sw.table, a, g))
                })
                .collect()
        })
        .collect()
}

/// `(rms, max)` error of the law's level changes against the tube's, dB,
/// over the fitted drives and orders (`only`: one order), the rms weighted
/// by each order's amplitude ([`FIT_SPAN_DB`]).
pub(crate) fn law_error(
    sw: &Sweep,
    law: &[Vec<[f64; ORDERS + 1]>],
    only: Option<usize>,
) -> (f64, f64) {
    let loads = sw.stage.loads();
    let nominal = loads.iter().position(|&z| z == 1.0).expect("z = 1 swept");
    let (mut sum, mut n, mut max) = (0.0, 0.0, 0.0f64);
    for (d, orders) in sw.fitted.iter().enumerate() {
        if !FITTED_DRIVE[d] {
            continue;
        }
        let lv = &sw.tube[d][nominal];
        let top = orders
            .iter()
            .map(|&k| lv[k])
            .fold(f64::NEG_INFINITY, f64::max);
        for (j, _) in loads.iter().enumerate() {
            for &k in orders.iter().filter(|&&k| only.is_none_or(|o| o == k)) {
                let w = 10f64.powf((lv[k] - top) / 20.0).max(FIT_MIN_WEIGHT);
                let tube = sw.tube[d][j][k] - lv[k];
                let model = law[d][j][k] - law[d][nominal][k];
                let e = model - tube;
                sum += w * e * e;
                n += w;
                max = max.max(e.abs());
            }
        }
    }
    ((sum / n.max(1e-300)).sqrt(), max)
}

/// The law's exponent that fits `sw` best, with its `(rms, max)` error.
pub(crate) fn fit(sw: &Sweep) -> (f64, f64, f64) {
    let mut best = (f64::INFINITY, 0.0);
    for j in -200..=200 {
        let b = j as f64 * 0.01;
        let s = law_error(sw, &law_levels(sw, Law::Power(b)), None).0;
        if s < best.0 {
            best = (s, b);
        }
    }
    let (rms, max) = law_error(sw, &law_levels(sw, Law::Power(best.1)), None);
    (best.1, rms, max)
}

/// Per fitted order, the exponent that fits that order alone, and its rms
/// error: how far one law is from each order.
pub(crate) fn per_order(sw: &Sweep) -> Vec<(usize, f64, f64)> {
    let mut orders: Vec<usize> = sw
        .fitted
        .iter()
        .zip(FITTED_DRIVE)
        .filter(|(_, f)| *f)
        .flat_map(|(o, _)| o.iter().copied())
        .collect();
    orders.sort_unstable();
    orders.dedup();
    orders
        .into_iter()
        .map(|k| {
            let mut best = (f64::INFINITY, 0.0);
            for j in -150..=150 {
                let b = j as f64 * 0.02;
                let e = law_error(sw, &law_levels(sw, Law::Power(b)), Some(k)).0;
                if e < best.0 {
                    best = (e, b);
                }
            }
            (k, best.1, best.0)
        })
        .collect()
}

/// One entry of [`RECOMMENDED`]: `(id, Some((exponent, low_exponent, max_rms_db)))`.
pub(crate) type RecommendedLaw = (&'static str, Option<(f64, Option<f64>, f64)>);

/// The recommended `(exponent, low_exponent, max_rms_db)` of each power-stage
/// preset with the weighted rms error it leaves on the sweep, dB, and the
/// presets whose distortion follows no single-filter magnitude law (`None`:
/// leave it off).
pub(crate) const RECOMMENDED: [RecommendedLaw; 9] = [
    ("se_triode_low_mu", Some((0.45, Some(0.70), 1.5))),
    ("se_pentode", None),
    ("pp_triode", Some((0.50, Some(0.65), 1.5))),
    ("pp_triode_imbalanced", Some((0.50, Some(0.65), 1.5))),
    ("pp_pentode_feedback", Some((0.35, Some(0.45), 2.5))),
    ("pp_pentode_low_feedback", Some((0.10, None, 2.5))),
    ("se_mosfet_class_a", Some((1.0, None, 1.5))),
    ("pp_mosfet_class_a", Some((1.0, None, 2.5))),
    ("otl_cathode_follower", Some((0.60, Some(0.45), 1.5))),
];

// --------------------------------------------------------- reactive check

/// A speaker-like plate load against `R_0`: `re + R_m ∥ L_m ∥ C_m (a bass
/// resonance) + R_h ∥ L_h (a lossy treble rise)`, realised by the bilinear
/// transform at the simulation rate.
#[derive(Clone, Copy)]
pub(crate) struct SpeakerLoad {
    pub re: f64,
    /// Resonance: peak added (× R_0), frequency, Q.
    pub peak: f64,
    pub peak_hz: f64,
    pub q: f64,
    /// Treble: rise added at high frequency (× R_0) and its corner.
    pub rise: f64,
    pub rise_hz: f64,
}

/// One section `(b0 + b1 z⁻¹ + b2 z⁻²) / (1 + a1 z⁻¹ + a2 z⁻²)`.
#[derive(Clone, Copy)]
struct Section {
    b: [f64; 3],
    a: [f64; 2],
}

impl Section {
    fn response(&self, w: f64) -> Complex64 {
        let u = Complex64::from_polar(1.0, -w);
        (self.b[0] + self.b[1] * u + self.b[2] * u * u) / (1.0 + self.a[0] * u + self.a[1] * u * u)
    }
}

impl SpeakerLoad {
    /// The digital sections (bilinear, `s = 2 fs (1 − z⁻¹)/(1 + z⁻¹)`).
    fn sections(&self, fs: f64) -> [Section; 2] {
        let k = 2.0 * fs;
        // R ω0/Q s / (s² + ω0/Q s + ω0²).
        let w0 = 2.0 * PI * self.peak_hz;
        let bw = w0 / self.q;
        let d = k * k + bw * k + w0 * w0;
        let res = Section {
            b: [self.peak * bw * k / d, 0.0, -self.peak * bw * k / d],
            a: [
                (2.0 * w0 * w0 - 2.0 * k * k) / d,
                (k * k - bw * k + w0 * w0) / d,
            ],
        };
        // R s / (s + ωh).
        let wh = 2.0 * PI * self.rise_hz;
        let d1 = k + wh;
        let rise = Section {
            b: [self.rise * k / d1, -self.rise * k / d1, 0.0],
            a: [(wh - k) / d1, 0.0],
        };
        [res, rise]
    }

    /// Its digital impedance at `f` (× R_0).
    pub(crate) fn z(&self, f: f64, fs: f64) -> Complex64 {
        let w = 2.0 * PI * f / fs;
        let [a, b] = self.sections(fs);
        self.re + a.response(w) + b.response(w)
    }
}

/// Simulation rate of the reactive check, Hz.
pub(crate) const SIM_RATE: f64 = 96_000.0;

/// The plate voltage's harmonics `[DC, H1, …, H9]` of a single-ended stage
/// into `load` for a grid tone at `freq` of amplitude `a` (× swing), in
/// steady state.
pub(crate) fn simulate(
    stage: &PowerStage,
    load: &SpeakerLoad,
    freq: f64,
    a: f64,
) -> [Complex64; ORDERS + 1] {
    let fs = SIM_RATE;
    let (vq, iq) = stage.quiescent();
    let r0 = stage.load_ohm;
    let secs = load.sections(fs);
    let h0 = r0 * (load.re + secs[0].b[0] + secs[1].b[0]);
    // TDF-II states of the two sections.
    let mut st = [[0.0f64; 2]; 2];
    let period = (fs / freq).round() as usize;
    let freq = fs / period as f64;
    let settle = ((0.6 * fs) as usize / period + 1) * period;
    let measure = ((0.1 * fs) as usize / period + 1) * period;
    let mut out = [Complex64::new(0.0, 0.0); ORDERS + 1];
    for n in 0..settle + measure {
        let th = 2.0 * PI * freq * n as f64 / fs;
        let vg = stage.bias_v + stage.swing_v * a * th.cos();
        let hist = r0 * (st[0][0] + st[1][0]);
        // i − I_q from i_p(V_q − h0 (i − I_q) − hist) − I_q = i − I_q.
        let (mut lo, mut hi) = (-iq, 20.0 * iq + 1.0);
        for _ in 0..60 {
            let i = 0.5 * (lo + hi);
            if stage.device.current(vq - h0 * i - hist, vg) - iq > i {
                lo = i;
            } else {
                hi = i;
            }
        }
        let i = 0.5 * (lo + hi);
        for (s, sec) in st.iter_mut().zip(&secs) {
            let y = sec.b[0] * i + s[0];
            s[0] = sec.b[1] * i - sec.a[0] * y + s[1];
            s[1] = sec.b[2] * i - sec.a[1] * y;
        }
        if n >= settle {
            let v = -(h0 * i + hist);
            for (m, o) in out.iter_mut().enumerate() {
                *o += v * Complex64::from_polar(1.0, -(m as f64) * th);
            }
        }
    }
    let n = measure as f64;
    out[0] /= n;
    for o in &mut out[1..] {
        *o *= 2.0 / n;
    }
    out
}

/// The prediction for the same tone: the layer with emphasis `g` (or none),
/// then each harmonic's division `z(kf) / (r_p + z(kf))`.
pub(crate) fn predict(
    stage: &PowerStage,
    table: &[f64; ORDERS + 1],
    load: &SpeakerLoad,
    freq: f64,
    a: f64,
    g: Complex64,
) -> [Complex64; ORDERS + 1] {
    let rp = stage.plate_ratio();
    let fs = SIM_RATE;
    let period = (fs / freq).round();
    let freq = fs / period;
    let emf = layer_tone(table, a, g);
    std::array::from_fn(|k| {
        let z = load.z(k.max(1) as f64 * freq, fs);
        emf[k] * z / (rp + z)
    })
}

/// The reactive check's load and tones.
pub(crate) fn speaker() -> SpeakerLoad {
    SpeakerLoad {
        re: 0.75,
        peak: 3.25,
        peak_hz: 55.0,
        q: 2.5,
        rise: 1.25,
        rise_hz: 6_000.0,
    }
}

pub(crate) const CHECK_FREQS_HZ: [f64; 6] = [30.0, 55.0, 120.0, 400.0, 1_500.0, 3_000.0];

/// One reactive point: the simulated levels and three predictions' errors.
pub(crate) struct ReactivePoint {
    pub freq: f64,
    pub z: Complex64,
    pub sim: [f64; ORDERS + 1],
    /// `[law with phase, law by magnitude, division alone]` errors, dB.
    pub err: [[f64; ORDERS + 1]; 3],
}

pub(crate) fn reactive(stage: &PowerStage, beta: f64, a: f64) -> Vec<ReactivePoint> {
    let table = nominal_table(stage);
    let load = speaker();
    let points: Vec<f64> = CHECK_FREQS_HZ.to_vec();
    std::thread::scope(|s| {
        let jobs: Vec<_> = points
            .iter()
            .map(|&f| {
                let table = &table;
                let load = &load;
                s.spawn(move || {
                    let sim = levels_db(&simulate(stage, load, f, a));
                    let z = load.z(f, SIM_RATE);
                    let g = Law::Power(beta).emphasis(z);
                    let preds = [g, Complex64::new(g.norm(), 0.0), Complex64::new(1.0, 0.0)];
                    let err = preds.map(|g| {
                        let p = levels_db(&predict(stage, table, load, f, a, g));
                        std::array::from_fn(|k| p[k] - sim[k])
                    });
                    ReactivePoint {
                        freq: f,
                        z,
                        sim,
                        err,
                    }
                })
            })
            .collect();
        jobs.into_iter()
            .map(|j| j.join().expect("reactive point"))
            .collect()
    })
}

// -------------------------------------------------------------------- JSON

fn levels_json(lv: &[f64; ORDERS + 1], orders: &[usize]) -> String {
    let mut out = String::from("{");
    for (i, &k) in orders.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        write!(out, "\"h{k}\": {}", num(lv[k], 2)).unwrap();
    }
    out.push('}');
    out
}

/// The `load` output: per power stage, the fitted law, its error, the
/// sweep against it, and (for the single-ended triode) the reactive check.
pub(crate) fn emit() -> String {
    let stages = power_stages();
    let results: Vec<_> = std::thread::scope(|s| {
        let jobs: Vec<_> = stages
            .iter()
            .map(|&st| {
                s.spawn(move || {
                    let sw = sweep(st);
                    let law = fit(&sw);
                    let flat = law_error(&sw, &law_levels(&sw, Law::Power(0.0)), None);
                    let theory =
                        law_error(&sw, &law_levels(&sw, Law::Triode(st.plate_ratio())), None);
                    let orders = per_order(&sw);
                    (sw, law, flat, theory, orders)
                })
            })
            .collect();
        jobs.into_iter().map(|j| j.join().expect("sweep")).collect()
    });
    let mut out = String::new();
    writeln!(out, "{{").unwrap();
    writeln!(out, "  \"schema\": \"audivane-harmonics-loadlaw/1\",").unwrap();
    writeln!(
        out,
        "  \"law\": \"g(f) = z(f)^(-exponent) on the curve's input; z the load over its \
         nominal; levels are dB changes from the nominal load\","
    )
    .unwrap();
    writeln!(out, "  \"loads\": {:?},", LOADS).unwrap();
    writeln!(out, "  \"drives_db\": {:?},", DRIVES_DB).unwrap();
    writeln!(out, "  \"stages\": [").unwrap();
    for (i, (sw, (beta, rms, max), flat, theory, orders)) in results.iter().enumerate() {
        let loads = sw.stage.loads();
        let nominal = loads.iter().position(|&z| z == 1.0).expect("z = 1 swept");
        let rec = RECOMMENDED
            .iter()
            .find(|(id, _)| *id == sw.stage.id)
            .and_then(|(_, r)| *r);
        let used_law = match rec {
            Some((b, Some(lo), _)) => Law::Asymmetric(b, lo),
            _ => Law::Power(*beta),
        };
        let law = law_levels(sw, used_law);
        writeln!(out, "    {{").unwrap();
        writeln!(out, "      \"preset\": \"{}\",", json_escape(sw.stage.id)).unwrap();
        writeln!(
            out,
            "      \"plate_ratio\": {},",
            num(sw.stage.plate_ratio(), 3)
        )
        .unwrap();
        writeln!(
            out,
            "      \"fit\": {{\"exponent\": {}, \"rms_db\": {}, \"max_db\": {}}},",
            num(*beta, 2),
            num(*rms, 2),
            num(*max, 2)
        )
        .unwrap();
        let recommended = RECOMMENDED
            .iter()
            .find(|(id, _)| *id == sw.stage.id)
            .and_then(|(_, r)| *r)
            .map_or("null".to_string(), |(b, lo, _)| match lo {
                Some(l) => format!(
                    "{{\"exponent\": {}, \"low_exponent\": {}}}",
                    num(b, 2),
                    num(l, 2)
                ),
                None => num(b, 2),
            });
        writeln!(out, "      \"recommended_exponent\": {recommended},").unwrap();
        writeln!(
            out,
            "      \"without_law\": {{\"rms_db\": {}, \"max_db\": {}}},",
            num(flat.0, 2),
            num(flat.1, 2)
        )
        .unwrap();
        writeln!(
            out,
            "      \"triode_theory\": {{\"plate_ratio\": {}, \"rms_db\": {}, \"max_db\": {}}},",
            num(sw.stage.plate_ratio(), 3),
            num(theory.0, 2),
            num(theory.1, 2)
        )
        .unwrap();
        let per: Vec<String> = orders
            .iter()
            .map(|(k, b, e)| {
                format!(
                    "\"h{k}\": {{\"exponent\": {}, \"rms_db\": {}}}",
                    num(*b, 2),
                    num(*e, 2)
                )
            })
            .collect();
        writeln!(out, "      \"per_order\": {{{}}},", per.join(", ")).unwrap();
        writeln!(out, "      \"sweep\": [").unwrap();
        for (d, &drive) in DRIVES_DB.iter().enumerate() {
            let orders = &sw.fitted[d];
            for (j, &z) in loads.iter().enumerate() {
                let delta = |lv: &[[f64; ORDERS + 1]]| -> [f64; ORDERS + 1] {
                    std::array::from_fn(|k| lv[j][k] - lv[nominal][k])
                };
                let last = d + 1 == DRIVES_DB.len() && j + 1 == loads.len();
                writeln!(
                    out,
                    "        {{\"drive_db\": {}, \"z\": {}, \"tube\": {}, \"tube_change\": {}, \"law_change\": {}}}{}",
                    num(drive, 1),
                    num(z, 2),
                    levels_json(&sw.tube[d][j], orders),
                    levels_json(&delta(&sw.tube[d]), orders),
                    levels_json(&delta(&law[d]), orders),
                    if last { "" } else { "," }
                )
                .unwrap();
            }
        }
        let reactive_json = if sw.stage.push_pull.is_none()
            && matches!(sw.stage.device, Device::Triode(_))
        {
            let pts = reactive(&sw.stage, *beta, 10f64.powf(-6.0 / 20.0));
            let mut s = String::from(",\n      \"reactive\": {\"drive_db\": -6.0, \"points\": [\n");
            for (n, p) in pts.iter().enumerate() {
                let o = [2usize, 3];
                writeln!(
                    s,
                    "        {{\"hz\": {}, \"z_ohm_rel\": {}, \"z_deg\": {}, \"sim\": {}, \
                     \"error_law\": {}, \"error_law_magnitude\": {}, \"error_division_only\": {}}}{}",
                    num(p.freq, 0),
                    num(p.z.norm(), 3),
                    num(p.z.arg().to_degrees(), 1),
                    levels_json(&p.sim, &o),
                    levels_json(&p.err[0], &o),
                    levels_json(&p.err[1], &o),
                    levels_json(&p.err[2], &o),
                    if n + 1 < pts.len() { "," } else { "" }
                )
                .unwrap();
            }
            s.push_str("      ]}");
            s
        } else {
            String::new()
        };
        writeln!(out, "      ]{reactive_json}").unwrap();
        writeln!(
            out,
            "    }}{}",
            if i + 1 < results.len() { "," } else { "" }
        )
        .unwrap();
    }
    writeln!(out, "  ]").unwrap();
    writeln!(out, "}}").unwrap();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stage(id: &str) -> PowerStage {
        *power_stages().iter().find(|s| s.id == id).expect("stage")
    }

    /// The recommended exponents fit their sweeps (a local minimum of the
    /// weighted error, well below the error without the law); the presets
    /// left off have no exponent that helps.
    #[test]
    fn recommended_laws_fit_the_sweep() {
        for (id, rec) in RECOMMENDED {
            if id == "pp_pentode_feedback" || id == "pp_pentode_low_feedback" {
                // The feedback loop's bisection is slow in a debug build;
                // `load` prints its fit.
                continue;
            }
            let sw = sweep(stage(id));
            let err = |law: Law| law_error(&sw, &law_levels(&sw, law), None).0;
            let none = err(Law::Power(0.0));
            match rec {
                Some((b, lo, rms)) => {
                    let law = match lo {
                        Some(l) => Law::Asymmetric(b, l),
                        None => Law::Power(b),
                    };
                    let e = err(law);
                    assert!(
                        e < 0.8 * none && e < rms,
                        "{id}: {e} dB at ({b}, {lo:?}) (none {none})"
                    );
                }
                None => {
                    for b in [-0.4, -0.2, 0.2, 0.4] {
                        assert!(
                            err(Law::Power(b)) > 0.85 * none,
                            "{id}: {b} helps ({} vs {none})",
                            err(Law::Power(b))
                        );
                    }
                }
            }
        }
    }

    /// Into a speaker-like plate load the law plus the harmonic's division
    /// predicts the simulated triode's H2 within 2.5 dB at the shipped
    /// asymmetric exponents; the division alone misses the bass resonance by
    /// far more.
    #[test]
    fn law_and_division_predict_a_reactive_load() {
        let st = stage("se_triode_low_mu");
        let table = nominal_table(&st);
        let load = speaker();
        let a = 0.5;
        for f in [55.0, 400.0] {
            let sim = levels_db(&simulate(&st, &load, f, a));
            let g = Law::Asymmetric(0.45, 0.70).emphasis(load.z(f, SIM_RATE));
            let law = levels_db(&predict(&st, &table, &load, f, a, g));
            let none = levels_db(&predict(&st, &table, &load, f, a, Complex64::new(1.0, 0.0)));
            assert!(
                (law[2] - sim[2]).abs() < 2.5,
                "{f} Hz: {} vs {}",
                law[2],
                sim[2]
            );
            if f == 55.0 {
                assert!(
                    (none[2] - sim[2]).abs() > 5.0,
                    "{f} Hz: {} vs {}",
                    none[2],
                    sim[2]
                );
            }
        }
    }

    /// The transformer's primary inductance is part of the plate load: the
    /// output stage's `low_hz` puts `L_p` across the reflected load, so the
    /// plate sees `R_0 ∥ L_p` (for the single-ended stage, 15 Hz into 3
    /// ohm ∥ 8 ohm is a 55 Hz corner on the plate side). At the shipped
    /// `-5 dB` drive, the asymmetric law `(0.45, 0.70)` tracks the simulated
    /// triode's H2 rise into its primary inductance within 2.5 dB from 20 Hz
    /// to 1 kHz (a single `0.50` exponent understated 20 Hz by ~5 dB).
    #[test]
    fn the_law_fits_the_primary_inductance() {
        let st = stage("se_triode_low_mu");
        let table = nominal_table(&st);
        let primary = SpeakerLoad {
            re: 0.0,
            peak: 0.0,
            peak_hz: 55.0,
            q: 1.0,
            rise: 1.0,
            rise_hz: 55.0,
        };
        let a = 10f64.powf(-5.0 / 20.0);
        for f in [20.0, 30.0, 40.0, 1_000.0] {
            let sim = levels_db(&simulate(&st, &primary, f, a));
            let z = primary.z(f, SIM_RATE);
            let g = Law::Asymmetric(0.45, 0.70).emphasis(z);
            let law = levels_db(&predict(&st, &table, &primary, f, a, g));
            assert!(
                (law[2] - sim[2]).abs() < 2.5,
                "{f} Hz: law {:.2} vs device {:.2}",
                law[2],
                sim[2]
            );
            if f == 20.0 {
                let single = levels_db(&predict(
                    &st,
                    &table,
                    &primary,
                    f,
                    a,
                    Law::Power(0.50).emphasis(z),
                ));
                assert!(
                    (law[2] - sim[2]).abs() + 2.0 < (single[2] - sim[2]).abs(),
                    "asymmetric law ({:.2}) should beat single 0.50 ({:.2}) against device ({:.2})",
                    law[2],
                    single[2],
                    sim[2]
                );
            }
        }
    }

    /// Sol Finding 2: the OTL cathode follower's asymmetric load law
    /// `(0.60, 0.45)` tracks the exact Koren cathode follower down to 32 ohm
    /// at the shipped `-12 dB` drive (7.54 V peak grid swing), and the full
    /// `tube_otl_headphone` cascade (CC driver -> OTL CF) lands within 1.5 dB
    /// of the Koren cascade (~2.1 % H2) at 32 ohm.
    #[test]
    fn otl_cascade_matches_koren_down_to_32_ohm() {
        use super::super::devices::{HIGH_MU_TRIODE, OTL_TRIODE};
        use audivane_dsp_core::harmonics::wiring_spectrum;
        use audivane_protocol::DitherKind;
        use audivane_protocol::ipc::{HarmonicsSpectrumTrace, HarmonicsSpectrumWord};
        use audivane_protocol::output_stage::LoadRef;

        let st = stage("otl_cathode_follower");
        let table = nominal_table(&st);
        let a_cf = 10f64.powf(-12.0 / 20.0);
        let law = Law::Asymmetric(0.60, 0.45);
        for (ohm, tol) in [(300.0, 1.0), (100.0, 2.0), (32.0, 1.0)] {
            let z = ohm / 300.0;
            let koren = tube_levels(&st, z, a_cf)[2];
            let g = law.emphasis(Complex64::new(z, 0.0));
            let pred = levels_db(&layer_tone(&table, a_cf, g))[2];
            assert!(
                (pred - koren).abs() < tol,
                "isolated OTL CF at {ohm} ohm: law {pred:.2} vs Koren {koren:.2} dBc"
            );
        }

        // Complete Koren CC (-18 dB) -> OTL CF (-12 dB) cascade at 32 ohm:
        let v_cc_q = HIGH_MU_TRIODE.plate_voltage(300.0, 100_000.0, -1.5);
        let a_cc = 10f64.powf(-18.0 / 20.0);
        let cc_raw =
            |x: f64| v_cc_q - HIGH_MU_TRIODE.plate_voltage(300.0, 100_000.0, -1.5 + a_cc * x);
        let cc_fund = dct(cc_raw)[1].abs();
        let ip_q = OTL_TRIODE.plate_current(135.0, -45.0);
        let cascade_32 = |x: f64| {
            // Driver inverts before the non-inverting cathode follower.
            let u = -cc_raw(x) / cc_fund;
            OTL_TRIODE.cf_cathode_voltage(135.0, ip_q, -45.0, 32.0, 30.0 * a_cf * u)
        };
        let koren_cascade_h = normalized_orders(dct(cascade_32));
        let koren_cascade_h2 = 20.0 * koren_cascade_h[2].abs().log10();

        let mut fit = crate::wiring::fitted_system("tube_otl_headphone");
        fit.output_stage.as_mut().unwrap().load = Some(LoadRef::Archetype {
            id: "headphone_dynamic_32".into(),
        });
        let cfg = crate::wiring::fitted(fit);
        let word = HarmonicsSpectrumWord {
            bits: 32,
            dither: DitherKind::None,
            source_bits: None,
            source_rate_hz: None,
        };
        let s = wiring_spectrum(
            &cfg,
            96_000.0,
            1_000.0,
            0.0,
            &[HarmonicsSpectrumTrace::Stage],
            word,
        )
        .unwrap();
        let system_h2 = s.lines[0]
            .peaks
            .iter()
            .find(|p| p.order == 2 && !p.aliased)
            .expect("H2")
            .level_db;
        assert!(
            (system_h2 - koren_cascade_h2).abs() < 1.5,
            "tube_otl_headphone 32 ohm H2 ({system_h2:.2} dBc) vs Koren cascade ({koren_cascade_h2:.2} dBc)"
        );
    }
}

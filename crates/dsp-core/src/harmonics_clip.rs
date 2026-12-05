//! A Chebyshev layer driven past its edge, or crossing over: the stage's
//! device curve beyond full scale ([`audivane_protocol::HarmonicsClip`]),
//! crossover distortion ([`audivane_protocol::HarmonicsCrossover`]),
//! blocking and recovery, oversampled where the rate calls for it.
//!
//! # Curve
//!
//! At drive `d` the stage sees `u = d x`. Inside full scale (`|u| <= 1`) the
//! curve is the layer's polynomial, `F(u) = u + Σ a_k (T_k(u) − T_k(0))`
//! (the levels with their signs, before the amount), exactly the curve the
//! bank reads at drive 0. Past the edge it is the device's: on each side,
//! for `u = ±(1 + t)`,
//!
//! ```text
//! v = t0 + r τ + (1 − r) w S(τ / w; 2)    grid current past t0 (τ = t − t0)
//! F = F(±1) ± s h S(v / h; p)              the output nears its limit
//! S(z; p) = z / (1 + z^p)^(1/p)
//! ```
//!
//! with `s` the polynomial's slope at the edge (held at 0 or above), so the
//! value and the slope are continuous there. `S` has unit slope at 0 and
//! tends to 1: the output rises at most `s h` past its edge value, with a
//! knee as hard as `p`. A triode's grid conducts on the half-wave that
//! drives it positive: the grid's resistance against the driver's source
//! impedance divides what reaches it (`r`, after an onset of width `w`, the
//! grid diode's; from `t0` past the edge, the bias's distance from 0 V over
//! the swing), and the plate then runs out of swing (`h`, `p`); on the
//! other half it cuts off (`h` the distance to cutoff, `p` the shape of the
//! 3/2 law's approach). A solid-state amp clips at its rails (small `h`,
//! hard `p`), a class D amp at its modulator's limit (harder still). The
//! presets' sides are fitted to the same device equations their levels come
//! from (`examples/harmonics_presetgen.rs`). The output is
//!
//! ```text
//! y = (1 − a) x + a F(d x) / N(d),    N(d) = h1(d) for d <= 1, d above
//! ```
//!
//! (`a` the amount, `h1(d)` the polynomial's fundamental for a sine of
//! amplitude `d`, as the bank renormalises it): at drive 0 and below it is
//! the bank's layer, and above it the small-signal gain holds while the
//! peak output stays at the device's limit, `F_max / d` of full scale: the
//! stage is the amp before its volume, which brings the level back up.
//!
//! # Crossover
//!
//! A push-pull pair biased in class AB or B adds the error `X(u)` of its
//! transfer at its bias against the same pair biased just in class A, whose
//! distortion the levels already carry (so class A adds nothing). For the
//! power laws (`i ∝ (β ± u)₊^n`, `n` 3/2 for tubes, 2 for MOSFETs, `β` the
//! overlap where both conduct) `X = S_β(u)/S_β(1) − S_1(u)/S_1(1)` with
//! `S_β(u) = (β + u)₊^n − (β − u)₊^n`; for bipolar emitter followers with
//! emitter resistors, Oliver's exponential model (each half
//! `v − v_o = ln(j/q) + ρ (j − q)` in thermal voltages, `j` its current over
//! the full-scale current, `q` the idle, `ρ` the emitter resistor's drop at
//! full-scale current, the load 36 emitter resistors), minus its straight
//! line through full scale. Global feedback divides the error by
//! `1 + T(f)`, `T(f) = T0 / (1 + j f / f_l)`: a first-order shelf from
//! `1 / (1 + T0)` to 1 above `(1 + T0) f_l`, so the residue rises 6 dB/oct
//! as the loop gain falls (Black's distortion reduction). `X` lives inside
//! full scale (it is 0 at ±1) and is read at the clamped `u`. Inside its
//! edge (drive 0 dB or below) the layer's curve stays in the stage's bank,
//! its tilt with it, and this core adds the crossover error alone (aligned
//! as below); past the edge it carries the whole curve, the crossover error
//! in it, and its tilt (below, "Tilt").
//!
//! # Blocking and recovery
//!
//! **Blocking:** while the grid conducts, what the divider drops,
//! `t − v(t)`, charges the coupling capacitor through the driver's source
//! impedance (`dc/dt = (t − v)/τ_c`), shifting the operating point toward
//! cutoff; the grid leak discharges it (`dc/dt = −c/τ_g`). With the
//! layer's [`BlockingCurves`] the stage then runs on the device's own
//! curve around the shifted operating point, moved along its DC load line
//! (`F(u) + Δ(c, u)`, the tables between the stored shifts), and that
//! curve's centre follows the output transformer's current: the output's
//! mean `m` moves it back toward conduction by `k m` (`k = R_L / (R_L +
//! r_p)`, at most the shift itself), `m` settling where the load's own
//! mean is zero over the primary's time constant. Without tables the shift reads the curve at
//! rest (`u → u − c`) less its rest output `F(−c)`. Either way the shifted
//! rest point's DC is removed (the next coupling does not pass it), so what
//! remains is the gain and symmetry the shift costs until it recovers. A
//! balanced push-pull pair, both halves conducting, charges one capacitor
//! per half (`c` on the positive half, `c₂` on the negative): its output
//! `½(F(v − c) − F(−v − c₂))` stays odd while the halves match. **Recovery:** a feedback amp's loop
//! integrator winds up by the input its clipped output does not deliver
//! (`t − v_out`) and unwinds with `τ_r`, its windup `w` added to the input
//! (`u → u + w`): the output sticks at the rail after the input falls back.
//! `c` and `w` stay within what the input can drive them to (`0..=U − 1`,
//! `U` the largest `u` that reaches the curve).
//!
//! # Load, sag and bias
//!
//! A layer driven past its edge keeps its load law, sag and bias
//! ([`Front`]). The sag's and the bias's envelopes run as the sag/bias
//! layer's (`crate::tube_dynamics`, the same detectors on the grid swing
//! `d |x|` and the plate's on the load's current), and the curve plays on
//! their rail `s` and operating point `b`: `s F(b/s + u/s)` less the
//! shifted rest output and the slope the shift adds inside the edge, so the
//! direct path stays `F'(0) u` (a lower rail scales the whole
//! characteristic, its clipping limits with it). A push-pull pair's common
//! bias shift is not applied here. With a load the grid's own drive runs
//! the curve at the load's midband current limit, `F(ρ d x) / ρ` (`ρ` the
//! emphasis's gain at 1 kHz): a current limit's voltage is `I R` and a
//! triode's swing follows its gain on the load line, so a lower load clips
//! earlier and lower; blocking, crossover and the clip all act there. The
//! load law's distortion replaces the grid's own in-edge distortion: its
//! emphasis `g` drives it (`u = d (g ∗ x)`) through the load layer's smooth
//! continuation into the swing the operating point leaves
//! (`crate::harmonics_load::overdrive`, `crate::tube_dynamics`), its even
//! part through its own DC blocker, so inside the edge the stage is the
//! load-following layer's `F'(0) d x + σ D_b(w)` (a bass impedance drop
//! raises the distortion, as the law does, rather than driving the grid
//! into its clip). Past the grid's edge that term falls with the curve's
//! slope there (1 at the edge, 0 clipped), and its drive is held at what an
//! input within full scale gives it. The clip's frequency dependence is the
//! midband one. The bound adds the shifted rest output and slope, and
//! `max(1, 1/ρ)` and `(σ_max + 1/ρ) sup |D|` for the load.
//!
//! # Tilt
//!
//! A tilted layer driven past its edge keeps its tilt on its distortion:
//! each tilted order's term through its own order's shelves at its
//! harmonic's frequency, the orders whose filters are equal through one (a
//! feedback amp's distortion rises where its loop gain falls, at the
//! product's own frequency, so the feedback presets' per-order corners,
//! `f_ol / k` in fundamental terms, are one filter). Each acts on its
//! orders' distortion inside the edge, `z + Σ_g (T_g − 1) D_g`, `D_g =
//! Σ_{k in g} a_k (T_k(a) − T_k(0) − T_k'(0) a)` at the curve's argument
//! held to the edge: inside it the tilt of the distortion, as the bank
//! tilts it, past it the tilt of the distortion at the edge, the clipping
//! excess unfiltered (a clipped amp's loop has run out: its error is not
//! shaped by the loop gain, and the clipped wave's missing fundamental is
//! never boosted). Even and odd orders use separate filter states so the
//! even tilt correction also passes through a DC blocker. The bound adds
//! `Σ_g (‖T_g‖₁ + 1) sup |D_g|`, with the blocker's norm on even sets.
//!
//! # Drive follow
//!
//! A layer the master volume can take past its edge
//! (`crate::harmonics::follow`) runs here at every volume: built at the top
//! of its range, with the follow's gain `g <= 1` on its drive and `1/g`
//! after the curve, before the output filters store their history,
//! its small-signal gain held at the configured layer's
//! ([`ClipCore::hold_linear`]): the curve at drive `d g` turned down by the
//! drive, a volume control ahead of an amp with the level put back after.
//! It takes the clamped input (an over's excess passes at unity, as through
//! the rest of the stage), and the follow's bound takes it at each offset
//! of its grid ([`ClipCore::bound_at`]).
//!
//! # Aliasing
//!
//! A clipping curve is not band-limited. Below [`CLEAN_RATE_HZ`] the core
//! runs at `M` times the rate (2, 4 or 8, at least 352.8 kHz inside):
//! linear-phase Kaiser FIRs up and down (stop band from the image of the
//! audio band's edge, 100 dB), so the core's output is the curve of the
//! band-limited input, delayed by `K` samples ([`ClipCore::latency`]); the
//! stage delays everything else by the same `K` (`crate::harmonics`,
//! "Latency"). At [`CLEAN_RATE_HZ`] and above it runs at the rate, without
//! delay. What still folds back is measured by the stage's aliasing probe.
//!
//! # Bound
//!
//! The DC blocker (5 Hz) acts on the even part of the curve only,
//! `F_e(u) = (F(u) + F(−u))/2`, as the bank's does on its even terms. The
//! oversampled stream is then `z = F_o(u') − F_o(−c) + E{X} + HPF(F_e(u'))`,
//! so `|z| <= Z = max|F_o| + max|F_o(c)| + ‖e‖₁ max|X| + b0 (max F_e −
//! min F_e)` over the reachable `u'` (the maxima on a fine grid with a slope
//! margin). Oversampled, the interpolated input is held within
//! `U = 1.25 d` past the edge (a band-limited signal's peaks between
//! samples, about +1.9 dB; the curve is saturated beyond) and within full
//! scale below it (as the stage clamps its input), and the decimated output
//! within `1.2 Z` past the edge (the ringing of a band-limited clipped wave
//! past its flat top, Gibbs, is at most 18 % of full scale) or
//! `(1.02 + 2 Σ|a_k| + 2 ‖e‖₁ max|X|) Z` below it (a smooth curve, whose
//! peak band-limiting moves by at most the distortion it removes), as the
//! tape layer holds its path: the filters' own L1 norms (2 to 3 at
//! 44.1 kHz) bound only sequences no band-limited signal makes. The
//! layer's path is `a (G / N − x)` against the stage's (delayed) dry
//! signal, the split `{linear: a, residual: a Y / N}`, `Y` the hold
//! oversampled, else `Z`.

use crate::db_to_lin;
use crate::harmonics::{
    DC_BLOCK_HZ, HarmonicsError, LEN, MIN_DRIVEN_FUNDAMENTAL, T_AT_0, ToneSpectrum,
    harmonic_amplitudes,
};
use crate::harmonics_layer::{FollowRamp, LayerKind, Split};
use crate::harmonics_load::EMPHASIS_STATES;
use crate::harmonics_set_primary::{PrimaryDrive, PrimaryState};
use crate::harmonics_tilt::{TiltFilter, TiltState};
use crate::output_stage::OutputFilter;
use crate::tube_dynamics::{DynamicsCore, DynamicsState, Swing, TubeDynamicsConfig};
use audivane_protocol::output_stage::OutputStage;
use audivane_protocol::{
    BiasClass, BlockingCurves, ChebyshevLayer, ClipSide, CrossoverLaw, HARMONICS_ORDERS,
    HarmonicsCrossover,
};
use std::f64::consts::PI;
use std::sync::Arc;

/// Rate from which the core runs without oversampling (4× 44.1 kHz).
pub const CLEAN_RATE_HZ: f64 = 352_800.0;
/// Largest oversampling factor.
const MAX_FACTOR: usize = 8;
/// Most taps per polyphase branch (the latency at the base rate).
const MAX_K: usize = 96;
/// Base-rate history the up filter and the dry delay keep.
const UP_LEN: usize = 128;
/// Oversampled history the down filter keeps (`>= MAX_FACTOR MAX_K + 1`).
const DOWN_LEN: usize = 1024;
/// Stop-band attenuation of the oversampling filters, dB.
const STOP_DB: f64 = 100.0;
/// Top of the band kept clean, Hz.
const PASS_HZ: f64 = 20_000.0;
/// Hardness of the grid diode's onset.
const ONSET_KNEE: f64 = 2.0;
/// Largest interpolated input the curve sees, over the samples' full scale:
/// a band-limited signal's peaks between samples, up to about +1.9 dB
/// (beyond it the input is held: the curve is saturated there).
const UP_REACH: f64 = 1.25;
/// The decimated output is held within this times the curve stream's
/// certified range: a band-limited clipped wave rings past its flat top by
/// about 9 % of its jump (Gibbs), at most 18 % of full scale; the hold acts
/// only on sequences no band-limited signal makes.
const GIBBS: f64 = 1.2;
/// The hold's margin over a smooth curve's range (inside its edge).
const SMOOTH_HOLD: f64 = 0.02;
/// Grid points for the bound's maxima (per side).
const BOUND_GRID: usize = 1 << 15;
/// Crossover table: the fine part's reach and the points of each part.
const X_FINE: f64 = 0.0625;
const X_POINTS: usize = 4096;
/// Exponential crossover: the emitter resistor's drop at full-scale
/// current over the thermal voltage (about 0.8 V for 0.22 ohm at 3.75 A),
/// and the load over the emitter resistor (8 ohm over 0.22 ohm).
const EXP_RHO: f64 = 32.0;
const EXP_LOAD: f64 = 36.0;
/// Class B's idle for the exponential law (the bias at conduction onset).
const EXP_CLASS_B_IDLE: f64 = 0.01;
/// State below this flushes to 0 (2^-100, as the stage's blockers).
const FLUSH: f64 = 7.888_609_052_210_118e-31;

/// `S(z; p) = z / (1 + z^p)^(1/p)` for `z >= 0`.
#[inline(always)]
fn soft(z: f64, p: f64) -> f64 {
    // `z^p` of a huge `z` is infinite, and `z / ∞^(1/p)` would be ∞/∞:
    // there, the form that cannot overflow.
    let zp = z.powf(p);
    if zp.is_finite() {
        z / (1.0 + zp).powf(1.0 / p)
    } else {
        (1.0 + z.powf(-p)).powf(-1.0 / p)
    }
}

/// One side's curve past the edge.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Side {
    /// `F(±1)` and the slope there (held at 0 or above).
    edge: f64,
    slope: f64,
    headroom: f64,
    knee: f64,
    conduct: f64,
    onset: f64,
    conduct_from: f64,
}

impl Side {
    fn new(p: &ClipSide, edge: f64, slope: f64) -> Self {
        Self {
            edge,
            slope: slope.max(0.0),
            headroom: p.headroom,
            knee: p.knee,
            conduct: p.conduct,
            onset: p.onset,
            conduct_from: p.conduct_from,
        }
    }

    /// What reaches the device for `t` past the edge (the grid divider).
    #[inline(always)]
    fn reached(&self, t: f64) -> f64 {
        let tau = t - self.conduct_from;
        if self.conduct >= 1.0 || tau <= 0.0 {
            t
        } else {
            self.conduct_from
                + self.conduct * tau
                + (1.0 - self.conduct) * self.onset * soft(tau / self.onset, ONSET_KNEE)
        }
    }

    /// The output past the edge value, in input units (before the slope).
    #[inline(always)]
    fn excess(&self, t: f64) -> f64 {
        if self.headroom <= 0.0 {
            return 0.0;
        }
        self.headroom * soft(self.reached(t) / self.headroom, self.knee)
    }

    /// `|F(±(1 + t))|` measured from the edge: `edge ± slope excess`.
    #[inline(always)]
    fn rise(&self, t: f64) -> f64 {
        self.slope * self.excess(t)
    }
}

/// `F(u)` and `F(−u)` of the curve `coef` (orders to `top`) continued past
/// `±1` by its sides.
#[inline(always)]
fn both(coef: &[f64; LEN], top: usize, pos: &Side, neg: &Side, u: f64) -> (f64, f64) {
    let a = u.abs();
    if a <= 1.0 {
        let (mut t0, mut t1) = (1.0, u);
        let (mut odd, mut even) = (u, 0.0);
        for (k, &ck) in coef.iter().enumerate().take(top + 1).skip(2) {
            let t2 = 2.0 * u * t1 - t0;
            if k % 2 == 1 {
                odd += ck * t2;
            } else {
                even += ck * (t2 - T_AT_0[k]);
            }
            t0 = t1;
            t1 = t2;
        }
        (even + odd, even - odd)
    } else {
        let t = a - 1.0;
        let fp = pos.edge + pos.rise(t);
        let fm = neg.edge - neg.rise(t);
        if u > 0.0 { (fp, fm) } else { (fm, fp) }
    }
}

/// The curve of `l` at drive 0 dB, its sides past the edge from its clip
/// curve (swapped with `invert_even`, as the stage plays it).
fn layer_curve(l: &ChebyshevLayer) -> ([f64; LEN], usize, Side, Side) {
    let a = levels(l);
    let top = (2..LEN).rev().find(|&k| a[k] != 0.0).unwrap_or(1);
    let clip = l.clip_curve();
    let (pp, np) = if l.invert_even {
        (clip.negative, clip.positive)
    } else {
        (clip.positive, clip.negative)
    };
    let (fp, sp) = poly(&a, 1.0);
    let (fm, sm) = poly(&a, -1.0);
    (a, top, Side::new(&pp, fp, sp), Side::new(&np, fm, sm))
}

/// A series layer's curve past full scale (module docs of
/// [`crate::harmonics`], "Series edge"): the layer at drive `d <= 1` is
/// `(1 − a) x + a F(d x) / N`, and past `|x| = 1` it keeps reading `F`
/// there: its polynomial up to `|d x| = 1` (the curve's own edge), then the
/// device's clip curve. Static: a bias shift or blocking past the edge is a
/// clipping layer's ([`ClipCore`]).
#[derive(Clone, Debug)]
pub(crate) struct PastEdge {
    coef: [f64; LEN],
    top: usize,
    pos: Side,
    neg: Side,
    d: f64,
    /// `a / N`.
    scale: f64,
    /// `1 − a`.
    keep: f64,
}

/// Points of [`PastReach`]'s table.
const PAST_POINTS: usize = 4096;

/// What a series layer's output can reach past full scale
/// ([`PastEdge::reach`]): for an input `t` past `±1`, its excess over the
/// shaped part's bound is at most `keep t + E(t)`, `E` nondecreasing, on a
/// grid to `t_max` and held at `tail` beyond.
#[derive(Clone, Debug, PartialEq)]
pub struct PastReach {
    dt: f64,
    table: Vec<f64>,
    tail: f64,
    keep: f64,
    /// Additional reach until the device stops accepting excess.
    growth: f64,
    edge: f64,
}

impl PastReach {
    /// Only `keep t` past the edge (the rest held within the bound).
    pub(crate) fn linear(keep: f64) -> Self {
        Self {
            dt: 1.0,
            table: vec![0.0],
            tail: 0.0,
            keep,
            growth: 0.0,
            edge: 0.0,
        }
    }

    /// Unity dry excess plus a bounded extension of the device's path.
    pub(crate) fn with_capped_growth(growth: f64, edge: f64) -> Self {
        Self {
            growth,
            edge,
            ..Self::linear(1.0)
        }
    }

    /// The bound for `t >= 0` past the edge.
    pub(crate) fn at(&self, t: f64) -> f64 {
        let i = (t / self.dt).ceil();
        let e = if i.is_finite() && (i as usize) < self.table.len() {
            self.table[i as usize]
        } else {
            self.tail
        };
        self.keep * t + e + self.growth * t.min(self.edge)
    }
}

impl PastEdge {
    /// For layer `l` (drive at most 0 dB, amount above 0); `None` otherwise.
    pub(crate) fn new(l: &ChebyshevLayer) -> Option<Self> {
        if !(l.drive_db <= 0.0 && l.amount > 0.0) {
            return None;
        }
        let (coef, top, pos, neg) = layer_curve(l);
        let d = db_to_lin(l.drive_db);
        let mut raw = [0.0; HARMONICS_ORDERS];
        raw.copy_from_slice(&coef[2..]);
        let n = if d < 1.0 {
            harmonic_amplitudes(raw, d)[1]
        } else {
            1.0
        };
        if !(n.is_finite() && n.abs() >= MIN_DRIVEN_FUNDAMENTAL * d) {
            return None;
        }
        Some(Self {
            coef,
            top,
            pos,
            neg,
            d,
            scale: l.amount / n,
            keep: 1.0 - l.amount,
        })
    }

    #[inline(always)]
    fn both(&self, u: f64) -> (f64, f64) {
        both(&self.coef, self.top, &self.pos, &self.neg, u)
    }

    /// The even and odd parts of the layer's excess over its value at `xc`
    /// (the input clamped to full scale) for `x` past it: the even part
    /// goes through the stage's DC blocker, the odd part straight on.
    #[inline(always)]
    pub(crate) fn excess(&self, x: f64, xc: f64) -> (f64, f64) {
        let (f, g) = self.both(self.d * x);
        let (fe, ge) = self.both(self.d * xc);
        let even = 0.5 * ((f + g) - (fe + ge));
        let odd = 0.5 * ((f - g) - (fe - ge));
        (self.scale * even, self.scale * odd + self.keep * (x - xc))
    }

    /// Its certified reach past the edge, `blocker` the DC blocker's L1
    /// norm on the even part (1 without it). Off the audio thread.
    pub(crate) fn reach(&self, blocker: f64) -> PastReach {
        // Past the curve's edge every side stays within `edge ± slope h`;
        // inside it the polynomial within `1 + Σ |a_k| (1 + |T_k(0)|)`.
        let inside = 1.0
            + (2..=self.top)
                .map(|k| self.coef[k].abs() * (1.0 + T_AT_0[k].abs()))
                .sum::<f64>();
        let side = |s: &Side| s.edge.abs() + s.slope * s.headroom.max(0.0);
        let g = inside.max(side(&self.pos)).max(side(&self.neg));
        // Lipschitz constant of F, for the grid's margin.
        let lip = 1.0
            + (2..=self.top)
                .map(|k| self.coef[k].abs() * (k * k) as f64)
                .sum::<f64>()
                .max(self.pos.slope)
                .max(self.neg.slope);
        let t_max = 8.0 / self.d;
        let dt = t_max / (PAST_POINTS - 1) as f64;
        let w = self.scale.abs() * (1.0 + blocker);
        let margin = w * self.d * lip * dt;
        let mut table = Vec::with_capacity(PAST_POINTS);
        let mut run: f64 = 0.0;
        for i in 0..PAST_POINTS {
            let t = i as f64 * dt;
            let (even, odd) = self.excess(1.0 + t, 1.0);
            let (e2, o2) = self.excess(-1.0 - t, -1.0);
            let o = (odd - self.keep * t).abs().max((o2 + self.keep * t).abs());
            let e = even.abs().max(e2.abs());
            run = run.max(o + blocker * e + margin);
            table.push(run * (1.0 + 1e-9));
        }
        let tail = (2.0 * g * w).max(run) * (1.0 + 1e-9);
        PastReach {
            growth: 0.0,
            edge: 0.0,
            dt,
            table,
            tail,
            keep: self.keep.abs(),
        }
    }
}

/// The crossover error and its feedback filter.
#[derive(Clone, Debug)]
struct Crossover {
    /// `X` on `[0, X_FINE]` and `[0, 1]` (odd: the sign is the input's).
    fine: Arc<Vec<f64>>,
    coarse: Arc<Vec<f64>>,
    /// The feedback's first-order shelf `(b0, b1, a1)` (`None`: none).
    shelf: Option<(f64, f64, f64)>,
    /// `X'(0)` (the small-signal gain it adds, before the shelf).
    slope0: f64,
    /// `max |X|`, and the shelf's L1 norm.
    peak: f64,
    l1: f64,
    /// The shelf's DC gain, `1 / (1 + T0)`.
    dc: f64,
}

impl Crossover {
    #[inline(always)]
    fn table(&self, u: f64) -> f64 {
        let a = u.abs().min(1.0);
        let (tab, scale) = if a < X_FINE {
            (&self.fine, (X_POINTS - 1) as f64 / X_FINE)
        } else {
            (&self.coarse, (X_POINTS - 1) as f64)
        };
        let pos = a * scale;
        let i = (pos as usize).min(X_POINTS - 2);
        let f = pos - i as f64;
        let v = tab[i] + f * (tab[i + 1] - tab[i]);
        if u < 0.0 { -v } else { v }
    }

    fn new(c: &HarmonicsCrossover, os_rate: f64) -> Option<Self> {
        if !c.is_on() {
            return None;
        }
        let x = crossover_curve(c)?;
        let fine: Vec<f64> = (0..X_POINTS)
            .map(|i| x(X_FINE * i as f64 / (X_POINTS - 1) as f64))
            .collect();
        let coarse: Vec<f64> = (0..X_POINTS)
            .map(|i| x(i as f64 / (X_POINTS - 1) as f64))
            .collect();
        let peak = fine
            .iter()
            .chain(&coarse)
            .fold(0.0f64, |m, v| m.max(v.abs()));
        // A slope margin between points (the table is what runs).
        let slope0 = fine[1] * (X_POINTS - 1) as f64 / X_FINE;
        // `feedback_db` is the feedback's amount, `20 log10(1 + T0)`.
        let t0 = db_to_lin(c.feedback_db) - 1.0;
        let (shelf, l1, dc) = if c.feedback_db > 0.0 {
            // E(s) = (s + ωz) / (s + ωz (1 + T0)), bilinear: unity at Nyquist.
            let k = 2.0 * os_rate;
            let wz = 2.0 * PI * c.loop_hz;
            let wp = wz * (1.0 + t0);
            let den = k + wp;
            let b0 = (k + wz) / den;
            let b1 = (wz - k) / den;
            let a1 = (wp - k) / den;
            let l1 = b0.abs() + (b1 - a1 * b0).abs() / (1.0 - a1.abs());
            (Some((b0, b1, a1)), l1, 1.0 / (1.0 + t0))
        } else {
            (None, 1.0, 1.0)
        };
        Some(Self {
            fine: Arc::new(fine),
            coarse: Arc::new(coarse),
            shelf,
            slope0,
            peak,
            l1,
            dc,
        })
    }
}

/// `X(u)` for `u` in `[0, 1]` (odd), `None` when it is zero (class A).
fn crossover_curve(c: &HarmonicsCrossover) -> Option<Box<dyn Fn(f64) -> f64>> {
    match c.law {
        CrossoverLaw::ThreeHalves | CrossoverLaw::Square => {
            let n = if c.law == CrossoverLaw::Square {
                2.0
            } else {
                1.5
            };
            let beta = match c.class {
                BiasClass::A => return None,
                BiasClass::B => 0.0,
                BiasClass::Ab => c.idle,
            };
            if beta >= 1.0 {
                return None;
            }
            let s = move |b: f64, u: f64| (b + u).max(0.0).powf(n) - (b - u).max(0.0).powf(n);
            let (sb, s1) = (s(beta, 1.0), s(1.0, 1.0));
            Some(Box::new(move |u| s(beta, u) / sb - s(1.0, u) / s1))
        }
        CrossoverLaw::Exponential => {
            let idle = match c.class {
                BiasClass::A => return None,
                BiasClass::B => EXP_CLASS_B_IDLE,
                BiasClass::Ab => c.idle,
            };
            Some(Box::new(exponential_crossover(idle)))
        }
    }
}

/// Oliver's complementary emitter-follower pair (module docs), tabulated by
/// its top half's current and inverted to `X(u)` on `[0, 1]`.
fn exponential_crossover(idle: f64) -> impl Fn(f64) -> f64 {
    let q = idle / EXP_RHO;
    let rho = EXP_RHO;
    let lambda = EXP_RHO * EXP_LOAD;
    let phi = move |j: f64| (j / q).ln() + rho * (j - q);
    // The other half's current for the top's `j1`: φ(j2) = −φ(j1).
    let other = move |j1: f64| {
        let target = -phi(j1);
        let (mut lo, mut hi) = (q * 1e-30, q);
        for _ in 0..200 {
            let mid = (lo * hi).sqrt();
            if phi(mid) < target {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        (lo * hi).sqrt()
    };
    let point = move |j1: f64| {
        let j2 = other(j1);
        let vo = lambda * (j1 - j2);
        (vo + phi(j1), vo)
    };
    let (v_fs, vo_fs) = point(1.0);
    // Log-spaced from the idle to past full scale: dense at the crossing.
    let n = 20_000;
    let mut pts: Vec<(f64, f64)> = vec![(0.0, 0.0)];
    for i in 1..=n {
        let j1 = q * (1.05 / q).powf(i as f64 / n as f64);
        let (v, vo) = point(j1);
        pts.push((v / v_fs, vo / vo_fs));
    }
    move |u: f64| {
        let i = pts.partition_point(|p| p.0 < u).clamp(1, pts.len() - 1);
        let (a, b) = (pts[i - 1], pts[i]);
        let f = if b.0 > a.0 {
            (u - a.0) / (b.0 - a.0)
        } else {
            0.0
        };
        a.1 + f * (b.1 - a.1) - u
    }
}

/// The oversampling filters at one base rate.
#[derive(Clone, Debug)]
struct Oversampler {
    m: usize,
    k: usize,
    /// The prototype, `m k + 1` taps (unit DC gain).
    h: Arc<Vec<f64>>,
    /// Its polyphase branches times `m`, each `k + 1` taps (zero padded).
    phases: Arc<Vec<f64>>,
    /// The prototype's L1 norm.
    down_l1: f64,
}

/// The factor for `rate`: the power of two that reaches [`CLEAN_RATE_HZ`].
pub(crate) fn factor(rate: f64) -> usize {
    let mut m = 1;
    while m < MAX_FACTOR && rate * (m as f64) < CLEAN_RATE_HZ - 1.0 {
        m *= 2;
    }
    m
}

/// The delay the oversampling adds at `rate`, samples (0 without it).
pub(crate) fn latency(rate: f64) -> usize {
    Oversampler::new(rate).map_or(0, |o| o.k)
}

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let q = 0.25 * x * x;
    for k in 1..200 {
        term *= q / (k * k) as f64;
        sum += term;
        if term < 1e-17 * sum {
            break;
        }
    }
    sum
}

impl Oversampler {
    fn new(rate: f64) -> Option<Self> {
        let m = factor(rate);
        if m == 1 {
            return None;
        }
        let os = rate * m as f64;
        let pass = PASS_HZ.min(0.45 * rate);
        let stop = rate - pass;
        let dw = 2.0 * PI * (stop - pass) / os;
        let beta = 0.1102 * (STOP_DB - 8.7);
        let taps = ((STOP_DB - 8.0) / (2.285 * dw)).ceil() as usize;
        let k = taps.div_ceil(m).clamp(2, MAX_K);
        let n = m * k + 1;
        let fc = 0.5 * rate / os; // cycles per oversampled sample
        let mid = (n - 1) as f64 / 2.0;
        let i0b = bessel_i0(beta);
        let mut h: Vec<f64> = (0..n)
            .map(|i| {
                let t = i as f64 - mid;
                let sinc = if t == 0.0 {
                    2.0 * fc
                } else {
                    (2.0 * PI * fc * t).sin() / (PI * t)
                };
                let r = t / mid;
                sinc * bessel_i0(beta * (1.0 - r * r).max(0.0).sqrt()) / i0b
            })
            .collect();
        let sum: f64 = h.iter().sum();
        for v in &mut h {
            *v /= sum;
        }
        let mut phases = vec![0.0; m * (k + 1)];
        for phi in 0..m {
            for i in 0..=k {
                let j = i * m + phi;
                if j < n {
                    phases[phi * (k + 1) + i] = m as f64 * h[j];
                }
            }
        }
        let down_l1 = h.iter().map(|v| v.abs()).sum();
        Some(Self {
            m,
            k,
            h: Arc::new(h),
            phases: Arc::new(phases),
            down_l1,
        })
    }
}

/// A clipping (or crossing) Chebyshev layer at one output rate.
#[derive(Clone, Debug)]
pub(crate) struct ClipCore {
    /// `a_k` of `F` (index `k`; `a_1 = 1`), and the highest order.
    coef: [f64; LEN],
    top: usize,
    pos: Side,
    neg: Side,
    /// The drive in front, `1 / N(d)` after, the amount.
    gin: f64,
    gout: f64,
    amount: f64,
    /// Blocking: `(dt / τ_c, exp(−dt / τ_g))` and the conducting side
    /// (`+1` the positive half, `−1` the negative one).
    blocking: Option<(f64, f64, f64)>,
    /// Recovery: `(dt / τ_r, exp(−dt / τ_r))`.
    recovery: Option<(f64, f64)>,
    /// The largest blocking shift and windup.
    state_cap: f64,
    /// The largest `|u|` the crossover error alone reads, and the span
    /// the state caps and the grid bound cover (the drive times
    /// [`UP_REACH`] oversampled, else the drive). A clipping curve reads
    /// past it, certified to its limits.
    reach: f64,
    crossover: Option<Crossover>,
    /// The even part's DC blocker at the oversampled rate, `(b0, a1)`.
    hpf: Option<(f64, f64)>,
    os: Option<Oversampler>,
    /// The held output's bound (module docs, "Bound"): `Z`, times [`GIBBS`]
    /// oversampled, before `1 / N` and the amount.
    peak: f64,
    /// `F'(0)`.
    slope0: f64,
    /// Settling a simulated tone needs (five blocking recovery time
    /// constants, at most [`MAX_SETTLE_S`]).
    settle_s: f64,
    /// Inside its edge (drive 0 dB or below) with crossover: the bank
    /// carries the curve (its tilt included) and this core only the
    /// crossover error (module docs, "Crossover").
    crossover_only: bool,
    /// Blocking in a balanced push-pull pair: both halves' grids conduct,
    /// each on its own half-cycle, into its own coupling capacitor.
    pair: bool,
    /// What drives the curve besides the input: the load law's emphasis,
    /// the sag's rail and the bias's operating point (module docs, "Load,
    /// sag and bias"; `None`: none of them).
    front: Option<Box<Front>>,
    /// The layer's tilt on its distortion inside the edge, at the
    /// oversampled rate (module docs, "Tilt"): one filter per set of
    /// orders that share one, at most one per order.
    tilt: Vec<ClipTilt>,
    /// A blocked stage's curves around its shifted rest points
    /// ([`BlockingCurves`]; `None`: the shift reads the curve at rest).
    family: Option<Box<Family>>,
    /// Driven by the drive follow (`crate::harmonics::follow`): it takes
    /// the clamped input (the excess of an over passes at unity, as
    /// through the rest of the stage) and its bound is the one at the gain
    /// `bound_g` it plays there ([`Self::bound_at`]).
    followed: bool,
    bound_g: f64,
}

/// [`BlockingCurves`] as the core reads them.
#[derive(Clone, Debug)]
struct Family {
    shifts: Vec<f64>,
    span: f64,
    /// Points per unit of input.
    scale: f64,
    tables: Vec<Vec<f64>>,
    /// `max |Δ|` over every table.
    peak: f64,
    /// Each shift's small-signal gain at rest, relative to the unshifted
    /// one's: `1 + Δ'(0)`.
    gains: Vec<f64>,
    /// The load line following the output's mean: `load_follow`, and the
    /// mean's one-pole step and keep per oversampled sample (`None`: off).
    follow: Option<(f64, f64, f64)>,
}

impl Family {
    fn new(c: &BlockingCurves, dt: f64) -> Option<Self> {
        c.validate().ok()?;
        let follow = (c.load_follow > 0.0 && c.load_ms > 0.0).then(|| {
            let keep = (-dt / (1e-3 * c.load_ms)).exp();
            (c.load_follow, 1.0 - keep, keep)
        });
        let n = c.deltas[0].len();
        let mut fam = Self {
            shifts: c.shifts.clone(),
            span: c.span,
            scale: (n - 1) as f64 / (2.0 * c.span),
            tables: c.deltas.clone(),
            peak: c
                .deltas
                .iter()
                .flatten()
                .fold(0.0f64, |m, v| m.max(v.abs())),
            gains: Vec::new(),
            follow,
        };
        let h = 1.0 / fam.scale;
        fam.gains = (0..fam.tables.len())
            .map(|i| (1.0 + (fam.read(i, h) - fam.read(i, -h)) / (2.0 * h)).max(0.0))
            .collect();
        Some(fam)
    }

    /// The small-signal gain at rest at shift `c` (1 at and below rest).
    fn gain(&self, c: f64) -> f64 {
        if c <= 0.0 {
            return 1.0;
        }
        let n = self.shifts.len();
        let i = self.shifts.iter().position(|&s| s >= c).unwrap_or(n);
        if i == n {
            return self.gains[n - 1];
        }
        let (c0, g0) = if i == 0 {
            (0.0, 1.0)
        } else {
            (self.shifts[i - 1], self.gains[i - 1])
        };
        g0 + (c - c0) / (self.shifts[i] - c0) * (self.gains[i] - g0)
    }

    /// Table `i` at input `v` (Catmull-Rom; held at its ends).
    #[inline(always)]
    fn read(&self, i: usize, v: f64) -> f64 {
        let t = &self.tables[i];
        let last = t.len() - 1;
        let p = ((v + self.span) * self.scale).clamp(0.0, last as f64);
        let j = (p as usize).min(last - 1);
        let f = p - j as f64;
        let at = |k: isize| t[(k.clamp(0, last as isize)) as usize];
        let j = j as isize;
        let (p0, p1, p2, p3) = (at(j - 1), at(j), at(j + 1), at(j + 2));
        p1 + 0.5
            * f
            * (p2 - p0
                + f * (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3 + f * (3.0 * (p1 - p2) + p3 - p0)))
    }

    /// The curve's change at shift `c >= 0` for input `v`: between the
    /// tables either side of `c` (0 at rest), held past the last.
    #[inline(always)]
    fn delta(&self, c: f64, v: f64) -> f64 {
        if c <= 0.0 {
            return 0.0;
        }
        let n = self.shifts.len();
        let i = self.shifts.iter().position(|&s| s >= c).unwrap_or(n);
        if i == n {
            return self.read(n - 1, v);
        }
        let (c0, d0) = if i == 0 {
            (0.0, 0.0)
        } else {
            (self.shifts[i - 1], self.read(i - 1, v))
        };
        let f = (c - c0) / (self.shifts[i] - c0);
        d0 + f * (self.read(i, v) - d0)
    }
}

/// Longest settle a readout tone gives a blocking shift, seconds.
const MAX_SETTLE_S: f64 = 2.0;

/// Per-channel state.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ClipState {
    /// Base-rate input, newest first from `up_pos` (written twice).
    up: [f64; 2 * UP_LEN],
    up_pos: usize,
    /// Oversampled curve output, newest first from `down_pos`.
    down: [f64; 2 * DOWN_LEN],
    down_pos: usize,
    /// The dry signal's delay, and the follow's gain for the delayed hold.
    dry: [f64; UP_LEN],
    gains: [f64; UP_LEN],
    dry_pos: usize,
    /// Blocking shift (a pair: its positive half's), windup, the shelf's
    /// and the blocker's state; `c2` a pair's negative half's shift.
    c: f64,
    c2: f64,
    /// A blocked stage's output mean (its load line's centre).
    m: f64,
    w: f64,
    shelf: (f64, f64),
    hp: (f64, f64),
    /// The load law's even part's DC blocker (as `hp` for the curve's).
    hp_law: (f64, f64),
    primary: PrimaryState,
    /// The even-order tilt correction's DC blocker.
    hp_tilt: (f64, f64),
    /// With a [`Front`]: the emphasis's and the current filter's states,
    /// the envelopes, the input's own history when the curve reads the
    /// emphasised one (newest first from `up_pos`), and the rail and the
    /// operating point this sample.
    emph: [f64; EMPHASIS_STATES],
    cur: [f64; EMPHASIS_STATES],
    env: DynamicsState,
    upx: [f64; 2 * UP_LEN],
    rail: (f64, f64),
    tilt: [TiltState; HARMONICS_ORDERS],
}

impl Default for ClipState {
    fn default() -> Self {
        Self {
            up: [0.0; 2 * UP_LEN],
            up_pos: 0,
            down: [0.0; 2 * DOWN_LEN],
            down_pos: 0,
            dry: [0.0; UP_LEN],
            gains: [1.0; UP_LEN],
            dry_pos: 0,
            c: 0.0,
            c2: 0.0,
            m: 0.0,
            w: 0.0,
            shelf: (0.0, 0.0),
            hp: (0.0, 0.0),
            hp_law: (0.0, 0.0),
            primary: PrimaryState::default(),
            hp_tilt: (0.0, 0.0),
            emph: [0.0; EMPHASIS_STATES],
            cur: [0.0; EMPHASIS_STATES],
            env: DynamicsState::default(),
            upx: [0.0; 2 * UP_LEN],
            rail: (1.0, 0.0),
            tilt: [TiltState::default(); HARMONICS_ORDERS],
        }
    }
}

/// One set of a tilted layer's orders that share a filter: their terms
/// (`D_g`, the distortion inside the edge) through it.
#[derive(Clone, Debug)]
struct ClipTilt {
    filter: TiltFilter,
    even: bool,
    /// The set's Chebyshev amplitudes (0 off it).
    coef: [f64; LEN],
    slope0: f64,
    sup: f64,
}

impl ClipTilt {
    /// `D_g(a) = Σ_{k in g} a_k (T_k(a) − T_k(0) − T_k'(0) a)`, `a` held
    /// to the edge.
    #[inline(always)]
    fn distortion(&self, a: f64) -> f64 {
        let a = a.clamp(-1.0, 1.0);
        poly(&self.coef, a).0 - self.slope0 * a
    }
}

impl PrimaryDrive {
    /// Voltage lost to cutoff on this half-wave. The loss is bounded by
    /// the idle-to-edge swing. Both the soft limit and excess loss have a
    /// slope no larger than one before the curve's edge slope is applied.
    #[inline(always)]
    fn cutoff_loss(&self, v: f64, side: &Side) -> f64 {
        let polarity = self.polarity();
        let t = polarity * v - 1.0;
        let edge = side.edge.abs();
        if t <= 0.0 || edge == 0.0 {
            return 0.0;
        }
        polarity * edge * soft(side.slope * (t - side.excess(t)) / edge, 2.0)
    }
}

/// The load law, sag and bias of a stage driven past its edge (module
/// docs, "Load, sag and bias").
#[derive(Clone, Debug)]
struct Front {
    /// The load law's emphasis on the curve's drive.
    emphasis: Option<Arc<OutputFilter>>,
    /// The output current per unit input into the load (the plate sag of a
    /// load-following layer).
    current: Option<Arc<OutputFilter>>,
    /// The sag and bias envelopes (its own curve unused).
    dynamics: Option<DynamicsCore>,
    supply_gain: f64,
    /// The emphasis's L1 norm (1 without one), and its midband gain `ρ`
    /// (1 kHz): past the edge the stage's ceiling follows the load by it.
    l1: f64,
    rho: f64,
    primary_cutoff: Option<PrimaryDrive>,
    /// The lowest rail and the largest operating point the envelopes read.
    floor: f64,
    b_max: f64,
}

impl Front {
    /// The front of `l` at `rate` into `output` (`None`: nothing to add).
    fn new(
        l: &ChebyshevLayer,
        rate: f64,
        curve_rate: f64,
        dc_block: bool,
        output: Option<&OutputStage>,
    ) -> Result<Option<Self>, HarmonicsError> {
        let stage = output.filter(|_| l.follows_load());
        if stage.is_none() && !l.is_dynamic() {
            return Ok(None);
        }
        let err = |e: String| HarmonicsError::InvalidLevel(e);
        let (emphasis, rho) = match stage {
            Some(st) => {
                let law = l.load_law.unwrap_or_default();
                let e = crate::harmonics_load::emphasis(&law, st, rate)
                    .map_err(|e| err(format!("load_law: {e}")))?;
                let resp = crate::output_stage::Response::new(st).map_err(err)?;
                let z = resp.driven_impedance(1000.0).norm() / resp.nominal_ohm();
                let rho = db_to_lin(crate::harmonics_load::emphasis_db(&law, z.max(1e-9)));
                (Some(e), rho)
            }
            None => (None, 1.0),
        };
        let dynamics = if l.is_dynamic() {
            // Its envelopes only: the curve read at drive 0 (the preset's
            // units, where the bias depth is given), nothing past it.
            let at = ChebyshevLayer {
                drive_db: 0.0,
                load_law: None,
                tilt: None,
                crossover: None,
                clip: None,
                ..l.clone()
            };
            let cfg = TubeDynamicsConfig::from_dynamic_layer(&at, dc_block)
                .map_err(|e| err(e.to_string()))?;
            Some(
                DynamicsCore::try_new_plate(&cfg, rate, None, l.shared_plate_depth())
                    .map_err(|e| err(e.to_string()))?,
            )
        } else {
            None
        };
        let current = match (
            stage,
            l.shared_plate_depth().is_none() && l.sag.is_some_and(|s| s.is_on()),
        ) {
            (Some(st), true) => Some(
                crate::harmonics_load::current(st, rate)
                    .map_err(|e| err(format!("load_law: {e}")))?,
            ),
            _ => None,
        };
        let (floor, b_max) = dynamics
            .as_ref()
            .map_or((1.0, 0.0), DynamicsCore::envelope_range);
        Ok(Some(Self {
            l1: emphasis.as_ref().map_or(1.0, |e| e.l1()),
            rho,
            primary_cutoff: match stage {
                Some(st) => PrimaryDrive::new(l, st, curve_rate, dc_block)
                    .map_err(|e| err(format!("load_law.primary_cutoff: {e}")))?,
                None => None,
            },
            emphasis,
            current,
            dynamics,
            supply_gain: stage.and_then(|_| l.load_law?.supply_gain).unwrap_or(0.0),
            floor,
            b_max,
        }))
    }
}

/// The signed levels of `l` at drive 0, amount 1 (index `k`).
fn levels(l: &ChebyshevLayer) -> [f64; LEN] {
    let mut a = [0.0; LEN];
    a[1] = 1.0;
    for (i, (level, sign)) in l.levels_db.iter().zip(l.effective_signs()).enumerate() {
        if let Some(db) = *level {
            a[i + 2] = sign.factor() * db_to_lin(db);
        }
    }
    a
}

/// `F` and `F'` at `u` in `[−1, 1]`.
fn poly(a: &[f64; LEN], u: f64) -> (f64, f64) {
    let (mut t0, mut t1) = (1.0, u);
    let (mut d0, mut d1) = (0.0, 1.0);
    let (mut f, mut df) = (u, 1.0);
    for (k, &ak) in a.iter().enumerate().skip(2) {
        let t2 = 2.0 * u * t1 - t0;
        let d2 = 2.0 * t1 + 2.0 * u * d1 - d0;
        f += ak * (t2 - T_AT_0[k]);
        df += ak * d2;
        (t0, t1, d0, d1) = (t1, t2, d1, d2);
    }
    (f, df)
}

impl ClipCore {
    /// Build it for layer `l` at `rate` (off the audio thread).
    pub(crate) fn build(
        l: &ChebyshevLayer,
        rate: f64,
        dc_block: bool,
    ) -> Result<Self, HarmonicsError> {
        Self::build_with(l, rate, dc_block, false)
    }

    /// [`Self::build`] for a layer driven past its edge with its load law
    /// into `output`, its sag and its bias (module docs, "Load, sag and
    /// bias").
    pub(crate) fn build_driven(
        l: &ChebyshevLayer,
        rate: f64,
        dc_block: bool,
        output: Option<&OutputStage>,
    ) -> Result<Self, HarmonicsError> {
        Self::build_with_front(l, rate, dc_block, output, false)
    }

    /// A wired fit gets its drive from the input voltage, which can exceed
    /// the curve edge even when the jack's reference voltage is below it.
    pub(crate) fn build_wired(
        l: &ChebyshevLayer,
        rate: f64,
        dc_block: bool,
        output: Option<&OutputStage>,
    ) -> Result<Self, HarmonicsError> {
        Self::build_with_front(l, rate, dc_block, output, true)
    }

    fn build_with_front(
        l: &ChebyshevLayer,
        rate: f64,
        dc_block: bool,
        output: Option<&OutputStage>,
        wired: bool,
    ) -> Result<Self, HarmonicsError> {
        let mut core = Self::build_with(l, rate, dc_block, wired)?;
        if core.crossover_only {
            return Ok(core);
        }
        let curve_rate = rate * core.factor() as f64;
        if let Some(front) = Front::new(l, rate, curve_rate, dc_block, output)? {
            core.front = Some(Box::new(front));
            let hold = if core.os.is_some() { GIBBS } else { 1.0 };
            core.peak = core.certify(core.reach) * hold;
        }
        Ok(core)
    }

    fn build_with(
        l: &ChebyshevLayer,
        rate: f64,
        dc_block: bool,
        wired: bool,
    ) -> Result<Self, HarmonicsError> {
        let (a, top, pos, neg) = layer_curve(l);
        let clip = l.clip_curve();
        let (pp, np) = if l.invert_even {
            (clip.negative, clip.positive)
        } else {
            (clip.positive, clip.negative)
        };
        let d = db_to_lin(l.drive_db);
        let n = if d <= 1.0 {
            let mut raw = [0.0; HARMONICS_ORDERS];
            raw.copy_from_slice(&a[2..]);
            let h1 = harmonic_amplitudes(raw, d)[1];
            if h1.is_nan() || h1.abs() < MIN_DRIVEN_FUNDAMENTAL * d {
                return Err(HarmonicsError::InvalidLevel(format!(
                    "drive_db {}: these levels cancel the fundamental at this drive",
                    l.drive_db
                )));
            }
            h1
        } else {
            d
        };
        let os = Oversampler::new(rate);
        let m = os.as_ref().map_or(1, |o| o.m);
        let os_rate = rate * m as f64;
        let dt = 1.0 / os_rate;
        // Oversampled, the interpolated input reaches past its samples (a
        // band-limited signal's peaks between them): into the clip curve
        // when the stage is driven past its edge, else held at full scale
        // (as the stage clamps its input).
        let reach = match (&os, d > 1.0 || wired) {
            (None, _) => d,
            (Some(_), true) => d * UP_REACH,
            (Some(_), false) => 1.0,
        };
        // The fixed input path can cross the edge regardless of the jack's
        // reference. Give the grid and recovery states room to charge under
        // overdrive, using the fitter's +12 dB input span.
        let state_reach = if wired {
            reach * crate::db_to_lin(12.0)
        } else {
            reach
        };
        let excess = (state_reach - 1.0).max(0.0);
        let conducting = if pos.conduct < 1.0 {
            Some(1.0)
        } else if neg.conduct < 1.0 {
            Some(-1.0)
        } else {
            None
        };
        let blocking = match (&clip.blocking, conducting) {
            (Some(b), Some(side)) if excess > 0.0 => Some((
                dt / (1e-3 * b.charge_ms),
                (-dt / (1e-3 * b.recover_ms)).exp(),
                side,
            )),
            _ => None,
        };
        let recovery = match clip.recovery_ms {
            Some(ms) if excess > 0.0 => {
                let r = dt / (1e-3 * ms);
                Some((r.min(1.0), (-r).exp()))
            }
            _ => None,
        };
        let state_cap = excess;
        let crossover = l.crossover.and_then(|c| Crossover::new(&c, os_rate));
        // The even part is 0 for an odd curve with the same device on both
        // halves and no blocking (one-sided).
        let same = |p: &ClipSide, q: &ClipSide| {
            p.headroom == q.headroom
                && p.knee == q.knee
                && p.conduct == q.conduct
                && p.onset == q.onset
                && p.conduct_from == q.conduct_from
        };
        // A pair's halves block alike: only a one-sided stage's blocking
        // makes even orders.
        let pair = blocking.is_some() && pos.conduct < 1.0 && neg.conduct < 1.0;
        let even = a.iter().skip(2).step_by(2).any(|&v| v != 0.0)
            || !same(&pp, &np)
            || (blocking.is_some() && !pair);
        let hpf = (dc_block && even).then(|| {
            let fc = DC_BLOCK_HZ.min(0.1 * os_rate);
            let k = (PI * fc / os_rate).tan();
            (1.0 / (1.0 + k), (k - 1.0) / (1.0 + k))
        });
        let mut core = Self {
            coef: a,
            top,
            pos,
            neg,
            gin: d,
            gout: 1.0 / n,
            amount: l.amount,
            blocking,
            recovery,
            state_cap,
            reach,
            crossover,
            hpf,
            os,
            peak: 0.0,
            followed: false,
            bound_g: 1.0,
            slope0: poly(&a, 0.0).1,
            settle_s: clip
                .blocking
                .as_ref()
                .map_or(0.0, |b| (5e-3 * b.recover_ms).min(MAX_SETTLE_S)),
            family: None,
            front: None,
            tilt: Vec::new(),
            crossover_only: d <= 1.0 && !wired,
            pair: false,
        };
        core.pair = core.blocking.is_some() && pos.conduct < 1.0 && neg.conduct < 1.0;
        if !core.crossover_only {
            core.tilt = core.tilt_filters(l, os_rate);
        }
        if !core.pair && core.blocking.is_some() {
            core.family = clip
                .blocking
                .as_ref()
                .and_then(|b| b.curves.as_ref())
                .and_then(|c| Family::new(c, dt))
                .map(Box::new);
        }
        if core.crossover_only {
            // `|E{X}| <= ‖e‖₁ max|X|`, through the down filter's L1 norm:
            // small, certified without a hold.
            let x = core.crossover.as_ref().map_or(0.0, |x| x.peak * x.l1);
            core.peak = x * core.os.as_ref().map_or(1.0, |o| o.down_l1) * (1.0 + 1e-9);
            return Ok(core);
        }
        // The hold (module docs, "Bound"): a clipped wave rings by Gibbs; a
        // curve inside its edge is smooth, and band-limiting it changes its
        // peak by at most what its distortion holds above the band.
        let hold = if d > 1.0 || wired {
            GIBBS
        } else {
            let x = core.crossover.as_ref().map_or(0.0, |x| x.peak * x.l1);
            1.0 + SMOOTH_HOLD + 2.0 * (a.iter().skip(2).map(|v| v.abs()).sum::<f64>() + x)
        };
        core.peak = core.certify(reach) * if core.os.is_some() { hold } else { 1.0 };
        Ok(core)
    }

    /// Samples of delay at the base rate (0 without oversampling).
    pub(crate) fn latency(&self) -> usize {
        self.os.as_ref().map_or(0, |o| o.k)
    }

    /// The oversampling factor.
    /// Whether the core runs only a crossover (its layer inside its edge).
    pub(crate) fn is_crossover_only(&self) -> bool {
        self.crossover_only
    }

    pub(crate) fn factor(&self) -> usize {
        self.os.as_ref().map_or(1, |o| o.m)
    }

    /// `F(u)` and `F(−u)`.
    #[inline(always)]
    fn both(&self, u: f64) -> (f64, f64) {
        both(&self.coef, self.top, &self.pos, &self.neg, u)
    }

    /// The crossover error through the feedback's shelf, for `u`.
    #[inline(always)]
    fn crossing(&self, st: &mut ClipState, v: f64, scale: f64) -> f64 {
        let Some(x) = &self.crossover else {
            return 0.0;
        };
        let e = scale * x.table(v);
        match x.shelf {
            Some((b0, b1, a1)) => {
                let y = b0 * e + b1 * st.shelf.0 - a1 * st.shelf.1;
                st.shelf = (e, y);
                y
            }
            None => e,
        }
    }

    /// Odd and even output of the curve at `u`, with the output scale
    /// applied before the crossover filter and DC blocker.
    #[inline(always)]
    fn curve(&self, st: &mut ClipState, u: f64, scale: f64) -> (f64, f64) {
        if self.pair {
            return self.pair_curve(st, u, scale);
        }
        let v = u + st.w - st.c;
        let (mut odd, even);
        if let (Some(fam), Some((_, _, s))) = (&self.family, self.blocking) {
            // The device around its shifted rest point (module docs,
            // "Blocking"): the curve at rest at the unshifted input plus
            // the change the shift makes, read on the grid-current side.
            let x = u + st.w;
            let (f, g) = self.both(x);
            // The shift less what the load line's centre (the output's
            // mean, on the device's side) takes back.
            // It takes back at most what the capacitor shifted: without a
            // shift the stage plays its curve at rest, as inside the edge.
            let c = match fam.follow {
                Some((k, _, _)) => {
                    let shift = s * st.c;
                    let back = k * s * st.m;
                    shift
                        - if shift >= 0.0 {
                            back.clamp(0.0, shift)
                        } else {
                            back.clamp(shift, 0.0)
                        }
                }
                None => s * st.c,
            };
            let (dp, dn) = (s * fam.delta(c, s * x), s * fam.delta(c, -s * x));
            odd = 0.5 * (f - g) + 0.5 * (dp - dn);
            even = 0.5 * (f + g) + 0.5 * (dp + dn);
            // The tables leave out a shift's static output: the plate's
            // response to the centre, `k m` scaled by the local gain. With
            // it the mean settles where the load's own mean is zero and
            // relaxes over `L / (r_p ∥ R_L)` with the local `r_p`.
            if let Some((k, step, keep)) = fam.follow {
                let back = k * fam.gain(c) * st.m;
                st.m = (keep * st.m + step * (odd + even + back)).clamp(-fam.span, fam.span);
            }
        } else {
            let (f, g) = self.both(v);
            odd = 0.5 * (f - g);
            even = 0.5 * (f + g);
            if st.c != 0.0 {
                // The shifted rest point's output, odd part (the even part's
                // goes through the blocker).
                let (r, s) = self.both(-st.c);
                odd -= 0.5 * (r - s);
            }
        }
        let odd = scale * odd + self.crossing(st, v, scale);
        let t = v.abs() - 1.0;
        if t > 0.0 {
            let side = if v > 0.0 { &self.pos } else { &self.neg };
            let sign = v.signum();
            if let Some((rate, keep, conducting)) = self.blocking {
                if sign == conducting {
                    st.c += conducting * rate * (t - side.reached(t));
                }
                st.c *= keep;
            }
            if let Some((rate, keep)) = self.recovery {
                st.w = st.w * keep + sign * rate * (t - side.excess(t));
            }
        } else {
            if let Some((_, keep, _)) = self.blocking {
                st.c *= keep;
            }
            if let Some((_, keep)) = self.recovery {
                st.w *= keep;
            }
        }
        st.c = st.c.clamp(-self.state_cap, self.state_cap);
        st.w = st.w.clamp(-self.state_cap, self.state_cap);
        (odd, scale * even)
    }

    /// [`Self::curve`] for a push-pull pair with blocking: each half's
    /// coupling capacitor charges from its own grid current and shifts
    /// that half toward cutoff, and the output is the difference of the two
    /// half-stages, `½ (F(v − c₊) − F(−v − c₋))` less its value at rest
    /// (the pair's even part, its mismatch, read unshifted). Equal shifts
    /// keep it odd: a balanced pair blocks without even orders.
    #[inline(always)]
    fn pair_curve(&self, st: &mut ClipState, u: f64, scale: f64) -> (f64, f64) {
        let v = u + st.w;
        let (a, _) = self.both(v - st.c);
        let (b, _) = self.both(-v - st.c2);
        let mut odd = 0.5 * (a - b);
        if st.c != 0.0 || st.c2 != 0.0 {
            let (ra, _) = self.both(-st.c);
            let (rb, _) = self.both(-st.c2);
            odd -= 0.5 * (ra - rb);
        }
        let odd = scale * odd + self.crossing(st, v, scale);
        let (f, g) = self.both(v);
        let even = 0.5 * (f + g);
        if let Some((rate, keep, _)) = self.blocking {
            let ta = v - st.c - 1.0;
            if ta > 0.0 {
                st.c += rate * (ta - self.pos.reached(ta));
            }
            let tb = -v - st.c2 - 1.0;
            if tb > 0.0 {
                st.c2 += rate * (tb - self.neg.reached(tb));
            }
            st.c = (st.c * keep).clamp(0.0, self.state_cap);
            st.c2 = (st.c2 * keep).clamp(0.0, self.state_cap);
        }
        if let Some((rate, keep)) = self.recovery {
            let t = v.abs() - 1.0;
            st.w *= keep;
            if t > 0.0 {
                let side = if v > 0.0 { &self.pos } else { &self.neg };
                st.w += v.signum() * rate * (t - side.excess(t));
            }
            st.w = st.w.clamp(-self.state_cap, self.state_cap);
        }
        (odd, scale * even)
    }

    #[inline(always)]
    fn block_even(&self, state: &mut (f64, f64), even: f64) -> f64 {
        if let Some((b0, a1)) = self.hpf {
            let y = b0 * (even - state.0) - a1 * state.1;
            *state = (even, y);
            y
        } else {
            even
        }
    }

    /// Certify `Z` for inputs reaching `|u| <= reach` (module docs).
    fn certify(&self, reach: f64) -> f64 {
        self.certify_at(reach, self.gin, true)
    }

    /// [`Self::certify`] at drive `gin`, past the reach too with `tail`
    /// (without it: inputs within full scale, the curve's argument within
    /// what they reach through the rail, the operating point and the load's
    /// midband gain).
    fn certify_at(&self, reach: f64, gin: f64, tail: bool) -> f64 {
        let cap = self.state_cap;
        let reach = match (&self.front, tail) {
            (Some(f), false) => (f.b_max + f.rho.max(1.0) * reach) / f.floor,
            _ => reach,
        };
        let span = reach
            + if self.blocking.is_some() { cap } else { 0.0 }
            + if self.recovery.is_some() { cap } else { 0.0 };
        let maxima = |hi: f64| {
            let mut odd: f64 = 0.0;
            let (mut emin, mut emax) = (f64::INFINITY, f64::NEG_INFINITY);
            let mut step: f64 = 0.0;
            let mut prev: Option<(f64, f64)> = None;
            for i in 0..=BOUND_GRID {
                let u = hi * i as f64 / BOUND_GRID as f64;
                let (f, g) = self.both(u);
                let (o, e) = (0.5 * (f - g), 0.5 * (f + g));
                odd = odd.max(o.abs());
                emin = emin.min(e);
                emax = emax.max(e);
                if let Some((po, pe)) = prev {
                    step = step.max((o - po).abs()).max((e - pe).abs());
                }
                prev = Some((o, e));
            }
            // Between grid points a value moves at most about one step.
            (odd + step, emin - step, emax + step)
        };
        let (mut odd, mut emin, mut emax) = maxima(span);
        if !self.crossover_only && tail {
            // It takes the stage's whole input (`full_input`), so past the
            // span too: there each side stays between its edge and its
            // limit, `edge ± slope h` (the knee's `S < 1`).
            let lim = |s: &Side, sign: f64| s.edge + sign * s.slope * s.headroom.max(0.0);
            let (p0, p1) = (self.pos.edge, lim(&self.pos, 1.0));
            let (m0, m1) = (self.neg.edge, lim(&self.neg, -1.0));
            let (plo, phi) = (p0.min(p1), p0.max(p1));
            let (mlo, mhi) = (m0.min(m1), m0.max(m1));
            odd = odd.max(0.5 * (phi - mlo).abs().max((plo - mhi).abs()));
            emin = emin.min(0.5 * (plo + mlo));
            emax = emax.max(0.5 * (phi + mhi));
        }
        let mut z = odd;
        if let Some(f) = &self.front {
            // A rail `s <= 1` scales the curve (`s F(u / s)`, within the
            // ranges above); an operating point `b` takes away the shifted
            // rest output and the slope it adds inside the edge; a load
            // divides the curve by `ρ` and adds its law's distortion, at
            // most `(σ + 1/ρ) sup |D|` (`σ` the smooth continuation's scale
            // at the emphasis's largest drive, `d ‖g‖₁`).
            if f.b_max > 0.0 {
                let bz = f.b_max / f.floor;
                let (mut rest, mut slope): (f64, f64) = (0.0, 0.0);
                for i in 0..=256 {
                    let b = bz * (2.0 * i as f64 / 256.0 - 1.0);
                    let (fb, gb) = self.both(b);
                    rest = rest.max(fb.abs()).max(gb.abs());
                    if b.abs() <= 1.0 {
                        slope = slope.max((poly(&self.coef, b).1 - self.slope0).abs());
                    }
                }
                z += rest + slope;
            }
            if f.emphasis.is_some() {
                let (mut sup, mut slope): (f64, f64) = (0.0, 0.0);
                for i in 0..=BOUND_GRID {
                    let v = 2.0 * i as f64 / BOUND_GRID as f64 - 1.0;
                    let (fv, dv) = poly(&self.coef, v);
                    sup = sup.max((fv - self.slope0 * v).abs());
                    slope = slope.max((dv - self.slope0).abs());
                }
                // Between grid points: at most about its slope times the
                // step, twice over for the slope's own change.
                sup += 2.0 * slope * 2.0 / BOUND_GRID as f64;
                let sigma = crate::harmonics_load::overdrive(gin * f.l1).1;
                z = z.max(z / f.rho) + (sigma + 1.0 / f.rho) * sup;
            }
            if let Some(cutoff) = &f.primary_cutoff {
                let side = if cutoff.polarity() > 0.0 {
                    &self.pos
                } else {
                    &self.neg
                };
                // Each half-wave evaluation is Lipschitz, and its absolute
                // loss is at most the edge swing. The DC blocker's L1 is
                // 2 b0. The rail is at most unity and cancels in the
                // Lipschitz bound. A followed core clamps its input and
                // bounds the interpolator by UP_REACH.
                let history = cutoff.path_l1();
                let input = if self.os.is_some() { UP_REACH } else { 1.0 };
                let lip = side.slope * cutoff.cutoff_lipschitz() * history * gin * input;
                // During a volume ramp the filter can still hold output
                // from a lower drive with greater makeup. The Lipschitz
                // term keeps that drive cancelled in the bound.
                let correction = if tail { side.edge.abs() } else { lip };
                let hp = self.hpf.map_or(1.0, |(b0, _)| 2.0 * b0);
                let down_l1 = self.os.as_ref().map_or(1.0, |os| os.down_l1);
                z += down_l1 * ((1.0 + hp) * correction + cutoff.bass_bound() * gin) / f.rho;
            }
        }
        for t in &self.tilt {
            // `(T − 1) s D_g`, `s <= 1`.
            let dc = if t.even {
                self.hpf.map_or(1.0, |(b0, _)| 2.0 * b0)
            } else {
                1.0
            };
            z += dc * (t.filter.l1_norm() + 1.0) * t.sup;
        }
        if self.blocking.is_some() {
            let (o, lo, hi) = maxima(cap);
            z += o;
            if self.pair {
                // `½ |F(a) − F(b)| <= max |F|`: the halves' even parts too,
                // on the span and at rest.
                z += emax.abs().max(emin.abs()) + hi.abs().max(lo.abs());
            }
            if let Some(f) = &self.family {
                // The change's odd part and its even part through the
                // blocker (at most twice its range).
                z += 3.0 * f.peak;
            }
        }
        if let Some(x) = &self.crossover {
            z += x.l1 * x.peak * (1.0 + 1e-3);
        }
        z += match self.hpf {
            Some((b0, _)) => b0 * (emax - emin),
            None => emax.abs().max(emin.abs()),
        };
        z
    }

    /// The amount its dry signal is replaced by (0 for the crossover error
    /// alone, which subtracts none).
    pub(crate) fn wet_amount(&self) -> f64 {
        if self.crossover_only {
            0.0
        } else {
            self.amount
        }
    }

    /// The layer's tilt on its distortion (module docs, "Tilt"): each
    /// tilted order's term through its own order's shelves at its
    /// harmonic's frequency, the orders whose filters are equal through one,
    /// and each set's `sup |D_g|` over the edge.
    fn tilt_filters(&self, l: &ChebyshevLayer, rate: f64) -> Vec<ClipTilt> {
        let Some(t) = l.tilt.as_ref() else {
            return Vec::new();
        };
        let mut sets: Vec<ClipTilt> = Vec::new();
        for k in (2..=self.top).filter(|&k| self.coef[k] != 0.0) {
            let Some(f) = TiltFilter::new(&t.order_shelves(k), k, rate) else {
                continue;
            };
            let even = self.hpf.is_some() && k.is_multiple_of(2);
            match sets.iter_mut().find(|g| g.even == even && g.filter == f) {
                Some(g) => g.coef[k] = self.coef[k],
                None => {
                    let mut coef = [0.0; LEN];
                    coef[k] = self.coef[k];
                    sets.push(ClipTilt {
                        filter: f,
                        even,
                        coef,
                        slope0: 0.0,
                        sup: 0.0,
                    });
                }
            }
        }
        for g in &mut sets {
            g.slope0 = poly(&g.coef, 0.0).1;
            g.sup = (0..=4096)
                .map(|i| g.distortion(2.0 * i as f64 / 4096.0 - 1.0).abs())
                .fold(0.0f64, f64::max)
                * (1.0 + 1e-3);
        }
        sets
    }

    /// The tilt's correction for the curve's drive `u` on rail `s`:
    /// `Σ_g (T_g − 1) s D_g` (module docs, "Tilt").
    #[inline(always)]
    fn tilted(&self, st: &mut ClipState, u: f64, makeup: f64) -> f64 {
        let s = st.rail.0;
        let (mut odd, mut even) = (0.0, 0.0);
        for (g, ts) in self.tilt.iter().zip(st.tilt.iter_mut()) {
            let d = makeup * s * g.distortion(u / s);
            let correction = g.filter.tick(ts, d) - d;
            if g.even {
                even += correction;
            } else {
                odd += correction;
            }
        }
        odd + self.block_even(&mut st.hp_tilt, even)
    }

    /// One base-rate step of the front: the envelopes on the grid swing
    /// (and the plate's on the load's current), the rail and operating
    /// point they hold this sample (`st.rail`), and the emphasised input.
    #[inline(always)]
    fn front_step(&self, f: &Front, st: &mut ClipState, xc: f64, gin: f64) -> f64 {
        let v = match &f.emphasis {
            Some(e) => e.tick(&mut st.emph[..e.stride()], xc),
            None => xc,
        };
        if let Some(dy) = &f.dynamics {
            let grid = (gin * xc.abs()).min(1.0);
            let plate = match &f.current {
                Some(c) => (gin * c.tick(&mut st.cur[..c.stride()], xc).abs()).min(1.0),
                None => grid,
            };
            st.rail = dy.envelopes(&mut st.env, Swing { plate, grid });
        }
        v
    }

    /// The curve for the drive `u` (the emphasised input times the drive)
    /// against the input's own `x`, on the rail and operating point of
    /// `st.rail` (module docs, "Load, sag and bias"), at drive `gin`.
    #[inline(always)]
    fn shaped(&self, st: &mut ClipState, u: f64, x: f64, gin: f64, makeup: f64) -> f64 {
        let (s, b) = st.rail;
        let inv = 1.0 / s;
        let bz = b * inv;
        let front = self.front.as_deref().filter(|f| f.emphasis.is_some());
        // The grid's drive: the input's own, and with a load the input at
        // the load's midband current limit (`ρ`), so a lower load clips
        // earlier and lower (module docs).
        let rho = front.map_or(1.0, |f| f.rho);
        let a = rho * (gin * x);
        let arg = bz + a * inv;
        let (mut odd, mut even) = self.curve(st, arg, makeup);
        let mut bass = 0.0;
        if let Some(cutoff) = front.and_then(|f| f.primary_cutoff.as_ref()) {
            let side = if cutoff.polarity() > 0.0 {
                &self.pos
            } else {
                &self.neg
            };
            let drive = gin * inv;
            let (current, voltage) = cutoff.tick(&mut st.primary, x, drive);
            let (coupled, shift) = cutoff.cutoff_shift(current, voltage);
            let raw = cutoff.bass(&mut st.primary, x, drive, current, voltage);
            bass = cutoff.block_bass(&mut st.primary, s * makeup * raw / rho);
            let driven = arg + coupled;
            // Apply only the incremental cutoff loss. The midband curve
            // already contains the original grid and plate swing limits.
            let p =
                makeup * (cutoff.cutoff_loss(arg, side) - cutoff.cutoff_loss(driven + shift, side));
            let n = makeup
                * (cutoff.cutoff_loss(-arg, side) - cutoff.cutoff_loss(-driven + shift, side));
            odd += 0.5 * (p - n);
            even += 0.5 * (p + n);
        }
        if bz != 0.0 {
            // `s F(b/s + u/s)` less the shifted rest output and the slope
            // the shift adds (inside the edge): the direct path stays
            // `F'(0) u` (the even part's rest goes through the blocker).
            let (fb, gb) = self.both(bz);
            odd -= makeup
                * if self.hpf.is_some() {
                    0.5 * (fb - gb)
                } else {
                    fb
                };
            let slope = poly(&self.coef, bz.clamp(-1.0, 1.0)).1 - self.slope0;
            odd -= makeup * slope * a.clamp(-s, s) / s;
        }
        // The rail scales the curve's output as its operating point moves.
        // Its filter history has already been normalized for drive follow.
        let z = s * (odd + self.block_even(&mut st.hp, even)) / rho + bass;
        let tilt = self.tilted(st, u, makeup);
        let Some(f) = front else {
            return z + tilt;
        };
        // The load's emphasis drives the distortion (the load law, its
        // smooth continuation where a low load takes it past the edge:
        // `crate::harmonics_load::overdrive`) in place of the grid's own
        // in-edge distortion; past the grid's edge its share falls with the
        // curve's slope there (1 at the edge, 0 clipped). Its drive is held
        // at what an input within full scale gives it.
        // Around the operating point `b`: `D_b(v) = F(b + v) − F(b) −
        // F'(b) v`, the point held to the edge (the load core's form).
        let (fb, sb) = poly(&self.coef, bz.clamp(-1.0, 1.0));
        let d_in = |v: f64| {
            let p = (bz + v).clamp(-1.0, 1.0);
            poly(&self.coef, p).0 - fb - sb * (p - bz.clamp(-1.0, 1.0))
        };
        // The emphasised drive mapped smoothly into the swing the operating
        // point leaves, `m = 1 − |b|`, as in `tube_dynamics_process::rail_arg_overdrive`.
        let u_max = gin * f.l1;
        let m = (1.0 - bz.abs()).max(crate::tube_dynamics::OVERDRIVE_M_FLOOR);
        let (wq, sc) = crate::harmonics_load::overdrive(u.clamp(-u_max, u_max) * inv / m);
        let wp = m * wq;
        let (p, mm) = (d_in(wp), d_in(-wp));
        let (q, r) = (d_in(a * inv), d_in(-a * inv));
        let law_scale = 0.5 * s * makeup;
        let odd = law_scale * (sc * (p - mm) - (q - r) / rho);
        let even = law_scale * (sc * (p + mm) - (q + r) / rho);
        let law = odd + self.block_even(&mut st.hp_law, even);
        if arg.abs() <= 1.0 {
            return z + law + tilt;
        }
        let h = 1e-4 * arg.abs();
        let (fp, _) = self.both(arg + h);
        let (fm, _) = self.both(arg - h);
        let edge = if arg > 0.0 {
            self.pos.slope
        } else {
            self.neg.slope
        };
        let w = ((fp - fm) / (2.0 * h) / edge.max(1e-12)).clamp(0.0, 1.0);
        z + w * law + tilt
    }

    /// The certified bound of the core's output `G / N` (before the amount),
    /// at the gain its bound is taken at ([`Self::bound_at`]).
    pub(crate) fn peak_bound(&self) -> f64 {
        self.peak * self.gout / self.bound_g
    }

    /// Driven by the drive follow: the clamped input, the excess of an over
    /// at unity ([`LayerKind::full_input`]).
    pub(crate) fn set_followed(&mut self) {
        if !self.crossover_only {
            self.followed = true;
        }
    }

    /// Its bound where the follow plays it at any gain from `g` to `g_hi`
    /// (`<= 1`, its drive `d g`, its output over `g`): for inputs within
    /// full scale, the curve's peak up to the higher drive over the lower
    /// gain (`sup |Z|` grows with the drive, `1/g` falls). For the follow's
    /// grid of offsets; the core keeps its own hold.
    pub(crate) fn bound_at(&mut self, g: f64, g_hi: f64) {
        if !self.followed || g.is_nan() || g <= 0.0 {
            return;
        }
        let d = self.gin * g_hi.max(g);
        let hold = if self.os.is_none() {
            1.0
        } else if d > 1.0 {
            GIBBS
        } else {
            let x = self.crossover.as_ref().map_or(0.0, |x| x.peak * x.l1);
            1.0 + SMOOTH_HOLD + 2.0 * (self.coef.iter().skip(2).map(|v| v.abs()).sum::<f64>() + x)
        };
        let reach = if self.os.is_some() { d * UP_REACH } else { d };
        self.peak = self.certify_at(reach, d, false) * hold;
        self.bound_g = g;
    }

    /// The curve's own output `G / N` for the clamped input `xc` (no dry
    /// signal subtracted, no amount), and the dry signal delayed with it.
    #[inline(always)]
    fn run(&self, st: &mut ClipState, xc: f64, g: f64) -> (f64, f64) {
        let gin = self.gin * g;
        let makeup = g.recip();
        // The curve's own input: the emphasised drive (its load) and the
        // rail and operating point this sample.
        let v = match &self.front {
            Some(f) => self.front_step(f, st, xc, gin),
            None => xc,
        };
        // Attenuate each new sample before it enters the return FIR.
        // The existing peak certificate still holds because this gain
        // is in [0, 1].
        let supply_gain = self
            .front
            .as_ref()
            .map_or(1.0, |f| 1.0 - f.supply_gain * (1.0 - st.rail.0));
        let Some(os) = &self.os else {
            let u = gin * v;
            let z = if self.crossover_only {
                self.crossing(st, u, makeup)
            } else {
                self.shaped(st, u, xc, gin, makeup)
            };
            let limit = self.peak * makeup;
            return ((supply_gain * z).clamp(-limit, limit) * self.gout, xc);
        };
        let (m, k) = (os.m, os.k);
        // The dry signal, `k` samples late.
        let dry_at = (st.dry_pos + UP_LEN - k) % UP_LEN;
        let dry = st.dry[dry_at];
        let g_then = st.gains[dry_at];
        st.dry[st.dry_pos] = xc;
        st.gains[st.dry_pos] = g;
        st.dry_pos = (st.dry_pos + 1) % UP_LEN;
        // Newest first.
        st.up_pos = (st.up_pos + UP_LEN - 1) % UP_LEN;
        st.up[st.up_pos] = v;
        st.up[st.up_pos + UP_LEN] = v;
        let emphasised = self.front.as_ref().is_some_and(|f| f.emphasis.is_some());
        if emphasised {
            st.upx[st.up_pos] = xc;
            st.upx[st.up_pos + UP_LEN] = xc;
        }
        let n = m * k + 1;
        let mut out = 0.0;
        for phi in 0..m {
            let taps = &os.phases[phi * (k + 1)..(phi + 1) * (k + 1)];
            let hist = &st.up[st.up_pos..st.up_pos + k + 1];
            let mut u = 0.0;
            for (h, x) in taps.iter().zip(hist) {
                u += h * x;
            }
            // A clipping curve takes all of it (certified over its whole
            // range); the crossover error alone reads within the reach.
            let z = if self.crossover_only {
                self.crossing(st, (gin * u).clamp(-self.reach, self.reach), makeup)
            } else {
                let ux = if emphasised {
                    let hist = &st.upx[st.up_pos..st.up_pos + k + 1];
                    taps.iter().zip(hist).map(|(h, x)| h * x).sum::<f64>()
                } else {
                    u
                };
                self.shaped(st, gin * u, ux, gin, makeup)
            };
            let z = supply_gain * z;
            st.down_pos = (st.down_pos + DOWN_LEN - 1) % DOWN_LEN;
            st.down[st.down_pos] = z;
            st.down[st.down_pos + DOWN_LEN] = z;
            if phi == 0 {
                let hist = &st.down[st.down_pos..st.down_pos + n];
                for (h, z) in os.h.iter().zip(hist) {
                    out += h * z;
                }
            }
        }
        // Held within its bound (module docs, "Bound").
        let limit = self.peak / g_then;
        (out.clamp(-limit, limit) * self.gout, dry)
    }
}

impl ClipCore {
    /// Whether its load's emphasis drives it (a load-following layer).
    #[cfg(test)]
    pub(crate) fn emphasised(&self) -> bool {
        self.front.as_ref().is_some_and(|f| f.emphasis.is_some())
    }

    /// Whether it runs sag or bias.
    pub(crate) fn dynamic(&self) -> bool {
        self.front.as_ref().is_some_and(|f| f.dynamics.is_some())
    }

    /// The rail and operating point its sag and bias play now (`None`:
    /// neither is on), as a sag/bias layer reports them
    /// ([`crate::harmonics::Harmonics::live_layers`]).
    pub(crate) fn operating_point(&self, st: &ClipState) -> Option<(f64, f64)> {
        let dy = self.front.as_ref()?.dynamics.as_ref()?;
        Some(if dy.uses_shared_plate() {
            st.rail
        } else {
            dy.operating_point(&st.env)
        })
    }

    pub(crate) fn supply_state<'a>(
        &'a self,
        state: &'a mut ClipState,
    ) -> Option<(&'a DynamicsCore, &'a mut DynamicsState)> {
        let dy = self.front.as_ref()?.dynamics.as_ref()?;
        Some((dy, &mut state.env))
    }

    /// Hold the small-signal gain at `linear` (`1 +` [`LayerKind::rest_gain`]):
    /// the drive follow's, the configured layer's at the reference, so the
    /// volume moves the drive and an inverse gain after it, never the
    /// stage's own gain ([`crate::harmonics::follow`]). The curve's output
    /// scale changes with it, the bound with it.
    pub(crate) fn hold_linear(&mut self, linear: f64) {
        let x = self.crossover.as_ref().map_or(0.0, |x| x.slope0 * x.dc);
        let slope = self.gin * (self.slope0 + x);
        if self.crossover_only || self.amount <= 0.0 || slope.abs() < 1e-12 {
            return;
        }
        let gout = ((linear - 1.0) / self.amount + 1.0) / slope;
        if gout.is_finite() && gout > 0.0 {
            self.gout = gout;
        }
    }

    /// `a (G / N − x_d)` with the drive times `g` (the follow's; 1 held):
    /// the curve of `d g x` over `N g`. The inverse gain is applied before
    /// the output filter history so a moving drive leaves the dry signal
    /// aligned and does not rescale a filter tail.
    #[inline(always)]
    pub(crate) fn tick_gain(&self, st: &mut ClipState, xc: f64, g: f64) -> f64 {
        let (y, dry) = self.run(st, xc, g);
        if self.crossover_only {
            return self.amount * y;
        }
        self.amount * (y - dry)
    }
}

impl LayerKind for ClipCore {
    type State = ClipState;

    /// `a (G / N − x_d)`: the curve against the delayed dry signal (the
    /// crossover error alone, `a G / N`, inside the edge).
    #[inline(always)]
    fn tick(&self, st: &mut ClipState, xc: f64) -> f64 {
        self.tick_gain(st, xc, 1.0)
    }

    /// With the drive following the volume: the follow's gain `g` on the
    /// curve's drive (`d g`), the dry signal unscaled
    /// ([`ClipCore::tick_gain`]).
    #[inline(always)]
    fn tick_follow(&self, st: &mut ClipState, xc: f64, i: usize, g: &FollowRamp) -> f64 {
        self.tick_gain(st, xc, g.get(i)[0])
    }

    #[inline(always)]
    fn tick_pair_follow(
        &self,
        st0: &mut ClipState,
        st1: &mut ClipState,
        xc: [f64; 2],
        i: usize,
        g: &FollowRamp,
    ) -> (f64, f64) {
        let g = g.get(i)[0];
        (self.tick_gain(st0, xc[0], g), self.tick_gain(st1, xc[1], g))
    }

    fn split(&self) -> Split {
        Split::Fixed {
            linear: if self.crossover_only {
                0.0
            } else {
                self.amount
            },
            delayed: 0.0,
            residual: self.amount * self.peak_bound(),
        }
    }

    fn reach_bound(&self) -> Option<f64> {
        // The crossover error alone holds by itself; it reads the input as
        // far as the stage's reach takes it, as the bank's curve does.
        self.crossover_only.then_some(0.0)
    }

    fn full_input(&self) -> bool {
        // Its curve runs past the edge (its output held) and it subtracts
        // its own dry signal: given all of the input, the layer mixes the
        // configured dry fraction with the held wet output. Driven by the
        // follow it takes the clamped input (`followed`).
        !self.crossover_only && !self.followed
    }

    fn margin(&self) -> f64 {
        // Rounding in the filters (the grid margin is in the bound).
        1e-9
    }

    fn steady_tone(&self, _rate: f64, _freq: f64, _amp: f64) -> Option<ToneSpectrum> {
        // Not a polynomial past the edge: simulated.
        None
    }

    fn readout_cost(&self, _rate: f64) -> f64 {
        // The filters and up to four curve points per sample: about a
        // quarter of a tape layer per factor. A crossover-only core (a load
        // or dynamic layer's crossing) runs one curve point and no load
        // law: timed, it adds about a sixteenth per factor (pp_amp's
        // readout, 0.32 s without its crossing and 0.36 s with it).
        let per = if self.crossover_only { 0.0625 } else { 0.25 };
        per * self.factor() as f64
    }

    fn readout_settle_s(&self) -> f64 {
        // Its blocker, and a blocking shift's recovery.
        crate::harmonics::READOUT_SETTLE_SECONDS.max(self.settle_s)
    }

    fn presettle(&self, st: &mut ClipState, xc: &[f64]) {
        self.presettle_at(st, xc, 1.0);
    }

    fn presettle_at(&self, st: &mut ClipState, xc: &[f64], g: f64) {
        // Its sag and bias envelopes on the grid swing at the drive now (and
        // the plate's on the load's current, its filter settled on the loop
        // first), as a sag/bias layer's.
        let Some(f) = self.front.as_deref() else {
            return;
        };
        let Some(dy) = &f.dynamics else {
            return;
        };
        let env = self.gin * g;
        match &f.current {
            Some(c) => {
                let mut z = [0.0; EMPHASIS_STATES];
                let z = &mut z[..c.stride()];
                // At least a second of the loop at any rate it runs at.
                let n = xc.len().max(1);
                let passes = (768_000.0 / n as f64).ceil().clamp(1.0, 1e6) as usize;
                for _ in 0..passes {
                    for &x in xc {
                        c.tick(z, x);
                    }
                }
                let i: Vec<f64> = xc.iter().map(|&x| c.tick(z, x)).collect();
                dy.presettle_load(&mut st.env, xc, env, &i);
            }
            None => dy.presettle_env(&mut st.env, xc, env),
        }
    }

    fn rest_gain(&self) -> f64 {
        let x = self.crossover.as_ref().map_or(0.0, |x| x.slope0 * x.dc);
        if self.crossover_only {
            return self.amount * self.gout * self.gin * x;
        }
        self.amount * (self.gout * self.gin * (self.slope0 + x) - 1.0)
    }

    #[inline]
    fn end_block(&self, st: &mut ClipState) {
        for v in [
            &mut st.c,
            &mut st.c2,
            &mut st.m,
            &mut st.w,
            &mut st.shelf.0,
            &mut st.shelf.1,
            &mut st.hp.0,
            &mut st.hp.1,
            &mut st.hp_law.0,
            &mut st.hp_law.1,
            &mut st.hp_tilt.0,
            &mut st.hp_tilt.1,
        ] {
            // Decayed tails flush; a state an extreme input left non-finite
            // starts over.
            if !(v.abs() >= FLUSH && v.is_finite()) {
                *v = 0.0;
            }
        }
        if let Some(cutoff) = self.front.as_ref().and_then(|f| f.primary_cutoff.as_ref()) {
            cutoff.flush(&mut st.primary);
        }
        for t in &mut st.tilt {
            t.flush();
        }
    }
}

#[cfg(test)]
#[path = "harmonics_clip_tests.rs"]
mod tests;

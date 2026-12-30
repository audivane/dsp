//! The voltage-driven transformer core of a flux layer
//! ([`audivane_protocol::TransformerCore`]; the physics is in the protocol's
//! `flux_link` module docs).
//!
//! # Loop
//!
//! In units where `b = 1` is the knee flux and the magnetising current has
//! slope 1 at the operating point (the output stage's small-signal `L_p`),
//! the source drives the primary through its impedance `R_s`, the flux is
//! the winding voltage low-passed at the bass corner `f_L`, and the
//! magnetising current `m(b) / r` drops across `R_s`:
//!
//! ```text
//! b = r · ω_L / (s + ω_L) · C (x − (m(b) − b) / r),
//! ```
//!
//! `r = f_sat / f_L`, `m` the normalised magnetisation curve (with memory:
//! hysteresis), `C` the linked load's flux-path correction (the primary
//! voltage over the source-side one, against the nominal resistive load's;
//! 1 there and on its own). `C` acts on the layer's whole output, its
//! response to the nonlinear current included, so the core sees the
//! loaded primary it would in the circuit. The layer's output is
//!
//! - linked to an output stage: the source-side voltage
//!   `y = x − (m(b) − b) / r`; the stage's network turns it into the primary
//!   and load voltages (its own `L_p` is the linear part `b / r`);
//! - on its own (a winding of its own, as an interstage): the primary
//!   voltage `x − m(b) / r`, whose linear part is the primary inductance's
//!   high pass, `−3 dB` at `f_L`, no DC.
//!
//! The flux low pass is the backward-Euler (implicit) section
//! `b[n] = (1 − c) b[n−1] + c r u[n]`, `c = 1 − e^{−ω_L / f_s}` (its pole
//! matched). `C` is a minimum-phase fit ([`OutputFilter`]) whose output
//! is `c₀ u[n] + P` (`c₀` its first sample, `P` what its past already
//! commits), so every sample solves
//!
//! ```text
//! F(b) = (1 − c c₀) b + c c₀ m(b) − ((1 − c) b[n−1] + c r (c₀ x[n] + P)) = 0
//! ```
//!
//! (a fit needs `c₀ > 0` and `c c₀ < 1`, checked at build), strictly
//! increasing in `b`, with a safeguarded Newton iteration inside a bracket
//! that always holds the root (`m' >= s_min > 0` on every branch gives the
//! far end). It never fails to return a value inside the bracket, so it
//! cannot wedge or produce NaN. Hard saturation is the same equation: past
//! the knee `m` grows steeply, the drop across the source impedance pulls
//! the winding voltage down and the flux stops near saturation, as in the
//! circuit. The path filter then takes the sample's output.
//!
//! # Curve
//!
//! The material's reversible curve against total flux `t` (saturation at 1,
//! initial slope 1) is the Frohlich-Kennelly law generalised by a knee
//! order `k` (Jiles, "Introduction to Magnetism and Magnetic Materials",
//! ch. 4; `k = 1` is Frohlich's `B = H / (α + β |H|)`, the classic fit of
//! transformer iron and the form of the single-ended triode reference):
//!
//! ```text
//! H(t) = t / (1 − |t|^k)^(1/k),     H'(t) = (1 − |t|^k)^(−1 − 1/k),
//! ```
//!
//! The smooth law uses `H(t) = atanh(t)` and `H'(t) = 1 / (1 − t²)`,
//! as in the push-pull triode circuit. Both continue as a straight line
//! when their slope reaches the air-core slope `A` (`μ_i / μ_0`).
//! Their permeability falls steadily with flux (the Hanna
//! curve), so a core biased off centre is asymmetric to first order and
//! makes mostly H2, about 20 dB over its H3, rising 1 dB per dB and 12 dB
//! per octave toward the bass. On top
//! of it, the irreversible part: a Preisach operator whose density depends
//! only on the loop's width `α − β` and is uniform for widths up to
//! `D = 2 b_h` (hysterons with small coercive fields at every flux, so a
//! biased core's minor loops are hysteretic too), exact for the Rayleigh law
//! on small loops (Bertotti, "Hysteresis in Magnetism", ch. 9). Its Everett
//! function is `E(Δ) = (η/2) Δ²` for `Δ <= D` and `η D (Δ − D/2)` beyond:
//! from a reversal `(t_r, p_r)` travelling `s`, `p = p_r − s E(|t − t_r|)`;
//! the virgin curve `p = −sign(t) η (t²` up to `D/2`, `D|t| − D²/4` beyond`)`;
//! Madelung's rules close minor loops (a stack of reversals, at most
//! [`STACK`] deep; past that the oldest pair is forgotten). `η D = ρ_R`, so
//! a large loop's permeability rises by up to `1 / (1 − ρ_R)` and
//! `q = p + ρ_R t` stays within `±η b_h²`: the loop's width. Small loops
//! have an area growing as the flux cubed: H3 falls about 1 dB per dB of
//! level at low levels, where the cubic term gives 2. An air gap `g` (its reluctance
//! over the iron's at the operating point) adds `g H'(t₀) t` to the current;
//! the standing flux `t₀ = dc_bias` sets the operating point. Normalised:
//!
//! ```text
//! m(b) = (g H'(t₀)(t₀ + b) + H(t₀ + b) + p(t₀ + b) − h₀) / S,     S = g H'(t₀) + H'(t₀).
//! ```
//!
//! # Bound
//!
//! Each sample's flux and path are held within limits a steady signal
//! within the design level never reaches, so the solve above is the
//! circuit there and the limits only catch what a loaded, saturated loop
//! would otherwise feed back without end.
//!
//! - On its own (`C = 1`): a cap `|m| <= r g` (`g` the drive follow's gain
//!   in front, 1 without it). Backward Euler keeps `m[n] <= r g x[n]`
//!   whenever the flux rises (and the mirror), so for inputs within
//!   `±g` the cap never bites, and the path `−m / r` is within `±g`:
//!   `R = 1`.
//! - Linked: the flux stays in `[b₋, b₊]` with
//!   `m_a(b₊) = s U + W`, `m_a(b₋) = −s U − W` (`m_a` the anhysteretic
//!   curve, `W` the hysteresis's widest swing, `s = r g`), the reach of an
//!   output up to [`DESIGN_Y`] times full scale through the path filter:
//!   `U = c₀ + (‖C‖₁ − c₀) DESIGN_Y`. The interval is tabulated against
//!   `s` (8 points per octave, the point below taken: a subset of the
//!   exact one). The path `(b − m) / r` over it is within
//!   `max |m_a(b) − b| + W` over `r`, on a grid of [`BOUND_GRID`] points
//!   plus its Lipschitz margin; it is clamped to that range's largest over
//!   the follow's gains up to [`LIMIT_UP_TO`] (`p_lim`), so a quiet core
//!   driven hard by the follow is held to its loud range, not the wide
//!   one its small `s` gives. `R` is the smaller of the range at `g = 1`
//!   and `p_lim`.
//!
//! The drive follow passes its gain to the core, so the limits are those
//! of the drive it applies; the flux is the core's own (never rescaled),
//! so a volume drop leaves the stored flux to decay through the winding
//! instead of multiplying it by the drop's makeup gain.
//!
//! # DC
//!
//! A biased core's asymmetric current and a core's remanence after a loud
//! passage are DC in the source's terms; the winding removes it. On its
//! own the layer's output is the winding's (no DC by construction); linked,
//! the output stage's primary inductance removes it. Neither runs through
//! the stage's DC blocker.
//!
//! # Aliasing
//!
//! No ADAA: the nonlinearity acts on the flux, which the loop low-passes at
//! `f_L`, so its harmonics are those of the bass. Gently driven it is
//! alias-free at every rate; in hard saturation the magnetising-current
//! spikes are as wide as the saturated core's time constant and fold at
//! base rates (the readout's alias probe, a 20 kHz tone, does not reach it).
//!
//! # Readouts
//!
//! A linked core, and one on its own when a period is under 64 samples,
//! runs the tone through the audio path itself ([`XfCore::tick_gain`], the
//! follow's gain and the limits included) over a window of whole periods,
//! at the rate (a linked core at most 96 kHz, its path refitted there),
//! from the linear periodic flux, until consecutive 20 ms runs agree to
//! `1e-10` of the level (at most [`SIM_MAX_SECONDS`]). Otherwise a steady
//! tone runs one period on a grid of `M` points (`M = rate / f` rounded,
//! held within 64..=2048, the low pass at that grid's rate): from the
//! linear periodic solution, period by period with Aitken's extrapolation
//! on the flux at the period's start, until it repeats, then its DFT.
//! Calibration solves `r` for the target H3 on a 512-point grid, refined
//! on a 4096-point one, into the nominal load (rate independent, so a
//! layer is the same core at every output rate).

use crate::harmonics::output_stage::design::fit_min_phase;
use crate::harmonics::output_stage::{OutputFilter, Response, stage_key};
use crate::{Complex64, math::db::lin_to_db};
use audivane_protocol::flux_link::TransformerMagnetization;
use audivane_protocol::output_stage::OutputStage;
use audivane_protocol::{CoreMaterial, TransformerCore};
use std::f64::consts::TAU;
use std::sync::{Arc, Mutex, MutexGuard};

/// Deepest reversal memory of the hysteresis (pairs dropped from the
/// bottom past it).
pub(crate) const STACK: usize = 32;
/// Flux-path states per channel (the output stage's taps' history and one
/// per pole).
const PATH_STATES: usize = 4 + crate::harmonics::output_stage::MAX_POLES;
/// Points of the bound's grid.
const BOUND_GRID: usize = 4096;
/// Newton iterations per sample at most (bisection steps between).
const MAX_ITER: usize = 40;
/// The calibration grids, points per period: the search, then its
/// refinement.
const CAL_POINTS: usize = 512;
const CAL_FINE_POINTS: usize = 4096;
/// The readout grid's range, points per period.
const TONE_MIN_POINTS: usize = 64;
const TONE_MAX_POINTS: usize = 2048;
/// The band the load correction follows, Hz (held flat outside it: the
/// flux above it is too small to matter, and below it the load is
/// resistive).
const PATH_LO_HZ: f64 = 5.0;
const PATH_HI_HZ: f64 = 2_000.0;
/// Outputs up to this many times full scale pass the linked core's flux
/// path without reaching its limits (module docs, "Bound").
const DESIGN_Y: f64 = 1.5;
/// The linked path's limit covers its drive up to this many times the
/// calibrated one.
const LIMIT_UP_TO: f64 = 1_000.0;
/// Longest a readout tone is simulated, seconds.
const SIM_MAX_SECONDS: f64 = 6.0;
/// States below this are flushed (2^-100, as elsewhere).
const FLUSH_BELOW: f64 = crate::FLUSH_BELOW_2_POW_MINUS_100;

/// A material's curve and hysteresis (module docs, "Curve").
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Material {
    /// Knee order `k` (1: Frohlich; larger: squarer).
    pub knee: i32,
    /// Irreversible part: the Rayleigh coefficient `η` (normalised) and
    /// the flux `b_h` the Rayleigh region reaches.
    pub rayleigh: f64,
    pub rayleigh_to: f64,
    /// Air-core slope `A = μ_i / μ_0` past saturation.
    pub air: f64,
}

/// The table, archetype estimates. Knee: the steels follow Frohlich's law
/// (`k = 1`), nickel-iron and amorphous ribbon have squarer curves (2), 80 %
/// nickel and nanocrystalline the squarest (3). Irreversible part: the
/// Rayleigh coefficient in these units is `ν B_sat / μ_i²` (Rayleigh's
/// `μ = μ_i + ν H`): the low-level loop's area per flux cubed, what sets a
/// quiet core's H3. It is set from the materials' data on its own, not from
/// the loop width: silicon steel about 6 (non-oriented, with its lower
/// initial permeability, about 8), 50 % nickel and amorphous ribbon about a
/// quarter to a sixth of that (their initial permeability is several times
/// higher for a similar `ν`), 80 % nickel and nanocrystalline ribbon about
/// a tenth. The Rayleigh region `b_h` follows the coercivity relative to
/// the initial permeability (`H_c μ_i / B_sat`), narrowest for the
/// high-permeability alloys. The saturation flux itself (1.5, 1.7, 1.5,
/// 0.75, 1.5 and 1.2 T) is folded into the core size `r`.
pub(crate) fn material(m: CoreMaterial) -> Material {
    let (knee, rayleigh, rayleigh_to, air) = match m {
        CoreMaterial::NonOrientedSteel => (1, 8.0, 0.05, 600.0),
        CoreMaterial::GrainOrientedSteel => (1, 6.25, 0.04, 1_000.0),
        CoreMaterial::Nickel50 => (2, 1.5, 0.02, 4_000.0),
        CoreMaterial::Nickel80 => (3, 0.6, 0.01, 20_000.0),
        CoreMaterial::Amorphous => (2, 1.0, 0.02, 8_000.0),
        CoreMaterial::Nanocrystalline => (3, 0.6, 0.008, 30_000.0),
    };
    Material {
        knee,
        rayleigh,
        rayleigh_to,
        air,
    }
}

/// The normalised curve at the operating point (module docs, "Curve").
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Curve {
    magnetization: TransformerMagnetization,
    knee: i32,
    /// Where the curve hands over to the air line, and its value there.
    air_from: f64,
    air_h: f64,
    air: f64,
    /// Gap term's slope (`g H'(t₀)`).
    gap: f64,
    /// Standing flux `t₀`.
    bias: f64,
    /// `η`, `b_h`.
    eta: f64,
    hyst_to: f64,
    /// `h₀` (the current at rest, hysteresis included) and `1 / S`.
    h0: f64,
    inv_s: f64,
}

impl Curve {
    pub(crate) fn new(core: &TransformerCore) -> Self {
        let m = material(core.material);
        let mut c = Self {
            magnetization: core.magnetization,
            knee: m.knee,
            air_from: 1.0,
            air_h: 0.0,
            air: m.air,
            gap: 0.0,
            bias: core.dc_bias,
            // Scaled, its permeability rise `2 η b_h` held below 0.9 (the
            // curve stays monotonic on every branch).
            eta: (core.hysteresis * m.rayleigh).min(0.9 / (2.0 * m.rayleigh_to)),
            hyst_to: m.rayleigh_to,
            h0: 0.0,
            inv_s: 1.0,
        };
        // The air line starts where the reversible slope reaches A.
        let k = f64::from(m.knee);
        c.air_from = match c.magnetization {
            TransformerMagnetization::Material => (1.0 - m.air.powf(-k / (k + 1.0))).powf(1.0 / k),
            TransformerMagnetization::Smooth => (1.0 - m.air.recip()).sqrt(),
        };
        c.air_h = c.knee(c.air_from).0;
        let s0 = c.rev(core.dc_bias).1;
        c.gap = core.gap * s0;
        c.inv_s = 1.0 / (c.gap + s0);
        c.h0 = c.gap * core.dc_bias + c.rev(core.dc_bias).0 + c.virgin(core.dc_bias).0;
        c
    }

    /// `(1 − t^k)^(−1/k)` at `t >= 0` below the air line.
    #[inline(always)]
    fn root(&self, t: f64) -> f64 {
        match self.knee {
            1 => 1.0 / (1.0 - t),
            2 => 1.0 / (1.0 - t * t).sqrt(),
            3 => 1.0 / (1.0 - t * t * t).cbrt(),
            k => (1.0 - t.powi(k)).powf(-1.0 / f64::from(k)),
        }
    }

    #[inline(always)]
    fn knee(&self, t: f64) -> (f64, f64) {
        match self.magnetization {
            TransformerMagnetization::Material => {
                let q = self.root(t);
                (t * q, q.powi(self.knee + 1))
            }
            TransformerMagnetization::Smooth => (t.atanh(), (1.0 - t * t).recip()),
        }
    }

    /// `(H(t), H'(t))`, odd in `t`.
    #[inline(always)]
    fn rev(&self, t: f64) -> (f64, f64) {
        let a = t.abs();
        let (h, d) = if a <= self.air_from {
            self.knee(a)
        } else {
            (self.air_h + self.air * (a - self.air_from), self.air)
        };
        (h.copysign(t), d)
    }

    /// The virgin curve `(p, dp/dt)` at `t`.
    #[inline(always)]
    fn virgin(&self, t: f64) -> (f64, f64) {
        let a = t.abs();
        let d = 2.0 * self.hyst_to;
        if a <= 0.5 * d {
            (-self.eta * t * a, -2.0 * self.eta * a)
        } else {
            (
                -self.eta * (d * a - 0.25 * d * d) * t.signum(),
                -self.eta * d,
            )
        }
    }

    /// The Everett function `(E(Δ), E'(Δ))`, `Δ >= 0`.
    #[inline(always)]
    fn everett(&self, delta: f64) -> (f64, f64) {
        let d = 2.0 * self.hyst_to;
        if delta <= d {
            (0.5 * self.eta * delta * delta, self.eta * delta)
        } else {
            (self.eta * d * (delta - 0.5 * d), self.eta * d)
        }
    }

    /// `m_a(b)` and its slope: the curve with the irreversible part's
    /// linear trend `−ρ_R t` and without its bounded rest `q`.
    #[inline(always)]
    fn anhysteretic(&self, b: f64) -> (f64, f64) {
        let t = self.bias + b;
        let (h, d) = self.rev(t);
        let (h0, _) = self.rev(self.bias);
        let rho = 2.0 * self.eta * self.hyst_to;
        (
            (self.gap * b + h - h0 - rho * b) * self.inv_s,
            (self.gap + d - rho) * self.inv_s,
        )
    }

    /// The hysteresis's widest swing, `2W / S`.
    fn hyst_span(&self) -> f64 {
        2.0 * self.eta * self.hyst_to * self.hyst_to * self.inv_s
    }

    /// The least slope `m` can have on any branch.
    fn min_slope(&self) -> f64 {
        let mut least = f64::INFINITY;
        for i in 0..=4096 {
            let t = 2.0 * i as f64 / 4096.0;
            least = least.min(self.rev(t).1);
        }
        // The grid can miss the dip between points by at most this.
        (self.gap + 0.98 * least - 2.0 * self.eta * self.hyst_to) * self.inv_s
    }
}

/// Per-channel hysteresis memory (module docs, "Curve").
#[derive(Clone, Copy, Debug)]
pub(crate) struct Hyst {
    /// Total flux and the hysteresis current now.
    u: f64,
    p: f64,
    /// Direction of travel (+1, −1; 0 before any).
    dir: f64,
    len: usize,
    stack: [(f64, f64); STACK],
}

impl Default for Hyst {
    fn default() -> Self {
        Self {
            u: 0.0,
            p: 0.0,
            dir: 0.0,
            len: 0,
            stack: [(0.0, 0.0); STACK],
        }
    }
}

impl Hyst {
    /// At rest at the standing flux, magnetised up the virgin curve.
    fn at_rest(c: &Curve) -> Self {
        let u = c.bias;
        Self {
            u,
            p: c.virgin(u).0,
            // Reached travelling away from zero (either sign of bias).
            dir: if u == 0.0 { 0.0 } else { u.signum() },
            ..Self::default()
        }
    }

    /// The reversal the branch to `u` travelling `s` starts from, given a
    /// reversal now (`turn`): `(index, virgin)` with `index` into the
    /// entries (the stack, then the turn point when `turn`).
    #[inline(always)]
    fn active(&self, s: f64, u: f64, turn: bool) -> (usize, bool) {
        let n = self.len + usize::from(turn);
        if n == 0 {
            return (0, true);
        }
        let at = |i: usize| {
            if i == self.len {
                self.u
            } else {
                self.stack[i].0
            }
        };
        let mut j = n - 1;
        loop {
            if j >= 1 {
                if s * (u - at(j - 1)) >= 0.0 {
                    if j == 1 {
                        return (0, true);
                    }
                    j -= 2;
                    continue;
                }
                return (j, false);
            }
            // j == 0: the first reversal, reached up the virgin curve;
            // its mirror closes onto the virgin curve again.
            return (0, s * (u + at(0)) >= 0.0);
        }
    }

    /// `(p, dp/dt)` at the total flux `u` travelling `s` from now.
    #[inline(always)]
    fn eval(&self, c: &Curve, s: f64, u: f64) -> (f64, f64) {
        let turn = self.dir != 0.0 && s != self.dir;
        let (j, v) = self.active(s, u, turn);
        if v {
            return c.virgin(u);
        }
        let (ur, pr) = if turn && j == self.len {
            (self.u, self.p)
        } else {
            self.stack[j]
        };
        let (e, de) = c.everett((u - ur).abs());
        (pr - s * e, -de)
    }

    /// Move to `u` travelling `s` (after the solve).
    #[inline(always)]
    fn commit(&mut self, c: &Curve, s: f64, u: f64) {
        if u == self.u {
            return;
        }
        let turn = self.dir != 0.0 && s != self.dir;
        let (p, _) = self.eval(c, s, u);
        if turn {
            if self.len == STACK {
                // Forget the oldest pair (keeps the alternation).
                self.stack.copy_within(2.., 0);
                self.len -= 2;
            }
            self.stack[self.len] = (self.u, self.p);
            self.len += 1;
        }
        let (j, v) = self.active(s, u, false);
        self.len = if v { 0 } else { j + 1 };
        self.dir = s;
        self.u = u;
        self.p = p;
    }
}

/// Per-channel state of a transformer core.
#[derive(Clone, Copy, Debug)]
pub(crate) struct XfState {
    ready: bool,
    /// AC flux and the curve's value there.
    b: f64,
    m: f64,
    hyst: Hyst,
    path: [f64; PATH_STATES],
}

impl Default for XfState {
    fn default() -> Self {
        Self {
            ready: false,
            b: 0.0,
            m: 0.0,
            hyst: Hyst::default(),
            path: [0.0; PATH_STATES],
        }
    }
}

/// The flux-path corrections by output stage and rate.
type Key = (String, u64);
static PATHS: Mutex<crate::harmonics::readouts::sim::Lru<Key, Arc<OutputFilter>>> =
    Mutex::new(crate::harmonics::readouts::sim::Lru::new(16));

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Empty the cache.
pub(crate) fn clear_cache() {
    lock(&PATHS).clear();
}

/// The linked load's flux-path correction at `rate` (module docs, "Loop";
/// `None` into a resistive load): the core's flux path into the stage's
/// real load, `H_p(s) / s` with `H_p = Z_A / (R_s + Z_A)` the primary
/// divider, over the nominal one `(R / (R_s + R)) / (s + ω_L)`. Minimum
/// phase (a passive divider), so its magnitude fixes it. Cached; off the
/// audio thread.
pub(crate) fn flux_path(
    stage: &OutputStage,
    corner_hz: f64,
    rate: f64,
) -> Result<Option<Arc<OutputFilter>>, String> {
    let resp = Response::new(stage)?;
    let (rs, r) = (stage.source_ohm, stage.nominal_ohm);
    let hr = r / (rs + r);
    let wl = TAU * corner_hz;
    let ratio = |f: f64| {
        let s = Complex64::new(0.0, TAU * f);
        let za = resp.driven_impedance(f);
        let hp = za / (rs + za);
        (hp * (s + wl) / (s * hr)).norm()
    };
    let (lo, hi) = (ratio(PATH_LO_HZ), ratio(PATH_HI_HZ));
    // Flat (a resistive nominal load): no filter.
    let flat = (0..64).all(|i| {
        let f = PATH_LO_HZ * (PATH_HI_HZ / PATH_LO_HZ).powf(i as f64 / 63.0);
        (ratio(f) - 1.0).abs() < 1e-4
    });
    if flat {
        return Ok(None);
    }
    let key = (
        format!("{} {}", corner_hz.to_bits(), stage_key(stage)),
        rate.to_bits(),
    );
    if let Some(f) = lock(&PATHS).get_mut(&key) {
        return Ok(Some(f.clone()));
    }
    let t = |f: f64| {
        let m = if f <= PATH_LO_HZ {
            lo
        } else if f >= PATH_HI_HZ {
            hi
        } else {
            ratio(f)
        };
        Complex64::new(m, 0.0)
    };
    let f = Arc::new(fit_min_phase(&t, rate)?);
    if f.stride() > PATH_STATES {
        return Err(format!("its flux path has {} states", f.stride()));
    }
    Ok(Some(
        lock(&PATHS).get_or_insert_with(key, || f.clone()).clone(),
    ))
}

/// A calibrated transformer core at one rate.
#[derive(Clone, Debug)]
pub(crate) struct XfCore {
    curve: Curve,
    /// `r = f_sat / f_L`, `1 / r`.
    r: f64,
    inv_r: f64,
    /// The low pass's `c` at the rate and its bass corner.
    c: f64,
    corner_hz: f64,
    /// Least slope of `m` on any branch.
    s_min: f64,
    /// Linked to the output stage (module docs, "Loop"): its output is the
    /// source-side voltage, the stage's network applies the winding.
    linked: bool,
    /// The linked load's flux-path correction `C` on the layer's output,
    /// its first sample `c₀`, and the stage it was fitted for (the
    /// readouts refit it at their rate).
    path: Option<Arc<OutputFilter>>,
    c0: f64,
    stage: Option<Arc<OutputStage>>,
    /// The flux interval against scale (linked; module docs, "Bound").
    interval: Option<Arc<Interval>>,
    /// The design level `U` the interval is sized for.
    u: f64,
    /// Most the linked path may reach at any drive (module docs, "Bound").
    p_lim: f64,
    /// The bound's residual `R`.
    residual: f64,
    /// The winding form in series can take more than its nominal input.
    series_input: bool,
}

/// The backward-Euler pole for `corner_hz` at `rate`.
fn pole_c(corner_hz: f64, rate: f64) -> f64 {
    -(-TAU * corner_hz / rate).exp_m1()
}

/// Points per octave and range of the interval's table, as scale over `r`.
const INTERVAL_PER_OCTAVE: f64 = 8.0;
const INTERVAL_FROM: f64 = 1e-7;
const INTERVAL_TO: f64 = 1e3;

/// A linked core's flux interval `[b_lo(s), b_hi(s)]` against its scale
/// `s = r g` (`g` the follow's gain in front), on a log grid; between
/// points the one below (a subset of the exact interval, which grows with
/// `s`). Below the grid: no flux.
#[derive(Debug)]
pub(crate) struct Interval {
    log_s0: f64,
    inv_step: f64,
    lo: Vec<f64>,
    hi: Vec<f64>,
}

impl Interval {
    fn new(curve: &Curve, u: f64, r: f64) -> Self {
        let log_s0 = (r * INTERVAL_FROM).ln();
        let step = std::f64::consts::LN_2 / INTERVAL_PER_OCTAVE;
        let n = ((INTERVAL_TO / INTERVAL_FROM).ln() / step).ceil() as usize + 1;
        let (mut lo, mut hi) = (Vec::with_capacity(n), Vec::with_capacity(n));
        for i in 0..n {
            let s = (log_s0 + step * i as f64).exp();
            let (a, b) = curve.reach(s * u);
            lo.push(a);
            hi.push(b);
        }
        Self {
            log_s0,
            inv_step: 1.0 / step,
            lo,
            hi,
        }
    }

    #[inline(always)]
    fn at(&self, s: f64) -> (f64, f64) {
        let i = ((s.ln() - self.log_s0) * self.inv_step).floor();
        if i.is_nan() || i < 0.0 {
            return (0.0, 0.0);
        }
        let i = (i as usize).min(self.lo.len() - 1);
        (self.lo[i], self.hi[i])
    }
}

impl Curve {
    /// The flux the anhysteretic curve, offset by the hysteresis's widest
    /// swing, reaches at `±y`: `m_a(b_hi) = y + w`, `m_a(b_lo) = −y − w`
    /// (bisection; `m_a` is increasing).
    fn reach(&self, y: f64) -> (f64, f64) {
        let w = self.hyst_span();
        let solve = |target: f64| {
            let (mut lo, mut hi) = (-1.0, 1.0);
            while self.anhysteretic(hi).0 < target {
                hi *= 2.0;
            }
            while self.anhysteretic(lo).0 > target {
                lo *= 2.0;
            }
            for _ in 0..200 {
                let mid = 0.5 * (lo + hi);
                if self.anhysteretic(mid).0 < target {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            (lo, hi)
        };
        (solve(-y - w).0, solve(y + w).1)
    }
}

/// What a sample's flux may do (module docs, "Bound").
#[derive(Clone, Copy, Debug)]
struct Limits {
    b_lo: f64,
    b_hi: f64,
    /// Most `|m|` (the winding form's cap).
    cap: f64,
}

impl XfCore {
    /// Calibrate: `r` so that a sine of `level` (linear) at `cal_hz` makes
    /// `target_db` of H3 (of THD with `thd`) into the nominal load. `stage`
    /// is the linked output stage (its load's flux path), if any. Off the
    /// audio thread.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn try_new(
        core: &TransformerCore,
        corner_hz: f64,
        cal_hz: f64,
        target_db: f64,
        level: f64,
        thd: bool,
        rate: f64,
        stage: Option<&OutputStage>,
    ) -> Result<Self, String> {
        core.validate()?;
        let curve = Curve::new(core);
        let s_min = curve.min_slope();
        if s_min.is_nan() || s_min <= 0.0 {
            return Err("transformer: its curve is not monotonic".into());
        }
        let c = pole_c(corner_hz, rate);
        let path = match stage {
            Some(s) => flux_path(s, corner_hz, rate)?,
            None => None,
        };
        let c0 = path.as_ref().map_or(1.0, |p| p.direct());
        if !(c0 > 0.0 && c * c0 < 1.0) {
            return Err(format!(
                "transformer: its load's flux path cannot be solved (first sample {c0})"
            ));
        }
        // The design level: what the flux path passes of an output up to
        // `DESIGN_Y` (module docs, "Bound").
        let u = path
            .as_ref()
            .map_or(1.0, |p| c0 + (p.l1() - c0).max(0.0) * DESIGN_Y);
        let mut x = Self {
            curve,
            r: 1.0,
            inv_r: 1.0,
            c,
            corner_hz,
            s_min,
            linked: stage.is_some(),
            path,
            c0,
            stage: stage.map(|s| Arc::new(s.clone())),
            interval: None,
            u,
            p_lim: f64::INFINITY,
            residual: 0.0,
            series_input: false,
        };
        x.r = x.solve_r(cal_hz, target_db, level, thd)?;
        x.inv_r = 1.0 / x.r;
        if x.linked {
            x.interval = Some(Arc::new(Interval::new(&x.curve, u, x.r)));
            // The widest its path gets from its own drive up.
            let mut most = 0.0_f64;
            let mut g = 1.0;
            while g <= LIMIT_UP_TO {
                most = most.max(x.bound_at(x.r * g));
                g *= 1.25;
            }
            x.p_lim = most * (1.0 + 1e-9);
        }
        x.residual = x.bound();
        Ok(x)
    }

    /// The core driven `scale` times harder (the drive follow): `r` times
    /// `scale`, with its own bound.
    pub(crate) fn scaled(&self, scale: f64) -> Self {
        let mut x = self.clone();
        x.r *= scale;
        x.inv_r = 1.0 / x.r;
        if x.linked {
            x.interval = Some(Arc::new(Interval::new(&x.curve, x.u, x.r)));
        }
        x.residual = x.bound();
        x
    }

    /// The path's residual bound `R` (module docs, "Bound").
    pub(crate) fn residual(&self) -> f64 {
        self.residual
    }

    /// Enable bounded series input, returning the extra path reach per
    /// unit of input above full scale. The linked core's flux interval
    /// limits its overload response. The winding form with drive follow
    /// needs its original current limit on volume drops.
    pub(crate) fn enable_series_input(&mut self, follow: bool) -> Option<f64> {
        self.series_input = !self.linked && !follow;
        self.series_growth()
    }

    pub(crate) fn series_growth(&self) -> Option<f64> {
        self.series_input.then_some(1.0)
    }

    /// `R` at gain 1: the winding form's path is within `±1` (its cap);
    /// the linked form's within its interval's range and its limit.
    fn bound(&self) -> f64 {
        if !self.linked {
            return 1.0 + 1e-9;
        }
        self.bound_at(self.r).min(self.p_lim)
    }

    /// The linked path's range over the interval at scale `s`.
    fn bound_at(&self, s: f64) -> f64 {
        let inv = 1.0 / s;
        let (b_lo, b_hi) = self.curve.reach(s * self.u);
        let w = self.curve.hyst_span();
        let step = (b_hi - b_lo) / BOUND_GRID as f64;
        let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
        let mut lip = 0.0_f64;
        for i in 0..=BOUND_GRID {
            let b = b_lo + step * i as f64;
            let (m, d) = self.curve.anhysteretic(b);
            lo = lo.min(m - b);
            hi = hi.max(m - b);
            lip = lip.max((d - 1.0).abs());
        }
        // Between grid points and the hysteresis's swing: the path
        // `(b − m) / r` lies in [p_lo, p_hi].
        let margin = 0.5 * step * lip * 1.01 + w;
        let scale = inv * (1.0 + 1e-9);
        let p_hi = (margin - lo) * scale + 1e-12;
        let p_lo = (-margin - hi) * scale - 1e-12;
        p_hi.max(-p_lo)
    }

    /// The limits at the follow's gain `g` in front.
    #[inline(always)]
    fn limits(&self, g: f64) -> Limits {
        let s = self.r * g;
        match &self.interval {
            Some(iv) => {
                let (b_lo, b_hi) = iv.at(s);
                Limits {
                    b_lo,
                    b_hi,
                    cap: f64::INFINITY,
                }
            }
            None => Limits {
                b_lo: f64::NEG_INFINITY,
                b_hi: f64::INFINITY,
                cap: s,
            },
        }
    }

    /// `(m(b), m'(b))` travelling `s` from `h`.
    #[inline(always)]
    fn m_at(&self, h: &Hyst, s: f64, b: f64) -> (f64, f64) {
        let c = &self.curve;
        let t = c.bias + b;
        let (rv, d) = c.rev(t);
        let (p, dp) = h.eval(c, s, t);
        (
            (c.gap * t + rv + p - c.h0) * c.inv_s,
            (c.gap + d + dp) * c.inv_s,
        )
    }

    /// `m` along the branches from the state now: up the rising branch
    /// above `st.b`, down the falling one below it. Continuous and
    /// increasing in `b`.
    #[inline(always)]
    fn m_from(&self, st: &XfState, b: f64) -> f64 {
        let s = if b >= st.b { 1.0 } else { -1.0 };
        self.m_at(&st.hyst, s, b).0
    }

    /// The flux where [`Self::m_from`] reaches `target` (bisection; off
    /// the common path: only a cap that bites).
    fn b_for_m(&self, st: &XfState, target: f64) -> f64 {
        let up = target > st.m;
        let (mut lo, mut hi) = (st.b, st.b);
        let mut d = 1e-6 + st.b.abs() * 1e-3;
        for _ in 0..200 {
            if up {
                hi = st.b + d;
                if self.m_from(st, hi) >= target {
                    break;
                }
            } else {
                lo = st.b - d;
                if self.m_from(st, lo) <= target {
                    break;
                }
            }
            d *= 2.0;
        }
        for _ in 0..80 {
            let mid = 0.5 * (lo + hi);
            if self.m_from(st, mid) < target {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        if up { lo } else { hi }
    }

    /// One sample of the loop for the input `x`, the flux path's pending
    /// output `pend` and first sample `c0`, the low pass's `c` and the
    /// limits: the flux and the curve there.
    #[inline(always)]
    fn step(
        &self,
        st: &mut XfState,
        x: f64,
        pend: f64,
        c0: f64,
        cpole: f64,
        lim: Limits,
    ) -> (f64, f64) {
        if !st.ready {
            st.hyst = Hyst::at_rest(&self.curve);
            st.b = 0.0;
            st.m = 0.0;
            st.ready = true;
        }
        let k = cpole * c0;
        let a = 1.0 - k;
        let rhs = (1.0 - cpole) * st.b + cpole * self.r * (c0 * x + pend);
        // F(b_prev): its sign gives the direction.
        let f0 = a * st.b + k * st.m - rhs;
        // Already solved (within twice the solve's tolerance: rounding):
        // the flux stays. Stepping on rounding alone flips the direction
        // every sample at a remanent rest (`m(b) = 0`), each flip a
        // reversal, and holds a ±1e-17 cycle at the Nyquist rate forever.
        // A current the tolerance cannot tell from zero is zero, so the
        // rest is exact silence.
        let tol = 8e-16 * (st.b.abs() + rhs.abs() + 1e-300);
        if f0.abs() <= tol {
            if (k * st.m).abs() <= tol {
                st.m = 0.0;
            }
            return (st.b, st.m);
        }
        let (mut b, mut m) = (st.b, st.m);
        if f0 != 0.0 {
            let s = if f0 < 0.0 { 1.0 } else { -1.0 };
            let reach = -f0 / (a + k * self.s_min);
            let (mut lo, mut hi) = if s > 0.0 {
                (st.b, st.b + reach)
            } else {
                (st.b + reach, st.b)
            };
            let (_, d0) = self.m_at(&st.hyst, s, st.b);
            b = (st.b - f0 / (a + k * d0)).clamp(lo, hi);
            m = f64::NAN;
            for _ in 0..MAX_ITER {
                let (mv, dv) = self.m_at(&st.hyst, s, b);
                m = mv;
                let f = a * b + k * mv - rhs;
                let scale = b.abs() + rhs.abs() + 1e-300;
                if f.abs() <= 4e-16 * scale {
                    break;
                }
                if f < 0.0 {
                    lo = b;
                } else {
                    hi = b;
                }
                if hi - lo <= 1e-15 * scale {
                    break;
                }
                let next = b - f / (a + k * dv);
                b = if next > lo && next < hi {
                    next
                } else {
                    0.5 * (lo + hi)
                };
                m = f64::NAN;
            }
            if m.is_nan() {
                m = self.m_at(&st.hyst, s, b).0;
            }
        }
        // The limits (module docs, "Bound"): never on a steady signal
        // within the design level, so the solve above is the circuit.
        if b > lim.b_hi || b < lim.b_lo {
            b = b.clamp(lim.b_lo, lim.b_hi);
            m = self.m_from(st, b);
        }
        if m.abs() > lim.cap {
            b = self.b_for_m(st, lim.cap.copysign(m));
            m = self.m_from(st, b);
        }
        let s = if b >= st.b { 1.0 } else { -1.0 };
        st.hyst.commit(&self.curve, s, self.curve.bias + b);
        st.b = b;
        st.m = m;
        (b, m)
    }

    /// The path for flux `b` and curve `m`: the source-side drop
    /// `(b − m) / r` linked, the winding's `−m / r` on its own.
    #[inline(always)]
    fn out(&self, b: f64, m: f64) -> f64 {
        if self.linked {
            (b - m) * self.inv_r
        } else {
            -m * self.inv_r
        }
    }

    /// One sample of the distortion path for the clamped input `xc`.
    #[inline(always)]
    pub(crate) fn tick(&self, st: &mut XfState, xc: f64) -> f64 {
        self.tick_gain(st, xc, 1.0)
    }

    /// [`Self::tick`] for an input `g` times the clamped one (the drive
    /// follow's gain in front): the limits are the core's at `g`.
    #[inline(always)]
    pub(crate) fn tick_gain(&self, st: &mut XfState, x: f64, g: f64) -> f64 {
        let x = if x.is_finite() { x } else { 0.0 };
        let lim = self.limits(g);
        match &self.path {
            Some(f) => {
                let pend = f.pending(&st.path);
                let (b, m) = self.step(st, x, pend, self.c0, self.c, lim);
                let p = self.out(b, m).clamp(-self.p_lim, self.p_lim);
                f.tick(&mut st.path, x + p);
                p
            }
            None => {
                let mut lim = lim;
                if self.series_input {
                    // On a rising step, m cannot exceed r*x unless it
                    // already did before the step (and vice versa when
                    // falling). Keep that current available for recovery.
                    lim.cap = lim.cap.max(self.r * x.abs()).max(st.m.abs());
                }
                let (b, m) = self.step(st, x, 0.0, 1.0, self.c, lim);
                self.out(b, m).clamp(-self.p_lim, self.p_lim)
            }
        }
    }

    /// End of a block: flush the flux path's tails.
    #[inline]
    pub(crate) fn end_block(&self, st: &mut XfState) {
        if let Some(p) = &self.path {
            p.flush(&mut st.path);
        }
        if st.b.abs() < FLUSH_BELOW {
            st.b = 0.0;
        }
    }

    /// Steady-state `[DC, H1, …, H15]` of the path for
    /// `level · cos(2π f n / rate)` (module docs, "Readouts"). Off the
    /// audio thread.
    pub(crate) fn tone_harmonics(
        &self,
        freq_hz: f64,
        rate: f64,
        level: f64,
    ) -> crate::harmonics::ToneSpectrum {
        let mut out = [Complex64::new(0.0, 0.0); crate::harmonics::READOUT_LEN];
        if level <= 0.0 || !freq_hz.is_finite() || freq_hz <= 0.0 {
            return out;
        }
        if self.path.is_some() || rate / freq_hz < TONE_MIN_POINTS as f64 {
            return self.simulated(freq_hz, rate, level);
        }
        let m = (rate / freq_hz)
            .round()
            .clamp(TONE_MIN_POINTS as f64, TONE_MAX_POINTS as f64) as usize;
        let y = self.periodic(freq_hz, m, level);
        let n = m as f64;
        for (k, o) in out.iter_mut().enumerate() {
            let mut acc = Complex64::new(0.0, 0.0);
            for (i, &v) in y.iter().enumerate() {
                acc += v * Complex64::from_polar(1.0, -TAU * (k * i) as f64 / n);
            }
            *o = acc * if k == 0 { 1.0 / n } else { 2.0 / n };
        }
        out
    }

    /// The tone through the audio path itself ([`Self::tick_gain`]), at
    /// the rate (at most [`crate::harmonics::READOUT_MAX_SIM_RATE`] for a
    /// linked core, refitted there) over a window of whole periods, until
    /// it repeats.
    fn simulated(&self, freq_hz: f64, rate: f64, level: f64) -> crate::harmonics::ToneSpectrum {
        let mut out = [Complex64::new(0.0, 0.0); crate::harmonics::READOUT_LEN];
        let sim_rate = if self.linked {
            rate.min(crate::harmonics::READOUT_MAX_SIM_RATE)
        } else {
            rate
        };
        let core = if sim_rate == rate {
            None
        } else {
            match self.at_rate(sim_rate) {
                Ok(c) => Some(c),
                Err(_) => return out,
            }
        };
        let core = core.as_ref().unwrap_or(self);
        let (p, n) = coherent(freq_hz, sim_rate);
        let w = TAU * p as f64 / n as f64;
        // The follow's gain the core runs at for this level.
        let g = level.max(1.0);
        // Start from the linear periodic flux (b[-1]).
        let gain = core.path.as_ref().map_or(Complex64::new(1.0, 0.0), |f| {
            f.response(p as f64 * sim_rate / n as f64)
        });
        let z = Complex64::from_polar(1.0, -w);
        let lin = core.r * core.c / (1.0 - (1.0 - core.c) * z) * gain * level * z;
        let mut st = XfState {
            ready: true,
            b: lin.re,
            hyst: Hyst::at_rest(&core.curve),
            ..XfState::default()
        };
        st.m = core.m_at(&st.hyst, 1.0, st.b).0;
        let windows = ((0.02 * sim_rate / n as f64).ceil() as usize).max(1);
        let chunks = ((SIM_MAX_SECONDS * sim_rate / (windows * n) as f64).ceil() as usize).max(2);
        let mut buf = vec![0.0; n];
        let mut prev: Option<crate::harmonics::ToneSpectrum> = None;
        for _ in 0..chunks {
            for _ in 0..windows {
                for (i, v) in buf.iter_mut().enumerate() {
                    *v = core.tick_gain(&mut st, level * (w * i as f64).cos(), g);
                }
            }
            for (k, o) in out.iter_mut().enumerate() {
                let mut acc = Complex64::new(0.0, 0.0);
                for (i, &v) in buf.iter().enumerate() {
                    acc += v * Complex64::from_polar(1.0, -w * (k * i) as f64);
                }
                *o = acc
                    * if k == 0 {
                        1.0 / n as f64
                    } else {
                        2.0 / n as f64
                    };
            }
            if let Some(q) = prev
                && out
                    .iter()
                    .zip(&q)
                    .all(|(a, b)| (a - b).norm() <= 1e-10 * level)
            {
                break;
            }
            prev = Some(out);
        }
        out
    }

    pub(crate) fn filter_decay_s(&self) -> f64 {
        (1.0 / (TAU * self.corner_hz)).max(self.path.as_ref().map_or(0.0, |p| p.filter_decay_s()))
    }

    /// The same core at another rate (its pole and flux path there).
    fn at_rate(&self, rate: f64) -> Result<Self, String> {
        let mut x = self.clone();
        x.c = pole_c(self.corner_hz, rate);
        x.path = match &self.stage {
            Some(s) => flux_path(s, self.corner_hz, rate)?,
            None => None,
        };
        x.c0 = x.path.as_ref().map_or(1.0, |p| p.direct());
        if !(x.c0 > 0.0 && x.c * x.c0 < 1.0) {
            return Err("its flux path cannot be solved".into());
        }
        Ok(x)
    }

    /// One period of the path in steady state on an `m`-point grid, for the
    /// input `level cos θ` into the nominal load.
    fn periodic(&self, freq_hz: f64, m: usize, level: f64) -> Vec<f64> {
        let rate = m as f64 * freq_hz;
        let c = pole_c(self.corner_hz, rate);
        let w = TAU / m as f64;
        let xin = |i: usize| level * (w * i as f64).cos();
        let free = Limits {
            b_lo: f64::NEG_INFINITY,
            b_hi: f64::INFINITY,
            cap: f64::INFINITY,
        };
        // The linear periodic flux at the period's start:
        // r c / (1 − (1 − c) e^{-jw}) on the tone, b[-1].
        let z = Complex64::from_polar(1.0, -w);
        let lin = self.r * c / (1.0 - (1.0 - c) * z) * level * z;
        let mut st = XfState {
            ready: true,
            b: lin.re,
            m: 0.0,
            hyst: Hyst::at_rest(&self.curve),
            ..XfState::default()
        };
        st.m = self.m_at(&st.hyst, 1.0, st.b).0;
        let mut y = vec![0.0; m];
        let mut starts = [0.0_f64; 3];
        let mut periods = 0;
        // Settle (at most 400 periods), extrapolating every third.
        loop {
            let b_start = st.b;
            for (i, v) in y.iter_mut().enumerate() {
                let (b, mv) = self.step(&mut st, xin(i), 0.0, 1.0, c, free);
                *v = self.out(b, mv);
            }
            periods += 1;
            let drift = (st.b - b_start).abs();
            if periods >= 3 && drift <= 1e-13 * (1.0 + st.b.abs()) {
                break;
            }
            if periods >= 400 {
                break;
            }
            starts.rotate_left(1);
            starts[2] = st.b;
            if periods % 3 == 0 && periods >= 3 {
                let (a0, a1, a2) = (starts[0], starts[1], starts[2]);
                let den = a2 - 2.0 * a1 + a0;
                if den.abs() > 1e-300 {
                    let ext = a2 - (a2 - a1) * (a2 - a1) / den;
                    if ext.is_finite() && (ext - a2).abs() < 10.0 * (a2 - a1).abs().max(1e-12) {
                        st.b = ext;
                        st.m = self.m_at(&st.hyst, 1.0, st.b).0;
                    }
                }
            }
        }
        y
    }

    /// H3 (THD over H2 to H15 with `thd`) in dBc of the whole layer (`x`
    /// plus the path) for `level` at `freq_hz` on a grid of `points`, into
    /// the nominal load.
    fn h3_db(&self, freq_hz: f64, level: f64, points: usize, thd: bool) -> f64 {
        let y = self.periodic(freq_hz, points, level);
        let n = points as f64;
        let bin = |k: usize| {
            let mut a = Complex64::new(0.0, 0.0);
            for (i, &v) in y.iter().enumerate() {
                a += v * Complex64::from_polar(1.0, -TAU * (k * i) as f64 / n);
            }
            a * (2.0 / n)
        };
        let h1 = bin(1) + level;
        let num = if thd {
            (2..crate::harmonics::READOUT_LEN)
                .map(|k| bin(k).norm_sqr())
                .sum::<f64>()
                .sqrt()
        } else {
            bin(3).norm()
        };
        lin_to_db(num / h1.norm())
    }

    /// `r` for `target_db` at `cal_hz` and `level`: the first crossing on a
    /// log scan, then bisection.
    fn solve_r(
        &mut self,
        cal_hz: f64,
        target_db: f64,
        level: f64,
        thd: bool,
    ) -> Result<f64, String> {
        let at_grid = |x: &mut Self, r: f64, points: usize| {
            x.r = r;
            x.inv_r = 1.0 / r;
            x.h3_db(cal_hz, level, points, thd)
        };
        let at = |x: &mut Self, r: f64| at_grid(x, r, CAL_POINTS);
        let mut lo = 1e-4;
        let mut h_lo = at(self, lo);
        if h_lo >= target_db {
            return Err(format!(
                "transformer: target {target_db:.2} dBc is below what the smallest core makes ({h_lo:.2} dBc)"
            ));
        }
        let mut best = h_lo;
        let mut hi = lo;
        let mut found = false;
        while hi < 1e5 {
            hi = lo * 1.25;
            let h = at(self, hi);
            best = best.max(h);
            if h >= target_db {
                found = true;
                break;
            }
            lo = hi;
            h_lo = h;
        }
        let _ = h_lo;
        if !found {
            return Err(format!(
                "transformer: target {target_db:.2} dBc exceeds what the core can make (~{best:.2} dBc)"
            ));
        }
        let (mut l, mut h) = (lo.ln(), hi.ln());
        for _ in 0..40 {
            let mid = 0.5 * (l + h);
            if at(self, mid.exp()) < target_db {
                l = mid;
            } else {
                h = mid;
            }
        }
        // Refined on the fine grid by the secant in log r.
        let (mut l0, mut l1) = (0.5 * (l + h), 0.5 * (l + h) + 0.01);
        let mut g0 = at_grid(self, l0.exp(), CAL_FINE_POINTS) - target_db;
        for _ in 0..12 {
            if g0.abs() < 1e-5 {
                break;
            }
            let g1 = at_grid(self, l1.exp(), CAL_FINE_POINTS) - target_db;
            if g1 == g0 {
                break;
            }
            let l2 = l1 - g1 * (l1 - l0) / (g1 - g0);
            if !l2.is_finite() || (l2 - l1).abs() > 1.0 {
                break;
            }
            (l0, g0, l1) = (l1, g1, l2);
        }
        let r = l0.exp();
        let got = at_grid(self, r, CAL_FINE_POINTS);
        if !r.is_finite() || (got - target_db).abs() > 0.01 {
            return Err(format!(
                "transformer: calibration converged to {got:.3} dBc for {target_db:.3} dBc"
            ));
        }
        Ok(r)
    }
}

/// `(p, n)`: `p` whole periods of `freq_hz` in `n` samples at `rate`, the
/// fewest within 1e-6 of whole, else the closest of up to 64 (the tone then
/// sits at `p rate / n`).
fn coherent(freq_hz: f64, rate: f64) -> (usize, usize) {
    let mut best = (
        1usize,
        (rate / freq_hz).round().max(1.0) as usize,
        f64::INFINITY,
    );
    for p in 1..=64usize {
        let q = p as f64 * rate / freq_hz;
        let err = (q - q.round()).abs() / q;
        if err < best.2 {
            best = (p, q.round().max(1.0) as usize, err);
        }
        if err <= 1e-6 {
            break;
        }
    }
    (best.0, best.1)
}

/// `true` when the core's per-sample low pass matches its analog pole at
/// `rate` (used by the tests: the readout grid and the rate agree).
#[cfg(test)]
pub(crate) fn pole_matches(corner_hz: f64, rate: f64) -> bool {
    let c = pole_c(corner_hz, rate);
    ((1.0 - c).ln() + TAU * corner_hz / rate).abs() < 1e-12
}

#[cfg(test)]
mod tests;

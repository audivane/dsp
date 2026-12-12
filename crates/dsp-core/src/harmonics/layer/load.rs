//! A Chebyshev layer whose distortion follows the load: the stage that
//! drives the output stage's load ([`audivane_protocol::HarmonicsLoadLaw`]).
//!
//! A tube's distortion depends on the load its plate sees. A triode into a
//! higher load has a flatter load line and distorts less, so at a
//! speaker's impedance peaks (the bass resonance, the treble rise) its
//! harmonics fall and in the dips they rise; a pentode with feedback does
//! the same (its loop gain grows with the load). The layer models it as a
//! frequency-dependent drive of its curve, fitted to the device models
//! (`examples/harmonics_presetgen/main.rs`, `load`).
//!
//! # Model
//!
//! With `L` the layer's direct gain and `Σ a_k D_k` its distortion (the
//! curve minus its value and slope at 0, as the stage evaluates every
//! Chebyshev term), the layer's path is
//!
//! ```text
//! y = L x + s · Σ_k a_k D_k(w),  (w_p, s) = overdrive(d (g ∗ x)), w = w_p / (d U),
//! |g(f)| = |z(f)|^(−β),          z(f) = Z_A(f) / R_nom,
//! ```
//!
//! `Z_A` the impedance the output stage's source drives (its transformer's
//! network into the load: [`crate::harmonics::output_stage::Response::driven_impedance`]),
//! `R_nom` its nominal load and `β` the law's exponent. `g` is minimum
//! phase (the phase a passive load's power has) and is 1 where the load is
//! nominal, so the layer's levels hold there. Below 20 Hz and above 20 kHz
//! `z` holds its value at the band's edge (the drive of a real power tube
//! is coupled through capacitors, and the curve is not driven harder by
//! subsonic or ultrasonic content), and `|g|` stays within
//! ±[`MAX_EMPHASIS_DB`] (a soft limit).
//!
//! Harmonic `k` of a quiet tone at `f` then moves by `k β` dB per dB of
//! `|z(f)|` against its level at the nominal load (less near full scale:
//! the curve's own drive law); the load at the harmonic's own frequency
//! does not enter the generation. It enters through the output stage,
//! which divides every frequency by its source impedance into the load:
//! the distortion is a Thevenin source in series with the tube's
//! resistance, so harmonic `k` reaches the load through `Z(kf) / (R_s +
//! Z(kf))` and the fundamental through `Z(f) / (R_s + Z(f))`, exactly the
//! output stage's response at each (the presetgen's reactive check: the
//! law plus that division predicts a triode into a speaker-like load within
//! 2 dB on H2, the division alone misses the bass resonance by 10 dB; the
//! H2 phase it predicts agrees within 5 degrees from 55 Hz to 3 kHz, so two
//! stages' even orders that null into a resistive load fill in on a
//! reactive one, as the device's do). Into the transformer's own primary
//! inductance the law stays below the simulated triode's bass rise.
//!
//! **Why no inverse after the curve.** The linear part never passes the
//! emphasis: the stage evaluates its terms as pure distortion and carries
//! `L x` on the direct path, so the response is unity exactly (the direct
//! path is the static layer's, bit for bit, for every input), whatever
//! the emphasis. An inverse `1/g` after the curve would add `1/g(kf)` to
//! harmonic `k`: the load at the harmonic's frequency a second time, on
//! top of the output stage's division, which the device models do not
//! show; it would also put `‖1/g‖₁` into the bound.
//!
//! **The curve's range and smooth overdrive.** The layer's table is its curve
//! read at its drive `d` ([`crate::harmonics::layer_amplitudes`]), a
//! polynomial that is the preset's curve up to `|v| = 1/d` (`|d v| = 1` in
//! preset coordinates, where the rated swing ends). At high drive into a low
//! impedance `|d (g ∗ x)|` can exceed 1. Hard-clamping the curve's input at
//! `±1` flattens it into a square wave, collapsing H2, notching H3 so H5/H7
//! overtake it, and aliasing sharply at the clamp corner. Instead,
//! [`overdrive`] continues the curve smoothly past `±1` with an analytic
//! (`C^∞`) map `(w_p, scale)` (`g = (1 + v⁴)^(1/4)`, `w_p = v / g`,
//! `scale = g^(3/2)`), so each term evaluates `scale * D_k(w)` (`w = w_p /
//! d_raised` in `[-1, 1]`) before DC blocking and per-order tilt. This keeps
//! the device's own even/odd balance, keeps H2 and H3 monotonic into low
//! loads, and keeps aliasing below -60 dBc on capacitive loads at 192 kHz. It
//! lives behind one function so a later overdrive model can swap in
//! per-device clipping curves past `±1`.
//!
//! **Asymmetric load slope (`low_exponent`).** A power triode's load line
//! steepens into low impedances (speaker dips and transformer primary
//! inductance) faster than it flattens into impedance peaks: when
//! `low_exponent` is set, the emphasis blends smoothly across `|z| = 1`
//! (`|g(1)| = 1` exact) from `exponent` above nominal to `low_exponent` below.
//! A zero-feedback single-ended pentode has no single-filter magnitude law
//! (odd orders rise with load while H2 falls and nulls near `z = 2`), which
//! stays a known limitation.
//!
//! # Realisation
//!
//! The emphasis is fitted per output rate off the audio thread by the
//! output stage's minimum-phase fit ([`crate::harmonics::output_stage`],
//! "Realisation": its magnitude within 0.05 dB over 20 Hz to 20 kHz, the
//! smallest order that meets it) and cached by law, output stage and rate.
//! The curve runs in a [`DynamicsCore`] holding the layer's curve read at
//! drive `d U` (its table spans `|v| <= U` on `|w| <= 1`, `w = v / U`), so
//! sag, bias and tilt run as they do on any Chebyshev layer. Its terms are
//! taken in polynomial form, `b_k = C_k(d U) / C₁(d)` (`C_k` the curve's
//! harmonic `k` at a level, times the layer's amount), not renormalised at
//! the raised drive: `δ_d(v) = Σ b_k D_k(v / U)` exactly, and a curve whose
//! fundamental crosses zero between `d` and `d U` builds wherever the layer
//! does. The core holds `b_k / κ`, `κ = max(1, max |b_k|)` (within its
//! range), the bias depth in its units divided by `U`. With bias the
//! excursion is kept within `1/(d U) − |b|` (and `|w| <= 1`) at operating
//! point `b`, so both biased points `b ± w` stay within the curve's end
//! (its grid-current onset); the direct path is untouched. The screen's
//! and the bias's envelopes follow the grid swing `d |x|` (the effective
//! drive), the plate's the current the load draws, `d |i|` bounded at 1,
//! `i = h ∗ x` with `|h(f)| = 1/z(f)` (the law's fit at exponent 1, its
//! soft limit and band: [`current`]), so a load above the tap's sags the
//! rail less and a dip more; a sagging rail drives the core's curve past
//! `|w| = 1`
//! (`crate::harmonics::layer::tube_dynamics`, "Past the edge"). With a tilt, the
//! core's orders are the curve's terms at drive `d U`. Per sample: one
//! emphasis step (transposed direct form II, one section per pole), one
//! clamp and the core's curve (with plate sag, one current-filter step);
//! no allocation.
//!
//! Each load-following layer has its own supply.
//!
//! # Bound
//!
//! `|w| <= 1` for every input, so the core's certified remainder `R` (the
//! distortion at any drive and bias point, DC blocker and tilt included,
//! for any input sequence) bounds `|δ|`. With the direct gain `L d`
//! between `G_lo` and `G_hi`, the path is
//!
//! ```text
//! p = −(1 − Ḡ) x + ((L d − Ḡ) x + κ δ),    |·| <= ΔG/2 + κ R,
//! ```
//!
//! a fixed split (`crate::harmonics::layer`, "Bound"). The emphasis's L1 enters
//! through `U`: the core certifies its curve over `|v| <= U`. The joint
//! bound of a static layer (which keeps the curve's cancellations against
//! its direct path) does not hold, as `v` is not `x`: the layer's bound is
//! the triangle inequality's.
//!
//! # Readouts
//!
//! Without sag or bias the steady tone is in closed form: for `A cos θ` the
//! curve sees `(|g(f)| A / U) cos(θ + φ)` (`g(f)` the realised emphasis at
//! the build rate), each order's harmonics by an exact quadrature of
//! `D_k(clamp(·))` (2048 points: exact for the polynomial within the
//! clamp), turned by `j φ` at harmonic `j`, through its tilt filter and
//! (even orders) the DC blocker at `j f`, plus `(L − 1) A` at the
//! fundamental. A tone that reaches the clamp has products of every order,
//! and at the output rate they fold back: when the tone repeats within
//! 4096 samples (1 kHz at every engine rate, 40 Hz at 48 and 96 kHz), its
//! harmonics are a DFT over one period sampled at the rate,
//! so what folds onto a reported harmonic adds in with its phase (each
//! sampled bin held once, at the lowest order landing there); otherwise
//! only products above order 4080 could land on one. With sag or bias it is
//! simulated, as any sag/bias layer.
//!
//! Validation builds the layer at 96 kHz
//! ([`crate::harmonics::validate_load_layers`]).

use crate::harmonics::HarmonicsAnalysisConfig;
use crate::harmonics::circuit::resample::{Kernel, Ratio, Resampler};
use crate::harmonics::layer::group::FollowRamp;
use crate::harmonics::layer::set_primary::{PrimaryDrive, PrimaryState};
use crate::harmonics::layer::tilt::TiltFilter;
use crate::harmonics::layer::tube_dynamics::{
    DynamicsCore, DynamicsState, Swing, TubeDynamicsConfig,
};
use crate::harmonics::layer::{LayerKind, Split};
use crate::harmonics::output_stage::design::fit_min_phase;
use crate::harmonics::output_stage::{OutputFilter, Response, stage_key};
use crate::harmonics::readouts::sim::Lru;
use crate::harmonics::{
    DC_BLOCK_HZ, HarmonicsError, LEN, READOUT_LEN, T_AT_0, T_SLOPE_0, ToneSpectrum,
    harmonic_amplitudes, layer_amplitudes,
};
use crate::{Complex64, math::db::db_to_lin};
use audivane_protocol::output_stage::{LoadRef, OutputStage};
use audivane_protocol::{
    ChebyshevLayer, HARMONICS_ORDERS, HarmonicsLayer, HarmonicsLoadLaw, HarmonicsLoadReference,
};
use std::f64::consts::PI;
use std::sync::{Arc, Mutex, MutexGuard};

/// The most the emphasis drives the curve up or down, dB.
pub const MAX_EMPHASIS_DB: f64 = 12.0;
/// Knee of the soft limit, nepers.
const KNEE: f64 = 0.1;
/// Transition width between `exponent` (`|z| >= 1`) and `low_exponent`
/// (`|z| < 1`), nepers (~2 dB around nominal).
const LOW_KNEE: f64 = 0.25;
/// Preset-coordinate amplitude above which [`LoadCore::steady_tone`] samples
/// one period (`probe`) to include folded products above order 9 (below this,
/// `(1 + v⁴)^(1/4) - 1 < 0.002` and products above order 9 sit below -150 dBc).
pub(crate) const OVERDRIVE_PROBE_MIN: f64 = 0.30;
/// The band the load is followed in, Hz.
const BAND_LO_HZ: f64 = 20.0;
const BAND_HI_HZ: f64 = 20_000.0;
/// Most emphasis states per channel (the output stage's taps' history and
/// one per pole).
pub(crate) const EMPHASIS_STATES: usize = 4 + crate::harmonics::output_stage::MAX_POLES;
/// Points of the closed form's quadrature.
const QUADRATURE: usize = 2048;
/// Highest order checked for non-periodic alias fallback above H15.
pub(crate) const ALIAS_MAX_ORDER: usize = 63;

/// One extra alias above order 15: `(order, folded_freq_hz, complex_amplitude)`.
pub(crate) type ExtraAlias = (u32, f64, Complex64);

/// Interim smooth continuation of a Chebyshev curve past `±1` in preset
/// coordinates (`|v| <= 1` is the preset's rated swing; `eng/harm-overdrive`
/// swaps this single function for each device's clipping curve).
///
/// Returns `(w_p, scale)` with `|w_p| < min(|v|, 1)` and `scale >= 1`:
/// `g(v) = (1 + v⁴)^(1/4)`, `w_p = v / g`, `scale = g^(3/2)`.
///
/// Analytic (`C^∞`) and branchless everywhere:
/// - Small signals (`|v| << 1`): `g = 1 + v⁴/4 + …`, so `w_p = v + O(v⁵)`
///   (unit slope, zero 2nd/3rd-order error; < 0.1 dB on shipped amp drives
///   at 0 dBFS nominal load).
/// - Strict range bound: `g > max(1, |v|)` for all `v`, so `|w_p| < min(|v|, 1)`
///   and `w = w_p / d_raised` stays inside `[-1, 1]` without any hard corner.
/// - Scaling each distortion term by `scale = g^(3/2)` (even in `v`, preserving
///   order parity for DC blocking and per-order tilt) keeps H2 and H3 rising
///   smoothly into low impedances while keeping 15 kHz electrostatic aliasing
///   at 192 kHz well below -60 dBc.
#[inline(always)]
pub(crate) fn overdrive(v: f64) -> (f64, f64) {
    if !v.is_finite() {
        return (0.0, 1.0);
    }
    let v2 = v * v;
    let g = (1.0 + v2 * v2).sqrt().sqrt();
    (v / g, g * g.sqrt())
}

/// The enabled output stage of `config` (`None`: none, or the stage off).
pub(crate) fn output_of(config: &HarmonicsAnalysisConfig) -> Option<&OutputStage> {
    config
        .output_stage
        .as_ref()
        .filter(|o| config.enabled && o.enabled)
}

/// Whether `layer` follows the load in `config`: its law is on and the
/// stage has an enabled output stage (else it is an ordinary layer).
pub(crate) fn applies(layer: &ChebyshevLayer, config: &HarmonicsAnalysisConfig) -> bool {
    layer.follows_load() && output_of(config).is_some()
}

/// Whether any of `indices` of `config` follows the load (readout cache
/// keys then name the output stage).
pub(crate) fn any_applies(config: &HarmonicsAnalysisConfig, indices: &[usize]) -> bool {
    indices.iter().any(|&i| {
        matches!(config.layers.get(i), Some(HarmonicsLayer::Chebyshev(l)) if applies(l, config))
    })
}

// -------------------------------------------------------------- emphasis

/// `|g|` of the law at relative load magnitude `z` (soft-limited).
/// Exact 0 dB at `z = 1`; when `low_exponent` differs from `exponent`,
/// blends smoothly across `ln(z) = 0`.
pub(crate) fn emphasis_db(law: &HarmonicsLoadLaw, z: f64) -> f64 {
    let cap = MAX_EMPHASIS_DB / 20.0 * std::f64::consts::LN_10;
    let softplus = |x: f64| if x > 30.0 { x } else { x.exp().ln_1p() };
    let e_hi = law.exponent;
    let e_lo = law.effective_low_exponent();
    let x = z.ln();
    let a = if e_lo == e_hi {
        -e_hi * x
    } else {
        -0.5 * (e_hi + e_lo) * x + 0.5 * (e_lo - e_hi) * (x.hypot(LOW_KNEE) - LOW_KNEE)
    };
    let a = a - KNEE * softplus((a - cap) / KNEE) + KNEE * softplus((-cap - a) / KNEE);
    a * 20.0 / std::f64::consts::LN_10
}

/// The flat-reference law needs no emphasis when its exponents are zero
/// or the live termination is already the reference resistor.
pub(crate) fn bypass_emphasis(law: &HarmonicsLoadLaw, stage: &OutputStage) -> bool {
    law.reference == Some(HarmonicsLoadReference::FlatNominal)
        && ((law.exponent == 0.0 && law.effective_low_exponent() == 0.0)
            || matches!(stage.load_ref(), LoadRef::Resistor { ohm } if ohm == stage.nominal_ohm))
}

/// The target magnitude, with the same output elements in the reference
/// and live networks when the law names a flat nominal termination.
fn target(resp: &Response, flat: Option<&Response>, law: &HarmonicsLoadLaw, f: f64) -> f64 {
    let f = f.clamp(BAND_LO_HZ, BAND_HI_HZ);
    let reference = flat.map_or(resp.nominal_ohm(), |r| r.driven_impedance(f).norm());
    let z = resp.driven_impedance(f).norm() / reference;
    db_to_lin(emphasis_db(law, z.max(1e-9)))
}

/// The original law's nominal current-limit scale at 1 kHz.
pub(crate) fn midband_gain(law: &HarmonicsLoadLaw, stage: &OutputStage) -> Result<f64, String> {
    let response = Response::new(stage)?;
    Ok(target(&response, None, law, 1_000.0))
}

/// Realised emphasis filters by law, output stage and rate.
type Key = (String, u64);
static FILTERS: Mutex<Lru<Key, Arc<OutputFilter>>> = Mutex::new(Lru::new(16));

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The realised emphasis of `law` into `stage` at `rate` (cached). Off the
/// audio thread.
pub(crate) fn emphasis(
    law: &HarmonicsLoadLaw,
    stage: &OutputStage,
    rate: f64,
) -> Result<Arc<OutputFilter>, String> {
    let key = (
        format!(
            "{:?} {:?} {:?} {}",
            law.exponent.to_bits(),
            law.low_exponent.map(f64::to_bits),
            law.reference,
            stage_key(stage)
        ),
        rate.to_bits(),
    );
    if let Some(f) = lock(&FILTERS).get_mut(&key) {
        return Ok(f.clone());
    }
    let resp = Response::new(stage)?;
    let flat = match law.reference {
        Some(HarmonicsLoadReference::FlatNominal) => Some(Response::new(&OutputStage {
            load: Some(LoadRef::Resistor {
                ohm: stage.nominal_ohm,
            }),
            ..stage.clone()
        })?),
        None => None,
    };
    let target = |f| target(&resp, flat.as_ref(), law, f);
    // Constant outside the band: evaluated once there (the fit's grid has
    // a bin every 0.5 Hz up to Nyquist).
    let (lo, hi) = (target(BAND_LO_HZ), target(BAND_HI_HZ));
    let t = |f: f64| {
        let m = if f <= BAND_LO_HZ {
            lo
        } else if f >= BAND_HI_HZ {
            hi
        } else {
            target(f)
        };
        Complex64::new(m, 0.0)
    };
    let f = Arc::new(fit_min_phase(&t, rate)?);
    if f.stride() > EMPHASIS_STATES {
        return Err(format!("its load emphasis has {} states", f.stride()));
    }
    Ok(lock(&FILTERS).get_or_insert_with(key, || f.clone()).clone())
}

/// The output current per unit input into `stage`'s load at `rate`,
/// relative to the nominal load at the same voltage: `1 / z(f)` (the
/// emphasis of exponent 1, soft-limited to ±[`MAX_EMPHASIS_DB`] and held
/// outside the band as the law is), so a load of three times the nominal
/// draws a third of the current and sags the rail a third as far (cached).
/// Off the audio thread.
pub(crate) fn current(stage: &OutputStage, rate: f64) -> Result<Arc<OutputFilter>, String> {
    emphasis(&HarmonicsLoadLaw::new(1.0), stage, rate)
}

/// Empty the cache.
pub(crate) fn clear_cache() {
    lock(&FILTERS).clear();
}

// ------------------------------------------------------------------ core

/// Per-channel state of a [`LoadCore`].
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LoadState {
    core: DynamicsState,
    emphasis: [f64; EMPHASIS_STATES],
    /// The current filter's states (with plate sag).
    current: [f64; EMPHASIS_STATES],
    primary: PrimaryState,
}

/// One order of the closed form: its weight in the layer's units (`κ a_k`)
/// and its tilt filter (unweighted).
#[derive(Clone, Copy, Debug)]
struct ToneTerm {
    k: usize,
    weight: f64,
    tilt: Option<TiltFilter>,
}

pub(crate) const LOAD_OVERSAMPLE: usize = 4;
/// Switch to native processing before serial stereo A/B exhausts its
/// callback budget. The fitted pentodes' tested folds at the transition
/// were below -116 dBc, including with a resistive load.
const NATIVE_LOAD_RATE_HZ: f64 = 240_000.0;

#[derive(Clone, Debug)]
struct Oversampling {
    kernel: Arc<Kernel>,
    interpolation_l1: f64,
    decimation_l1: f64,
}

/// A load-following Chebyshev layer built at a processing rate (module docs).
#[derive(Clone, Debug)]
pub(crate) struct LoadCore {
    core: DynamicsCore,
    emphasis: Option<Arc<OutputFilter>>,
    /// With plate sag: the output current per unit input into the load,
    /// `1 / z(f)` (the law at exponent 1: [`current`]); the plate detector
    /// follows it.
    current: Option<Arc<OutputFilter>>,
    primary: Option<PrimaryDrive>,
    amount: f64,
    /// `1 / U`.
    inv_u: f64,
    /// Linear drive `d = 10^(drive_db / 20)`.
    drive: f64,
    u: f64,
    /// `κ`: the core's distortion in the layer's units.
    kappa: f64,
    /// Maximum sample passed to the load filter (the full series edge and
    /// the interpolation phase L1 when the oversampled path is selected).
    input_peak: f64,
    /// Worst-case [`overdrive`] scale over `|x| <= input_peak`.
    scale_max: f64,
    /// Where the curve ends in the core's units, `1 / (d U)` (at least 1):
    /// both `inv_d_raised` and the bias excursion limit.
    end: f64,
    /// The layer's direct gain `L`.
    linear: f64,
    supply_gain: f64,
    /// Sag or bias on: no closed-form tone.
    dynamic: bool,
    rate: f64,
    oversampling: Option<Oversampling>,
    pentode_fit: Option<pentode::PentodeFit>,
    terms: Vec<ToneTerm>,
    dc_block: bool,
    hpf: (f64, f64),
    /// With the drive following the volume: its follow (`None`: none).
    follow: Option<Box<follow::LoadFollow>>,
}

impl LoadCore {
    /// Build `layer` (its law on) at `rate` into `stage` (enabled). Off the
    /// audio thread: fits the emphasis (cached) and certifies the core.
    pub(crate) fn build(
        layer: &ChebyshevLayer,
        index: usize,
        stage: &OutputStage,
        rate: f64,
        dc_block: bool,
    ) -> Result<Self, HarmonicsError> {
        Self::build_reach(layer, index, stage, rate, dc_block, None)
    }

    /// [`Self::build`] with the bias reach `reach` (in the layer's units)
    /// certified as given (the drive follow's bound holds the reference's
    /// at every drive).
    pub(crate) fn build_reach(
        layer: &ChebyshevLayer,
        index: usize,
        stage: &OutputStage,
        rate: f64,
        dc_block: bool,
        reach: Option<f64>,
    ) -> Result<Self, HarmonicsError> {
        let err = |e: String| HarmonicsError::Dynamics(index, e);
        let law = layer.load_law.unwrap_or_default();
        law.validate().map_err(err)?;
        let antialias = law.oversample && !layer.has_crossover();
        let oversampling = (antialias && rate < NATIVE_LOAD_RATE_HZ).then(|| {
            let kernel = Arc::new(Kernel::new(Ratio::Up(LOAD_OVERSAMPLE)));
            let (up, down) = kernel.peak_norms();
            Oversampling {
                kernel,
                interpolation_l1: up,
                decimation_l1: down,
            }
        });
        let pentode_fit = if oversampling.is_some() && dc_block {
            pentode::PentodeFit::for_layer(layer, stage, rate)
        } else {
            None
        };
        let rate = if oversampling.is_some() {
            rate * LOAD_OVERSAMPLE as f64
        } else {
            rate
        };
        let emphasis = (!bypass_emphasis(&law, stage))
            .then(|| emphasis(&law, stage, rate))
            .transpose()
            .map_err(|e| err(format!("load_law: {e}")))?;
        let own = layer_amplitudes(layer)?;
        let linear = 1.0
            + own
                .iter()
                .enumerate()
                .map(|(i, a)| a * T_SLOPE_0[i + 2])
                .sum::<f64>();
        let d = db_to_lin(layer.drive_db);
        let l1 = emphasis.as_ref().map_or(1.0, |filter| filter.l1().max(1.0));
        let u = l1.min(1.0 / d);
        let d_raised = (d * u).min(1.0);
        let u = d_raised / d;
        // The core's curve in polynomial form: `b_k = C_k(d U) / C₁(d)` (the
        // curve's terms at drive `d U` in the layer's units, not renormalised
        // at the raised drive, so its fundamental may cross zero there),
        // scaled into the core's range by `κ`.
        let mut full = layer.clone();
        full.drive_db = 0.0;
        full.amount = 1.0;
        full.sag = None;
        full.bias = None;
        full.load_law = None;
        let a0 = layer_amplitudes(&full)?;
        let c1 = harmonic_amplitudes(a0, d)[1];
        let h = harmonic_amplitudes(a0, d_raised);
        let mut b = [0.0; HARMONICS_ORDERS];
        for (i, bk) in b.iter_mut().enumerate() {
            *bk = h[i + 2] / c1 * layer.amount;
        }
        let kappa = b.iter().fold(1.0_f64, |m, bk| m.max(bk.abs()));
        if !kappa.is_finite() {
            return Err(err("load_law: the curve cancels its fundamental".into()));
        }
        let a_raised = b.map(|bk| bk / kappa);
        // The core: sag, bias and tilt as the layer's, its bias in its units,
        // its curve `a_raised`.
        let mut raised = layer.clone();
        raised.preset = None;
        raised.load_law = None;
        raised.drive_db = 0.0;
        if let Some(bias) = &mut raised.bias {
            bias.depth /= u;
        }
        let mut cfg = TubeDynamicsConfig::from_dynamic_layer(&raised, dc_block)
            .map_err(|e| err(e.to_string()))?;
        cfg.amplitudes = a_raised;
        // The envelopes see the grid swing `d |x|`; the curve ends at
        // `1 / (d U)`.
        cfg.drive = d.min(1.0);
        cfg.edge = 1.0 / d_raised;
        let core = DynamicsCore::try_new_plate(
            &cfg,
            rate,
            reach.map(|r| r / u),
            layer.shared_plate_depth(),
        )
        .map_err(|e| err(e.to_string()))?;
        let end = 1.0 / d_raised;
        let z_max = core.z_max();
        let cap = end * crate::harmonics::layer::tube_dynamics::PAST_EDGE_REACH;
        let reach_max = end.max(z_max.min(cap));
        let (_, lo, hi) = core.bias_parts();
        let b_max = lo.abs().max(hi.abs());
        let m_min = (reach_max - b_max * z_max)
            .max(crate::harmonics::layer::tube_dynamics::OVERDRIVE_M_FLOOR * reach_max);
        // The native signal can reach the series edge. The interpolated
        // waveform can exceed it, without any clipping before the load filter.
        let input_peak = if antialias {
            (1.0 + crate::harmonics::SERIES_EDGE)
                * oversampling.as_ref().map_or(1.0, |o| o.interpolation_l1)
        } else {
            1.0
        };
        let scale_max = overdrive(input_peak * (l1 / u) * z_max / m_min).1;
        let current = if cfg.sag.depth_db > 0.0 && raised.amount > 0.0 {
            Some(self::current(stage, rate).map_err(|e| err(format!("load_law: {e}")))?)
        } else {
            None
        };
        let primary = if layer.amount > 0.0 {
            PrimaryDrive::new(layer, stage, rate, dc_block)
                .map_err(|e| err(format!("load_law.primary_cutoff: {e}")))?
        } else {
            None
        };
        let terms = (2..LEN)
            .filter(|&k| a_raised[k - 2] != 0.0)
            .map(|k| ToneTerm {
                k,
                weight: kappa * a_raised[k - 2],
                tilt: layer
                    .tilt
                    .as_ref()
                    .and_then(|t| TiltFilter::new(&t.order_shelves(k), k, rate)),
            })
            .collect();
        let fc = DC_BLOCK_HZ.min(0.1 * rate);
        let kk = (PI * fc / rate).tan();
        Ok(Self {
            emphasis,
            current,
            primary,
            amount: layer.amount,
            inv_u: 1.0 / u,
            drive: d,
            u,
            kappa,
            input_peak,
            scale_max,
            end,
            linear,
            supply_gain: if layer.amount > 0.0 {
                law.supply_gain.unwrap_or(0.0)
            } else {
                0.0
            },
            dynamic: raised.has_sag_or_bias() && raised.amount > 0.0,
            rate,
            oversampling,
            pentode_fit,
            terms,
            dc_block,
            hpf: (1.0 / (1.0 + kk), (kk - 1.0) / (1.0 + kk)),
            core,
            follow: None,
        })
    }

    fn emphasis_l1(&self) -> f64 {
        self.emphasis
            .as_ref()
            .map_or(1.0, |filter| filter.l1().max(1.0))
    }

    #[inline]
    fn emphasize(&self, state: &mut LoadState, input: f64) -> f64 {
        self.emphasis.as_ref().map_or(input, |filter| {
            filter.tick(&mut state.emphasis[..filter.stride()], input)
        })
    }

    /// Hold Drive Follow's direct gain at its reference and use the
    /// variable curve at every offset, including in the peak certificate.
    pub(crate) fn set_follow_linear(&mut self, linear: f64) {
        self.linear = linear;
        self.pentode_fit = None;
    }

    pub(crate) fn pentode_fit(&self) -> Option<&pentode::PentodeFit> {
        self.pentode_fit.as_ref()
    }

    pub(crate) fn plate(&self, st: &LoadState) -> f64 {
        self.core.plate_now(&st.core)
    }

    pub(crate) fn resampler(&self) -> Option<Resampler> {
        self.oversampling
            .as_ref()
            .map(|o| Resampler::new(o.kernel.clone(), Ratio::Up(LOAD_OVERSAMPLE)))
    }

    pub(crate) fn sample_factor(&self) -> usize {
        if self.oversampling.is_some() {
            LOAD_OVERSAMPLE
        } else {
            1
        }
    }

    pub(crate) fn rate(&self) -> f64 {
        self.rate
    }

    /// Maximum sample passed to the high-rate load and norm of its return FIR.
    pub(crate) fn distortion_reach(&self) -> (f64, f64) {
        (
            self.input_peak,
            self.oversampling.as_ref().map_or(1.0, |o| o.decimation_l1),
        )
    }

    /// Even correction including the DC blocker and the return FIR, at
    /// any drive. Drive makeup cancels the raw swing's factor of drive.
    fn bass_residual_bound(&self) -> f64 {
        self.primary.as_ref().map_or(0.0, |p| {
            let down = self.oversampling.as_ref().map_or(1.0, |o| o.decimation_l1);
            self.amount * p.bass_bound() * down
        })
    }

    #[inline(always)]
    fn bass_distortion(&self, st: &mut LoadState, x: f64, drive: f64) -> f64 {
        let Some(primary) = &self.primary else {
            return 0.0;
        };
        let (current, voltage) = primary.tick(&mut st.primary, x, drive);
        let even = primary.bass(&mut st.primary, x, drive, current, voltage);
        primary.block_bass(&mut st.primary, even * (self.amount / drive))
    }

    fn max_supply_loss(&self) -> f64 {
        self.supply_gain * (1.0 - self.core.envelope_range().0)
    }

    /// Bound the gain change relative to the direct path. The native
    /// split uses the gain interval's midpoint. The high-rate path keeps
    /// the resting gain on the delayed dry path and returns all of the
    /// rail-dependent correction through its FIR.
    fn supply_residual_bound(&self) -> f64 {
        let loss = self.linear.abs() * self.max_supply_loss();
        match &self.oversampling {
            Some(os) => loss * self.input_peak * os.decimation_l1,
            None => 0.5 * loss,
        }
    }

    #[inline(always)]
    fn with_supply_gain(&self, st: &LoadState, x: f64, distortion: f64) -> f64 {
        if self.supply_gain == 0.0 {
            return distortion;
        }
        let rail = self.core.rail_at(&st.core, self.core.plate_now(&st.core));
        let loss = self.supply_gain * (1.0 - rail);
        (1.0 - loss) * distortion - loss * self.linear * x
    }

    /// Whether sag or bias is on (its readout tones are simulated).
    pub(crate) fn dynamic(&self) -> bool {
        self.dynamic
    }

    pub(crate) fn supply_state<'a>(
        &'a self,
        state: &'a mut LoadState,
    ) -> (&'a DynamicsCore, &'a mut DynamicsState) {
        (&self.core, &mut state.core)
    }

    /// `(drive d, operating point b)` now, `b` in the layer's units.
    pub(crate) fn operating_point(&self, st: &LoadState) -> (f64, f64) {
        match &self.follow {
            // The bias the follow plays now, in the core's units now.
            Some(f) => {
                let (d, b) = self.core.operating_point_at(&st.core, f.bias());
                (d, b * self.units())
            }
            None => {
                let (d, b) = self.core.operating_point(&st.core);
                (d, b * self.u)
            }
        }
    }

    /// Live operating point after high-rate phase zero, with the bias
    /// parameters at the same ramp sample.
    pub(crate) fn operating_point_sample(&self, st: &LoadState, i: usize) -> (f64, f64) {
        match &self.follow {
            Some(f) => {
                let (inv_u, bias) = f.live_at(i);
                let (d, b) = self.core.operating_point_at(&st.core, bias);
                (d, b / inv_u)
            }
            None => self.operating_point(st),
        }
    }

    /// The detectors' inputs for `xc` at the grid swing per unit input
    /// `env`: the plate's on the output current into the load (bounded at
    /// full current), the others on the grid swing.
    #[inline(always)]
    pub(crate) fn swing(&self, st: &mut LoadState, xc: f64, env: f64) -> Swing {
        let grid = (env * xc.abs()).min(1.0);
        let plate = match &self.current {
            Some(f) => {
                let i = f.tick(&mut st.current[..f.stride()], xc);
                (env * i.abs()).min(1.0)
            }
            None => grid,
        };
        Swing { plate, grid }
    }

    /// The distortion of one sample in the layer's units (the sag
    /// compresses the curve, not the direct gain).
    #[inline(always)]
    pub(crate) fn parts(&self, st: &mut LoadState, xc: f64) -> f64 {
        let e = self.emphasize(st, xc);
        let sw = self.swing(st, xc, self.core.env_gain());
        self.kappa
            * self
                .core
                .tick_parts_driven(&mut st.core, sw, e * self.inv_u, self.end)
            + self.bass_distortion(st, xc, self.drive)
    }

    /// Complex DFT bins `[0..=q/2]` (cosine phase, scaled `1/q` at DC and
    /// Nyquist, `2/q` elsewhere) of each term's `scale * D_k(w)` under
    /// [`overdrive`] for preset-coordinate amplitude `m_preset`,
    /// `θ_n = 2π (p n mod q) / q + φ`, sampled over one period of length `q`.
    fn probe_all(&self, m_preset: f64, ph: f64, p: usize, q: usize) -> Vec<Vec<Complex64>> {
        use realfft::RealFftPlanner;
        let top = self.terms.iter().map(|t| t.k).max().unwrap_or(1);
        let mut bufs: Vec<Vec<f64>> = vec![vec![0.0; q]; self.terms.len()];
        let mut d = [0.0; LEN];
        for n in 0..q {
            let idx = (p * n) % q;
            let th = 2.0 * PI * idx as f64 / q as f64 + ph;
            let (wp, scale) = overdrive(m_preset * th.cos());
            let w = (wp * self.end).clamp(-1.0, 1.0);
            let (mut t0, mut t1) = (1.0, w);
            for (k, dk) in d.iter_mut().enumerate().take(top + 1).skip(2) {
                let t2 = 2.0 * w * t1 - t0;
                t0 = t1;
                t1 = t2;
                *dk = scale * (t1 - T_SLOPE_0[k] * w - T_AT_0[k]);
            }
            for (buf, t) in bufs.iter_mut().zip(&self.terms) {
                buf[n] = d[t.k];
            }
        }
        let mut planner = RealFftPlanner::<f64>::new();
        let fft = planner.plan_fft_forward(q);
        let mut scratch = fft.make_scratch_vec();
        let inv_q = 1.0 / q as f64;
        bufs.into_iter()
            .map(|mut buf| {
                let mut spec = fft.make_output_vec();
                fft.process_with_scratch(&mut buf, &mut spec, &mut scratch)
                    .expect("FFT length matches q");
                for (b, s) in spec.iter_mut().enumerate() {
                    let real = b == 0 || 2 * b == q;
                    *s *= if real { inv_q } else { 2.0 * inv_q };
                    if real {
                        s.im = 0.0;
                    }
                }
                spec
            })
            .collect()
    }

    /// Cosine-phase harmonics `[DC, H1, …, H_max]` of `scale * D_k(w)` under
    /// [`overdrive`] for preset-coordinate amplitude `m_preset` (real FFT on
    /// [`QUADRATURE`] samples).
    fn order_harmonics_up_to(k: usize, m_preset: f64, inv_d_raised: f64, max: usize) -> Vec<f64> {
        use realfft::RealFftPlanner;
        let n = QUADRATURE;
        let mut buf: Vec<f64> = (0..n)
            .map(|i| {
                let th = 2.0 * PI * i as f64 / n as f64;
                let (wp, scale) = overdrive(m_preset * th.cos());
                let w = (wp * inv_d_raised).clamp(-1.0, 1.0);
                let (mut t0, mut t1) = (1.0, w);
                for _ in 2..=k {
                    let t2 = 2.0 * w * t1 - t0;
                    t0 = t1;
                    t1 = t2;
                }
                scale * (t1 - T_SLOPE_0[k] * w - T_AT_0[k])
            })
            .collect();
        let mut planner = RealFftPlanner::<f64>::new();
        let fft = planner.plan_fft_forward(n);
        let mut spec = fft.make_output_vec();
        fft.process(&mut buf, &mut spec)
            .expect("FFT length matches QUADRATURE");
        let inv_n = 1.0 / n as f64;
        (0..=max)
            .map(|j| {
                spec[j].re
                    * if j == 0 || 2 * j == n {
                        inv_n
                    } else {
                        2.0 * inv_n
                    }
            })
            .collect()
    }

    /// Steady-state tone `[DC, H1, …, H15]` plus any in-band aliases above
    /// order 15 produced by [`overdrive`] on sampled bins not claimed by
    /// orders `0..=15`.
    pub(crate) fn steady_tone_with_aliases(
        &self,
        rate: f64,
        freq: f64,
        amp: f64,
    ) -> Option<(ToneSpectrum, Vec<ExtraAlias>)> {
        if self.dynamic || self.oversampling.is_some() || self.primary.is_some() {
            return None;
        }
        // With the drive following the volume, only held where it was built.
        if self.follow.as_ref().is_some_and(|f| !f.at_build()) {
            return None;
        }
        debug_assert_eq!(rate, self.rate);
        let g = self
            .emphasis
            .as_ref()
            .map_or(Complex64::ONE, |filter| filter.response(freq));
        let (m_preset, ph) = (g.norm() * amp * self.drive, g.arg());
        let w = 2.0 * PI * freq / rate;
        let (b0, a1) = self.hpf;
        let hpf_at = |omega: f64| {
            let z = Complex64::from_polar(1.0, -omega);
            b0 * (1.0 - z) / (1.0 + a1 * z)
        };
        let mut y = [Complex64::new(0.0, 0.0); READOUT_LEN];
        y[1] += (self.linear - 1.0) * amp;
        let mut extra = Vec::new();
        let periodic = if m_preset > OVERDRIVE_PROBE_MIN {
            period(freq, rate)
        } else {
            None
        };
        if let Some((p, q)) = periodic {
            let specs = self.probe_all(m_preset, ph, p, q);
            for (i, t) in self.terms.iter().enumerate() {
                let mut h = [Complex64::new(0.0, 0.0); READOUT_LEN];
                for (j, hj) in h.iter_mut().enumerate() {
                    let r = (j * p) % q;
                    *hj = if 2 * r <= q {
                        specs[i][r]
                    } else {
                        specs[i][q - r].conj()
                    };
                }
                crate::harmonics::keep_sampled_bins(&mut h, freq, rate);
                for (j, (yj, &c)) in y.iter_mut().zip(&h).enumerate() {
                    if c == Complex64::new(0.0, 0.0) {
                        continue;
                    }
                    let mut v = t.weight * c;
                    if let Some(f) = &t.tilt {
                        v *= f.response(w * j as f64);
                    }
                    if self.dc_block && t.k.is_multiple_of(2) {
                        v *= hpf_at(w * j as f64);
                    }
                    *yj += v;
                }
            }
            // Derive aliases above order 15 from every remaining sampled bin.
            let half = q / 2;
            let mut claimed = vec![false; half + 1];
            for k in 0..READOUT_LEN {
                let r = (k * p) % q;
                claimed[r.min(q - r)] = true;
            }
            let mut order_of_bin = vec![0u32; half + 1];
            for k in READOUT_LEN..=q {
                let r = (k * p) % q;
                let b = r.min(q - r);
                if !claimed[b] && order_of_bin[b] == 0 {
                    order_of_bin[b] = k as u32;
                }
            }
            for b in 1..=half {
                let order = order_of_bin[b];
                if order == 0 || f64::from(order) * freq <= 0.5 * rate {
                    continue;
                }
                let wb = 2.0 * PI * b as f64 / q as f64;
                let mut sum = Complex64::new(0.0, 0.0);
                for (i, t) in self.terms.iter().enumerate() {
                    let mut v = t.weight * specs[i][b];
                    if let Some(f) = &t.tilt {
                        v *= f.response(wb);
                    }
                    if self.dc_block && t.k.is_multiple_of(2) {
                        v *= hpf_at(wb);
                    }
                    sum += v;
                }
                if sum.norm() > 0.0 {
                    extra.push((order, b as f64 * rate / q as f64, sum));
                }
            }
        } else {
            let max_ord = if m_preset > OVERDRIVE_PROBE_MIN {
                ALIAS_MAX_ORDER
            } else {
                READOUT_LEN - 1
            };
            let mut extra_by_k: Vec<Complex64> = vec![Complex64::new(0.0, 0.0); max_ord + 1];
            for t in &self.terms {
                let h = Self::order_harmonics_up_to(t.k, m_preset, self.end, max_ord);
                for (j, &c) in h.iter().enumerate() {
                    if c == 0.0 {
                        continue;
                    }
                    let mut v = t.weight * Complex64::from_polar(c, j as f64 * ph);
                    if let Some(f) = &t.tilt {
                        v *= f.response(w * j as f64);
                    }
                    if self.dc_block && t.k.is_multiple_of(2) {
                        v *= hpf_at(w * j as f64);
                    }
                    if j < READOUT_LEN {
                        y[j] += v;
                    } else if j as f64 * freq > 0.5 * rate {
                        extra_by_k[j] += v;
                    }
                }
            }
            for (k, &v) in extra_by_k.iter().enumerate().skip(READOUT_LEN) {
                if v.norm() > 0.0 {
                    extra.push((k as u32, crate::harmonics::folded_hz(k, freq, rate), v));
                }
            }
        }
        Some((y, extra))
    }
}

/// Longest period, in samples, a clipped readout tone is probed over.
const PROBE_MAX_PERIOD: usize = 4096;

/// `(p, q)`: the tone at `freq` repeats every `q` samples at `rate` (`p`
/// cycles, `q` the least, at most [`PROBE_MAX_PERIOD`]).
fn period(freq: f64, rate: f64) -> Option<(usize, usize)> {
    let r = freq / rate;
    (1..=PROBE_MAX_PERIOD).find_map(|q| {
        let c = r * q as f64;
        let p = c.round();
        ((c - p).abs() < 1e-9 * c.max(1.0) && p >= 1.0).then_some((p as usize, q))
    })
}

impl LayerKind for LoadCore {
    type State = LoadState;

    /// `κ δ(clamp(g ∗ x / U)) + (L − 1) x`: the layer minus the dry signal
    /// the bank carries.
    #[inline(always)]
    fn tick(&self, st: &mut LoadState, xc: f64) -> f64 {
        if let Some(f) = &self.follow {
            // Held (a readout's stage at a volume).
            return self.follow_tick(f, st, xc, 0);
        }
        let d = self.parts(st, xc);
        self.with_supply_gain(st, xc, d) + (self.linear - 1.0) * xc
    }

    #[inline(always)]
    fn tick_follow(&self, st: &mut LoadState, xc: f64, i: usize, g: &FollowRamp) -> f64 {
        match &self.follow {
            Some(f) => self.follow_tick(f, st, xc, i),
            None => {
                let [gin, gout, _] = g.get(i);
                self.tick_scaled(st, xc, gin, gout)
            }
        }
    }

    #[inline(always)]
    fn tick_pair_follow(
        &self,
        st0: &mut LoadState,
        st1: &mut LoadState,
        xc: [f64; 2],
        i: usize,
        g: &FollowRamp,
    ) -> (f64, f64) {
        (
            self.tick_follow(st0, xc[0], i, g),
            self.tick_follow(st1, xc[1], i, g),
        )
    }

    fn split(&self) -> Split {
        if let Some(o) = &self.oversampling {
            return Split::Fixed {
                linear: 1.0 - self.linear,
                delayed: 0.0,
                residual: o.decimation_l1
                    * self.kappa
                    * self.scale_max
                    * self.core.remainder_bound()
                    + self.supply_residual_bound()
                    + self.bass_residual_bound()
                    + self
                        .pentode_fit
                        .as_ref()
                        .map_or(0.0, pentode::PentodeFit::bound),
            };
        }
        let mid = self.linear * (1.0 - 0.5 * self.max_supply_loss());
        Split::Fixed {
            linear: 1.0 - mid,
            delayed: 0.0,
            residual: self.kappa * self.scale_max * self.core.remainder_bound()
                + self.supply_residual_bound()
                + self.bass_residual_bound(),
        }
    }

    fn reach_bound(&self) -> Option<f64> {
        // Its emphasis and curve run on the input as it comes (the curve's
        // table spans |v| <= U, the clamp to it holds its remainder); its
        // direct part (L d − 1) x grows with it.
        let l = self.linear;
        if self.oversampling.is_some() {
            // The remainder already covers the full series edge. Only
            // the delayed direct correction grows past native full scale.
            return Some((l - 1.0).abs());
        }
        let low = l * (1.0 - self.max_supply_loss());
        Some((low - 1.0).abs().max((l - 1.0).abs()))
    }

    fn margin(&self) -> f64 {
        // Rounding in κ and the difference with the dry signal (the core's
        // bounds carry their own margin).
        1e-12
    }

    fn steady_tone(&self, rate: f64, freq: f64, amp: f64) -> Option<ToneSpectrum> {
        self.steady_tone_with_aliases(rate, freq, amp)
            .map(|(y, _)| y)
    }

    fn readout_cost(&self, _rate: f64) -> f64 {
        if self.dynamic || self.oversampling.is_some() || self.primary.is_some() {
            crate::harmonics::layer::tube_dynamics::READOUT_COST
                * self.core.cost_factor()
                * self.sample_factor() as f64
        } else {
            0.0
        }
    }

    fn readout_settle_s(&self) -> f64 {
        // The emphasis and the DC blocker.
        crate::harmonics::READOUT_SETTLE_SECONDS
    }

    fn presettle(&self, st: &mut LoadState, xc: &[f64]) {
        // With the follow, the envelopes see the drive now.
        let env = self
            .follow
            .as_ref()
            .map_or(self.core.env_gain(), |f| f.drive());
        match &self.current {
            // The plate detector on the load's current over the loop, its
            // filter settled on the loop first (at least a second of it).
            Some(f) => {
                let mut z = [0.0; EMPHASIS_STATES];
                let z = &mut z[..f.stride()];
                let n = xc.len().max(1);
                let passes = (self.rate / n as f64).ceil().clamp(1.0, 1e6) as usize;
                for _ in 0..passes {
                    for &x in xc {
                        f.tick(z, x);
                    }
                }
                let i: Vec<f64> = xc.iter().map(|&x| f.tick(z, x)).collect();
                self.core.presettle_load(&mut st.core, xc, env, &i);
            }
            None => self.core.presettle_env(&mut st.core, xc, env),
        }
    }

    fn bias_limit(&self) -> Option<(f64, f64)> {
        self.core
            .bias_limit()
            .map(|(depth, reach)| (depth * self.u, reach * self.u))
    }

    fn rest_gain(&self) -> f64 {
        self.linear - 1.0
    }

    #[inline]
    fn end_block(&self, st: &mut LoadState) {
        match &self.follow {
            // The follow's filters, which can be on orders the core has
            // none for.
            Some(f) => {
                if f.terms.tilted {
                    self.core.end_block_terms(&mut st.core, &f.terms.filters);
                }
            }
            None => self.core.end_block(&mut st.core),
        }
        if let Some(filter) = &self.emphasis {
            filter.flush(&mut st.emphasis[..filter.stride()]);
        }
        if let Some(f) = &self.current {
            f.flush(&mut st.current[..f.stride()]);
        }
        if let Some(primary) = &self.primary {
            primary.flush(&mut st.primary);
        }
    }
}

pub(crate) mod follow;

#[cfg(test)]
mod tests;

pub(crate) mod span;

pub(crate) mod pentode;

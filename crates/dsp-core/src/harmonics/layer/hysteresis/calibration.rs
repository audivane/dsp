//! Tape drive calibration, formulation fitting and bound probes, run when
//! constructing a layer.

use super::machine::{Oversampler, Playback, RecordEq, ShortWave, biased_width};
use super::{
    ALPHA_TILDE, BassEq, ChannelState, HYSTERESIS_MAX_ASYMMETRY, HYSTERESIS_MAX_CALIBRATION_HZ,
    HYSTERESIS_MAX_EQ_DB, HYSTERESIS_MAX_EQ_HZ, HYSTERESIS_MAX_H3_DB,
    HYSTERESIS_MIN_CALIBRATION_HZ, HYSTERESIS_MIN_EQ_HZ, HYSTERESIS_MIN_H3_DB, HysteresisConfig,
    HysteresisCore, HysteresisError, JaParams, MAX_SUBSTEPS, STEP_STRETCH, langevin_and_deriv,
};
use crate::harmonics::layer::tilt::TiltFilter;
use crate::{
    Complex64,
    math::db::{db_to_lin, lin_to_db},
};
use audivane_protocol::{OrderTilt, TapeMachine, TiltShelf};
use std::f64::consts::PI;

/// First-order DC blocker corner frequency in Hz on the distortion residual.
const DC_BLOCK_HZ: f64 = 5.0;

/// Minimum dimensionless pinning field `k̃` (`saturation = 0.0`).
const K_TILDE_MIN: f64 = 0.5;
/// Ratio `k̃_max / k̃_min` across `saturation ∈ [0, 1]` (`0.5 ..= 8.0`).
const K_TILDE_SPAN: f64 = 16.0;
/// Reversibility span: `c = 1.0 - C_SPAN * width` (`width = 0 -> c = 1.0`,
/// `width = 1 -> c = 0.5`).
const C_SPAN: f64 = 0.5;

/// Maximum RK4 step in dimensionless field `h` relative to the Langevin knee
/// scale (`1.0`). Combined with `0.5 * k̃` to stay well inside RK4's stability
/// region (`|λ| <= 2.785`) and accurately resolve the Langevin curvature.
const MAX_LANGEVIN_STEP_DH: f64 = 0.75;

/// Minimum periodic samples per evaluation in build-time calibration.
const CAL_MIN_POINTS: usize = 256;
/// Highest calibration probe frequency, as a fraction of the output rate
/// (its H3 stays below Nyquist): a higher `calibration_hz` is calibrated
/// here.
const CAL_MAX_PROBE: f64 = 0.16;

/// The residual bound is the probed largest residual times this, when
/// that is below the analytic bound ([`residual_probe`]); the output and DC
/// estimate bounds add this fraction of it (`(PROBE_MARGIN − 1) ×` the
/// probed residual) to what the probe reached.
const PROBE_MARGIN: f64 = 1.5;
/// States on the probe's last major-loop turn that it jumps from.
const PROBE_STATES: usize = 16;
/// The path's output clamp `Q` holds `|x_c + p| <= Q` with `p` this much
/// above what [`path_probe`] reaches: smaller than [`PROBE_MARGIN`], since
/// the probe includes a search for the path's worst case (which reaches
/// 1.5–1.7× the excess over full scale random ramps, jumps and holds do).
const WORST_CASE_MARGIN: f64 = 1.1;
/// The field offset's unit: `asymmetry = 1` offsets the core's field by
/// the Langevin knee (`h = 1`, where `L` has bent to 0.31 of saturation),
/// whatever the drive.
const ASYMMETRY_FIELD: f64 = 1.0;
/// A layer whose fundamental at the calibration frequency rises more than
/// this above its small-signal gain at any of these levels expands (a field
/// offset deep in saturation): refused.
const MAX_EXPANSION_DB: f64 = 1.0;
const EXPANSION_LEVELS_DB: [f64; 6] = [-40.0, -30.0, -20.0, -12.0, -6.0, 0.0];
/// Highest rate the layer's path is probed at ([`path_probe`]); above it
/// the probe runs on the layer calibrated there (the loop is rate
/// independent; this keeps the build short and the clamps the same at
/// every higher rate).
const PATH_PROBE_MAX_RATE: f64 = 96_000.0;

impl HysteresisCore {
    /// Calibrate a hysteresis layer at `output_rate` (validated; off the audio
    /// thread). Always validates and solves the drive at `amount = 1`, even
    /// when `config.amount == 0`, so unreachable targets fail at build time.
    #[cfg(test)]
    pub(crate) fn try_new(
        config: &HysteresisConfig,
        output_rate: f64,
    ) -> Result<Self, HysteresisError> {
        Self::try_new_scaled(config, output_rate, 1.0).map(|(c, _)| c)
    }

    /// `try_new` with the solved drive times `scale`, capped where
    /// the loop stops integrating stably; returns the scale used. Probed at
    /// that drive, so its bound holds for every input within full scale
    /// there (and, through a gain `r <= 1` in front and `1/r` after with
    /// the path held to the same bound, at every drive below it).
    pub(crate) fn try_new_scaled(
        config: &HysteresisConfig,
        output_rate: f64,
        scale: f64,
    ) -> Result<(Self, f64), HysteresisError> {
        let (cal, scale) = Calibrated::new_scaled(config, output_rate, scale)?;
        let mut core = cal.core_unprobed(config.amount);
        let op = cal.operating();
        // The residual: its analytic bound, tightened by the probe.
        let d_an = if cal.h_bias == 0.0 {
            // The field `g z` with `|z| <= Z` is `(g Z)(z / Z)`: the bound
            // at drive `g Z`, times `Z`.
            certified_residual_bound(cal.ja, cal.drive * cal.z_max, cal.m_star) * cal.z_max
        } else {
            // `|m − m_b| <= m* + |m_b|`.
            (cal.m_star + cal.m_bias.abs()) * op.inv_chi_g + cal.z_max
        };
        let d_probe = residual_probe(&op, cal.z_max);
        core.d_max = d_an.min(PROBE_MARGIN * d_probe);
        #[cfg(test)]
        {
            core.d_analytic = d_an;
            core.d_probe = d_probe;
        }
        // The path: probed through the whole layer (EQ, blocker, inverse) at
        // up to PATH_PROBE_MAX_RATE.
        let probe_rate = output_rate.min(PATH_PROBE_MAX_RATE);
        // The machine's playback response carries the music too, and a hot
        // core's saturation takes some of its overshoot away (a full-scale
        // 20 Hz square through the head bump's fall reaches less at the
        // drive follow's top than nearly linear, at low volume): the linear
        // limit's exact bound as well, the L1 norms of its impulse response
        // at the output rate (on its own thread while the probe runs).
        let linear = || -> Result<(f64, f64), HysteresisError> {
            if cal.eq.play.is_none() && !cal.eq.os.has_gap() {
                return Ok((0.0, 0.0));
            }
            Ok(linear_path_l1(&core))
        };
        let probe = || -> Result<(f64, f64), HysteresisError> {
            if probe_rate == output_rate {
                return Ok(path_probe(&core, probe_rate));
            }
            let mut at = Calibrated::new_scaled(config, probe_rate, scale)?
                .0
                .core_unprobed(config.amount);
            at.d_max = core.d_max;
            Ok(path_probe(&at, probe_rate))
        };
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        let (probed, lin) = std::thread::scope(|s| {
            let lin = s.spawn(linear);
            let probed = probe();
            (
                probed,
                lin.join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
            )
        });
        // The browser build has no threads: both on this one, the probe
        // first as above.
        #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
        let (probed, lin) = (probe(), linear());
        let ((p_max, xp_max), (y_lin, q_lin)) = (probed?, lin?);
        // Or, where tighter, the path's certified bound from the residual's
        // clamp: the blocker's estimate is a convex mix of past residuals,
        // so `|HPF(D(d))| <= 2 b0 ‖D‖₁ D`, and the inverse EQ adds its
        // `‖p⁻¹‖₁` (without a playback response or gap loss: they carry
        // the music too, so the probe alone bounds them).
        let y_an = if cal.eq.play.is_none() && !cal.eq.os.has_gap() {
            let post =
                cal.eq.bass.map_or(1.0, |e| e.post_l1) * cal.eq.rec.map_or(1.0, |r| r.post_l1);
            config.amount * post * cal.eq.os.down_l1 * 2.0 * cal.hpf_b0 * core.d_max
        } else {
            f64::INFINITY
        };
        core.y_max = (PROBE_MARGIN * p_max).max(y_lin).min(y_an);
        core.q_max = xp_max.max(q_lin).max(1.0);
        core.drive_scale = scale;
        Ok((core, scale))
    }

    /// Validate `config` and calibrate it at `output_rate` without the
    /// probes (what the daemon checks at every engine rate).
    pub(crate) fn check(
        config: &HysteresisConfig,
        output_rate: f64,
    ) -> Result<(), HysteresisError> {
        Calibrated::new(config, output_rate).map(drop)
    }
}

fn validate_config(config: &HysteresisConfig) -> Result<(), HysteresisError> {
    if let Some(m) = &config.machine {
        m.validate().map_err(HysteresisError::InvalidParameter)?;
    }
    if !config.saturation.is_finite() || !(0.0..=1.0).contains(&config.saturation) {
        return Err(HysteresisError::InvalidParameter(format!(
            "saturation must be in 0..=1 (got {})",
            config.saturation
        )));
    }
    if !config.width.is_finite() || !(0.0..=1.0).contains(&config.width) {
        return Err(HysteresisError::InvalidParameter(format!(
            "width must be in 0..=1 (got {})",
            config.width
        )));
    }
    if !config.amount.is_finite() || !(0.0..=1.0).contains(&config.amount) {
        return Err(HysteresisError::InvalidParameter(format!(
            "amount must be in 0..=1 (got {})",
            config.amount
        )));
    }
    if !config.target_h3_db.is_finite()
        || !(HYSTERESIS_MIN_H3_DB..=HYSTERESIS_MAX_H3_DB).contains(&config.target_h3_db)
    {
        return Err(HysteresisError::InvalidParameter(format!(
            "target_h3_db must be in {HYSTERESIS_MIN_H3_DB}..={HYSTERESIS_MAX_H3_DB} dBc (got {})",
            config.target_h3_db
        )));
    }
    if !config.calibration_hz.is_finite()
        || !(HYSTERESIS_MIN_CALIBRATION_HZ..=HYSTERESIS_MAX_CALIBRATION_HZ)
            .contains(&config.calibration_hz)
    {
        return Err(HysteresisError::InvalidParameter(format!(
            "calibration_hz must be in {HYSTERESIS_MIN_CALIBRATION_HZ}..={HYSTERESIS_MAX_CALIBRATION_HZ} Hz (got {})",
            config.calibration_hz
        )));
    }
    if !config.asymmetry.is_finite() || config.asymmetry.abs() > HYSTERESIS_MAX_ASYMMETRY {
        return Err(HysteresisError::InvalidParameter(format!(
            "asymmetry must be in -{HYSTERESIS_MAX_ASYMMETRY}..={HYSTERESIS_MAX_ASYMMETRY} (got {})",
            config.asymmetry
        )));
    }
    if let Some((hz, db)) = config.bass_eq {
        if !hz.is_finite() || !(HYSTERESIS_MIN_EQ_HZ..=HYSTERESIS_MAX_EQ_HZ).contains(&hz) {
            return Err(HysteresisError::InvalidParameter(format!(
                "bass_eq.hz must be in {HYSTERESIS_MIN_EQ_HZ}..={HYSTERESIS_MAX_EQ_HZ} Hz (got {hz})"
            )));
        }
        if !db.is_finite() || !(0.0..=HYSTERESIS_MAX_EQ_DB).contains(&db) {
            return Err(HysteresisError::InvalidParameter(format!(
                "bass_eq.db must be in 0..={HYSTERESIS_MAX_EQ_DB} dB (got {db})"
            )));
        }
    }
    Ok(())
}

impl JaParams {
    fn from_config(config: &HysteresisConfig) -> Self {
        let c = 1.0 - C_SPAN * config.width;
        let k_tilde = K_TILDE_MIN * K_TILDE_SPAN.powf(config.saturation);
        let max_step_dh = (0.5 * k_tilde).min(MAX_LANGEVIN_STEP_DH);
        let chi0 = (c / 3.0) / (1.0 - c * ALPHA_TILDE / 3.0);
        Self {
            c,
            inv_k: 1.0 / k_tilde,
            max_step_dh,
            chi0,
        }
    }
}

/// Unique positive fixed point `m* ∈ [0, 1)` of `m* = L(g + α̃ m*)`.
/// Exists and is unique because `α̃ L'(q) <= α̃ / 3 << 1`.
fn saturation_fixed_point(g: f64) -> f64 {
    if g <= 0.0 {
        return 0.0;
    }
    let mut m = langevin_and_deriv(g).0;
    for _ in 0..16 {
        let q = g + ALPHA_TILDE * m;
        let (l, lp) = langevin_and_deriv(q);
        let err = m - l;
        m -= err / (1.0 - ALPHA_TILDE * lp);
        if err.abs() <= 1e-15 * m.abs().max(1e-15) {
            break;
        }
    }
    m.clamp(0.0, 1.0)
}

/// The core's rest point with the field offset `h_bias`: the anhysteretic
/// magnetization there, `m_b = L(h_b + α̃ m_b)` (the state an AC bias field
/// leaves the tape in around the offset), and the small-signal (reversible)
/// susceptibility there, `χ_b = c L'(q_b) / (1 − α̃ c L'(q_b))`. At `m = m_an`
/// the irreversible term is 0, so small signals around the rest point see
/// exactly `χ_b`: the residual `(m − m_b)/(χ_b g) − z` keeps no linear part.
/// Without an offset: `(0, χ₀)`.
fn rest_point(ja: JaParams, h_bias: f64) -> (f64, f64) {
    if h_bias == 0.0 {
        return (0.0, ja.chi0);
    }
    let m = saturation_fixed_point(h_bias.abs()).copysign(h_bias);
    let lp = langevin_and_deriv(h_bias + ALPHA_TILDE * m).1;
    (m, ja.c * lp / (1.0 - ALPHA_TILDE * ja.c * lp))
}

impl BassEq {
    fn new((hz, db): (f64, f64), rate: f64) -> Option<Self> {
        let shelf = |db: f64| OrderTilt {
            low: TiltShelf::new(hz, db),
            high: TiltShelf::new(crate::harmonics::layer::tilt::UNITY_HZ, 0.0),
        };
        let pre = TiltFilter::new(&shelf(db), 1, rate)?;
        let post = TiltFilter::new(&shelf(-db), 1, rate)?;
        Some(Self {
            pre,
            post,
            post_l1: post.l1_norm(),
        })
    }
}

/// Everything linear around the core at one rate: the bass EQ pair, the
/// tape machine's record EQ and playback response, and the oversampling
/// ([`crate::harmonics::layer::hysteresis::machine`]).
#[derive(Clone, Debug)]
struct Emphasis {
    bass: Option<BassEq>,
    rec: Option<RecordEq>,
    /// The short-wavelength saturation after the core.
    sw: Option<ShortWave>,
    play: Option<Playback>,
    os: Oversampler,
    /// Certified bounds of the core's input and of its step from one core
    /// sample to the next, for inputs within full scale
    /// ([`Self::bounds`]).
    z_max: f64,
    jump: f64,
}

impl Emphasis {
    /// `config`'s at `rate`, with the short-wavelength ceiling `f0` (Hz
    /// per ips; from the machine's formulation).
    fn new(config: &HysteresisConfig, rate: f64, f0: Option<f64>) -> Self {
        let m = config.machine.as_ref();
        let mut e = Self {
            bass: config.bass_eq.and_then(|e| BassEq::new(e, rate)),
            rec: m.and_then(|m| RecordEq::new(m, rate)),
            sw: m.zip(f0).and_then(|(m, f)| ShortWave::new(m, f, rate)),
            play: m.and_then(|m| Playback::new(m, rate)),
            os: Oversampler::new(rate, m.map(|m| (m.gap_um, m.speed_ips))),
            z_max: 1.0,
            jump: 2.0,
        };
        (e.z_max, e.jump) = e.bounds();
        e
    }

    /// The exact worst cases of the core's input `z = U(P x)` over inputs
    /// within full scale: `max Σ|c|` over the interpolator's phases, `c` the
    /// coefficients of one core sample on the input (the impulse response
    /// of `P` through that phase), and `max Σ|Δc|` between consecutive core
    /// samples (a phase to the next, and the last to the next input's
    /// first). `P`'s impulse response is run until it has decayed below
    /// 1e-15 of its peak; the rest is covered by a 1e-9 margin.
    fn bounds(&self) -> (f64, f64) {
        let rate = self.os.rate;
        let mut p = Vec::new();
        if self.bass.is_none() && self.rec.is_none() {
            p.push(1.0);
        } else {
            let mut st = ChannelState::default();
            let cap = (2.0 * rate) as usize;
            let mut quiet = 0;
            let mut peak = 0.0_f64;
            while p.len() < cap {
                let v = self.front(&mut st, if p.is_empty() { 1.0 } else { 0.0 });
                peak = peak.max(v.abs());
                p.push(v);
                quiet = if v.abs() < 1e-15 * peak { quiet + 1 } else { 0 };
                if quiet > 64 {
                    break;
                }
            }
        }
        let os = &self.os;
        let (r, k) = (os.factor, os.up_taps);
        // Phase `ph`'s coefficient on the input `t` samples back.
        let coef: Vec<Vec<f64>> = (0..r)
            .map(|ph| {
                let a = &os.up[ph * k..(ph + 1) * k];
                let mut c = vec![0.0; p.len() + k - 1];
                for j in 0..k {
                    let aj = a[k - 1 - j];
                    if aj != 0.0 {
                        for (i, &pi) in p.iter().enumerate() {
                            c[i + j] += aj * pi;
                        }
                    }
                }
                c
            })
            .collect();
        let z_max = coef
            .iter()
            .map(|c| c.iter().map(|v| v.abs()).sum::<f64>())
            .fold(0.0, f64::max);
        let mut jump = 0.0_f64;
        for ph in 0..r {
            let j: f64 = if ph + 1 < r {
                coef[ph + 1]
                    .iter()
                    .zip(&coef[ph])
                    .map(|(a, b)| (a - b).abs())
                    .sum()
            } else {
                // Phase 0 of the next input reads one input later.
                let (next, last) = (&coef[0], &coef[r - 1]);
                (0..=next.len())
                    .map(|u| {
                        let a = next.get(u).copied().unwrap_or(0.0);
                        let b = if u == 0 { 0.0 } else { last[u - 1] };
                        (a - b).abs()
                    })
                    .sum()
            };
            jump = jump.max(j);
        }
        (z_max * (1.0 + 1e-9) + 1e-9, jump * (1.0 + 1e-9) + 1e-9)
    }

    /// The core input at the output rate, as [`HysteresisCore::front`].
    fn front(&self, st: &mut ChannelState, x: f64) -> f64 {
        let mut z = x;
        if let Some(eq) = &self.bass {
            z = eq.pre.tick(&mut st.pre, z);
        }
        if let Some(r) = &self.rec {
            for (f, s) in r.pre.iter().zip(&mut st.rec) {
                z = f.tick(s, z);
            }
        }
        z
    }

    /// `|P(f)|` into the core.
    fn pre_gain(&self, f: f64) -> f64 {
        let rate = self.os.rate;
        self.bass.map_or(1.0, |e| e.gain(f, rate)) * self.rec.map_or(1.0, |r| r.gain(f))
    }

    /// The playback response the whole output leaves through at `f`.
    fn out_gain(&self, f: f64) -> f64 {
        self.play.map_or(1.0, |p| p.response(f).norm()) * self.os.gap_gain(f)
    }
}

/// Complex frequency response of the 1st-order bilinear HPF
/// `H(z) = b0 (1 - z⁻¹) / (1 + a1 z⁻¹)` at `freq_hz`.
fn hpf_response(b0: f64, a1: f64, freq_hz: f64, sample_rate: f64) -> Complex64 {
    let w = 2.0 * PI * freq_hz / sample_rate;
    let (sin_w, cos_w) = w.sin_cos();
    let nr = b0 * (1.0 - cos_w);
    let ni = b0 * sin_w;
    let dr = 1.0 + a1 * cos_w;
    let di = -a1 * sin_w;
    let den = dr * dr + di * di;
    Complex64::new((nr * dr + ni * di) / den, (ni * dr - nr * di) / den)
}

/// Design the 5 Hz 1st-order bilinear HPF `(b0, a1)` at `output_rate`.
fn design_dc_blocker(output_rate: f64) -> (f64, f64) {
    let fc = DC_BLOCK_HZ.min(0.1 * output_rate);
    let k = (PI * fc / output_rate).tan();
    let b0 = 1.0 / (1.0 + k);
    let a1 = (k - 1.0) / (1.0 + k);
    (b0, a1)
}

/// Precomputed coherent cosine table for steady-state periodic H3 evaluation
/// via Poincaré fixed-point iteration.
struct PeriodicProbe {
    ja: JaParams,
    hpf_1: Complex64,
    hpf_3: Complex64,
    /// Field offset `h_b`.
    h_bias: f64,
    /// `|P(f)|` and `|P(3f)|` of the EQ into the core (bass pair and record
    /// EQ; 1 without them): the core sees the tone at `|P(f)|` times its
    /// level, and its harmonic `k` leaves through `P⁻¹(k f)`.
    eq_1: f64,
    eq_3: f64,
    /// The playback response on the whole output at `f` and `3f`.
    out_1: f64,
    out_3: f64,
    /// The short-wavelength saturation before the playback, and `f`.
    sw: Option<ShortWave>,
    freq: f64,
    cos1: Vec<f64>,
    sin1: Vec<f64>,
    cos3: Vec<f64>,
    sin3: Vec<f64>,
}

impl PeriodicProbe {
    fn new(
        ja: JaParams,
        hpf_b0: f64,
        hpf_a1: f64,
        freq_hz: f64,
        sample_rate: f64,
        h_bias: f64,
        eq: &Emphasis,
    ) -> Self {
        Self::with_gains(
            ja,
            hpf_b0,
            hpf_a1,
            freq_hz,
            sample_rate,
            h_bias,
            [eq.pre_gain(freq_hz), eq.pre_gain(3.0 * freq_hz)],
            [eq.out_gain(freq_hz), eq.out_gain(3.0 * freq_hz)],
            eq.sw,
        )
    }

    /// [`Self::new`] with the EQ into the core `pre`, the playback `out`
    /// at `f` and `3f` and the short-wavelength saturation given.
    #[allow(clippy::too_many_arguments)]
    fn with_gains(
        ja: JaParams,
        hpf_b0: f64,
        hpf_a1: f64,
        freq_hz: f64,
        sample_rate: f64,
        h_bias: f64,
        pre: [f64; 2],
        out: [f64; 2],
        sw: Option<ShortWave>,
    ) -> Self {
        let hpf_1 = hpf_response(hpf_b0, hpf_a1, freq_hz, sample_rate);
        let hpf_3 = hpf_response(hpf_b0, hpf_a1, 3.0 * freq_hz, sample_rate);
        let [eq_1, eq_3] = pre;
        let [out_1, out_3] = out;
        let period = sample_rate / freq_hz;
        let (cycles, n) = if period >= CAL_MIN_POINTS as f64 {
            (1usize, CAL_MIN_POINTS)
        } else {
            let cyc = (CAL_MIN_POINTS as f64 / period).ceil().max(1.0) as usize;
            let pts = (cyc as f64 * period).round().max(16.0) as usize;
            (cyc, pts)
        };
        let mut cos1 = Vec::with_capacity(n);
        let mut sin1 = Vec::with_capacity(n);
        let mut cos3 = Vec::with_capacity(n);
        let mut sin3 = Vec::with_capacity(n);
        let w1 = 2.0 * PI * cycles as f64 / n as f64;
        let w3 = 3.0 * w1;
        for i in 0..n {
            let (s1, c1) = (w1 * i as f64).sin_cos();
            let (s3, c3) = (w3 * i as f64).sin_cos();
            cos1.push(c1);
            sin1.push(s1);
            cos3.push(c3);
            sin3.push(s3);
        }
        Self {
            ja,
            hpf_1,
            hpf_3,
            h_bias,
            eq_1,
            eq_3,
            out_1,
            out_3,
            sw,
            freq: freq_hz,
            cos1,
            sin1,
            cos3,
            sin3,
        }
    }

    /// Run one full periodic orbit of the field `h_b + amp_h cos` starting
    /// from `(h = h_b + amp_h * cos1[0], m = m0)` and return the ending
    /// magnetization `Psi(m0)`.
    fn orbit_end(&self, h_b: f64, amp_h: f64, m0: f64, m_star: f64) -> f64 {
        let n = self.cos1.len();
        let mut h_prev = h_b + amp_h * self.cos1[0];
        let mut m = m0;
        for i in 1..=n {
            let h = h_b + amp_h * self.cos1[i % n];
            m = self.ja.step_rk4(h_prev, h, m, m_star);
            h_prev = h;
        }
        m
    }

    /// Find the steady-state periodic initial magnetization `m0 = Psi(m0)`
    /// for the field `h_b + amp_h cos` via Aitken/secant acceleration
    /// (typically 3–5 orbits even at tiny `amp_h`), starting near the rest
    /// point `(m_b, χ_b)`.
    fn steady_m0(&self, h_b: f64, amp_h: f64, m_b: f64, chi_b: f64, m_star: f64) -> f64 {
        let mut m0 = (m_b + chi_b * amp_h).clamp(-m_star, m_star);
        let mut m1 = self.orbit_end(h_b, amp_h, m0, m_star);
        let mut f0 = m1 - m0;
        for _ in 0..12 {
            let tol = 1e-13 * m1.abs().max(1e-12);
            if f0.abs() <= tol {
                return m1;
            }
            let m2 = self.orbit_end(h_b, amp_h, m1, m_star);
            let f1 = m2 - m1;
            let denom = f1 - f0;
            if denom.abs() <= 1e-20 {
                return m2;
            }
            let cand = (m1 - f1 * (m1 - m0) / denom).clamp(-m_star, m_star);
            let m_cand = self.orbit_end(h_b, amp_h, cand, m_star);
            let f_cand = m_cand - cand;
            if f_cand.abs() < f1.abs() {
                m0 = cand;
                m1 = m_cand;
                f0 = f_cand;
            } else {
                m0 = m1;
                m1 = m2;
                f0 = f1;
            }
        }
        m1
    }

    /// Steady-state H3 in dBc for a sine of peak amplitude `level ∈ (0, 1]`,
    /// input field drive `drive > 0`, and wet mix `amount ∈ (0, 1]`.
    fn h3_dbc(&self, drive: f64, level: f64, amount: f64) -> f64 {
        if drive <= 0.0 || level <= 0.0 || amount <= 0.0 {
            return f64::NEG_INFINITY;
        }
        let (y1_mag, y3_mag) = self.tone(drive, level, amount);
        if y1_mag <= 0.0 || y3_mag <= 0.0 {
            return f64::NEG_INFINITY;
        }
        lin_to_db(y3_mag / y1_mag)
    }

    /// The steady output's fundamental relative to the input's (1 for
    /// small signals: the residual has no linear part).
    fn fundamental_gain(&self, drive: f64, level: f64) -> f64 {
        self.tone(drive, level, 1.0).0 / (level * self.out_1)
    }

    /// `(|H1|, |H3|)` of the steady output for the sine `level`.
    fn tone(&self, drive: f64, level: f64, amount: f64) -> (f64, f64) {
        let h_b = self.h_bias;
        let (m_b, chi_b) = rest_point(self.ja, h_b);
        // The tone at the core's input (after `P`).
        let z_amp = level * self.eq_1;
        let amp_h = drive * z_amp;
        let m_star = saturation_fixed_point(h_b.abs() + amp_h);
        let m0 = self.steady_m0(h_b, amp_h, m_b, chi_b, m_star);
        let inv_chi_g = 1.0 / (chi_b * drive);

        let n = self.cos1.len();
        let mut h_prev = h_b + amp_h * self.cos1[0];
        let mut m = m0;
        let mut d1_re = 0.0;
        let mut d1_im = 0.0;
        let mut d3_re = 0.0;
        let mut d3_im = 0.0;
        for i in 0..n {
            let c1 = self.cos1[i];
            let s1 = self.sin1[i];
            let c3 = self.cos3[i];
            let s3 = self.sin3[i];
            if i > 0 {
                let h = h_b + amp_h * c1;
                m = self.ja.step_rk4(h_prev, h, m, m_star);
                h_prev = h;
            }
            let z = z_amp * c1;
            let d = (m - m_b) * inv_chi_g - z;
            d1_re += d * c1;
            d1_im -= d * s1;
            d3_re += d * c3;
            d3_im -= d * s3;
        }
        let norm = 2.0 / n as f64;
        let d1 = Complex64::new(d1_re * norm, d1_im * norm);
        let d3 = Complex64::new(d3_re * norm, d3_im * norm);

        // In the core input's phase: the input tone is `level` there up to
        // `P(f)`'s phase, and `P⁻¹(f)` times that phase is `1/|P(f)|`.
        let mut y1 = Complex64::new(level, 0.0) + self.hpf_1 * (d1 * (amount / self.eq_1));
        let mut y3 = self.hpf_3 * (d3 * (amount / self.eq_3));
        // The short-wavelength saturation, steady at the fundamental's
        // level (on the fundamental and H3 alike).
        if let Some(sw) = &self.sw {
            let u = sw.level_at(self.freq, y1.norm());
            y1 *= sw.steady_at(self.freq, self.freq, u, amount);
            y3 *= sw.steady_at(3.0 * self.freq, self.freq, u, amount);
        }
        (self.out_1 * y1.norm(), self.out_3 * y3.norm())
    }
}

/// Solve dimensionless input field drive `g > 0` so a 0 dBFS sine at
/// `calibration_hz` (at `amount = 1.0`) produces `target_h3_db` dBc of H3 at
/// `output_rate`. A calibration frequency above [`CAL_MAX_PROBE`] of the rate
/// is probed there (the loop is rate independent, so only the DC blocker and
/// the EQ, both flat up there, tell the two apart).
fn solve_drive(
    ja: JaParams,
    hpf_b0: f64,
    hpf_a1: f64,
    config: &HysteresisConfig,
    eq: &Emphasis,
    output_rate: f64,
) -> Result<f64, HysteresisError> {
    let target_h3_db = config.target_h3_db;
    let probe_hz = config.calibration_hz.min(CAL_MAX_PROBE * output_rate);
    // Symmetric: the field offset goes on after (see `Calibrated`).
    let probe = PeriodicProbe::new(ja, hpf_b0, hpf_a1, probe_hz, output_rate, 0.0, eq);
    let target_lin = db_to_lin(target_h3_db);

    // Combine the cubic Langevin estimate (|H3/H1| ≈ g² / 60) and the linear
    // Rayleigh hysteresis estimate (|H3/H1| ≈ (4 / 15π) ((1 - c) / (c k̃)) g).
    let g_lan = (60.0 * target_lin).sqrt();
    let g_ray = if ja.c < 1.0 {
        (15.0 * PI / 4.0) * (ja.c / ((1.0 - ja.c) * ja.inv_k)) * target_lin
    } else {
        f64::INFINITY
    };
    let g0 = g_lan.min(g_ray).clamp(1e-8, 100.0);

    let mut lo = g0 * 0.25;
    let mut h_lo = probe.h3_dbc(lo, 1.0, 1.0);
    for _ in 0..48 {
        if h_lo <= target_h3_db {
            break;
        }
        lo *= 0.25;
        h_lo = probe.h3_dbc(lo, 1.0, 1.0);
    }
    if h_lo > target_h3_db {
        return Err(HysteresisError::Uncalibratable(format!(
            "could not bracket lower bound for {target_h3_db:.2} dBc"
        )));
    }

    let mut hi = g0 * 2.0;
    let mut prev_h = h_lo;
    let mut reached = false;
    for _ in 0..48 {
        let h_hi = probe.h3_dbc(hi, 1.0, 1.0);
        if h_hi >= target_h3_db {
            reached = true;
            break;
        }
        if hi > 1e4 || (h_hi <= prev_h && hi > 10.0) {
            return Err(HysteresisError::Uncalibratable(format!(
                "target {target_h3_db:.2} dBc exceeds maximum achievable H3 (~{:.2} dBc)",
                prev_h.max(h_hi)
            )));
        }
        prev_h = h_hi;
        hi *= 2.0;
    }
    if !reached {
        return Err(HysteresisError::Uncalibratable(format!(
            "target {target_h3_db:.2} dBc could not be bracketed"
        )));
    }

    let (mut l_lo, mut l_hi) = (lo.ln(), hi.ln());
    for _ in 0..52 {
        let l_mid = 0.5 * (l_lo + l_hi);
        let h_mid = probe.h3_dbc(l_mid.exp(), 1.0, 1.0);
        if h_mid < target_h3_db {
            l_lo = l_mid;
        } else {
            l_hi = l_mid;
        }
    }
    let drive = (0.5 * (l_lo + l_hi)).exp();
    let achieved = probe.h3_dbc(drive, 1.0, 1.0);
    if !drive.is_finite() || drive <= 0.0 || (achieved - target_h3_db).abs() > 1e-2 {
        return Err(HysteresisError::Uncalibratable(format!(
            "solver converged to {achieved:.4} dBc for target {target_h3_db:.4} dBc"
        )));
    }
    Ok(drive)
}

/// Certified per-sample bound of the distortion residual
/// `d[n] = m[n] / (χ₀ g) − x_c[n]` over all inputs `|x_c[n]| <= 1`.
fn certified_residual_bound(ja: JaParams, drive: f64, m_star: f64) -> f64 {
    if drive <= 0.0 {
        return 0.0;
    }
    let chi0_g = ja.chi0 * drive;
    let u_max = m_star / chi0_g;
    let l_g = langevin_and_deriv(drive).0;
    let d_an =
        (1.0 - (ja.c * l_g) / chi0_g).max(0.0) + (ja.c * ALPHA_TILDE * m_star) / (3.0 * chi0_g);
    (u_max + 1.0).min(d_an + (1.0 - ja.c) * u_max)
}

/// The core's operating point, shared by the runtime, the residual probe and
/// the bounds: field `h = drive · z + h_bias` for the core input `z`,
/// magnetization stored relative to `m_bias`, residual
/// `(m − m_b) · inv_chi_g − z`.
#[derive(Clone, Copy, Debug)]
struct Operating {
    ja: JaParams,
    drive: f64,
    h_bias: f64,
    m_bias: f64,
    inv_chi_g: f64,
    m_star: f64,
}

impl Operating {
    /// Magnetization (relative to `m_b`) after the field moves from core
    /// input `z0` to `z1`, from relative magnetization `m`.
    fn step(&self, z0: f64, z1: f64, m: f64) -> f64 {
        let h0 = self.drive * z0 + self.h_bias;
        let h1 = self.drive * z1 + self.h_bias;
        self.ja.step_rk4(h0, h1, m + self.m_bias, self.m_star) - self.m_bias
    }

    fn residual(&self, z: f64, m: f64) -> f64 {
        m * self.inv_chi_g - z
    }
}

/// The largest residual `|d|` the core reaches over
/// core inputs within `±z_max` on a set of probing paths: the first
/// magnetization curve from rest to `z_max`, three turns of the major loop
/// (triangle `±z_max`), and from 16 states spread over the last turn,
/// single jumps (one sample, as the runtime takes them) and reversal ramps
/// to `{±z_max, ±z_max/2, 0}`, each followed by a jump and a ramp to
/// `{±z_max, 0}`. Ramps move in steps well inside one RK4 step and are
/// watched all along. Not a proof: the runtime clamps at [`PROBE_MARGIN`]
/// times what this reaches (where that is below the analytic bound), so
/// the bound holds by construction and the probe only decides whether real
/// signals could ever touch the clamp (tested: never).
fn residual_probe(op: &Operating, z_max: f64) -> f64 {
    if op.drive <= 0.0 {
        return 0.0;
    }
    let dz = 0.25 * op.ja.max_step_dh / op.drive;
    let mut p = 0.0_f64;
    let note = |p: &mut f64, z: f64, m: f64| *p = p.max(op.residual(z, m).abs());
    // Ramp `(z, m)` to `to`, watching every step; `keep` collects states.
    let ramp =
        |p: &mut f64, (z, m): (f64, f64), to: f64, mut keep: Option<&mut Vec<(f64, f64)>>| {
            let n = ((to - z).abs() / dz).ceil().max(1.0) as usize;
            let every = (n / (PROBE_STATES / 2)).max(1);
            let (mut z_now, mut m_now) = (z, m);
            for i in 1..=n {
                let next = if i == n {
                    to
                } else {
                    z + (to - z) * (i as f64 / n as f64)
                };
                m_now = op.step(z_now, next, m_now);
                z_now = next;
                note(p, z_now, m_now);
                if let Some(k) = keep.as_deref_mut()
                    && i % every == 0
                {
                    k.push((z_now, m_now));
                }
            }
            (z_now, m_now)
        };
    let jump = |p: &mut f64, (z, m): (f64, f64), to: f64| {
        let m = op.step(z, to, m);
        note(p, to, m);
        (to, m)
    };
    let mut at = ramp(&mut p, (0.0, 0.0), z_max, None);
    let mut states: Vec<(f64, f64)> = Vec::with_capacity(PROBE_STATES + 2);
    for turn in 0..3 {
        let keep = turn == 2;
        at = ramp(&mut p, at, -z_max, keep.then_some(&mut states));
        at = ramp(&mut p, at, z_max, keep.then_some(&mut states));
    }
    let levels = [-z_max, -0.5 * z_max, 0.0, 0.5 * z_max, z_max];
    let ends = [-z_max, 0.0, z_max];
    for &state in &states {
        for &t1 in &levels {
            for first in [jump(&mut p, state, t1), ramp(&mut p, state, t1, None)] {
                // A minor loop's reversal, then out to the ends.
                for &t2 in &levels {
                    let second = ramp(&mut p, first, t2, None);
                    for &t3 in &ends {
                        jump(&mut p, second, t3);
                        ramp(&mut p, second, t3, None);
                    }
                }
            }
        }
    }
    p
}

/// H3 at a tape's maximum output level (MOL): 3 %.
pub(super) const MOL_H3_DB: f64 = -30.46;
/// Rate the formulation is fitted at (the loop is rate independent; this
/// only places the DC blocker and the filters).
const FIT_RATE: f64 = 192_000.0;
/// The formulation fit's 10 kHz level sweep: from and step, dB re the
/// probe's unit level.
const FIT_SWEEP_DB: (f64, f64) = (-24.0, 0.25);
/// How far above MOL the sweep runs, dB: the SOL is the most a 10 kHz tone
/// plays back below this.
const FIT_ABOVE_MOL_DB: f64 = 8.0;
/// The ceilings the fit searches, Hz per ips.
const FIT_F0: (f64, f64) = (1.0, 1e5);

/// The short-wavelength ceiling `f_0` (Hz per ips; [`ShortWave`]) of `m`'s
/// formulation for the loop `ja` (without the bias's width): datasheets give
/// the 1 kHz MOL (3 % H3) and the 10 kHz SOL (the most a 10 kHz tone plays
/// back, the peak of its level sweep), here at 15 ips IEC (datasheets quote
/// 15 ips NAB, 2.5 dB less gap; [`audivane_protocol::TAPE_FORMULATIONS`]
/// holds them converted), and the core's field at MOL (its level unit:
/// the detector's levels are relative to MOL). Cached by loop and gap.
fn formulation_f0(ja: JaParams, m: &TapeMachine) -> (f64, f64) {
    use std::collections::HashMap;
    use std::sync::Mutex;
    type Fits = HashMap<[u64; 4], (f64, f64)>;
    static CACHE: Mutex<Option<Fits>> = Mutex::new(None);
    let key = [
        ja.inv_k.to_bits(),
        ja.c.to_bits(),
        ja.max_step_dh.to_bits(),
        m.sol_gap_db.to_bits(),
    ];
    if let Some(v) = CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|c| c.get(&key))
    {
        return *v;
    }
    let f0 = fit_formulation(ja, m.sol_gap_db);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let c = cache.get_or_insert_with(HashMap::new);
    if c.len() > 256 {
        c.clear();
    }
    c.insert(key, f0);
    f0
}

/// [`formulation_f0`] uncached. The datasheet's machine (15 ips IEC,
/// aligned, no bump or gap): MOL where the steady 1 kHz tone's H3 reaches
/// 3 % (the short-wavelength loss is under 0.01 dB there), and the 10 kHz
/// level sweep in closed form: the core is rate independent and the
/// treble reaches it at its reproduced level, so its 10 kHz output is the
/// 1 kHz one's, then the loss steady at that level. `f_0` (the sweep's peak
/// falls with it) solved by bisection for the peak `gap` dB under MOL.
fn fit_formulation(ja: JaParams, sol_gap_db: f64) -> (f64, f64) {
    let datasheet = TapeMachine {
        enabled: true,
        speed_ips: 15.0,
        eq: audivane_protocol::TapeEq::Iec,
        sol_gap_db,
        bias_db: 0.0,
        head_bump_db: 0.0,
        head_bump_hz: None,
        gap_um: 0.0,
    };
    let (b0, a1) = design_dc_blocker(FIT_RATE);
    let probe =
        PeriodicProbe::with_gains(ja, b0, a1, 1_000.0, FIT_RATE, 0.0, [1.0; 2], [1.0; 2], None);
    let Some(a_mol) = mol_level(&probe) else {
        return (FIT_F0.1, 1.0);
    };
    let target = probe.tone(1.0, a_mol, 1.0).0 * db_to_lin(-sol_gap_db);
    // The sweep from well below MOL to FIT_ABOVE_MOL_DB over it (the range
    // of a datasheet's sweep): its largest output, which grows with `f0` at
    // every level (parabolic between the grid's points around it).
    let (from, step) = FIT_SWEEP_DB;
    let top_db = lin_to_db(a_mol) + FIT_ABOVE_MOL_DB;
    let core: Vec<f64> = (0..=((top_db - from) / step).ceil() as usize)
        .map(|k| {
            probe
                .tone(1.0, db_to_lin((from + step * k as f64).min(top_db)), 1.0)
                .0
        })
        .collect();
    let peak = |f0: f64| -> f64 {
        let Some(sw) = ShortWave::new(&datasheet, f0, FIT_RATE).map(|s| s.scaled(1.0 / a_mol))
        else {
            return f64::INFINITY;
        };
        let out: Vec<f64> = core
            .iter()
            .map(|&c| lin_to_db(c * sw.steady(10_000.0, c, 1.0).norm()))
            .collect();
        let (k, &top) = out
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .unwrap_or((0, &f64::NEG_INFINITY));
        if k == 0 || k + 1 >= out.len() {
            return top;
        }
        let (l, r) = (out[k - 1], out[k + 1]);
        let den = l - 2.0 * top + r;
        if den >= 0.0 {
            return top;
        }
        top - 0.125 * (r - l).powi(2) / den
    };
    let target = lin_to_db(target);
    let (mut lo, mut hi) = (FIT_F0.0.ln(), FIT_F0.1.ln());
    if peak(hi.exp()) < target {
        return (FIT_F0.1, a_mol);
    }
    if peak(lo.exp()) > target {
        return (FIT_F0.0, a_mol);
    }
    for _ in 0..50 {
        let mid = 0.5 * (lo + hi);
        if peak(mid.exp()) < target {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    ((0.5 * (lo + hi)).exp(), a_mol)
}

/// The level at which `probe`'s H3 reaches [`MOL_H3_DB`] (field per unit
/// level 1): `None` if it never does.
fn mol_level(probe: &PeriodicProbe) -> Option<f64> {
    let h3 = |a: f64| probe.h3_dbc(1.0, a, 1.0);
    // Bracket MOL from below (H3 rises with level up to there).
    let mut hi = 1e-3_f64;
    while h3(hi) < MOL_H3_DB {
        hi *= 2.0;
        if hi > 1e4 {
            return None;
        }
    }
    let mut lo = hi * 0.5;
    while h3(lo) > MOL_H3_DB {
        lo *= 0.5;
        if lo < 1e-9 {
            return None;
        }
    }
    let (mut lo, mut hi) = (lo.ln(), hi.ln());
    for _ in 0..30 {
        let mid = 0.5 * (lo + hi);
        if h3(mid.exp()) < MOL_H3_DB {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    Some((0.5 * (lo + hi)).exp())
}

/// A layer calibrated and checked at one rate, before the probes.
struct Calibrated {
    /// The loop as it runs (its width moved by the record bias).
    ja: JaParams,
    hpf_b0: f64,
    hpf_a1: f64,
    eq: Emphasis,
    drive: f64,
    h_bias: f64,
    m_bias: f64,
    chi_b: f64,
    /// Bound of the core's input: 1, or the EQ's and interpolator's gain.
    z_max: f64,
    m_star: f64,
}

impl Calibrated {
    /// Validate `config`, solve the drive on the symmetric core (the H3
    /// target holds without the offset, at the standard bias), add the
    /// field offset and the bias's loop width, and refuse what the runtime
    /// could not run well: a full-scale jump needing more than
    /// [`MAX_SUBSTEPS`] stretched steps, or a layer that expands.
    fn new(config: &HysteresisConfig, rate: f64) -> Result<Self, HysteresisError> {
        Self::new_scaled(config, rate, 1.0).map(|(c, _)| c)
    }

    /// [`Self::new`] with the solved drive times `scale` (at most what the
    /// loop runs stably: the scale used is returned). The expansion check
    /// runs at the solved drive. A scaled layer is the harmonics stage's
    /// drive follow at the top of its range ([`crate::harmonics::follow`]).
    fn new_scaled(
        config: &HysteresisConfig,
        rate: f64,
        scale: f64,
    ) -> Result<(Self, f64), HysteresisError> {
        if !rate.is_finite() || rate <= 0.0 {
            return Err(HysteresisError::InvalidSampleRate);
        }
        validate_config(config)?;
        let ja_cal = JaParams::from_config(config);
        let (hpf_b0, hpf_a1) = design_dc_blocker(rate);
        // The formulation's treble saturation: its 10 kHz SOL the
        // datasheet's gap below its 1 kHz MOL ([`formulation_f0`]).
        let fit = config.machine.map(|m| formulation_f0(ja_cal, &m));
        let mut eq = Emphasis::new(config, rate, fit.map(|f| f.0));
        // Its detector in units of MOL (the drive over the field there):
        // solved without it, then again with it (it moves 1 kHz a little
        // at low speeds).
        let sw = eq.sw.take();
        let mut solved = solve_drive(ja_cal, hpf_b0, hpf_a1, config, &eq, rate)?;
        if let (Some(sw), Some((_, a_mol))) = (sw, fit) {
            eq.sw = Some(sw.scaled(solved / a_mol));
            solved = solve_drive(ja_cal, hpf_b0, hpf_a1, config, &eq, rate)?;
            eq.sw = Some(sw.scaled(solved / a_mol));
        }
        let ja = match config.machine {
            Some(m) if m.bias_db != 0.0 => JaParams::from_config(&HysteresisConfig {
                width: biased_width(config.width, m.bias_db),
                ..config.clone()
            }),
            _ => ja_cal,
        };
        let (z_max, jump) = (eq.z_max, eq.jump);
        // The hottest drive a full-scale jump still integrates stably.
        let hottest = STEP_STRETCH * MAX_SUBSTEPS as f64 * ja.max_step_dh / jump;
        let scale = if scale > 1.0 && solved > 0.0 {
            scale.min((hottest / solved).max(1.0))
        } else {
            scale
        };
        let drive = solved * scale;
        let h_bias = config.asymmetry * ASYMMETRY_FIELD;
        let (m_bias, chi_b) = rest_point(ja, h_bias);
        let m_star = saturation_fixed_point(drive * z_max + h_bias.abs());
        let steps = drive * jump / ja.max_step_dh;
        if steps > STEP_STRETCH * MAX_SUBSTEPS as f64 {
            return Err(HysteresisError::InvalidParameter(format!(
                "too hot for the loop: a full-scale jump needs {steps:.0} integration steps (at most {:.0}); lower target_h3_db or the bass EQ boost, or raise saturation",
                STEP_STRETCH * MAX_SUBSTEPS as f64
            )));
        }
        if h_bias != 0.0 {
            // At the standard alignment: an under-biased (wider) loop's gain
            // does grow with level, as real under-biased tape's does.
            let probe_hz = config.calibration_hz.min(CAL_MAX_PROBE * rate);
            let probe = PeriodicProbe::new(ja_cal, hpf_b0, hpf_a1, probe_hz, rate, h_bias, &eq);
            for level_db in EXPANSION_LEVELS_DB {
                let gain = lin_to_db(probe.fundamental_gain(solved, db_to_lin(level_db)));
                if !gain.is_finite() || gain > MAX_EXPANSION_DB {
                    return Err(HysteresisError::InvalidParameter(format!(
                        "asymmetry {} makes the loop expand ({gain:+.1} dB at {level_db} dBFS); lower it or target_h3_db",
                        config.asymmetry
                    )));
                }
            }
        }
        Ok((
            Self {
                ja,
                hpf_b0,
                hpf_a1,
                eq,
                drive,
                h_bias,
                m_bias,
                chi_b,
                z_max,
                m_star,
            },
            scale,
        ))
    }

    fn operating(&self) -> Operating {
        Operating {
            ja: self.ja,
            drive: self.drive,
            h_bias: self.h_bias,
            m_bias: self.m_bias,
            inv_chi_g: 1.0 / (self.chi_b * self.drive),
            m_star: self.m_star,
        }
    }

    /// The core with no clamps yet (for the probes).
    fn core_unprobed(&self, amount: f64) -> HysteresisCore {
        HysteresisCore {
            ja: self.ja,
            drive: self.drive,
            m_star: self.m_star,
            inv_chi0_g: 1.0 / (self.chi_b * self.drive),
            inv_drive: 1.0 / self.drive,
            amount,
            hpf_b0: self.hpf_b0,
            hpf_a1: self.hpf_a1,
            d_max: f64::INFINITY,
            y_max: f64::INFINITY,
            q_max: f64::INFINITY,
            #[cfg(test)]
            d_analytic: f64::INFINITY,
            #[cfg(test)]
            d_probe: 0.0,
            h_bias: self.h_bias,
            m_bias: self.m_bias,
            eq: self.eq.bass,
            rec: self.eq.rec,
            sw: self.eq.sw,
            play: self.eq.play,
            os: self.eq.os.clone(),
            drive_scale: 1.0,
            max_input: STEP_STRETCH * MAX_SUBSTEPS as f64 * self.ja.max_step_dh
                / (self.drive * self.eq.jump),
            series_input: false,
        }
    }
}

/// The largest `|p|` and `|x_d + p|` over inputs within full scale of
/// `core`'s path in its linear limit (no residual: the playback's gap loss,
/// bias and head bump on the music): the L1 norms of its impulse response
/// at the core's own rate, which is what a linear path's worst case is
/// (exact, so without [`WORST_CASE_MARGIN`]). Run for 32 time constants of
/// the slowest playback pole past the latency, then the tail past that
/// bounded by the last sample's size over `1 − r` (`r` that pole's radius).
fn linear_path_l1(core: &HysteresisCore) -> (f64, f64) {
    let mut st = ChannelState::default();
    let tau: f64 = core.play.map_or(0.0, |pb| {
        pb.sections[..pb.n]
            .iter()
            .map(crate::eq::biquad::Coeffs::decay_frames)
            .fold(0.0, f64::max)
    });
    let tau = if tau.is_finite() { tau } else { 0.0 };
    let n = core.latency() + core.os.gap_delay + 2 + (32.0 * tau).ceil() as usize;
    let (mut y, mut q, mut last) = (0.0_f64, 0.0_f64, 0.0_f64);
    for i in 0..n {
        let (p, xd) = core.back(&mut st, 0.0, if i == 0 { 1.0 } else { 0.0 }, 0.0);
        y += p.abs();
        q += (xd + p).abs();
        last = p.abs();
    }
    let tail = if tau > 0.0 {
        last / (1.0 - (-1.0 / tau).exp())
    } else {
        0.0
    };
    ((y + tail) * (1.0 + 1e-9), (q + tail) * (1.0 + 1e-9))
}

/// The largest `|p|` and `|x_c + WORST_CASE_MARGIN · p|` of a layer's whole
/// path (EQ, core, residual clamp, blocker, inverse EQ, amount) on probe
/// signals at `rate`: from rest, full-scale sines from 20 Hz to 20 kHz (and
/// at −6 dBFS in the bass), full-scale squares, held steps between the
/// extremes and random ramps, jumps and holds; and the path's worst case:
/// held at an extreme, a jump part or all of the way to the other, a jump
/// or a ramp over up to 6 ms part or all of the way back, and a jump back
/// (the inverse EQ's overshoot after a saturated swing, and the blocker's
/// estimate left behind by a quick minor loop; a random search over that
/// family, repeated swings included, finds no more). Not a proof: the
/// runtime clamps at these, which makes the bound hold by construction; the
/// probe only decides whether real signals could ever touch the clamps
/// (tested: never).
fn path_probe(core: &HysteresisCore, rate: f64) -> (f64, f64) {
    use crate::harmonics::readouts::sim::par_map;
    /// The worst `|p|`, `|x_d + margin p|` and `|x_d + p|` of a run.
    #[derive(Clone, Copy, Default)]
    struct Worst(f64, f64, f64);
    impl Worst {
        fn max(self, o: Self) -> Self {
            Self(self.0.max(o.0), self.1.max(o.1), self.2.max(o.2))
        }
    }
    // Runs `x` from `st`. The path answers the input `latency` samples back.
    let run = |st: &mut ChannelState, x: &mut dyn Iterator<Item = f64>| -> Worst {
        let mut w = Worst::default();
        for xc in x {
            let (p, xd) = core.tick_parts(st, xc);
            w = w.max(Worst(
                p.abs(),
                (xd + WORST_CASE_MARGIN * p).abs(),
                (xd + p).abs(),
            ));
        }
        w
    };
    // Every independent run on its own core (each a few hundred thousand
    // oversampled steps at 44.1 kHz).
    let threads = usize::MAX;
    let rest = ChannelState::default;
    let n = (0.12 * rate) as usize;
    let w = |f: f64| 2.0 * PI * f / rate;
    /// One run from rest.
    #[derive(Clone, Copy)]
    enum Run {
        Sine(f64, f64),
        Square(f64),
        Hold,
        Random,
    }
    let mut runs: Vec<Run> = [
        20.0, 31.5, 40.0, 63.0, 100.0, 160.0, 250.0, 500.0, 1e3, 2e3, 5e3, 1e4, 2e4,
    ]
    .into_iter()
    .filter(|&f| f < 0.45 * rate)
    .map(|f| Run::Sine(f, 1.0))
    .collect();
    runs.extend([20.0, 40.0, 100.0].map(|f| Run::Sine(f, 0.5)));
    runs.extend([20.0, 40.0, 100.0, 1e3].map(Run::Square));
    runs.extend([Run::Hold, Run::Random]);
    let hold = n / 2;
    let mut worst = par_map(&runs, threads, |&r| match r {
        Run::Sine(f, a) => run(
            &mut rest(),
            &mut (0..n).map(|i| a * (w(f) * i as f64).sin()),
        ),
        Run::Square(f) => run(
            &mut rest(),
            &mut (0..n).map(|i| (w(f) * i as f64).sin().signum()),
        ),
        Run::Hold => run(
            &mut rest(),
            &mut std::iter::repeat_n(1.0, hold)
                .chain(std::iter::repeat_n(-1.0, hold))
                .chain(std::iter::repeat_n(1.0, hold))
                .chain(std::iter::repeat_n(0.0, hold)),
        ),
        Run::Random => {
            let mut seed: u64 = 0x7A9E_5EED;
            let mut rnd = move || {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed >> 11) as f64 / (1u64 << 53) as f64
            };
            let mut x = Vec::with_capacity(4 * n);
            let mut at = 0.0_f64;
            while x.len() < 4 * n {
                let to = if rnd() < 0.3 {
                    (rnd() - 0.5).signum()
                } else {
                    2.0 * rnd() - 1.0
                };
                let len = 1 + (rnd() * 0.005 * rate) as usize;
                match (rnd() * 3.0) as u32 {
                    0 => x.extend((1..=len).map(|i| at + (to - at) * i as f64 / len as f64)),
                    1 => x.push(to),
                    _ => x.extend(std::iter::repeat_n(to, len)),
                }
                at = to;
            }
            run(&mut rest(), &mut x.into_iter())
        }
    })
    .into_iter()
    .fold(Worst::default(), Worst::max);

    // The path's worst case: held at an extreme `x0` (the blocker adapted),
    // a jump a fraction `out` of the way to the other, a jump or a ramp of
    // `len` samples a fraction `back` of the way back, and a jump back (the
    // inverse EQ's overshoot after a saturated swing, the blocker's
    // estimate left behind by a quick minor loop). A grid, then a finer one
    // around its worst.
    let ms = |t: f64| (t * 1e-3 * rate).round() as usize;
    for x0 in [-1.0, 1.0] {
        // On the major loop: from the other extreme.
        let mut held = rest();
        worst = worst.max(run(
            &mut held,
            &mut std::iter::repeat_n(-x0, ms(30.0)).chain(std::iter::repeat_n(x0, ms(400.0))),
        ));
        let held = &held;
        let swing = |&(out, back, len): &(f64, f64, usize)| -> Worst {
            let a = x0 - 2.0 * x0 * out;
            let b = a + (x0 - a) * back;
            run(
                &mut held.clone(),
                &mut std::iter::once(a)
                    .chain((1..=len).map(|i| a + (b - a) * i as f64 / len as f64))
                    .chain(std::iter::once(b))
                    .chain(std::iter::repeat_n(x0, ms(1.5).max(1))),
            )
        };
        let mut grid = Vec::new();
        for out in [0.2, 0.4, 0.6, 0.8, 1.0] {
            for back in (1..=10).map(|k| 0.1 * f64::from(k)) {
                for len in [0.0, 1.0, 2.0, 3.0, 4.0, 6.0].map(ms) {
                    grid.push((out, back, len));
                }
            }
        }
        let done = par_map(&grid, threads, swing);
        // The first largest `|x_d + p|`, as a sequential search finds.
        let mut best = (f64::NEG_INFINITY, grid[0]);
        for (&point, &v) in grid.iter().zip(&done) {
            if v.2 > best.0 {
                best = (v.2, point);
            }
            worst = worst.max(v);
        }
        let (_, (out0, back0, len0)) = best;
        let mut fine = Vec::new();
        for d_out in [-0.1, -0.05, 0.0, 0.05, 0.1] {
            for d_back in [-0.05, -0.025, 0.0, 0.025, 0.05] {
                for d_len in [-1.0, -0.5, 0.0, 0.5, 1.0] {
                    let out = (out0 + d_out).clamp(0.05, 1.0);
                    let back = (back0 + d_back).clamp(0.025, 1.0);
                    let len = (len0 as f64 + d_len * 1e-3 * rate).max(0.0) as usize;
                    fine.push((out, back, len));
                }
            }
        }
        worst = par_map(&fine, threads, swing)
            .into_iter()
            .fold(worst, Worst::max);
    }
    (worst.0, worst.1)
}

//! Minimum-phase tilt with sharp corners. The target is the ideal
//! piecewise-linear response in dB versus log2 frequency: flat below
//! `start_hz`, a constant slope up to `end_hz`, flat above.
//!
//! It is built from an exact decomposition of that target:
//! `sharp = smooth + corner(start) - corner(end)`, where `smooth` is the
//! fractional first-order shelf ramp (a difference of two softplus curves)
//! and `corner` is the cusp-shaped remainder `slope * k(log2(f / fc))`,
//! `k(x) = -1/2 * log2(1 + 4^-|x|)`. A cascade of first-order shelves fits
//! `smooth`; four peaking-type biquads per corner fit each cusp. Both fits
//! run in the digital domain against physical-Hz targets, so bilinear warping
//! is corrected, and each corner fits the residual the previous stages
//! actually leave.
//!
//! First-order section: `H(z) = (b0 + b1 z^-1) / (1 + a1 z^-1)`, DC gain 1,
//! Nyquist gain `10^(G/20)`. Corner section: the bilinear image of
//! `(s^2 + s w/Qz + w^2) / (s^2 + s w/Qp + w^2)`, unity at DC and Nyquist.
//! With `w > 0` and `Qz, Qp > 0` every pole and zero is strictly inside the
//! unit circle, so the cascade is stable and minimum-phase by construction.

use crate::Complex64;
use crate::eq::biquad::{BiquadState, Coeffs};
use audivane_protocol::{TILT_MAX_HZ, TILT_MIN_HZ, TiltConfig, TiltPivot, check_tilt_sections};
use std::f64::consts::PI;

mod corner;

use corner::fit_corner;

/// Normalized first-order shelf coefficients (`a0 == 1`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShelfCoeffs {
    pub b0: f64,
    pub b1: f64,
    pub a1: f64,
}

impl ShelfCoeffs {
    pub const IDENTITY: Self = Self {
        b0: 1.0,
        b1: 0.0,
        a1: 0.0,
    };

    /// Design a first-order high-shelf at corner `fc_hz` with high-frequency
    /// gain `gain_db` at `sample_rate`.
    pub fn high_shelf(fc_hz: f64, gain_db: f64, sample_rate: f64) -> Self {
        if !sample_rate.is_finite()
            || sample_rate <= 0.0
            || !fc_hz.is_finite()
            || fc_hz <= 0.0
            || fc_hz >= 0.5 * sample_rate
            || !gain_db.is_finite()
            || gain_db == 0.0
        {
            return Self::IDENTITY;
        }
        let k = (PI * fc_hz / sample_rate).tan();
        let s = 10f64.powf(gain_db / 40.0); // sqrt(g)
        let inv_s = 1.0 / s;
        let a0 = k + inv_s;
        if !a0.is_finite() || a0 == 0.0 {
            return Self::IDENTITY;
        }
        let inv_a0 = 1.0 / a0;
        let c = Self {
            b0: (k + s) * inv_a0,
            b1: (k - s) * inv_a0,
            a1: (k - inv_s) * inv_a0,
        };
        if c.b0.is_finite() && c.b1.is_finite() && c.a1.is_finite() {
            c
        } else {
            Self::IDENTITY
        }
    }

    /// Complex frequency response at `f_hz`.
    pub fn response(&self, f_hz: f64, sample_rate: f64) -> Complex64 {
        if !sample_rate.is_finite() || sample_rate <= 0.0 || !f_hz.is_finite() {
            return Complex64::new(f64::NAN, f64::NAN);
        }
        let w = 2.0 * PI * f_hz / sample_rate;
        let (sin_w, cos_w) = w.sin_cos();
        // z^-1 = cos(w) - j sin(w)
        let nr = self.b0 + self.b1 * cos_w;
        let ni = -self.b1 * sin_w;
        let dr = 1.0 + self.a1 * cos_w;
        let di = -self.a1 * sin_w;
        let den = dr * dr + di * di;
        Complex64::new((nr * dr + ni * di) / den, (ni * dr - nr * di) / den)
    }
}

/// One-word state of a transposed Direct Form II first-order section.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ShelfState {
    z1: f64,
}

impl ShelfState {
    #[inline]
    pub fn step(&mut self, c: &ShelfCoeffs, x: f64) -> f64 {
        let y = c.b0 * x + self.z1;
        self.z1 = c.b1 * x - c.a1 * y;
        y
    }
}

/// Accuracy contract, against the sharp target from 20 Hz to
/// `min(20 kHz, 0.45 fs)`. A design that misses it is an error.
pub const MAX_ERROR_DB: f64 = 0.1;
/// Corner zones: within this many octaves of `start_hz` or `end_hz`.
pub const CORNER_ZONE_OCT: f64 = 1.0 / 6.0;
/// Error allowance inside a corner zone, per dB/oct of slope, on top of
/// [`MAX_ERROR_DB`]: `MAX_ERROR_DB + CORNER_ALLOWANCE_PER_SLOPE * |slope|`.
pub const CORNER_ALLOWANCE_PER_SLOPE: f64 = 0.01;
/// The delivered change from `start_hz` to `end_hz` is the requested
/// (effective) total within this many dB.
pub const MAX_TOTAL_ERROR_DB: f64 = 0.1;
/// Effective totals smaller than this are an identity filter.
pub const IDENTITY_TOTAL_DB: f64 = 0.001;

/// Designed tilt filter coefficients for a single sample rate.
#[derive(Clone, Debug, PartialEq)]
pub struct TiltFilter {
    /// Linear broadband gain that puts the pivot at 0 dB.
    pub gain: f64,
    /// First-order high-shelf sections (the smooth ramp) in series.
    pub shelves: Vec<ShelfCoeffs>,
    /// Second-order corner sections in series (after the shelves).
    pub corners: Vec<Coeffs>,
    /// Centre frequency (Hz) of each corner section, for response grids.
    pub corner_hz: Vec<f64>,
    /// Sample rate the filter was designed for.
    pub sample_rate: f64,
    /// Set to `Some(effective_end_hz)` when `cfg.end_hz` exceeded `0.45 * fs`
    /// and was clamped at build time.
    pub clamped_end_hz: Option<f64>,
}

/// Per-channel processing state of a [`TiltFilter`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TiltState {
    shelves: Vec<ShelfState>,
    corners: Vec<BiquadState>,
}

impl TiltState {
    pub fn reset(&mut self) {
        self.shelves.fill(ShelfState::default());
        self.corners.fill(BiquadState::default());
    }

    /// Whether [`Self::copy_scaled`] can take `other` (the same sections).
    pub(crate) fn same_shape(&self, other: &Self) -> bool {
        self.shelves.len() == other.shelves.len() && self.corners.len() == other.corners.len()
    }

    /// Take `other`'s state for an input `k` times as large (the sections
    /// are linear; [`Self::same_shape`]). Never allocates.
    pub(crate) fn copy_scaled(&mut self, other: &Self, k: f64) {
        for (d, s) in self.shelves.iter_mut().zip(&other.shelves) {
            d.z1 = s.z1 * k;
        }
        for (d, s) in self.corners.iter_mut().zip(&other.corners) {
            *d = s.scaled(k);
        }
    }
}

impl TiltFilter {
    pub fn identity(sample_rate: f64) -> Self {
        Self {
            gain: 1.0,
            shelves: Vec::new(),
            corners: Vec::new(),
            corner_hz: Vec::new(),
            sample_rate,
            clamped_end_hz: None,
        }
    }

    /// The same sections and gain, bit for bit (a state made by one is the
    /// other's).
    pub(crate) fn same_filter(&self, other: &Self) -> bool {
        self.gain == other.gain && self.shelves == other.shelves && self.corners == other.corners
    }

    /// The slowest section's time constant, frames (see
    /// [`Coeffs::decay_frames`]).
    pub(crate) fn decay_frames(&self) -> f64 {
        let shelves = self
            .shelves
            .iter()
            .map(|c| crate::eq::biquad::pole_decay(c.a1.abs()));
        let corners = self.corners.iter().map(Coeffs::decay_frames);
        shelves.chain(corners).fold(0.0, f64::max)
    }

    pub fn is_identity(&self) -> bool {
        self.shelves.is_empty() && self.corners.is_empty() && (self.gain - 1.0).abs() < 1e-15
    }

    /// Total number of sections (first- and second-order).
    pub fn section_count(&self) -> usize {
        self.shelves.len() + self.corners.len()
    }

    /// Zeroed processing state sized for this filter (allocates; build time).
    pub fn new_state(&self) -> TiltState {
        TiltState {
            shelves: vec![ShelfState::default(); self.shelves.len()],
            corners: vec![BiquadState::default(); self.corners.len()],
        }
    }

    /// Frequencies where the response has structure (section corners), for
    /// peak searches such as the auto preamp.
    pub fn critical_frequencies(&self) -> Vec<f64> {
        let fs = self.sample_rate;
        self.shelves
            .iter()
            .map(|c| fs / PI * ((1.0 + c.a1) / (1.0 - c.a1)).atan())
            .chain(self.corner_hz.iter().copied())
            .filter(|f| f.is_finite())
            .collect()
    }

    /// Design off the audio thread. Invalid effective bands and designs that
    /// miss the accuracy contract are errors, never silent identity filters.
    pub fn design(cfg: &TiltConfig, sample_rate: f64) -> Result<Self, String> {
        Self::design_section(cfg, sample_rate).map(|(filter, _)| filter)
    }

    /// The EQ's whole tilt stage: `tilt` and, for a two-section tilt,
    /// `tilt_high` (see [`audivane_protocol::check_tilt_pair`]), each designed
    /// on its own and run as one cascade. The cascade is checked against the sum
    /// of the two targets with the single-section limits.
    pub fn design_stage(
        tilt: Option<&TiltConfig>,
        tilt_high: Option<&TiltConfig>,
        sample_rate: f64,
    ) -> Result<Self, String> {
        check_tilt_sections(tilt, tilt_high)?;
        let mut out = Self::identity(sample_rate);
        let mut targets = Vec::with_capacity(2);
        if let Some(cfg) = tilt {
            let (filter, target) = Self::design_section(cfg, sample_rate)?;
            out.append(filter);
            targets.extend(target);
        }
        if let Some(cfg) = tilt_high {
            let (filter, target) = Self::design_section(cfg, sample_rate)
                .map_err(|e| e.replacen("tilt:", "tilt_high:", 1))?;
            out.append(filter);
            targets.extend(target);
        }
        if targets.len() == 2 {
            let corners: Vec<(f64, f64)> = targets
                .iter()
                .flat_map(|t| [(t.start, t.slope.abs()), (t.end, t.slope.abs())])
                .collect();
            out.check_target(|f| targets.iter().map(|t| t.db(f)).sum(), &corners)
                .map_err(|e| e.replacen("tilt:", "tilt (both sections):", 1))?;
        }
        Ok(out)
    }

    /// Put `next` in series after `self`.
    fn append(&mut self, next: Self) {
        self.gain *= next.gain;
        self.shelves.extend(next.shelves);
        self.corners.extend(next.corners);
        self.corner_hz.extend(next.corner_hz);
        self.clamped_end_hz = next.clamped_end_hz.or(self.clamped_end_hz);
    }

    /// One section and its normalized target (`None` for an identity).
    fn design_section(
        cfg: &TiltConfig,
        sample_rate: f64,
    ) -> Result<(Self, Option<SectionTarget>), String> {
        if !cfg.enabled {
            return Ok((Self::identity(sample_rate), None));
        }
        let (start, end) = effective_band(cfg, sample_rate)?;
        let slope = cfg
            .effective_slope_db_per_oct()
            .ok_or("tilt: specify exactly one finite slope_db_per_oct or total_db")?;
        let total = cfg.effective_total_db().ok_or("tilt: invalid total gain")?;
        if slope.abs() > 6.0 + 1e-9 || total.abs() > 24.0 + 1e-9 {
            return Err("tilt: slope must be within +/-6 dB/oct and total within +/-24 dB".into());
        }
        let clamped_end_hz = (end < cfg.end_hz).then_some(end);
        let total_eff = slope * (end / start).log2();
        if total_eff.abs() < IDENTITY_TOTAL_DB {
            let identity = Self {
                clamped_end_hz,
                ..Self::identity(sample_rate)
            };
            return Ok((identity, None));
        }
        // The target is flat above the effective end, so an Hz pivot above it
        // is the `end` pivot: anchoring there (possibly above 0.45 fs, where
        // no fit controls the response) would shift the whole curve.
        let pivot = match cfg.pivot {
            TiltPivot::Hz(hz) if hz > end => TiltPivot::End,
            p => p,
        };
        let pivot_hz = match pivot {
            TiltPivot::Hz(hz) => Some(hz),
            TiltPivot::Center => Some((start * end).sqrt()),
            _ => None,
        };
        let fs = sample_rate;

        // 1. Smooth ramp: first-order shelves fitted to the softplus prototype.
        let shelves = smooth_cascade(slope, start, end, total_eff, fs, pivot_hz)?;
        let shelf_db = |f: f64| -> f64 {
            let mut h = Complex64::new(1.0, 0.0);
            for c in &shelves {
                h *= c.response(f, fs);
            }
            crate::math::db::lin_to_db(h.norm())
        };
        let sharp = |f: f64| sharp_db(slope, start, end, f);
        let sign = slope.signum();

        // 2. Start corner: fit what the shelves leave, minus the ideal end
        //    corner (fitted next, against the actual remainder).
        let corner_a = fit_corner(start, fs, slope.abs(), sign, |f| {
            sharp(f) - shelf_db(f) + slope * cusp(f, end)
        })?;
        let a_db = |f: f64| corner_a.db(f, fs);
        // 3. End corner: fit the actual remainder of shelves + start corner.
        let corner_b = fit_corner(end, fs, slope.abs(), -sign, |f| {
            sharp(f) - shelf_db(f) - a_db(f)
        })?;

        let mut corners = corner_a.coeffs(fs);
        corners.extend(corner_b.coeffs(fs));
        let mut corner_hz = corner_a.centres_hz(fs);
        corner_hz.extend(corner_b.centres_hz(fs));
        let mut result = Self {
            gain: 1.0,
            shelves,
            corners,
            corner_hz,
            sample_rate,
            clamped_end_hz,
        };

        // Normalize on the actual cascade. Start/end anchor the flat side at
        // DC/Nyquist, where every section's gain is exact by construction.
        let anchor = match pivot {
            TiltPivot::Start => 0.0,
            TiltPivot::End => fs / 2.0,
            _ => pivot_hz.unwrap_or(0.0),
        };
        result.gain = 1.0 / result.response(anchor).norm();
        let offset = match pivot {
            TiltPivot::Start => 0.0,
            TiltPivot::End => total_eff,
            _ => sharp(anchor),
        };
        if !result.gain.is_finite() || result.gain <= 0.0 {
            return Err("tilt: non-finite normalization gain".into());
        }
        let target = SectionTarget {
            slope,
            start,
            end,
            offset,
        };
        result.validate(&target, total_eff)?;
        Ok((result, Some(target)))
    }

    /// Independent dense check of the finished, normalized filter against
    /// the sharp target, the corner allowance and the delivered total.
    fn validate(&self, target: &SectionTarget, total: f64) -> Result<(), String> {
        let (start, end) = (target.start, target.end);
        let abs_slope = target.slope.abs();
        self.check_target(|f| target.db(f), &[(start, abs_slope), (end, abs_slope)])?;
        let delivered = crate::math::db::lin_to_db(self.response(end).norm())
            - crate::math::db::lin_to_db(self.response(start).norm());
        if !delivered.is_finite() || (delivered - total).abs() > MAX_TOTAL_ERROR_DB {
            return Err(format!(
                "tilt: delivered {delivered:.3} dB from start to end, requested {total:.3} dB"
            ));
        }
        Ok(())
    }

    /// Dense check of the response against `target` (dB) from 20 Hz to
    /// `min(20 kHz, 0.45 fs)`: [`MAX_ERROR_DB`], plus the corner allowance
    /// within [`CORNER_ZONE_OCT`] of each `(corner_hz, |slope|)`.
    fn check_target(
        &self,
        target: impl Fn(f64) -> f64,
        corners: &[(f64, f64)],
    ) -> Result<(), String> {
        let fs = self.sample_rate;
        let eval_end = 20_000.0_f64.min(0.45 * fs);
        let check = |f: f64| -> Result<(), String> {
            let error = (crate::math::db::lin_to_db(self.response(f).norm()) - target(f)).abs();
            let limit = corners
                .iter()
                .filter(|(hz, _)| (f / hz).log2().abs() < CORNER_ZONE_OCT)
                .map(|(_, abs_slope)| MAX_ERROR_DB + CORNER_ALLOWANCE_PER_SLOPE * abs_slope)
                .fold(MAX_ERROR_DB, f64::max);
            if !error.is_finite() || error > limit {
                return Err(format!(
                    "tilt: response validation failed at {f:.3} Hz ({error:.4} dB error; limit {limit:.3} dB)"
                ));
            }
            Ok(())
        };
        if eval_end > 20.0 {
            for i in 0..=2048 {
                check(20.0 * (eval_end / 20.0).powf(i as f64 / 2048.0))?;
                check(20.0 + (eval_end - 20.0) * i as f64 / 2048.0)?;
            }
        }
        Ok(())
    }

    /// Complex frequency response at `f_hz`.
    pub fn response(&self, f_hz: f64) -> Complex64 {
        let fs = self.sample_rate;
        if !fs.is_finite() || fs <= 0.0 || !f_hz.is_finite() {
            return Complex64::new(f64::NAN, f64::NAN);
        }
        // One sin/cos per frequency: z^-1 and z^-2 are shared by every section.
        let w = 2.0 * PI * f_hz / fs;
        let z1 = Complex64::new(w.cos(), -w.sin());
        let z2 = z1 * z1;
        let mut h = Complex64::new(self.gain, 0.0);
        for c in &self.shelves {
            h *= (c.b0 + c.b1 * z1) / (1.0 + c.a1 * z1);
        }
        for c in &self.corners {
            h *= (c.b0 + c.b1 * z1 + c.b2 * z2) / (1.0 + c.a1 * z1 + c.a2 * z2);
        }
        h
    }

    /// Process one channel slice in place (allocation-free). `state` must
    /// come from [`Self::new_state`] of this filter.
    pub fn process_channel(&self, buf: &mut [f64], state: &mut TiltState) {
        if self.gain != 1.0 {
            for x in buf.iter_mut() {
                *x *= self.gain;
            }
        }
        for (c, st) in self.shelves.iter().zip(state.shelves.iter_mut()) {
            for x in buf.iter_mut() {
                *x = st.step(c, *x);
            }
        }
        for (c, st) in self.corners.iter().zip(state.corners.iter_mut()) {
            for x in buf.iter_mut() {
                *x = st.step(c, *x);
            }
        }
    }
}

/// One designed section's sharp target, after pivot normalization.
#[derive(Clone, Copy, Debug)]
struct SectionTarget {
    slope: f64,
    start: f64,
    end: f64,
    /// The target's value at the pivot before normalization.
    offset: f64,
}

impl SectionTarget {
    fn db(&self, f: f64) -> f64 {
        sharp_db(self.slope, self.start, self.end, f) - self.offset
    }
}

/// Effective stream-rate band. Keep at least 1/6 octave after clamping.
/// This runs even for an enabled zero-slope tilt, so invalid settings cannot
/// become valid merely because the current gain happens to be zero.
pub fn effective_band(cfg: &TiltConfig, sample_rate: f64) -> Result<(f64, f64), String> {
    if !sample_rate.is_finite() || sample_rate < 100.0 {
        return Err("tilt: invalid stream sample rate".into());
    }
    let start = cfg.start_hz;
    let end = cfg.end_hz.min(0.45 * sample_rate);
    if !(TILT_MIN_HZ..=TILT_MAX_HZ).contains(&start)
        || !(TILT_MIN_HZ..=TILT_MAX_HZ).contains(&cfg.end_hz)
    {
        return Err(format!(
            "tilt: start_hz and end_hz must be within {TILT_MIN_HZ:.0}–{TILT_MAX_HZ:.0} Hz (got {start:.3}–{:.3} Hz)",
            cfg.end_hz
        ));
    }
    if cfg.end_hz <= start || end <= start || (end / start).log2() < 1.0 / 6.0 {
        return Err(format!(
            "tilt: effective band {start:.3}–{end:.3} Hz at {sample_rate:.0} Hz must span at least 1/6 octave after clamping end_hz to 0.45 * fs"
        ));
    }
    // A pivot above the effective (clamped) end, even above Nyquist, is
    // valid: the target is flat there, so it acts as the `end` pivot.
    if let TiltPivot::Hz(hz) = cfg.pivot
        && (!hz.is_finite() || hz < start || hz > cfg.end_hz)
    {
        return Err("tilt: Hz pivot must be inside the requested band".into());
    }
    Ok((start, end))
}

/// The ideal target before pivot normalization: 0 dB below `start`, slope
/// `slope` dB/oct up to `end`, flat above.
pub fn sharp_db(slope: f64, start: f64, end: f64, f: f64) -> f64 {
    if f <= start {
        return 0.0;
    }
    slope * (f / start).log2().min((end / start).log2())
}

/// Cusp remainder of a unit-slope corner at `fc`: `k(log2(f/fc))`, with
/// `x_+ = softplus-shelf(x) + k(x)`. Always <= 0, -0.5 at the corner.
fn cusp(f: f64, fc: f64) -> f64 {
    if f <= 0.0 {
        return 0.0;
    }
    -0.5 * (1.0 + 4f64.powf(-(f / fc).log2().abs())).log2()
}

/// Smooth ramp `slope/2 * log2((1 + (f/a)^2) / (1 + (f/b)^2))`: the sharp
/// target minus both cusps. Its low/high asymptotes are 0 and the total.
fn prototype_db(slope: f64, start: f64, end: f64, f: f64) -> f64 {
    slope / 2.0 * ((1.0 + (f / start).powi(2)) / (1.0 + (f / end).powi(2))).log2()
}

/// First-order shelf cascade for the smooth ramp: three sections per octave
/// from `start/4` to Nyquist (guards outside the band let the fit correct
/// bilinear warping), gains refined by damped least squares, the last gain
/// dependent so the Nyquist gain is exactly `total`.
fn smooth_cascade(
    slope: f64,
    start: f64,
    end: f64,
    total: f64,
    fs: f64,
    pivot_hz: Option<f64>,
) -> Result<Vec<ShelfCoeffs>, String> {
    let low = start / 4.0;
    let high = 0.4999 * fs;
    let n = ((high / low).log2() * 3.0).ceil() as usize + 1;
    let corners: Vec<f64> = (0..n)
        .map(|i| low * (high / low).powf(i as f64 / (n - 1) as f64))
        .collect();
    let mut gains = vec![0.0; n];
    let in_band = corners.iter().filter(|&&f| f >= start && f <= end).count();
    // Very narrow bands may contain no grid point: the dependent final
    // section still supplies a valid starting point for the fit.
    if in_band > 0 {
        for (g, &f) in gains.iter_mut().zip(&corners) {
            if f >= start && f <= end {
                *g = total / in_band as f64;
            }
        }
    }
    gains[n - 1] = total - gains[..n - 1].iter().sum::<f64>();

    let fit_low = 5.0_f64.min(start / 8.0);
    let mut freqs: Vec<f64> = (0..512)
        .map(|i| fit_low * (0.45 * fs / fit_low).powf(i as f64 / 511.0))
        .collect();
    // A linear grid keeps the short high-frequency interval from being
    // underweighted.
    freqs.extend((0..128).map(|i| fs * (0.35 + 0.10 * i as f64 / 127.0)));
    // Only pivots the shelves are fitted for: above 0.45 fs nothing is.
    freqs.extend(pivot_hz.filter(|&p| p <= 0.45 * fs));
    let targets: Vec<f64> = freqs
        .iter()
        .map(|&f| prototype_db(slope, start, end, f))
        .collect();
    let ratios: Vec<Vec<f64>> = freqs
        .iter()
        .map(|&f| {
            let kf = (PI * f / fs).tan();
            corners
                .iter()
                .map(|&c| (kf / (PI * c / fs).tan()).powi(2))
                .collect()
        })
        .collect();
    refine(&mut gains, &ratios, &targets, total)?;
    Ok(corners
        .iter()
        .zip(&gains)
        .map(|(&fc, &g)| ShelfCoeffs::high_shelf(fc, g, fs))
        .collect())
}

const DB_PER_LN: f64 = 10.0 / std::f64::consts::LN_10;

// Last gain is dependent: sum(gains) == total, giving an exact high plateau.
// DC is exactly unity for every shelf, so there is no broadband fit parameter.
fn fit_row(lins: &[f64], ratios: &[f64], jacobian: &mut [f64]) -> f64 {
    let mut ln_sum = 0.0;
    let mut product = 1.0;
    let mut last = 0.0;
    for (i, (&lin, &u2)) in lins.iter().zip(ratios).enumerate() {
        let num = 1.0 + lin * u2;
        let den = 1.0 + u2 / lin;
        // Each ratio is within the +/-72 dB section bound; take the log
        // every few factors so the running product cannot overflow.
        product *= num / den;
        if i % 8 == 7 {
            ln_sum += product.ln();
            product = 1.0;
        }
        let derivative = 0.5 * (lin * u2 / num + u2 / (lin + u2));
        if i < jacobian.len() {
            jacobian[i] = derivative;
        } else {
            last = derivative;
        }
    }
    for j in jacobian {
        *j -= last;
    }
    DB_PER_LN * (ln_sum + product.ln())
}

fn lins_of(gains: &[f64]) -> Vec<f64> {
    gains
        .iter()
        .map(|&g| crate::math::db::db_to_lin(g))
        .collect()
}

fn refine(
    gains: &mut Vec<f64>,
    ratios: &[Vec<f64>],
    targets: &[f64],
    total: f64,
) -> Result<(), String> {
    let m = gains.len() - 1;
    let mut damping = 1e-3_f64;
    let mut jac = vec![0.0; m];
    // Fixed iteration order and bounds: no random initialization or line search.
    for _ in 0..64 {
        let mut ata = vec![0.0; m * m];
        let mut atr = vec![0.0; m];
        let mut cost = 0.0;
        let mut max_error = 0.0_f64;
        let lins = lins_of(gains);
        for (row, &target) in ratios.iter().zip(targets) {
            let residual = target - fit_row(&lins, row, &mut jac);
            cost += residual * residual;
            max_error = max_error.max(residual.abs());
            for a in 0..m {
                atr[a] += jac[a] * residual;
                for b in a..m {
                    ata[a * m + b] += jac[a] * jac[b];
                }
            }
        }
        if max_error <= 0.015 {
            return Ok(());
        }
        for a in 0..m {
            for b in 0..a {
                ata[a * m + b] = ata[b * m + a];
            }
            ata[a * m + a] += damping;
        }
        let delta = solve_linear(&mut ata, &mut atr, m)
            .ok_or("tilt: damped refinement matrix is singular")?;
        let mut candidate = gains.clone();
        for (g, &d) in candidate[..m].iter_mut().zip(&delta) {
            *g += d;
        }
        candidate[m] = total - candidate[..m].iter().sum::<f64>();
        let bounded = candidate.iter().all(|g| g.is_finite() && g.abs() <= 36.0);
        let new_cost: f64 = if bounded {
            let lins = lins_of(&candidate);
            ratios
                .iter()
                .zip(targets)
                .map(|(row, &target)| (target - fit_row(&lins, row, &mut jac)).powi(2))
                .sum()
        } else {
            f64::INFINITY
        };
        if new_cost.is_finite() && new_cost < cost {
            *gains = candidate;
            damping = (damping / 3.0).max(1e-9);
        } else {
            damping *= 10.0;
        }
    }
    Err("tilt: damped refinement did not converge within 64 steps".into())
}

/// Solve `A x = b` in place via Gaussian elimination with partial pivoting.
fn solve_linear(a: &mut [f64], b: &mut [f64], n: usize) -> Option<Vec<f64>> {
    for col in 0..n {
        let mut pivot_row = col;
        let mut pivot_val = a[col * n + col].abs();
        for row in (col + 1)..n {
            let v = a[row * n + col].abs();
            if v > pivot_val {
                pivot_val = v;
                pivot_row = row;
            }
        }
        if !pivot_val.is_finite() || pivot_val < 1e-15 {
            return None;
        }
        if pivot_row != col {
            for k in col..n {
                a.swap(col * n + k, pivot_row * n + k);
            }
            b.swap(col, pivot_row);
        }
        let diag = a[col * n + col];
        for row in (col + 1)..n {
            let factor = a[row * n + col] / diag;
            if factor == 0.0 {
                continue;
            }
            for k in col..n {
                a[row * n + k] -= factor * a[col * n + k];
            }
            b[row] -= factor * b[col];
        }
    }
    let mut x = vec![0.0_f64; n];
    for row in (0..n).rev() {
        let mut sum = b[row];
        for k in (row + 1)..n {
            sum -= a[row * n + k] * x[k];
        }
        x[row] = sum / a[row * n + row];
        if !x[row].is_finite() {
            return None;
        }
    }
    Some(x)
}

#[cfg(test)]
mod tests;

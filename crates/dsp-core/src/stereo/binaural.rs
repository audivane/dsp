//! Measured binaural responses: four impulse responses (left speaker to left
//! ear, left to right, right to left, right to right) run through the matrix
//! convolver, with the same level rule and width step as the filter-model
//! crossfeed.
//!
//! - **Paths:** index 0 is `LL` (left speaker, left ear), 1 `LR` (left
//!   speaker, right ear), 2 `RL` (right speaker, left ear), 3 `RR` (right
//!   speaker, right ear). Output left = `LL * L + RL * R`; output right =
//!   `LR * L + RR * R`.
//! - **Rate:** a set at another rate is resampled with
//!   [`crate::upsampling::resample::resample_ir`], the filter kept.
//! - **Level:** one constant makes the A-weighted loudness of the centre
//!   (mono) path equal to the input channel's, measured over 20 Hz to 20 kHz
//!   on an FFT grid of half a hertz or finer, pink-noise weighted, the two
//!   ears at equal weight (their mean power). A centred mono signal then
//!   plays at the loudness it has with crossfeed off. The four responses are
//!   scaled by it at build. Width and ear trims follow, without compensation.
//! - **Peak:** each output's two path L1 norms bound its peak. The width's
//!   side contribution adds to that bound before each ear's trim scales it.
//!
//! No cut for safety: the limiter and the output headroom catch what a
//! worst-case signal does, as for every stage. Everything is built off the
//! audio thread; `process` neither allocates nor locks.

use crate::Stage as _;
use crate::convolution::matrix::{ConvIrs, FilterMatrix, MatrixConvolver};
use crate::eq::biquad::Coeffs;
use crate::math::fft::RealFftPair;
use crate::upsampling::resample::resample_ir;
use crate::{
    Complex64,
    level::loudness::a_weighting_db,
    math::db::{db_to_lin, lin_to_db},
};
use std::fmt;

/// Path order of a [`BinauralSet`]: `[LL, LR, RL, RR]`.
pub const LL: usize = 0;
pub const LR: usize = 1;
pub const RL: usize = 2;
pub const RR: usize = 3;

/// Why a binaural stage could not be built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BinauralError {
    /// One of the four impulse responses is empty.
    EmptyIr(usize),
    /// One of the four impulse responses has a non-finite tap (a NaN or an
    /// infinity): it would poison the stage's output for good.
    NonFiniteIr(usize),
    /// The file's rate is not usable.
    InvalidSampleRate(u32),
    /// The stage needs a positive sample rate and a frame budget.
    InvalidRate,
    /// The loaded responses do not fit the chain.
    Set(String),
}

impl fmt::Display for BinauralError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyIr(i) => write!(f, "the binaural response {i} is empty"),
            Self::NonFiniteIr(i) => write!(
                f,
                "the binaural response {i} has a non-finite tap (NaN or an infinity)"
            ),
            Self::InvalidSampleRate(rate) => write!(
                f,
                "the binaural responses have an invalid sample rate ({rate} Hz)"
            ),
            Self::InvalidRate => {
                write!(
                    f,
                    "binaural crossfeed needs a positive rate and frame budget"
                )
            }
            Self::Set(msg) => write!(f, "binaural responses: {msg}"),
        }
    }
}

impl std::error::Error for BinauralError {}

/// One measured speaker's position, as selected from a set.
#[derive(Clone, Debug, PartialEq)]
pub struct BinauralPosition {
    /// The chosen position's azimuth, degrees (SOFA: counterclockwise from
    /// the front, so the left speaker is positive). The nominal angle for a
    /// WAV, which carries no positions.
    pub azimuth_deg: f64,
    /// The chosen position's elevation, degrees (up positive).
    pub elevation_deg: f64,
    /// The azimuth asked for, degrees.
    pub requested_azimuth_deg: f64,
    /// The elevation asked for, degrees.
    pub requested_elevation_deg: f64,
    /// Great-circle angle between the two, degrees (0 for a WAV).
    pub distance_deg: f64,
    /// The chosen position's radius, metres (0 for a WAV).
    pub distance_m: f64,
}

/// The four measured responses of one binaural set, at the file's rate.
#[derive(Clone, Debug, PartialEq)]
pub struct BinauralSet {
    /// `[LL, LR, RL, RR]` at [`Self::sample_rate`].
    pub irs: [Vec<f64>; 4],
    pub sample_rate: u32,
    /// The left speaker's chosen position.
    pub left: BinauralPosition,
    /// The right speaker's chosen position.
    pub right: BinauralPosition,
    /// Where the responses came from ("SOFA SimpleFreeFieldHRIR", "HeSuVi
    /// 14-channel WAV", "Impulcifer hrir.wav"), for the readouts.
    pub source: String,
    /// Anything the loader had to assume (a nominal angle, a head
    /// orientation, an ignored extra), for the readouts.
    pub note: Option<String>,
}

/// The stage's arithmetic: four partitioned convolvers, the scaled paths and
/// the width step after them.
pub struct Binaural {
    sample_rate: f64,
    /// Scaled by the level constant.
    paths: [Vec<f64>; 4],
    conv: MatrixConvolver,
    level_db: f64,
    /// `(width - 1) / 2`.
    width_g: f64,
    side_hp: Option<Coeffs>,
    side: f64,
    /// Linear ear gains applied after width, outside the convolver.
    ear_gain: [f64; 2],
    /// Exact worst-case per output before width and trim.
    row_peak: [f64; 2],
    /// `|H|^2` of the stage's four combined paths on a uniform grid, for the
    /// A/B analytic level (interpolated; an FFT, not a direct sum).
    power: Option<PowerGrid>,
    /// The last [`Self::inherit_state`] carried the convolvers' history
    /// over (true also when only the width changed).
    conv_inherited: bool,
    /// The convolver has processed input since it was built or reset.
    conv_dirty: bool,
}

/// The stage's response powers on a uniform frequency grid, width included:
/// per output, the two paths' own powers and the real part of their
/// product (the cross term at correlation `rho`).
struct PowerGrid {
    bin_hz: f64,
    own: [Vec<f64>; 2],
    cross: [Vec<f64>; 2],
    product: [Vec<f64>; 2],
}

impl Binaural {
    /// Build for `sample_rate` and frames of at most `max_block`; `set`'s
    /// responses are resampled when their rate differs. Off the audio
    /// thread (it resamples, transforms and allocates).
    pub fn try_new(
        set: &BinauralSet,
        sample_rate: f64,
        max_block: usize,
    ) -> Result<Self, BinauralError> {
        if max_block == 0 || !sample_rate.is_finite() || sample_rate <= 0.0 {
            return Err(BinauralError::InvalidRate);
        }
        if set.sample_rate == 0 {
            return Err(BinauralError::InvalidSampleRate(set.sample_rate));
        }
        let longest = set.irs.iter().map(Vec::len).max().unwrap_or(0);
        if longest > crate::convolution::conv::MAX_COMBINED_IR_TAPS {
            return Err(BinauralError::Set(format!(
                "the longest response is {longest} taps; at most {} are allowed",
                crate::convolution::conv::MAX_COMBINED_IR_TAPS
            )));
        }
        for (i, ir) in set.irs.iter().enumerate() {
            if ir.is_empty() {
                return Err(BinauralError::EmptyIr(i));
            }
            // A non-finite tap survives resampling and the matrix convolver
            // and would make the stage output NaN for good: refuse it here
            // too (the loader refuses it; a caller-built set may not).
            if ir.iter().any(|x| !x.is_finite()) {
                return Err(BinauralError::NonFiniteIr(i));
            }
        }
        let rate = sample_rate.round() as u32;
        let mut irs: [Vec<f64>; 4] = std::array::from_fn(|i| {
            if rate == set.sample_rate {
                set.irs[i].clone()
            } else {
                resample_ir(&set.irs[i], set.sample_rate, rate)
            }
        });
        if irs.iter().any(Vec::is_empty) {
            return Err(BinauralError::Set(
                "resampling left an empty response".into(),
            ));
        }
        // A resampler that met a huge but finite tap could still overflow.
        for (i, ir) in irs.iter().enumerate() {
            if ir.iter().any(|x| !x.is_finite()) {
                return Err(BinauralError::NonFiniteIr(i));
            }
        }
        let scale = level_scale(&irs, sample_rate);
        for ir in &mut irs {
            for x in ir.iter_mut() {
                *x *= scale;
            }
        }
        let mut matrix = FilterMatrix::new(2);
        // Output left ear (0): LL from L, RL from R. Right ear (1): LR, RR.
        matrix.set(0, 0, irs[LL].clone());
        matrix.set(0, 1, irs[RL].clone());
        matrix.set(1, 0, irs[LR].clone());
        matrix.set(1, 1, irs[RR].clone());
        let conv = MatrixConvolver::new(&matrix, max_block);
        let l1 = |i: usize| irs[i].iter().map(|x| x.abs()).sum::<f64>();
        let row_peak = [l1(LL) + l1(RL), l1(LR) + l1(RR)];
        Ok(Self {
            sample_rate,
            paths: irs,
            conv,
            level_db: lin_to_db(scale),
            width_g: 0.0,
            side_hp: None,
            side: 0.0,
            ear_gain: [1.0; 2],
            row_peak,
            // `with_width` builds it (the stage always sets its width).
            power: None,
            conv_inherited: false,
            conv_dirty: false,
        })
    }

    /// Attach the stereo width the stage was built with (`g =
    /// (width - 1)/2`, and the `above_bass` high-pass on the side).
    pub fn with_width(mut self, width: f64, side_hp: Option<Coeffs>) -> Self {
        self.width_g = (width - 1.0) / 2.0;
        self.side_hp = side_hp;
        self.power = PowerGrid::of(&self.paths, self.sample_rate, self.width_g, self.side_hp);
        self
    }

    /// Set validated linear output gains without changing the response taps.
    pub(crate) fn with_ear_gain(mut self, ear_gain: [f64; 2]) -> Self {
        self.ear_gain = ear_gain;
        self
    }

    pub(crate) fn ear_gain(&self) -> [f64; 2] {
        self.ear_gain
    }

    /// `[LL, LR, RL, RR]` as the stage runs them: at `sample_rate`, scaled by
    /// the level constant.
    pub fn paths(&self) -> &[Vec<f64>; 4] {
        &self.paths
    }

    /// The level constant the stage applies, dB.
    pub fn level_db(&self) -> f64 {
        self.level_db
    }

    /// Complex response of one output (`0` left ear, `1` right ear) from one
    /// input (`0` left speaker, `1` right speaker) at `f_hz`, width and trim included.
    pub fn path_response(&self, output: usize, input: usize, f_hz: f64) -> Complex64 {
        let response = self.width_path(output, input, f_hz);
        let gain = self.ear_gain[output.min(1)];
        if gain == 1.0 {
            response
        } else {
            response * gain
        }
    }

    fn width_path(&self, output: usize, input: usize, f_hz: f64) -> Complex64 {
        let base = self.raw_path(output, input, f_hz);
        if self.width_g == 0.0 {
            return base;
        }
        let other = self.raw_path(1 - output, input, f_hz);
        let g = match &self.side_hp {
            Some(hp) => hp.response(f_hz, self.sample_rate) * self.width_g,
            None => Complex64::new(self.width_g, 0.0),
        };
        // L' = (1 + gH) yL - gH yR; R' = (1 + gH) yR - gH yL.
        base * (1.0 + g) - g * other
    }

    fn raw_path(&self, output: usize, input: usize, f_hz: f64) -> Complex64 {
        let i = match (output, input) {
            (0, 0) => LL,
            (0, 1) => RL,
            (1, 0) => LR,
            _ => RR,
        };
        response_of(&self.paths[i], f_hz, self.sample_rate)
    }

    /// Power of one output channel at `f_hz` for equal-power stereo input
    /// with inter-channel correlation `rho`, width and trim included. From the cached
    /// grid (interpolated), not a direct sum over the taps.
    pub fn output_power(&self, output: usize, f_hz: f64, rho: f64) -> f64 {
        match &self.power {
            Some(p) => {
                let gain = self.ear_gain[output.min(1)];
                p.at(output, f_hz, rho) * gain * gain
            }
            None => {
                let d = self.path_response(output, 0, f_hz);
                let c = self.path_response(output, 1, f_hz);
                d.norm_sqr() + c.norm_sqr() + 2.0 * rho * (d * c.conj()).re
            }
        }
    }

    /// Mean power of the two output channels, for the A/B analytic level.
    pub fn stereo_power(&self, f_hz: f64, rho: f64) -> f64 {
        0.5 * (self.output_power(0, f_hz, rho) + self.output_power(1, f_hz, rho))
    }

    /// Worst-case peak gain for inputs with `|L|, |R| <= 1`, width and trim included.
    pub fn peak_gain_bound(&self) -> f64 {
        let [left, right] = self.untrimmed_peak_bounds();
        (left * self.ear_gain[0]).max(right * self.ear_gain[1])
    }

    /// Per-ear peak bounds after width, before trim.
    pub(crate) fn untrimmed_peak_bounds(&self) -> [f64; 2] {
        let [left, right] = self.row_peak;
        let side_bound = if self.width_g == 0.0 {
            0.0
        } else {
            let side_l1 = self
                .side_hp
                .as_ref()
                .map_or(1.0, crate::stereo::crossfeed::l1_norm);
            self.width_g.abs() * side_l1 * (left + right)
        };
        [left + side_bound, right + side_bound]
    }

    /// Frames the output still rings after the convolver's delay once the
    /// input ends.
    pub fn ir_tail_frames(&self) -> usize {
        self.conv.ir_tail_frames()
    }

    /// Bytes [`Self::inherit_state`] copies.
    pub fn state_bytes(&self) -> usize {
        self.conv.state_bytes()
    }

    /// Whether the width state also matches, if the measured response
    /// history can be copied. The matrix compares precomputed filter
    /// fingerprints and buffer shapes without walking the responses.
    pub(crate) fn inherited_width_matches(&self, from: &Binaural) -> Option<bool> {
        if self.level_db != from.level_db
            || self.sample_rate != from.sample_rate
            || !self.conv.same_filter(&from.conv)
        {
            return None;
        }
        Some(self.width_g == from.width_g && self.side_hp == from.side_hp)
    }

    /// Move compatible histories at a silent boundary when the output
    /// will continue at the same width and trim.
    pub(crate) fn take_state(&mut self, from: &mut Binaural) -> bool {
        if self.ear_gain != from.ear_gain || self.inherited_width_matches(from) != Some(true) {
            return false;
        }
        std::mem::swap(&mut self.conv, &mut from.conv);
        std::mem::swap(&mut self.conv_dirty, &mut from.conv_dirty);
        std::mem::swap(&mut self.side, &mut from.side);
        self.conv_inherited = true;
        from.conv_inherited = false;
        true
    }

    /// Continue the convolvers' tail with the same responses and level.
    /// Returns true when the inherited stage produces the same output.
    pub fn inherit_state(&mut self, from: &Binaural) -> bool {
        self.conv_inherited = false;
        let Some(same_width) = self.inherited_width_matches(from) else {
            return false;
        };
        if same_width {
            self.side = from.side;
        }
        let conv = self.conv.inherit_state(&from.conv);
        self.conv_inherited = conv;
        if conv {
            self.conv_dirty = from.conv_dirty;
        }
        conv && same_width && self.ear_gain == from.ear_gain
    }

    /// Whether the last [`Self::inherit_state`] carried the convolvers'
    /// history over: the reverb tail continues, so a chain swap needs no
    /// warm-up for it even when the width changed.
    pub fn conv_inherited(&self) -> bool {
        self.conv_inherited
    }

    /// Run `left`/`right` (the same length) through convolution, width and trim.
    pub fn process(&mut self, left: &mut [f64], right: &mut [f64]) {
        let n = left.len().min(right.len());
        if n == 0 {
            return;
        }
        let (l, r) = (&mut left[..n], &mut right[..n]);
        let mut chans: [&mut [f64]; 2] = [l, r];
        self.conv_dirty = true;
        self.conv.process(&mut chans);
        if self.width_g != 0.0 {
            for i in 0..n {
                let d = chans[0][i] - chans[1][i];
                let d = match &self.side_hp {
                    Some(hp) => step(&mut self.side, hp, d),
                    None => d,
                };
                let u = self.width_g * d;
                chans[0][i] += u;
                chans[1][i] -= u;
            }
        }
        for (channel, gain) in chans.into_iter().zip(self.ear_gain) {
            if gain != 1.0 {
                for sample in channel {
                    *sample *= gain;
                }
            }
        }
    }

    /// Clear the convolver's and the width's state.
    pub fn reset(&mut self) {
        if std::mem::take(&mut self.conv_dirty) {
            self.conv.reset();
        }
        self.conv_inherited = false;
        self.side = 0.0;
    }

    /// The width-off stage with trim, for the convolution guards' row gains.
    pub fn conv_irs(&self) -> ConvIrs {
        let mut m = FilterMatrix::new(2);
        for (output, paths) in [[LL, RL], [LR, RR]].into_iter().enumerate() {
            let gain = self.ear_gain[output];
            for (input, path) in paths.into_iter().enumerate() {
                let mut ir = self.paths[path].clone();
                if gain != 1.0 {
                    ir.iter_mut().for_each(|tap| *tap *= gain);
                }
                m.set(output, input, ir);
            }
        }
        ConvIrs::Matrix(m)
    }

    /// The convolver's delay in frames (its base block); the responses' own
    /// lead-in is part of the filter, as for the convolution stage.
    pub fn latency_frames(&self) -> usize {
        crate::Stage::latency_frames(&self.conv)
    }
}

impl PowerGrid {
    /// One FFT per path (build time), then the width applied bin by bin.
    /// `None` for a response longer than the grid (the A/B terms then use
    /// the direct sum; rare and only at build).
    fn of(
        irs: &[Vec<f64>; 4],
        sample_rate: f64,
        width_g: f64,
        side_hp: Option<Coeffs>,
    ) -> Option<Self> {
        let max_len = irs.iter().map(Vec::len).max().unwrap_or(0);
        if max_len > 1 << 20 {
            return None;
        }
        let n = (4 * max_len)
            .max((2.0 * sample_rate).ceil() as usize)
            .next_power_of_two()
            .clamp(16, 1 << 20);
        let mut fft = RealFftPair::new(n);
        let specs: [(Vec<f64>, Vec<f64>); 4] = std::array::from_fn(|i| {
            let sp = fft.forward_padded_scaled(&irs[i], 1.0);
            (sp.re, sp.im)
        });
        let bins = n / 2 + 1;
        let bin_hz = sample_rate / n as f64;
        let mut own: [Vec<f64>; 2] = std::array::from_fn(|_| vec![0.0; bins]);
        let mut cross: [Vec<f64>; 2] = std::array::from_fn(|_| vec![0.0; bins]);
        let mut product: [Vec<f64>; 2] = std::array::from_fn(|_| vec![0.0; bins]);
        for k in 0..bins {
            let get = |i: usize| Complex64::new(specs[i].0[k], specs[i].1[k]);
            let (ll, lr, rl, rr) = (get(LL), get(LR), get(RL), get(RR));
            let g = if width_g == 0.0 {
                Complex64::new(0.0, 0.0)
            } else {
                let h = side_hp.map_or(Complex64::new(1.0, 0.0), |hp| {
                    hp.response(k as f64 * bin_hz, sample_rate)
                });
                h * width_g
            };
            let one = Complex64::new(1.0, 0.0);
            // L' = (1+g) yL - g yR, R' = (1+g) yR - g yL.
            let paths = [
                ((one + g) * ll - g * lr, (one + g) * rl - g * rr),
                ((one + g) * lr - g * ll, (one + g) * rr - g * rl),
            ];
            for (o, (d, c)) in paths.into_iter().enumerate() {
                own[o][k] = d.norm_sqr();
                cross[o][k] = c.norm_sqr();
                product[o][k] = (d * c.conj()).re;
            }
        }
        Some(Self {
            bin_hz,
            own,
            cross,
            product,
        })
    }

    fn at(&self, output: usize, f_hz: f64, rho: f64) -> f64 {
        let pos = (f_hz / self.bin_hz).max(0.0);
        let o = output.min(1);
        let own = interp(&self.own[o], pos);
        let cross = interp(&self.cross[o], pos);
        let product = interp(&self.product[o], pos);
        own + cross + 2.0 * rho * product
    }
}

/// Linear interpolation on a uniform grid (`pos` in bins, clamped).
fn interp(v: &[f64], pos: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let k = pos.floor() as usize;
    if k + 1 >= v.len() {
        return v[v.len() - 1];
    }
    let t = pos - k as f64;
    v[k] * (1.0 - t) + v[k + 1] * t
}

/// Denormal flush threshold, as in `crossfeed` (2^-100 ≈ −602 dBFS).
const FLUSH_BELOW: f64 = 7.888_609_052_210_118e-31;

#[inline]
fn step(state: &mut f64, c: &Coeffs, x: f64) -> f64 {
    let y = c.b0 * x + *state;
    *state = c.b1 * x - c.a1 * y;
    if state.abs() < FLUSH_BELOW {
        *state = 0.0;
    }
    y
}

/// Complex response of one FIR at `f_hz` (direct sum; build time only).
pub fn response_of(ir: &[f64], f_hz: f64, sample_rate: f64) -> Complex64 {
    let w = -2.0 * std::f64::consts::PI * f_hz / sample_rate;
    let (mut re, mut im) = (0.0, 0.0);
    for (n, &x) in ir.iter().enumerate() {
        let a = w * n as f64;
        re += x * a.cos();
        im += x * a.sin();
    }
    Complex64::new(re, im)
}

/// A set's `[LL, LR, RL, RR]` spectra on one uniform grid (build time only).
struct SetSpectra {
    spec: [(Vec<f64>, Vec<f64>); 4],
    bin_hz: f64,
    bins: usize,
}

/// The four responses' spectra on the level rule's grid (4x the longest
/// response, at least 2 s, capped at 4 Mi points); `None` for an unusable
/// rate or an empty set.
fn set_spectra(irs: &[Vec<f64>; 4], sample_rate: f64) -> Option<SetSpectra> {
    if !sample_rate.is_finite() || sample_rate <= 0.0 {
        return None;
    }
    let max_len = irs.iter().map(Vec::len).max().unwrap_or(0);
    if max_len == 0 {
        return None;
    }
    let target = (4 * max_len)
        .max((2.0 * sample_rate).ceil() as usize)
        .next_power_of_two()
        .clamp(16, 1 << 22);
    let mut fft = RealFftPair::new(target);
    let mut spec: [(Vec<f64>, Vec<f64>); 4] = std::array::from_fn(|_| (Vec::new(), Vec::new()));
    for (slot, ir) in spec.iter_mut().zip(irs.iter()) {
        let s = fft.forward_padded_scaled(ir, 1.0);
        *slot = (s.re, s.im);
    }
    Some(SetSpectra {
        spec,
        bin_hz: sample_rate / target as f64,
        bins: target / 2,
    })
}

/// Each ear's A-weighted power for a centred mono input on the level rule's
/// grid, pink-noise weighted, and the weights' own sum (the reference's
/// power): `(left, right, den)`, unnormalised.
fn ear_powers(s: &SetSpectra, sample_rate: f64) -> (f64, f64, f64) {
    let f_max = (0.5 * sample_rate).min(20_000.0);
    let (mut left, mut right) = (0.0, 0.0);
    let mut den = 0.0;
    for k in 1..=s.bins.min(s.spec[LL].0.len().saturating_sub(1)) {
        let f = k as f64 * s.bin_hz;
        if f < 20.0 || f > f_max {
            continue;
        }
        let w = db_to_lin(a_weighting_db(f)).powi(2) / f;
        let get = |i: usize| Complex64::new(s.spec[i].0[k], s.spec[i].1[k]);
        left += w * (get(LL) + get(RL)).norm_sqr();
        right += w * (get(LR) + get(RR)).norm_sqr();
        den += w;
    }
    (left, right, den)
}

/// The level constant of a set `[LL, LR, RL, RR]` at `sample_rate`: the
/// A-weighted loudness of a centred mono signal through the stage (mean of
/// the ears) set equal to the input's, pink-noise weighted.
pub fn level_scale(irs: &[Vec<f64>; 4], sample_rate: f64) -> f64 {
    let Some(s) = set_spectra(irs, sample_rate) else {
        return 1.0;
    };
    let (left, right, den) = ear_powers(&s, sample_rate);
    let num = 0.5 * (left + right);
    if num > 0.0 && den > 0.0 {
        let scale = (den / num).sqrt();
        if scale.is_finite() && scale > 0.0 {
            return scale;
        }
    }
    1.0
}

/// How much louder the left ear is than the right for a centred mono signal,
/// dB (A-weighted, pink-noise weighted, the same band and grid as
/// [`level_scale`]): the stage's level rule scales both ears alike, so this
/// is the set's own balance. `+inf` when only the left ear has energy,
/// `-inf` when only the right; 0 for a set with none.
pub fn ear_balance_db(irs: &[Vec<f64>; 4], sample_rate: f64) -> f64 {
    let Some(s) = set_spectra(irs, sample_rate) else {
        return 0.0;
    };
    let (left, right, _) = ear_powers(&s, sample_rate);
    match (left > 0.0, right > 0.0) {
        (true, true) => 10.0 * (left / right).log10(),
        (false, false) => 0.0,
        (true, false) => f64::INFINITY,
        (false, true) => f64::NEG_INFINITY,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Stage;
    use crate::stereo::crossfeed::Crossfeed;
    use audivane_protocol::{CrossfeedConfig, CrossfeedMode};

    fn pos(az: f64) -> BinauralPosition {
        BinauralPosition {
            azimuth_deg: az,
            elevation_deg: 0.0,
            requested_azimuth_deg: az,
            requested_elevation_deg: 0.0,
            distance_deg: 0.0,
            distance_m: 1.4,
        }
    }

    fn short(seed: u64, len: usize) -> Vec<f64> {
        let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..len)
            .map(|n| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                let x = ((s >> 11) as f64 / (1u64 << 53) as f64) - 0.5;
                x * (-(n as f64) / 24.0).exp()
            })
            .collect()
    }

    fn set(rate: u32) -> BinauralSet {
        BinauralSet {
            irs: [short(1, 96), short(2, 80), short(3, 90), short(4, 70)],
            sample_rate: rate,
            left: pos(30.0),
            right: pos(-30.0),
            source: "test".into(),
            note: None,
        }
    }

    fn binaural(rate: f64, max_block: usize) -> Crossfeed {
        let s = set(rate as u32);
        let cfg = CrossfeedConfig {
            enabled: true,
            mode: CrossfeedMode::Binaural,
            ..CrossfeedConfig::default()
        };
        Crossfeed::try_new_with(&cfg, rate, 2, max_block, Some(&s)).unwrap()
    }

    fn convolve(x: &[f64], h: &[f64]) -> Vec<f64> {
        let mut y = vec![0.0; x.len()];
        for (n, yn) in y.iter_mut().enumerate() {
            let k = h.len().min(n + 1);
            let mut acc = 0.0;
            for j in 0..k {
                acc += h[j] * x[n - j];
            }
            *yn = acc;
        }
        y
    }

    fn run(cf: &mut Crossfeed, l: &mut [f64], r: &mut [f64], max_block: usize) {
        let mut i = 0;
        let mut b = 1;
        while i < l.len() {
            let e = (i + b).min(l.len());
            cf.process(&mut [&mut l[i..e], &mut r[i..e]]);
            i = e;
            b = (b * 7 + 3) % max_block + 1;
        }
    }

    #[test]
    fn level_rule_is_the_centred_mono_match() {
        // A perfect bypass on one ear: mean power 1/2, so the rule lifts
        // the centre by sqrt(2).
        let mut irs: [Vec<f64>; 4] = std::array::from_fn(|_| vec![0.0; 8]);
        irs[LL][0] = 1.0;
        let scale = level_scale(&irs, 48_000.0);
        assert!((scale - 2f64.sqrt()).abs() < 0.01, "{scale}");
        // Both ears identical: no change.
        irs[RR][0] = 1.0;
        let scale = level_scale(&irs, 48_000.0);
        assert!((scale - 1.0).abs() < 0.01, "{scale}");
    }

    #[test]
    fn rendering_matches_naive_matrix_convolution_at_every_rate() {
        for rate in [44_100.0, 48_000.0, 96_000.0] {
            let max_block = 64;
            let mut cf = binaural(rate, max_block);
            let native = set(rate as u32);
            let staged = Binaural::try_new(&native, rate, max_block)
                .unwrap()
                .with_width(1.0, None);
            let paths = staged.paths().clone();
            let lat = cf.latency_frames();
            let n = 4096;
            let mut l: Vec<f64> = (0..n).map(|i| 0.5 * (i as f64 * 0.031).sin()).collect();
            let mut r: Vec<f64> = (0..n).map(|i| 0.4 * (i as f64 * 0.017).cos()).collect();
            let (in_l, in_r) = (l.clone(), r.clone());
            run(&mut cf, &mut l, &mut r, max_block);
            // The stage's paths are after resampling and the level rule; the
            // naive reference convolves them exactly.
            let ll = convolve(&in_l, &paths[LL]);
            let rl = convolve(&in_r, &paths[RL]);
            let lr = convolve(&in_l, &paths[LR]);
            let rr = convolve(&in_r, &paths[RR]);
            let mut peak = 0.0f64;
            let mut err = 0.0f64;
            for i in 0..n {
                let want_l = ll[i] + rl[i];
                let want_r = lr[i] + rr[i];
                if i + lat < n {
                    err = err.max((l[i + lat] - want_l).abs());
                    err = err.max((r[i + lat] - want_r).abs());
                }
                peak = peak.max(want_l.abs()).max(want_r.abs());
            }
            assert!(
                err <= 1e-12 * peak.max(1e-6),
                "{rate}: err {err:e}, peak {peak}"
            );
        }
    }

    #[test]
    fn channels_map_through_the_measured_paths_asymmetrically() {
        // Only LL and RR: left input stays on the left, right on the right.
        let mut s = set(48_000);
        for ir in s.irs.iter_mut() {
            ir.fill(0.0);
        }
        s.irs[LL][3] = 1.0;
        s.irs[RR][7] = 0.5;
        let cfg = CrossfeedConfig {
            enabled: true,
            mode: CrossfeedMode::Binaural,
            ..CrossfeedConfig::default()
        };
        let mut cf = Crossfeed::try_new_with(&cfg, 48_000.0, 2, 32, Some(&s)).unwrap();
        let lat = cf.latency_frames();
        let n = 256;
        let mut l = vec![0.0; n];
        let mut r = vec![0.0; n];
        l[0] = 1.0;
        r[1] = 1.0;
        run(&mut cf, &mut l, &mut r, 32);
        // Level scale only shifts everything; the relationship holds.
        let scale = db_to_lin(cf.level_db());
        assert!((l[lat + 3] / scale - 1.0).abs() < 1e-12);
        assert!((r[lat + 8] / scale - 0.5).abs() < 1e-12);
        assert!(r[lat + 3].abs() < 1e-12);
        assert!(l[lat + 8].abs() < 1e-12);
    }

    #[test]
    fn peak_bound_holds_and_is_the_row_l1_without_width() {
        let cf = binaural(48_000.0, 64);
        let bound = cf.peak_gain_bound();
        let staged = Binaural::try_new(&set(48_000), 48_000.0, 64)
            .unwrap()
            .with_width(1.0, None);
        let p = staged.paths();
        let l1 = |v: &[f64]| v.iter().map(|x| x.abs()).sum::<f64>();
        let exact = (l1(&p[LL]) + l1(&p[RL])).max(l1(&p[LR]) + l1(&p[RR]));
        assert!((bound / exact - 1.0).abs() < 1e-12);

        // The input that reaches the bound: L = sign(LL[N-1-n]),
        // R = sign(RL[N-1-n]).
        // Drive the louder output's row at its own bound.
        let (direct, cross) = if l1(&p[LL]) + l1(&p[RL]) >= l1(&p[LR]) + l1(&p[RR]) {
            (LL, RL)
        } else {
            (LR, RR)
        };
        let sign = |x: f64| if x < 0.0 { -1.0 } else { 1.0 };
        let tap = |ir: usize, n: usize| {
            let h = &p[ir];
            if n < h.len() { h[n] } else { 0.0 }
        };
        let taps = p[direct].len().max(p[cross].len());
        let mut cf = binaural(48_000.0, 64);
        let lat = cf.latency_frames();
        let n = taps + lat;
        let mut l: Vec<f64> = (0..n)
            .map(|i| {
                if i < taps {
                    sign(tap(direct, taps - 1 - i))
                } else {
                    0.0
                }
            })
            .collect();
        let mut r: Vec<f64> = (0..n)
            .map(|i| {
                if i < taps {
                    sign(tap(cross, taps - 1 - i))
                } else {
                    0.0
                }
            })
            .collect();
        run(&mut cf, &mut l, &mut r, 64);
        let out = if direct == LL { &l } else { &r };
        assert!(
            out[taps - 1 + lat].abs() > bound * (1.0 - 2e-9),
            "{} of {bound}",
            out[taps - 1 + lat].abs()
        );
    }

    #[test]
    fn cached_power_matches_the_direct_response_with_width() {
        for width in [1.0, 0.6, 1.4] {
            let s = set(48_000);
            let cfg = CrossfeedConfig {
                enabled: true,
                mode: CrossfeedMode::Binaural,
                width,
                width_shape: audivane_protocol::StereoWidthShape::AboveBass,
                ..CrossfeedConfig::default()
            };
            let cf = Crossfeed::try_new_with(&cfg, 48_000.0, 2, 64, Some(&s)).unwrap();
            for f in [20.0, 100.0, 700.0, 3000.0, 12_000.0, 20_000.0] {
                for rho in [0.0, 0.5, 1.0] {
                    let p = |o: usize| {
                        let d = cf.path_response(o, 0, f);
                        let c = cf.path_response(o, 1, f);
                        d.norm_sqr() + c.norm_sqr() + 2.0 * rho * (d * c.conj()).re
                    };
                    let want = 0.5 * (p(0) + p(1));
                    let got = cf.stereo_power_response(f, rho);
                    assert!(
                        (got / want - 1.0).abs() < 2e-3,
                        "width {width} at {f} Hz rho {rho}: {got} vs {want}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_b_level_matches_each_trim_to_its_room_channel() {
        use crate::level::ab_level::{ConvTerm, SideTerms};

        let mut set = set(48_000);
        set.irs = [vec![1.0], vec![0.0], vec![0.0], vec![1.0]];
        let build = |left, right| {
            let cfg = CrossfeedConfig {
                mode: CrossfeedMode::Binaural,
                binaural_left_trim_db: left,
                binaural_right_trim_db: right,
                ..Default::default()
            };
            Crossfeed::try_new_with(&cfg, 48_000.0, 2, 64, Some(&set)).unwrap()
        };
        let a = build(6.0, -6.0);
        let b = build(-6.0, 6.0);
        let mut matrix = crate::convolution::matrix::FilterMatrix::new(2);
        matrix.set(0, 0, vec![1.0]);
        matrix.set(1, 1, vec![0.1]);
        let measure = |crossfeed, conv| {
            SideTerms {
                sample_rate: 48_000.0,
                dc: None,
                crossfeed: Some(crossfeed),
                eq: None,
                eq_profile: None,
                conv,
                upsampler: None,
                harmonics_gain: 1.0,
                harmonics_peaks: &[],
                harmonics_l1: 1.0,
            }
            .power(1_000.0)
        };
        let expected = (db_to_lin(12.0) + 0.01 * db_to_lin(-12.0))
            / (db_to_lin(-12.0) + 0.01 * db_to_lin(12.0));
        for room in [
            crate::convolution::matrix::ConvIrs::Channels(vec![vec![1.0], vec![0.1]]),
            crate::convolution::matrix::ConvIrs::Matrix(matrix),
        ] {
            let conv = ConvTerm::of_conv(&room, 48_000.0);
            let ratio = measure(&a, conv.clone()) / measure(&b, conv);
            assert!((ratio - expected).abs() < 1e-10, "{ratio} vs {expected}");
        }
    }

    #[test]
    fn ear_trim_scales_the_width_output_and_its_power() {
        let set = set(48_000);
        let cfg = CrossfeedConfig {
            mode: CrossfeedMode::Binaural,
            width: 1.5,
            width_shape: audivane_protocol::StereoWidthShape::AboveBass,
            ..Default::default()
        };
        let build = |cfg: &CrossfeedConfig| {
            Crossfeed::try_new_with(cfg, 48_000.0, 2, 64, Some(&set)).unwrap()
        };
        let mut unity = build(&cfg);
        let mut explicit_zero = build(&CrossfeedConfig {
            binaural_left_trim_db: 0.0,
            binaural_right_trim_db: -0.0,
            ..cfg.clone()
        });
        let mut trimmed = build(&CrossfeedConfig {
            binaural_left_trim_db: 6.0,
            binaural_right_trim_db: -3.0,
            ..cfg
        });
        let gains = [db_to_lin(6.0), db_to_lin(-3.0)];
        assert_eq!(trimmed.binaural_paths(), unity.binaural_paths());
        assert_eq!(trimmed.latency_frames(), unity.latency_frames());
        assert_eq!(trimmed.ir_tail_frames(), unity.ir_tail_frames());
        assert_eq!(trimmed.level_db(), unity.level_db());

        let input = [
            (0..2048)
                .map(|i| (f64::from(i) * 0.031).sin())
                .collect::<Vec<_>>(),
            (0..2048)
                .map(|i| (f64::from(i) * 0.017).cos())
                .collect::<Vec<_>>(),
        ];
        let render = |stage: &mut Crossfeed| {
            let [mut l, mut r] = input.clone();
            run(stage, &mut l, &mut r, 64);
            [l, r]
        };
        let base = render(&mut unity);
        let zero = render(&mut explicit_zero);
        let output = render(&mut trimmed);
        for ear in 0..2 {
            for ((&base, &zero), &out) in base[ear].iter().zip(&zero[ear]).zip(&output[ear]) {
                assert_eq!(zero.to_bits(), base.to_bits());
                assert!((out - base * gains[ear]).abs() < 1e-12);
                assert!(out.abs() <= trimmed.peak_gain_bound());
            }
        }
        for f in [20.0, 700.0, 3_000.0, 20_000.0] {
            let rho = 0.5;
            let mut want = 0.0;
            for (ear, gain) in gains.into_iter().enumerate() {
                let left = unity.path_response(ear, 0, f);
                let right = unity.path_response(ear, 1, f);
                assert!((trimmed.path_response(ear, 0, f) - left * gain).norm() < 1e-12);
                assert!((trimmed.path_response(ear, 1, f) - right * gain).norm() < 1e-12);
                want += 0.5
                    * gain
                    * gain
                    * (left.norm_sqr() + right.norm_sqr() + 2.0 * rho * (left * right.conj()).re);
            }
            assert!((trimmed.stereo_power_response(f, rho) / want - 1.0).abs() < 2e-3);
        }
    }

    #[test]
    fn boosted_ear_reaches_the_flat_width_peak_bound() {
        let mut set = set(48_000);
        set.irs = [vec![1.0], vec![0.0], vec![0.0], vec![1.0]];
        for width in [1.0, 1.5] {
            let cfg = CrossfeedConfig {
                mode: CrossfeedMode::Binaural,
                width,
                binaural_left_trim_db: -6.0,
                binaural_right_trim_db: 12.0,
                ..Default::default()
            };
            let mut stage = Crossfeed::try_new_with(&cfg, 48_000.0, 2, 64, Some(&set)).unwrap();
            let mut l = vec![-1.0; 256];
            let mut r = vec![1.0; 256];
            run(&mut stage, &mut l, &mut r, 64);
            let peak = r.into_iter().map(f64::abs).fold(0.0, f64::max);
            assert!((peak - width * db_to_lin(12.0)).abs() < 1e-12);
            assert!((peak - stage.peak_gain_bound()).abs() < 1e-12);
        }
    }

    #[test]
    fn a_width_change_keeps_the_convolution_history() {
        let s = set(48_000);
        let cfg = |width: f64| CrossfeedConfig {
            enabled: true,
            mode: CrossfeedMode::Binaural,
            width,
            ..CrossfeedConfig::default()
        };
        let mut old = Crossfeed::try_new_with(&cfg(1.0), 48_000.0, 2, 1024, Some(&s)).unwrap();
        let mut l = vec![0.0; 1024];
        let mut r = vec![0.0; 1024];
        l[0] = 1.0;
        old.process(&mut [&mut l, &mut r]);
        let mut new = Crossfeed::try_new_with(&cfg(1.5), 48_000.0, 2, 1024, Some(&s)).unwrap();
        // Not the same stage state (the width moved), so the swap fades...
        assert!(!new.inherit_state(&old, true));
        // ...but the four convolvers' history is there: silence rings on.
        let mut zl = vec![0.0; 256];
        let mut zr = vec![0.0; 256];
        new.process(&mut [&mut zl, &mut zr]);
        assert!(
            zl.iter().chain(&zr).any(|x| x.abs() > 1e-9),
            "the tail was lost"
        );
    }

    #[test]
    fn non_finite_taps_are_refused() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            for path in 0..4 {
                let mut s = set(48_000);
                s.irs[path][7] = bad;
                let err = Binaural::try_new(&s, 48_000.0, 64).err().expect("refused");
                assert_eq!(err, BinauralError::NonFiniteIr(path), "{bad}");
            }
        }
        // The stage's guard is the loader's too: a set that reached it any
        // other way cannot run NaN taps for good.
        let mut s = set(48_000);
        s.irs[LR][0] = f64::NAN;
        let cfg = CrossfeedConfig {
            enabled: true,
            mode: CrossfeedMode::Binaural,
            ..CrossfeedConfig::default()
        };
        let err = Crossfeed::try_new_with(&cfg, 48_000.0, 2, 64, Some(&s)).unwrap_err();
        assert!(err.to_string().contains("non-finite"), "{err}");
    }

    #[test]
    fn ear_balance_is_the_two_ears_centred_mono_levels() {
        // Symmetric responses: balanced.
        let s = set(48_000);
        let mut irs = s.irs.clone();
        irs[RR] = irs[LL].clone();
        irs[LR] = irs[RL].clone();
        assert!(ear_balance_db(&irs, 48_000.0).abs() < 1e-9);

        // One ear 6 dB down: the balance moves by 6.02 dB (the level rule
        // scales both ears alike, so it never changes the balance).
        let mut irs = s.irs.clone();
        let base = ear_balance_db(&irs, 48_000.0);
        for i in [LR, RR] {
            for x in irs[i].iter_mut() {
                *x *= 0.5;
            }
        }
        let balance = ear_balance_db(&irs, 48_000.0);
        assert!(
            (balance - base - 6.02).abs() < 0.01,
            "{balance} from {base}"
        );

        // A silent ear: infinite.
        let mut irs = s.irs.clone();
        irs[LR].iter_mut().for_each(|x| *x = 0.0);
        irs[RR].iter_mut().for_each(|x| *x = 0.0);
        assert_eq!(ear_balance_db(&irs, 48_000.0), f64::INFINITY);
    }
}

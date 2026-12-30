//! Headphone crossfeed (bs2b and Linkwitz-style), measured binaural
//! responses, and a stereo width control.
//!
//! Stereo only (`channels == 2`), at the source sample rate, placed before the
//! parametric EQ so headphone correction EQ remains last before the
//! transducer. Each output channel is `direct(own) + cross(other)`: first-order
//! IIR sections, or the measured four-path matrix.
//!
//! - **bs2b modes** implement the published Bauer stereophonic-to-binaural
//!   design (bs2b library, MIT, by Boris Mikhaylov) for a feed level `L` dB and
//!   low-pass cut `Fc`. The direct/cross ratio at DC is exactly `L` dB. bs2b is
//!   not mono-flat (its direct and cross paths have different poles).
//! - **Linkwitz mode** is a complementary pair designed with the prewarped
//!   bilinear transform: `H_D + H_C = 1`, so mono is exactly flat. The corner
//!   (`f_c = 796.4 Hz`) gives a 0.3 ms low-frequency interaural delay.
//! - **`none`**: no crossfeed; the stage runs for its width alone.
//! - **`binaural`**: four measured responses (`LL`, `LR`, `RL`, `RR`) run
//!   through the matrix convolver ([`crate::convolution::matrix`]), loaded from a SOFA
//!   file or a HeSuVi/Impulcifer WAV by the caller. The level rule and the
//!   peak bound are in [`crate::stereo::binaural`]; the stage adds the convolver's
//!   latency and its IR tail to the chain's readouts.
//!
//! **Width (`CrossfeedConfig.width`, side gain `k`):** after the crossfeed
//! sums, the side `d = L − R` is scaled by `k` and the mid left alone:
//! `L′ = L + u`, `R′ = R − u` with `u = g·d`, `g = (k − 1)/2`. Written this
//! way, mono (`d = 0`) passes bit-exact at every `k`. The `above_bass` shape
//! takes `u = g·HP₁(d)`, a first-order high-pass at `width_corner_hz`: side
//! gain 1 in the bass, `k` above the corner. Crossfeed and width are both a
//! filter on the mid and one on the side, so they commute.
//!
//! **Mono bass (`mono_bass`, corner `mono_bass_hz`):** the side after the
//! width also runs through a second-order Butterworth high-pass `HP₂`
//! (prewarped bilinear, 12 dB/oct): with `s = d + 2·g·H(d)` the side the
//! width leaves (`H` = 1 or `HP₁`), `u = (HP₂(s) − d)/2`, still
//! `L′ = L + u`, `R′ = R − u`. The side below the corner goes, the mid is
//! untouched and mono still passes bit-exact. It composes with every width,
//! shape and crossfeed mode (binaural included) and, like the width, is not
//! loudness-compensated. Off, the width step is the one above, bit for bit.
//!
//! **Level:** one constant `s` scales the output, keeping the direct/cross
//! ratio in place of the bs2b library's own normalisation: `s` makes the
//! A-weighted loudness of the crossfeed part equal to the input's for a
//! stereo pink-noise reference with inter-channel correlation
//! [`MATCHED_CORRELATION`] (the weighting and match of
//! [`crate::level::loudness::analytic_offset_db`]; `s = 1` without crossfeed). The
//! EQ preamp is not adjusted for crossfeed, so nothing compensates twice;
//! the width and mono bass are never loudness-compensated (wider is also
//! louder).
//!
//! No cut for safety: worst-case signals can exceed the input's peak by +1.4
//! to +5.6 dB from the crossfeed, more with widening
//! ([`Crossfeed::peak_gain_bound`], exact). The chain is f64 to the
//! quantizer; the limiter and the output headroom (`output.headroom_db`)
//! handle what goes over, as for every stage. All of it is computed at
//! build, never on the audio thread.

use crate::convolution::matrix::ConvIrs;
use crate::eq::biquad::Coeffs;
use crate::level::loudness::analytic_offset_db;
use crate::stereo::binaural::{Binaural, BinauralError, BinauralSet};
use crate::{
    Complex64, Stage,
    math::db::{db_to_lin, lin_to_db},
};
use audivane_protocol::{
    BINAURAL_TRIM_MAX_DB, BINAURAL_TRIM_MIN_DB, CROSSFEED_CUTOFF_MAX_HZ, CROSSFEED_CUTOFF_MIN_HZ,
    CROSSFEED_FEED_MAX_DB, CROSSFEED_FEED_MIN_DB, CrossfeedConfig, CrossfeedMode, MONO_BASS_MAX_HZ,
    MONO_BASS_MIN_HZ, STEREO_WIDTH_CORNER_MAX_HZ, STEREO_WIDTH_CORNER_MIN_HZ, STEREO_WIDTH_MAX,
    STEREO_WIDTH_MIN, StereoWidthShape,
};
use std::f64::consts::PI;
use std::fmt;

/// Target low-frequency interaural delay of the Linkwitz-style mode (s).
pub const LINKWITZ_DELAY_S: f64 = 0.3e-3;

/// Inter-channel correlation of the stereo reference signal that the
/// level match is defined for: the middle of the 0.3..0.6 range typical
/// of mixed music; the `matched` gain moves between uncorrelated (0), typical
/// and mono (1) material.
pub const MATCHED_CORRELATION: f64 = 0.5;

/// Why a [`Crossfeed`] stage could not be built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CrossfeedError {
    /// Crossfeed is defined for stereo only.
    RequiresStereo { channels: usize },
    /// Sample rate must be positive and finite.
    InvalidSampleRate,
    /// Custom parameters out of range.
    InvalidParams(String),
    /// The binaural mode's measured responses are missing or unusable.
    Binaural(BinauralError),
}

impl fmt::Display for CrossfeedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RequiresStereo { channels } => {
                write!(f, "crossfeed requires stereo (2 channels), got {channels}")
            }
            Self::InvalidSampleRate => write!(f, "crossfeed requires a positive sample rate"),
            Self::InvalidParams(msg) => write!(f, "crossfeed: {msg}"),
            Self::Binaural(e) => write!(f, "crossfeed: {e}"),
        }
    }
}

impl std::error::Error for CrossfeedError {}

/// Denormal flush threshold for the filter states (`2^-100` ≈ −602 dBFS).
const FLUSH_BELOW: f64 = crate::FLUSH_BELOW_2_POW_MINUS_100;

/// Single-pole TDF-II filter state (`b2 == 0, a2 == 0`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct OnePoleState {
    z1: f64,
}

impl OnePoleState {
    #[inline]
    fn step(&mut self, c: &Coeffs, x: f64) -> f64 {
        let y = c.b0 * x + self.z1;
        self.z1 = c.b1 * x - c.a1 * y;
        // A decaying tail would otherwise settle in IEEE 754 subnormals
        // (slow on x86) and stay there.
        if self.z1.abs() < FLUSH_BELOW {
            self.z1 = 0.0;
        }
        y
    }
}

/// First-order section `(b0 + b1 z^-1) / (1 + a1 z^-1)`.
fn first_order(b0: f64, b1: f64, a1: f64) -> Coeffs {
    Coeffs {
        b0,
        b1,
        b2: 0.0,
        a1,
        a2: 0.0,
    }
}

/// Exact `‖h‖₁` of a stable first-order section: `h[0] = b0`,
/// `h[n] = (b1 + b0 p) p^(n-1)` with `p = -a1`.
pub(crate) fn l1_norm(c: &Coeffs) -> f64 {
    let p = -c.a1;
    c.b0.abs() + (c.b1 + c.b0 * p).abs() / (1.0 - p.abs())
}

fn scaled(c: &Coeffs, s: f64) -> Coeffs {
    first_order(c.b0 * s, c.b1 * s, c.a1)
}

/// Power of one output channel with direct response `d` and cross response
/// `c`, for equal-power stereo input with inter-channel correlation `rho`.
fn stereo_power(d: Complex64, c: Complex64, rho: f64) -> f64 {
    d.norm_sqr() + c.norm_sqr() + 2.0 * rho * (d * c.conj()).re
}

/// Linear gain that gives `direct`/`cross` the same A-weighted loudness as
/// their input for stereo pink noise with correlation `rho`.
fn matched_gain(direct: &Coeffs, cross: &Coeffs, fs: f64, rho: f64) -> f64 {
    let out = |f: f64| stereo_power(direct.response(f, fs), cross.response(f, fs), rho);
    db_to_lin(analytic_offset_db(&|_| 1.0, &out, fs))
}

/// Unscaled bs2b design: `(direct, cross, fc_hi)`.
pub(crate) fn bs2b_design(cutoff_hz: f64, feed_db: f64, fs: f64) -> (Coeffs, Coeffs, f64) {
    let gb_lo = feed_db * -5.0 / 6.0 - 3.0;
    let gb_hi = feed_db / 6.0 - 3.0;
    let g_lo = 10f64.powf(gb_lo / 20.0);
    let g_hi = 1.0 - 10f64.powf(gb_hi / 20.0);
    let fc_hi = cutoff_hz * 2f64.powf((gb_lo - 20.0 * g_hi.log10()) / 12.0);

    let x = (-2.0 * PI * cutoff_hz / fs).exp();
    let cross = first_order(g_lo * (1.0 - x), 0.0, -x);
    let xh = (-2.0 * PI * fc_hi / fs).exp();
    let direct = first_order(1.0 - g_hi * (1.0 - xh), -xh, -xh);
    (direct, cross, fc_hi)
}

/// Complementary (mono-flat) bilinear design used by the Linkwitz mode.
fn complementary_design(cutoff_hz: f64, feed_db: f64, fs: f64) -> (Coeffs, Coeffs) {
    let fc = cutoff_hz.min(0.49 * fs);
    let r = 10f64.powf(feed_db / 20.0);
    let g_c = 1.0 / (1.0 + r);
    let g_d = r / (1.0 + r);
    let k = (PI * fc / fs).tan();
    let inv = 1.0 / (k + 1.0);
    let a1 = (k - 1.0) * inv;
    let cross = first_order(g_c * k * inv, g_c * k * inv, a1);
    let direct = first_order((g_d * k + 1.0) * inv, (g_d * k - 1.0) * inv, a1);
    (direct, cross)
}

/// First-order high-pass at `fc_hz` (prewarped bilinear), the `above_bass`
/// width shape's filter on the side.
fn high_pass(fc_hz: f64, fs: f64) -> Coeffs {
    let k = (PI * fc_hz.min(0.49 * fs) / fs).tan();
    let inv = 1.0 / (k + 1.0);
    first_order(inv, -inv, (k - 1.0) * inv)
}

/// Second-order Butterworth high-pass at `fc_hz` (prewarped bilinear), the
/// mono bass filter on the side.
pub(crate) fn butterworth_high_pass(fc_hz: f64, fs: f64) -> Coeffs {
    let k = (PI * fc_hz.min(0.49 * fs) / fs).tan();
    let k2 = k * k;
    let q = std::f64::consts::SQRT_2;
    let norm = 1.0 / (1.0 + q * k + k2);
    Coeffs {
        b0: norm,
        b1: -2.0 * norm,
        b2: norm,
        a1: 2.0 * (k2 - 1.0) * norm,
        a2: (1.0 - q * k + k2) * norm,
    }
}

/// Two-word TDF-II biquad state with the same denormal flush as
/// [`OnePoleState`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct TwoPoleState {
    z1: f64,
    z2: f64,
}

impl TwoPoleState {
    #[inline]
    fn step(&mut self, c: &Coeffs, x: f64) -> f64 {
        let y = c.b0 * x + self.z1;
        self.z1 = c.b1 * x - c.a1 * y + self.z2;
        self.z2 = c.b2 * x - c.a2 * y;
        if self.z1.abs() < FLUSH_BELOW && self.z2.abs() < FLUSH_BELOW {
            self.z1 = 0.0;
            self.z2 = 0.0;
        }
        y
    }
}

/// The step on the side `d = L − R` after the crossfeed sums: the width
/// (`g = (k − 1)/2`, optionally on `HP₁(d)`) and mono bass (`HP₂` on the
/// side the width leaves). Shared by the filter models and the measured
/// responses ([`crate::stereo::binaural`]). `Copy` and allocation-free.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SideStep {
    /// `(k − 1)/2`; 0 leaves the width alone.
    width_g: f64,
    /// `Some(HP₁)` for the `above_bass` shape.
    side_hp: Option<Coeffs>,
    /// `Some(HP₂)` with mono bass.
    mono_bass: Option<Coeffs>,
    side: OnePoleState,
    bass: TwoPoleState,
    /// `‖h_G‖₁`, computed once at build: with mono bass it sums the impulse
    /// response, too slow for the real-time stage swaps that read it.
    l1: f64,
}

impl SideStep {
    pub(crate) fn new(width: f64, side_hp: Option<Coeffs>, mono_bass: Option<Coeffs>) -> Self {
        let mut step = Self {
            width_g: (width - 1.0) / 2.0,
            side_hp,
            mono_bass,
            side: OnePoleState::default(),
            bass: TwoPoleState::default(),
            l1: 0.0,
        };
        step.l1 = step.impulse_l1();
        step
    }

    /// The side passes unchanged (no width, no mono bass).
    #[inline]
    pub(crate) fn is_identity(&self) -> bool {
        self.width_g == 0.0 && self.mono_bass.is_none()
    }

    #[inline]
    pub(crate) fn apply(&mut self, yl: f64, yr: f64) -> (f64, f64) {
        // Exactly 0 for mono (yl == yr), so mono is unchanged.
        let d = yl - yr;
        let u = match &self.mono_bass {
            None => {
                if self.width_g == 0.0 {
                    return (yl, yr);
                }
                let d = match &self.side_hp {
                    Some(hp) => self.side.step(hp, d),
                    None => d,
                };
                self.width_g * d
            }
            Some(bass) => {
                let s = if self.width_g == 0.0 {
                    d
                } else {
                    let h = match &self.side_hp {
                        Some(hp) => self.side.step(hp, d),
                        None => d,
                    };
                    d + 2.0 * self.width_g * h
                };
                0.5 * (self.bass.step(bass, s) - d)
            }
        };
        (yl + u, yr - u)
    }

    /// `G(f)` with `u = G·d` at `f_hz`: `g·H` alone, or `(HP₂·(1 + 2g·H) − 1)/2`
    /// with mono bass.
    pub(crate) fn gain(&self, f_hz: f64, fs: f64) -> Complex64 {
        let h = self
            .side_hp
            .map_or(Complex64::new(1.0, 0.0), |hp| hp.response(f_hz, fs));
        let w = h * self.width_g;
        match &self.mono_bass {
            None => w,
            Some(bass) => (bass.response(f_hz, fs) * (1.0 + 2.0 * w) - 1.0) * 0.5,
        }
    }

    /// Exact `‖h_G‖₁`: the peak of `u` per unit peak of `d`. Cached at build,
    /// so real-time safe.
    #[inline]
    pub(crate) fn l1(&self) -> f64 {
        self.l1
    }

    /// Off the real-time thread only: up to `settle_frames` filter steps.
    fn impulse_l1(&self) -> f64 {
        if self.mono_bass.is_none() {
            if self.width_g == 0.0 {
                return 0.0;
            }
            return self.width_g.abs() * self.side_hp.as_ref().map_or(1.0, l1_norm);
        }
        let mut k = *self;
        k.reset();
        let n = k.settle_frames();
        let mut sum = 0.0;
        for i in 0..=n {
            let (l, _) = k.apply(if i == 0 { 1.0 } else { 0.0 }, 0.0);
            sum += (l - if i == 0 { 1.0 } else { 0.0 }).abs();
        }
        sum * (1.0 + 1e-9)
    }

    /// Slowest pole radius of the side filters in use (0 without any).
    pub(crate) fn pole_radius(&self) -> f64 {
        let mut p: f64 = 0.0;
        if let Some(hp) = &self.side_hp
            && self.width_g != 0.0
        {
            p = p.max(hp.a1.abs());
        }
        if let Some(b) = &self.mono_bass {
            // Complex or real pole pair of a stable biquad.
            let disc = b.a1 * b.a1 - 4.0 * b.a2;
            let r = if disc < 0.0 {
                b.a2.abs().sqrt()
            } else {
                (b.a1.abs() + disc.sqrt()) / 2.0
            };
            p = p.max(r);
        }
        p
    }

    /// Frames for the slowest side pole to decay below 1e-20.
    fn settle_frames(&self) -> usize {
        let p = self.pole_radius();
        if p > 0.0 {
            ((1e-20f64).ln() / p.ln()).ceil().clamp(1.0, 1e7) as usize
        } else {
            1
        }
    }

    /// Same coefficients and steps (the state aside).
    pub(crate) fn same_design(&self, s: &SideStep) -> bool {
        self.width_g == s.width_g && self.side_hp == s.side_hp && self.mono_bass == s.mono_bass
    }

    pub(crate) fn take_state(&mut self, from: &SideStep) {
        self.side = from.side;
        self.bass = from.bass;
    }

    pub(crate) fn reset(&mut self) {
        self.side = OnePoleState::default();
        self.bass = TwoPoleState::default();
    }
}

/// The stage's arithmetic: crossfeed paths, the width step after them, and
/// their filter states. `Copy` and allocation-free, so the stem mixer runs
/// the same kernel per stem ([`crate::stems`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Kernel {
    /// Scaled by `scale` (applied to both paths); used only with crossfeed.
    direct: Coeffs,
    cross: Coeffs,
    /// False for `none`: the output is the input times `scale`.
    crossfeed: bool,
    scale: f64,
    /// Width and mono bass on the side.
    side: SideStep,
    direct_l: OnePoleState,
    direct_r: OnePoleState,
    cross_l: OnePoleState,
    cross_r: OnePoleState,
}

impl Kernel {
    #[inline]
    pub(crate) fn frame(&mut self, xl: f64, xr: f64) -> (f64, f64) {
        let (yl, yr) = if self.crossfeed {
            let dl = self.direct_l.step(&self.direct, xl);
            let cl = self.cross_l.step(&self.cross, xr);
            let dr = self.direct_r.step(&self.direct, xr);
            let cr = self.cross_r.step(&self.cross, xl);
            (dl + cl, dr + cr)
        } else {
            (xl * self.scale, xr * self.scale)
        };
        self.side.apply(yl, yr)
    }

    /// Same coefficients and steps, bit for bit (the state aside).
    pub(crate) fn same_design(&self, s: &Kernel) -> bool {
        self.direct == s.direct
            && self.cross == s.cross
            && self.crossfeed == s.crossfeed
            && self.scale == s.scale
            && self.side.same_design(&s.side)
    }

    /// Take `from`'s filter state.
    pub(crate) fn take_state(&mut self, from: &Kernel) {
        self.direct_l = from.direct_l;
        self.direct_r = from.direct_r;
        self.cross_l = from.cross_l;
        self.cross_r = from.cross_r;
        self.side.take_state(&from.side);
    }

    /// Passes the input unchanged: no crossfeed, scale 1, no side step.
    pub(crate) fn is_identity(&self) -> bool {
        !self.crossfeed && self.scale == 1.0 && self.side.is_identity()
    }

    pub(crate) fn reset(&mut self) {
        self.direct_l = OnePoleState::default();
        self.direct_r = OnePoleState::default();
        self.cross_l = OnePoleState::default();
        self.cross_r = OnePoleState::default();
        self.side.reset();
    }

    /// Direct and cross responses of the whole stage at `f_hz`: with the
    /// crossfeed's `d`, `c` and the side step's `w = G(f)·(d − c)`
    /// ([`SideStep::gain`]), `D′ = d + w` and `C′ = c − w`.
    fn paths(&self, f_hz: f64, fs: f64) -> (Complex64, Complex64) {
        let (d, c) = if self.crossfeed {
            (
                self.direct.response(f_hz, fs),
                self.cross.response(f_hz, fs),
            )
        } else {
            (Complex64::new(self.scale, 0.0), Complex64::new(0.0, 0.0))
        };
        if self.side.is_identity() {
            return (d, c);
        }
        let w = self.side.gain(f_hz, fs) * (d - c);
        (d + w, c - w)
    }

    /// Exact worst-case peak gain `‖h_D′‖₁ + ‖h_C′‖₁` for `|L|, |R| <= 1`,
    /// summed from the impulse response of this very arithmetic until the
    /// slowest pole has decayed below 1e-20.
    fn l1_bound(&self) -> f64 {
        let mut k = *self;
        k.reset();
        let mut p: f64 = 0.0;
        if k.crossfeed {
            p = p.max(k.direct.a1.abs()).max(k.cross.a1.abs());
        }
        p = p.max(k.side.pole_radius());
        let n = if p > 0.0 {
            ((1e-20f64).ln() / p.ln()).ceil().clamp(1.0, 1e7) as usize
        } else {
            1
        };
        let mut sum = 0.0;
        for i in 0..=n {
            let (l, r) = k.frame(if i == 0 { 1.0 } else { 0.0 }, 0.0);
            sum += l.abs() + r.abs();
        }
        // The unsummed tail is below 1e-20 of the first terms times
        // 1/(1 − p) (≤ ~1e4 at the slowest corner), and processing rounds
        // a few ulps per sample: a 1e-9 relative margin (≈ 1e-8 dB) covers
        // both, so the peak bound and A/B headroom hold exactly.
        sum * (1.0 + 1e-9)
    }
}

impl fmt::Debug for Crossfeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Crossfeed")
            .field("active", &self.active)
            .field("sample_rate", &self.sample_rate)
            .field("width", &self.width)
            .field("width_shape", &self.width_shape)
            .field("peak_bound", &self.peak_bound)
            .field("level_db", &self.level_db)
            .field("binaural", &self.binaural.is_some())
            .finish()
    }
}

/// Stereo headphone crossfeed and width stage.
pub struct Crossfeed {
    active: bool,
    sample_rate: f64,
    width: f64,
    width_shape: StereoWidthShape,
    peak_bound: f64,
    /// The stage's constant gain, dB (0 without crossfeed; the binaural
    /// level rule when measured responses run).
    level_db: f64,
    kernel: Kernel,
    /// Measured responses instead of the filter model (`mode: binaural`).
    binaural: Option<Binaural>,
}

impl Crossfeed {
    /// Whether width state also matches, if the measured history can be copied.
    pub(crate) fn binaural_width_if_compatible(&self, from: &Crossfeed) -> Option<bool> {
        if self.active != from.active {
            return None;
        }
        self.binaural
            .as_ref()?
            .inherited_width_matches(from.binaural.as_ref()?)
    }

    /// Move a compatible measured history when width and trim are unchanged.
    pub(crate) fn take_binaural_state(&mut self, from: &mut Crossfeed) -> bool {
        let (Some(dst), Some(src)) = (&mut self.binaural, &mut from.binaural) else {
            return false;
        };
        self.active == from.active && dst.take_state(src)
    }

    /// Effective output gains for upstream handover.
    pub(crate) fn binaural_ear_gain(&self) -> [f64; 2] {
        self.binaural
            .as_ref()
            .filter(|_| self.active)
            .map_or([1.0; 2], Binaural::ear_gain)
    }

    pub(crate) fn binaural_untrimmed_peaks(&self) -> Option<[f64; 2]> {
        self.binaural.as_ref().map(Binaural::untrimmed_peak_bounds)
    }

    /// A measured stage whose last [`Self::inherit_state`] carried its
    /// convolvers' history over (its tail continues; only the width's
    /// one-pole may have started fresh).
    pub fn binaural_conv_inherited(&self) -> bool {
        self.binaural.as_ref().is_some_and(Binaural::conv_inherited)
    }

    /// Carry `from`'s filter state over when it runs the same kernel (every
    /// coefficient bit for bit); otherwise nothing changes. Returns whether
    /// it did. `copy` allows a measured stage's state to be copied: its
    /// convolver history runs to megabytes, so a chain swap hands it over
    /// only within its budget ([`Self::state_bytes`]); over it the stage
    /// starts fresh and its caller warms the chain up for its tail. The
    /// filter model's few doubles are always taken. Real-time safe.
    pub fn inherit_state(&mut self, from: &Crossfeed, copy: bool) -> bool {
        if self.active != from.active {
            return false;
        }
        if let (Some(d), Some(s)) = (&mut self.binaural, &from.binaural) {
            return copy && d.inherit_state(s);
        }
        if self.binaural.is_some() || from.binaural.is_some() {
            return false;
        }
        let same = self.kernel.same_design(&from.kernel);
        if same {
            self.kernel.take_state(&from.kernel);
        }
        same
    }

    /// Build a crossfeed stage for `sample_rate` and `channels` without
    /// measured responses: the `binaural` mode fails.
    ///
    /// Returns [`CrossfeedError::RequiresStereo`] when the config is active
    /// and `channels != 2`.
    pub fn try_new(
        config: &CrossfeedConfig,
        sample_rate: f64,
        channels: usize,
    ) -> Result<Self, CrossfeedError> {
        Self::try_new_with(config, sample_rate, channels, 0, None)
    }

    /// [`Self::try_new`], with the measured responses for `mode: binaural`
    /// and the largest block the stage will process.
    pub fn try_new_with(
        config: &CrossfeedConfig,
        sample_rate: f64,
        channels: usize,
        max_block: usize,
        binaural: Option<&BinauralSet>,
    ) -> Result<Self, CrossfeedError> {
        if config.is_active() && channels != 2 {
            return Err(CrossfeedError::RequiresStereo { channels });
        }
        if !sample_rate.is_finite() || sample_rate <= 0.0 {
            return Err(CrossfeedError::InvalidSampleRate);
        }

        let (cutoff_hz, feed_db) = config.effective_params();
        if !cutoff_hz.is_finite()
            || !(CROSSFEED_CUTOFF_MIN_HZ..=CROSSFEED_CUTOFF_MAX_HZ).contains(&cutoff_hz)
        {
            return Err(CrossfeedError::InvalidParams(format!(
                "cutoff_hz must be between {CROSSFEED_CUTOFF_MIN_HZ} and {CROSSFEED_CUTOFF_MAX_HZ} Hz (got {cutoff_hz})"
            )));
        }
        if !feed_db.is_finite()
            || !(CROSSFEED_FEED_MIN_DB..=CROSSFEED_FEED_MAX_DB).contains(&feed_db)
        {
            return Err(CrossfeedError::InvalidParams(format!(
                "feed_db must be between {CROSSFEED_FEED_MIN_DB} and {CROSSFEED_FEED_MAX_DB} dB (got {feed_db})"
            )));
        }
        let width = config.width;
        if !width.is_finite() || !(STEREO_WIDTH_MIN..=STEREO_WIDTH_MAX).contains(&width) {
            return Err(CrossfeedError::InvalidParams(format!(
                "width must be between {STEREO_WIDTH_MIN} and {STEREO_WIDTH_MAX} (got {width})"
            )));
        }
        let corner = config.width_corner_hz;
        if !corner.is_finite()
            || !(STEREO_WIDTH_CORNER_MIN_HZ..=STEREO_WIDTH_CORNER_MAX_HZ).contains(&corner)
        {
            return Err(CrossfeedError::InvalidParams(format!(
                "width_corner_hz must be between {STEREO_WIDTH_CORNER_MIN_HZ} and {STEREO_WIDTH_CORNER_MAX_HZ} Hz (got {corner})"
            )));
        }

        let mono_bass_hz = config.mono_bass_hz;
        if !mono_bass_hz.is_finite()
            || !(MONO_BASS_MIN_HZ..=MONO_BASS_MAX_HZ).contains(&mono_bass_hz)
        {
            return Err(CrossfeedError::InvalidParams(format!(
                "mono_bass_hz must be between {MONO_BASS_MIN_HZ} and {MONO_BASS_MAX_HZ} Hz (got {mono_bass_hz})"
            )));
        }

        for (name, db) in config.binaural_trim_fields() {
            if !(BINAURAL_TRIM_MIN_DB..=BINAURAL_TRIM_MAX_DB).contains(&db) {
                return Err(CrossfeedError::InvalidParams(format!(
                    "{name} must be between {BINAURAL_TRIM_MIN_DB} and {BINAURAL_TRIM_MAX_DB} dB (got {db})"
                )));
            }
        }

        let side_hp = match config.width_shape {
            StereoWidthShape::Flat => None,
            StereoWidthShape::AboveBass => Some(high_pass(corner, sample_rate)),
        };
        let mono_bass = config
            .mono_bass
            .then(|| butterworth_high_pass(mono_bass_hz, sample_rate));
        let side = SideStep::new(width, side_hp, mono_bass);

        if config.mode == CrossfeedMode::Binaural {
            let Some(set) = binaural else {
                return Err(CrossfeedError::Binaural(BinauralError::Set(
                    "the binaural mode needs a loaded SOFA or WAV file".into(),
                )));
            };
            let bin = Binaural::try_new(set, sample_rate, max_block)
                .map_err(CrossfeedError::Binaural)?
                .with_side(side)
                .with_ear_gain([
                    db_to_lin(config.binaural_left_trim_db),
                    db_to_lin(config.binaural_right_trim_db),
                ]);
            let level_db = bin.level_db();
            let peak_bound = bin.peak_gain_bound();
            let inert = Kernel {
                direct: first_order(1.0, 0.0, 0.0),
                cross: first_order(0.0, 0.0, 0.0),
                crossfeed: false,
                scale: 1.0,
                side: SideStep::new(1.0, None, None),
                direct_l: OnePoleState::default(),
                direct_r: OnePoleState::default(),
                cross_l: OnePoleState::default(),
                cross_r: OnePoleState::default(),
            };
            return Ok(Self {
                active: config.is_active(),
                sample_rate,
                width,
                width_shape: config.width_shape,
                peak_bound,
                level_db,
                kernel: inert,
                binaural: Some(bin),
            });
        }

        let crossfeed = config.crossfeed_active();
        let (direct, cross) = match config.mode {
            CrossfeedMode::Linkwitz => complementary_design(cutoff_hz, feed_db, sample_rate),
            CrossfeedMode::None => (first_order(1.0, 0.0, 0.0), first_order(0.0, 0.0, 0.0)),
            _ => {
                let (d, c, _) = bs2b_design(cutoff_hz, feed_db, sample_rate);
                (d, c)
            }
        };
        let unscaled = Kernel {
            direct,
            cross,
            crossfeed,
            scale: 1.0,
            side,
            direct_l: OnePoleState::default(),
            direct_r: OnePoleState::default(),
            cross_l: OnePoleState::default(),
            cross_r: OnePoleState::default(),
        };
        // The crossfeed part only: the width is never compensated.
        let scale = if crossfeed {
            matched_gain(&direct, &cross, sample_rate, MATCHED_CORRELATION)
        } else {
            1.0
        };
        let kernel = Kernel {
            direct: scaled(&direct, scale),
            cross: scaled(&cross, scale),
            scale,
            ..unscaled
        };
        let peak_bound = if side.is_identity() {
            l1_norm(&kernel.direct) + l1_norm(&kernel.cross)
        } else {
            kernel.l1_bound()
        };
        Ok(Self {
            active: config.is_active(),
            sample_rate,
            width,
            width_shape: config.width_shape,
            peak_bound,
            level_db: if config.is_active() {
                lin_to_db(scale)
            } else {
                0.0
            },
            kernel,
            binaural: None,
        })
    }

    /// The filter model's kernel with fresh state (`None` for measured
    /// responses).
    pub(crate) fn kernel(&self) -> Option<Kernel> {
        if self.binaural.is_some() {
            return None;
        }
        let mut k = self.kernel;
        k.reset();
        Some(k)
    }

    /// Crossfeed direct-path coefficients (level scale included; without
    /// crossfeed, the scale alone). The width is not in them; the binaural
    /// mode has no IIR coefficients (its first-order identity is returned).
    pub fn direct_coeffs(&self) -> Coeffs {
        self.kernel.direct
    }

    /// Crossfeed cross-path coefficients (level scale included; zero
    /// without crossfeed). The width is not in them; the binaural mode has
    /// no IIR coefficients (zero is returned).
    pub fn cross_coeffs(&self) -> Coeffs {
        self.kernel.cross
    }

    /// Complex response from input `input` (`0` L, `1` R) to output `output`
    /// (`0` L, `1` R) at `f_hz`, with level, width and any ear trim.
    /// The filter models use the direct path on the diagonal and the
    /// crossfeed path elsewhere.
    pub fn path_response(&self, output: usize, input: usize, f_hz: f64) -> Complex64 {
        if let Some(b) = &self.binaural {
            return b.path_response(output, input, f_hz);
        }
        let (d, c) = self.kernel.paths(f_hz, self.sample_rate);
        if output == input { d } else { c }
    }

    /// Complex frequency response of the stage's direct path (own channel
    /// to own ear, width included) at `f_hz`; the left ear's for the
    /// binaural mode.
    pub fn direct_response(&self, f_hz: f64) -> Complex64 {
        self.path_response(0, 0, f_hz)
    }

    /// Complex frequency response of the stage's cross path (other channel
    /// to this ear, width included) at `f_hz`; the left ear's for the
    /// binaural mode.
    pub fn cross_response(&self, f_hz: f64) -> Complex64 {
        self.path_response(0, 1, f_hz)
    }

    /// Complex frequency response for a mono signal (`L == R`) at `f_hz`;
    /// the width does not change it. The left ear's for the binaural mode.
    pub fn mono_response(&self, f_hz: f64) -> Complex64 {
        self.path_response(0, 0, f_hz) + self.path_response(0, 1, f_hz)
    }

    /// True when the stage runs measured responses (`mode: binaural`).
    pub fn is_binaural(&self) -> bool {
        self.binaural.is_some()
    }

    /// True when the stage plays its measured responses (enabled).
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Side gain `k` the stage was built with.
    pub fn width(&self) -> f64 {
        self.width
    }

    /// Width shape the stage was built with.
    pub fn width_shape(&self) -> StereoWidthShape {
        self.width_shape
    }

    /// Constant gain (dB) the stage applies: the crossfeed's loudness match
    /// or the binaural level rule (0 without crossfeed). 0 when inactive.
    pub fn level_db(&self) -> f64 {
        if self.active { self.level_db } else { 0.0 }
    }

    /// Worst-case peak gain of the stage as built, width included
    /// (`‖h_D′‖₁ + ‖h_C′‖₁`; the largest output row for the binaural mode)
    /// for inputs with `|L|, |R| <= 1`.
    pub fn peak_gain_bound(&self) -> f64 {
        self.peak_bound
    }

    /// Mean power of the two outputs at `f_hz`, with level, width and any
    /// ear trim, for equal-power stereo input with correlation `rho`.
    /// Returns 1 when inactive. A/B level matching uses [`MATCHED_CORRELATION`].
    pub fn stereo_power_response(&self, f_hz: f64, rho: f64) -> f64 {
        if !self.active {
            return 1.0;
        }
        if let Some(b) = &self.binaural {
            return b.stereo_power(f_hz, rho);
        }
        let (d, c) = self.kernel.paths(f_hz, self.sample_rate);
        stereo_power(d, c, rho)
    }

    /// One output's power for equal-power stereo input at correlation `rho`.
    pub(crate) fn output_power_response(&self, ear: usize, f_hz: f64, rho: f64) -> f64 {
        match self.binaural.as_ref().filter(|_| self.active) {
            Some(b) => b.output_power(ear, f_hz, rho),
            None => self.stereo_power_response(f_hz, rho),
        }
    }

    /// [`Self::peak_gain_bound`] in dB: how far over the input's peak a
    /// worst-case signal can go.
    pub fn peak_gain_db(&self) -> f64 {
        lin_to_db(self.peak_gain_bound())
    }

    /// Gain change (dB) of the stage as built (width included) for a stereo
    /// pink-noise input with inter-channel correlation `rho`, A-weighted (0
    /// at [`MATCHED_CORRELATION`] and width 1).
    pub fn loudness_change_db(&self, rho: f64) -> f64 {
        let out = |f: f64| self.stereo_power_response(f, rho);
        -analytic_offset_db(&|_| 1.0, &out, self.sample_rate)
    }

    /// The four measured responses (`[LL, LR, RL, RR]`) at the stream rate,
    /// with the common level applied. Width and trim follow these taps.
    pub fn binaural_paths(&self) -> Option<&[Vec<f64>; 4]> {
        self.binaural.as_ref().map(Binaural::paths)
    }

    /// The measured filter matrix with output trim applied and width off,
    /// for the convolution guards' row gains.
    pub fn binaural_conv_irs(&self) -> Option<ConvIrs> {
        self.binaural.as_ref().map(Binaural::conv_irs)
    }

    /// Frames the stage rings after its delay once the input ends (0
    /// without measured responses).
    pub fn ir_tail_frames(&self) -> usize {
        self.binaural.as_ref().map_or(0, Binaural::ir_tail_frames)
    }

    /// Bytes this stage's state takes (a binaural convolver's; the filter
    /// model's is a handful of doubles).
    pub fn state_bytes(&self) -> usize {
        self.binaural.as_ref().map_or(0, Binaural::state_bytes)
    }
}

impl Stage for Crossfeed {
    fn process(&mut self, chans: &mut [&mut [f64]]) {
        if !self.active || chans.len() != 2 {
            return;
        }
        let (left_slice, right_slice) = chans.split_at_mut(1);
        let left = &mut left_slice[0];
        let right = &mut right_slice[0];
        let frames = left.len().min(right.len());
        // Non-finite input would poison the filter state forever (and the
        // convolver's history).
        for x in left[..frames].iter_mut().chain(&mut right[..frames]) {
            if !x.is_finite() {
                *x = 0.0;
            }
        }

        if let Some(b) = &mut self.binaural {
            b.process(left, right);
            return;
        }
        let k = &mut self.kernel;
        for i in 0..frames {
            let (yl, yr) = k.frame(left[i], right[i]);
            left[i] = yl;
            right[i] = yr;
        }
    }

    fn latency_frames(&self) -> usize {
        self.binaural.as_ref().map_or(0, Binaural::latency_frames)
    }

    fn reset(&mut self) {
        self.kernel.reset();
        if let Some(b) = &mut self.binaural {
            b.reset();
        }
    }
}

#[cfg(test)]
mod tests;

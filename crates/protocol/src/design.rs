//! Upsampling filter design types.
//!
//! A [`FilterDesign`] is a rate-independent value: a kernel design (windowed
//! sinc or Lanczos) or one of the fixed-filter runtimes (cascade, interpolator,
//! block FFT). Everything that depends on the source rate or ratio is expressed
//! as a rule inside the design and evaluated at build time.
//!
//! [`StoredDesign`] wraps a [`FilterDesign`] with an optional `based_on`
//! catalogue name recorded by "Edit as custom".

use crate::{BandSpec, FilterErrorBudget, FilterPhase, OutputConfig, filter_error_budget_db};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::ops::Deref;

/// Catalogue name of the built-in Recommended design.
pub const RECOMMENDED_PRESET: &str = "recommended";

/// Kaiser beta to stopband attenuation in dB (matches `dsp-core`'s
/// `kaiser_attenuation_db`).
fn beta_to_stopband_db(beta: f64) -> f64 {
    beta / 0.1102 + 8.7
}

/// Stopband attenuation in dB to Kaiser beta (inverse of
/// `beta_to_stopband_db`).
fn stopband_db_to_beta(db: f64) -> f64 {
    0.1102 * (db - 8.7)
}

/// A custom filter design on the wire: the [`FilterDesign`] plus an optional
/// `based_on` catalogue name recorded when copying a preset into Custom.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(
    feature = "ts",
    derive(ts_rs::TS),
    ts(export, rename = "FilterDesign", as = "WireFilterDesign")
)]
pub struct StoredDesign {
    pub based_on: Option<String>,
    pub design: FilterDesign,
}

impl StoredDesign {
    pub fn new(design: FilterDesign) -> Self {
        Self {
            based_on: None,
            design,
        }
    }

    pub fn based_on(name: impl Into<String>, design: FilterDesign) -> Self {
        Self {
            based_on: Some(name.into()),
            design,
        }
    }

    pub fn with_output(&self, output: &OutputConfig) -> Self {
        Self {
            based_on: self.based_on.clone(),
            design: self.design.with_output(output),
        }
    }
}

impl From<FilterDesign> for StoredDesign {
    fn from(design: FilterDesign) -> Self {
        Self::new(design)
    }
}

impl Deref for StoredDesign {
    type Target = FilterDesign;

    fn deref(&self) -> &Self::Target {
        &self.design
    }
}

/// An upsampling filter design, independent of the rate.
#[derive(Clone, Debug, PartialEq)]
pub enum FilterDesign {
    /// A kernel run by the polyphase engines (windowed sinc, Lanczos or an
    /// optimal design).
    Kernel(KernelDesign),
    /// x3 stages first, then x2 stages, from the input side.
    Cascade(CascadeStage),
    /// A short interpolator.
    Interpolator(InterpMethod),
    /// Spectral zero-padding of Tukey-windowed blocks.
    BlockFft(BlockFftDesign),
    /// Consecutive x2 stages, input side first, each with its own filter:
    /// one stage per doubling (x2 is one stage, x64 six).
    TunableCascade(TunableCascade),
}

impl FilterDesign {
    /// The runtime kind's name: `kernel`, `cascade`, `interpolator` or
    /// `block_fft`.
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Kernel(_) => "kernel",
            Self::Cascade(_) => "cascade",
            Self::Interpolator(_) => "interpolator",
            Self::BlockFft(_) => "block_fft",
            Self::TunableCascade(_) => "tunable_cascade",
        }
    }

    /// The phase character of the design: a kernel's phase; the
    /// minimum-phase and asymmetric cascades as minimum and intermediate;
    /// a tunable cascade its stages' common phase, intermediate when they
    /// mix; the other runtimes linear.
    pub fn filter_phase(&self) -> FilterPhase {
        match self {
            Self::Kernel(k) => match k.phase {
                Phase::Linear => FilterPhase::Linear,
                Phase::Minimum(_) => FilterPhase::Minimum,
                Phase::Intermediate { .. } => FilterPhase::Intermediate,
            },
            Self::Cascade(stage) => stage_phase(*stage),
            Self::TunableCascade(t) => {
                let mut phases = t.stages.iter().map(TunableStage::filter_phase);
                let first = phases.next().unwrap_or(FilterPhase::Linear);
                if phases.all(|p| p == first) {
                    first
                } else {
                    FilterPhase::Intermediate
                }
            }
            _ => FilterPhase::Linear,
        }
    }

    /// Whether the design uses an output-dependent automatic budget
    /// ([`FilterErrorBudget::MatchOutput`]).
    pub fn has_match_output(&self) -> bool {
        matches!(
            self,
            FilterDesign::Kernel(KernelDesign {
                shape: Shape::WindowedSinc {
                    length: Length::Auto(FilterErrorBudget::MatchOutput),
                    ..
                } | Shape::Optimal {
                    length: Length::Auto(FilterErrorBudget::MatchOutput),
                    ..
                },
                ..
            })
        )
    }

    /// The design with an output-dependent automatic budget
    /// ([`FilterErrorBudget::MatchOutput`]) resolved for `output`; an
    /// optimal design's to at most its method's depth
    /// ([`OptimalMethod::max_budget_db`]). A design without one is returned
    /// unchanged.
    pub fn with_output(&self, output: &OutputConfig) -> Self {
        let mut d = self.clone();
        let db = filter_error_budget_db(output);
        match &mut d {
            FilterDesign::Kernel(KernelDesign {
                shape:
                    Shape::WindowedSinc {
                        length: Length::Auto(budget @ FilterErrorBudget::MatchOutput),
                        ..
                    },
                ..
            }) => *budget = FilterErrorBudget::Db(db),
            FilterDesign::Kernel(KernelDesign {
                shape:
                    Shape::Optimal {
                        method,
                        length: Length::Auto(budget @ FilterErrorBudget::MatchOutput),
                        ..
                    },
                ..
            }) => *budget = FilterErrorBudget::Db(db.min(method.max_budget_db())),
            _ => {}
        }
        d
    }
}

/// A kernel design: windowed sinc or Lanczos, sharing the phase, rate rules
/// and arithmetic path.
#[derive(Clone, Debug, PartialEq)]
pub struct KernelDesign {
    pub shape: Shape,
    /// How a decimating ratio scales the length.
    pub decimation: Decimation,
    pub phase: Phase,
    /// Force the centre branch to exactly 1 and 0 (linear phase, cutoff
    /// 1.0; the `standard` path only, no preset uses it).
    pub preserve_samples: bool,
    pub rates: Rates,
    pub numerics: Numerics,
}

/// What a kernel is made of.
#[derive(Clone, Debug, PartialEq)]
pub enum Shape {
    /// `sinc(fc k / L) * w[n]`.
    WindowedSinc {
        window: Window,
        length: Length,
        cutoff: Cutoff,
    },
    /// `sinc(x) sinc(x / a)` over exactly `+-a` lobes: `2a + 1` taps per
    /// input sample, no separate cutoff.
    Lanczos { lobes: usize },
    /// A linear-phase low-pass designed directly for its band (no window):
    /// unit gain up to `passband_end`, zero from `stopband_start` (fractions
    /// of the lower Nyquist), equal weight on both errors. The length is
    /// `fixed`, `per_input` or `auto` (the shortest that keeps the budget
    /// over the band); an even length is designed one tap shorter (odd,
    /// symmetric about its centre tap).
    Optimal {
        method: OptimalMethod,
        length: Length,
        passband_end: f64,
        stopband_start: f64,
    },
}

/// How an [`Shape::Optimal`] kernel is designed.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum OptimalMethod {
    /// Parks-McClellan: the smallest largest error in either band (the
    /// errors ripple at one level). Short kernels only.
    #[default]
    Equiripple,
    /// The smallest summed squared error over both bands: its largest error
    /// sits at the band edges and falls away from them. Longer kernels.
    LeastSquares,
}

/// The deepest automatic budget of an equiripple design, dB (f64 levels its
/// ripple to about 1e-10 on short kernels).
pub const EQUIRIPPLE_MAX_DB: f64 = 150.0;

/// The deepest automatic budget of a least-squares design, dB (its solve
/// floors at 137 to 153 dB).
pub const LEAST_SQUARES_MAX_DB: f64 = 135.0;

impl OptimalMethod {
    /// The deepest automatic budget of the method, dB: a `match_output`
    /// budget resolves to at most this.
    pub fn max_budget_db(self) -> f64 {
        match self {
            OptimalMethod::Equiripple => EQUIRIPPLE_MAX_DB,
            OptimalMethod::LeastSquares => LEAST_SQUARES_MAX_DB,
        }
    }
}

/// A window with its sampling convention.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export, as = "WireWindow"))]
pub enum Window {
    /// `beta: None` derives it from the band attenuation (Kaiser's
    /// formula; the `standard` path's band and automatic lengths).
    Kaiser {
        beta: Option<f64>,
        sampling: Sampling,
    },
    /// `alpha`: sigma as a fraction of the integer half length.
    Gaussian {
        alpha: f64,
        sampling: Sampling,
    },
    /// A Gaussian cut where it has fallen to `-(A + 10)` dB, with `A =
    /// kaiser_attenuation_db(beta)`: the `standard` path's Gaussian. Serializes
    /// on the wire as `stopband_db`; `None` derives it from the band
    /// attenuation.
    GaussianStopband {
        beta: Option<f64>,
        sampling: Sampling,
    },
    Flattop {
        set: FlattopSet,
        sampling: Sampling,
    },
    /// Dolph-Chebyshev, sidelobes at `20 log10(sidelobe_ratio)` dB.
    Chebyshev {
        sidelobe_ratio: f64,
        sampling: Sampling,
    },
    /// 4-term Nuttall.
    Nuttall {
        sampling: Sampling,
    },
    Hann {
        sampling: Sampling,
    },
    /// Flat over `1 - taper` of the length, cosine tapers at the ends.
    Tukey {
        taper: f64,
        sampling: Sampling,
    },
    /// Discrete prolate spheroidal (Slepian): the most energy within
    /// `nw / N` cycles per sample of any N-tap window (Kaiser approximates
    /// it with `beta = pi nw`). `nw: None` derives it from the band
    /// attenuation, as a Kaiser beta.
    Dpss {
        nw: Option<f64>,
        sampling: Sampling,
    },
}

/// How a window is sampled over the N taps of the kernel (n = 0 .. N-1).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum Sampling {
    /// Divides by N.
    Periodic,
    /// Divides by N - 1, centred on `(N - 1) / 2`.
    #[default]
    Symmetric,
    /// Gaussian centred on `floor((N - 1) / 2)`.
    IntegerCentre,
}

/// The published flat-top coefficient sets (Heinzel, Rüdiger and Schilling).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum FlattopSet {
    Hft196d,
    Hft223d,
    Hft248d,
}

/// A value that may depend on the source rate: `[upper_bound_exclusive,
/// value]` steps, the last one unbounded.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export, as = "WireStepped<T>"))]
pub enum Stepped<T> {
    Fixed(T),
    BySourceRate(Vec<(Option<u32>, T)>),
}

impl<T: Copy> Stepped<T> {
    /// The value at `source_rate`: the first step whose bound is above it
    /// (or unbounded). `None` when no step applies.
    pub fn at(&self, source_rate: u32) -> Option<T> {
        match self {
            Self::Fixed(v) => Some(*v),
            Self::BySourceRate(steps) => steps
                .iter()
                .find(|(bound, _)| bound.is_none_or(|b| source_rate < b))
                .map(|&(_, v)| v),
        }
    }
}

/// Kernel length rule of a windowed sinc.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export, as = "WireLength"))]
pub enum Length {
    /// Frames at the output rate: `taps * M` taps on the grid (`taps` at
    /// an integer ratio).
    Fixed(usize),
    /// Taps per input sample: `T * L` taps on the grid.
    PerInput(Stepped<usize>),
    /// A span at the output rate: `T = N / L - 1`.
    OutputSpan(Span),
    /// The shortest length whose window-formula transition fits between
    /// the band edges ([`Cutoff::Band`]).
    Band,
    /// The shortest measured length meeting the budget on the band edges
    /// ([`Cutoff::Band`]).
    Auto(FilterErrorBudget),
}

/// The output span of [`Length::OutputSpan`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export, as = "WireSpan"))]
pub enum Span {
    /// The power-of-two ladder above the output rate (about 1.5 s).
    Ladder,
    /// A fixed number of output-rate taps.
    Taps(usize),
}

/// The cutoff of a windowed sinc, as fractions of the lower Nyquist.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export, as = "WireCutoff"))]
pub enum Cutoff {
    /// The -6 dB point.
    Fraction(Stepped<f64>),
    /// The cutoff that puts the window's stopband edge at the source Nyquist.
    NyquistStop,
    /// Passband end, stopband start and attenuation: the cutoff midway,
    /// the length from [`Length::Band`] or [`Length::Auto`].
    Band(BandSpec),
}

/// How a decimating ratio sets the length.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(tag = "length", rename_all = "snake_case")]
pub enum Decimation {
    /// `T' = ceil(base * M / L)`, made odd by `odd`, with `base =
    /// base_taps` or the design's own T.
    Scale {
        #[serde(default)]
        odd: OddRule,
        #[serde(default)]
        base_taps: Option<usize>,
    },
    /// T unscaled (the `standard` path: its lengths count frames).
    #[default]
    Keep,
}

/// How an even decimated length is made odd.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum OddRule {
    #[default]
    Down,
    Up,
}

/// The phase of a kernel.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export, as = "WirePhase"))]
pub enum Phase {
    #[default]
    Linear,
    Minimum(PhaseMethod),
    /// `mix` counts toward linear phase: 0 is minimum, 1 linear.
    Intermediate {
        mix: f64,
        method: PhaseMethod,
    },
}

/// How a minimum or intermediate phase is made.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum PhaseMethod {
    /// The real-cepstrum transform of the phase presets.
    Cepstral,
    /// Checked zero reflection, the `standard` path's.
    #[default]
    Reflect,
}

/// Which ratios a design accepts, and the window it switches to at some.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct Rates {
    pub accept: Accept,
    #[serde(default)]
    pub fallback_window: Option<Fallback>,
}

/// The ratio classes.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum Accept {
    /// Integer upsampling only.
    Integer,
    /// Any output rate at or above the source rate.
    Upsampling,
    /// Any ratio, decimation included.
    #[default]
    Any,
}

/// A window that replaces the design's own when `when` holds.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct Fallback {
    pub when: FallbackWhen,
    pub window: Window,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum FallbackWhen {
    /// Neither rate is an integer multiple of the other.
    NotMultiple,
    /// The output rate is below the source rate.
    Decimating,
}

/// The arithmetic a kernel is built with.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct Numerics {
    #[serde(default)]
    pub path: ArithmeticPath,
    #[serde(default)]
    pub grid_cutoff: GridCutoff,
}

impl Default for Numerics {
    fn default() -> Self {
        Self {
            path: ArithmeticPath::Standard,
            grid_cutoff: GridCutoff::DesignRatio,
        }
    }
}

/// One of the existing kernel builders, each kept with its exact arithmetic.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum ArithmeticPath {
    /// f64 windowed sinc, pairwise branch sum, normalised before the phase
    /// transform.
    Fir,
    /// As [`Self::Fir`], normalised after the phase transform.
    FirAfter,
    /// Fixed-order f64 sinc `k ((fc pi)(1 / L))`, extended-precision
    /// window, sequential branch sum, normalised after the transform.
    ExactPiInverseAfter,
    /// Fixed-order f64 sinc `(k (fc / L)) pi`, extended-precision window,
    /// sequential branch sum, normalised before the transform.
    ExactOverRatioBefore,
    /// As [`Self::ExactPiInverseAfter`], with the pairwise branch sum.
    ExactPiInversePairwise,
    /// Gaussian window and sinc in double-double, rounded once, pairwise
    /// branch sum after the transform.
    DoubleDouble,
    /// The Custom builder: symmetric windows, the exact centre, a sequential
    /// `R / sum` scale before and after the reflected phase.
    #[default]
    Standard,
}

/// How the cutoff is placed on a rational grid.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum GridCutoff {
    /// When decimating, the cutoff times `out / in` (rounded to f64); the
    /// sinc divisor is the branch count L.
    Scaled,
    /// The cutoff unchanged on `R = max(L, M)`: the kernel is designed as
    /// at the integer ratio R, then every tap scaled by `L / R`.
    #[default]
    DesignRatio,
}

/// The cascade stage filters.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum CascadeStage {
    Fir,
    FirMinimum,
    FirAsymmetric,
    FrequencySampled,
    Elliptic,
    InverseChebyshev,
}

/// The phase character of a fixed cascade stage filter.
fn stage_phase(stage: CascadeStage) -> FilterPhase {
    match stage {
        CascadeStage::FirAsymmetric => FilterPhase::Intermediate,
        CascadeStage::FirMinimum | CascadeStage::Elliptic | CascadeStage::InverseChebyshev => {
            FilterPhase::Minimum
        }
        CascadeStage::Fir | CascadeStage::FrequencySampled => FilterPhase::Linear,
    }
}

/// Most stages of a [`TunableCascade`]: x64 is six x2 stages.
pub const TUNABLE_MAX_STAGES: usize = 6;

/// A cascade of x2 stages, input side first. Every stage zero-stuffs by 2,
/// filters at its output rate and multiplies by 2, so the list fixes the
/// ratio: `2^stages.len()`, x2 to x64. A list whose every row is the same
/// fixed recipe is that recipe's cascade preset at the ratio, bit for bit.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(deny_unknown_fields)]
pub struct TunableCascade {
    pub stages: Vec<TunableStage>,
}

impl TunableCascade {
    /// The rows a cascade preset expands to at the integer `ratio`: one
    /// fixed row per x2 stage. `None` unless `ratio` is a power of two
    /// from 2 to 64.
    pub fn expand(stage: CascadeStage, ratio: u32) -> Option<Self> {
        let n = tunable_stage_count(ratio)?;
        Some(Self {
            stages: vec![TunableStage::Fixed { stage }; n],
        })
    }

    /// The cascade preset this list is when every row is the same fixed
    /// recipe (that preset's own runtime builds it).
    pub fn legacy(&self) -> Option<CascadeStage> {
        let TunableStage::Fixed { stage } = *self.stages.first()? else {
            return None;
        };
        self.stages
            .iter()
            .all(|s| *s == TunableStage::Fixed { stage })
            .then_some(stage)
    }

    /// The integer ratio the list runs at, `2^stages`, when it has 1 to
    /// [`TUNABLE_MAX_STAGES`] rows.
    pub fn ratio(&self) -> Option<u32> {
        (1..=TUNABLE_MAX_STAGES)
            .contains(&self.stages.len())
            .then(|| 1 << self.stages.len())
    }
}

/// Stages of a tunable cascade at the integer `ratio`: `log2(ratio)` for a
/// power of two from 2 to 64, else `None`.
pub fn tunable_stage_count(ratio: u32) -> Option<usize> {
    let n = ratio.trailing_zeros() as usize;
    (ratio.is_power_of_two() && (1..=TUNABLE_MAX_STAGES).contains(&n)).then_some(n)
}

/// The filter of one x2 stage of a [`TunableCascade`]. Edges are fractions
/// of the stage's own input Nyquist; the stopband runs from there to the
/// stage's output Nyquist.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum TunableStage {
    /// The x2 stage filter of a cascade preset, unchanged.
    Fixed { stage: CascadeStage },
    /// A Kaiser windowed sinc, its length from the band (at most 1,023
    /// taps).
    Kaiser {
        phase: TunablePhase,
        /// 0.5 to 0.98 of the stage's input Nyquist.
        passband_end: f64,
        /// When set, the passband end in Hz (1,000 to 750,000); the
        /// fraction stays the fallback at a rate where it does not fit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        passband_end_hz: Option<f64>,
        /// Image attenuation, 60 to 140 dB.
        stop_db: f64,
    },
    /// An elliptic low-pass in second-order sections (minimum phase).
    Elliptic {
        /// 2 to 32.
        order: u32,
        passband_end: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        passband_end_hz: Option<f64>,
        /// Peak-to-peak passband ripple, 0.001 to 0.1 dB.
        ripple_db: f64,
        stop_db: f64,
    },
    /// An inverse Chebyshev low-pass in second-order sections (minimum
    /// phase, monotone passband).
    InverseChebyshev {
        order: u32,
        passband_end: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts", ts(optional))]
        passband_end_hz: Option<f64>,
        /// Loss at the passband end, 0.001 to 0.1 dB.
        ripple_db: f64,
        stop_db: f64,
    },
}

impl TunableStage {
    /// The phase character of the stage.
    pub fn filter_phase(&self) -> FilterPhase {
        match *self {
            Self::Fixed { stage } => stage_phase(stage),
            Self::Kaiser {
                phase: TunablePhase::Linear,
                ..
            } => FilterPhase::Linear,
            _ => FilterPhase::Minimum,
        }
    }
}

/// The phase of a tunable Kaiser stage.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum TunablePhase {
    Linear,
    /// Checked zero reflection of the linear-phase design.
    Minimum,
}

/// The short interpolators.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum InterpMethod {
    Nos,
    Cosine,
    CatmullRom,
    TableSinc,
}

/// A block FFT runtime.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct BlockFftDesign {
    pub block: BlockSize,
    pub overlap: Overlap,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum BlockSize {
    /// B input frames.
    Input(usize),
    /// P output frames (`B = P / ratio`).
    Output(usize),
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum Overlap {
    /// Hop B/2.
    Half,
    /// Hop B/4, overlapping blocks averaged.
    QuarterAverage,
}

/// A design field that is out of bounds or that refuses the design: the
/// path from the design (`design.window.beta`, `design.length`, `target`)
/// and the message.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct FieldError {
    pub path: String,
    pub message: String,
}

impl std::fmt::Display for FieldError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path, self.message)
    }
}

impl std::error::Error for FieldError {}

/// What a design costs at one source rate and ratio, before (or, in
/// `upsampler_response`, after) its kernel is designed.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct DesignPlan {
    /// FFT primary and final bridge when playback uses both stages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub bridge: Option<FractionalBridge>,
    /// L: polyphase branches (the grid runs at the source rate times L).
    pub grid_up: u32,
    /// M: the grid is decimated by M to the output rate (1 at an integer
    /// ratio).
    pub grid_down: u32,
    /// Kernel taps on the grid (0 for cascade, interpolator and block FFT).
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub grid_taps: usize,
    /// `grid_taps` is exact; false when it is an upper bound (a reflected
    /// intermediate phase) or the estimate of an automatic length before its
    /// search.
    pub grid_taps_exact: bool,
    /// Peak memory while the design is built (an upper bound), bytes.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub workspace_bytes: u64,
    /// Memory the running filter keeps, both channels (an estimate), bytes.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub resident_bytes: u64,
    /// Fraction of one core one pipeline (both channels) takes on this
    /// machine, as the admission check prices it; absent when it cannot be
    /// priced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub cpu_load: Option<f64>,
    /// Bounded-input peak: the largest output a full-scale input can produce
    /// (the largest polyphase branch's L1 norm), dB. Only once the kernel is
    /// designed (`upsampler_response`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub bounded_peak_db: Option<f64>,
    /// A tunable cascade's design at this source rate, as the engine's
    /// gates measured it. Absent for other designs, a list of identical
    /// fixed rows (its preset) and a list that does not build here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub tunable: Option<TunableReport>,
}

/// [`DesignPlan::tunable`]: what the gates measured of a tunable cascade
/// from one source rate. Stages count from 0, the input side.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct TunableReport {
    /// The weakest depth an adjustable row asks for, dB, and that row.
    /// Absent when every row is fixed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub requested_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub requested_stage: Option<u32>,
    /// The achieved depth: the smallest image attenuation from the source
    /// Nyquist to the output Nyquist, dB (positive), and where, Hz.
    pub image_db: f64,
    pub image_hz: f64,
    /// The limiting stage: the one whose stopband covers that image.
    pub image_stage: u32,
    /// The lowest passband end of the rows, Hz, the largest deviation of
    /// the whole cascade from 0 dB through it, dB, and the stage that
    /// contributes most to it.
    pub pass_hz: f64,
    pub pass_dev_db: f64,
    pub pass_stage: u32,
    /// Bounded-input peak of the whole cascade: the largest output a
    /// full-scale input can produce (the clocked impulse's largest branch
    /// L1 norm, its residual past quiet included), dB. The limiter handles
    /// overs.
    pub bounded_peak_db: f64,
    /// The delay the runtime reports and the impulse span with the FIR
    /// stages' buffering, output frames.
    pub delay_frames: u32,
    pub span_frames: u32,
    /// For a list with fixed rows whose images are shallower than 60 dB:
    /// the engine's warning, naming the stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub image_warning: Option<String>,
    /// Each pinned passband end that does not fit its stage here.
    #[serde(default)]
    pub notes: Vec<String>,
    /// Every stage alone, input side first.
    pub stages: Vec<TunableStageReport>,
}

/// One entry of [`TunableReport::stages`]: a stage's own design.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct TunableStageReport {
    /// Its input rate, Hz (it runs at twice that).
    pub input_rate: u32,
    /// Its order (taps minus one for a FIR).
    pub order: u32,
    /// FIR taps; absent for sections and fixed recursive tables.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub taps: Option<u32>,
    /// Its passband end as designed, fraction of its input Nyquist (a pin
    /// resolved), and its largest deviation from 0 dB through it, dB.
    pub passband_end: f64,
    pub pass_dev_db: f64,
    /// Where its stopband starts, fraction of its input Nyquist, and its
    /// smallest attenuation from there to its output Nyquist, dB.
    pub stop_edge: f64,
    pub stop_db: f64,
    /// Its own bounded-input peak, dB.
    pub bounded_peak_db: f64,
}

/// The short stage from the primary grid to the negotiated output.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct FractionalBridge {
    pub intermediate_rate: u32,
    pub ratio: crate::RateRatio,
    pub taps: u32,
    pub delay_intermediate_frames: u32,
}

/// Default `rates.accept` for a kernel design when omitted on the wire:
/// `integer` for `output_span`, `upsampling` for stepped values, `lanczos` and
/// `preserve_samples`, `any` otherwise.
fn default_accept(shape: &Shape, preserve_samples: bool) -> Accept {
    match shape {
        Shape::Lanczos { .. } => Accept::Upsampling,
        Shape::Optimal { length, .. } => {
            if matches!(length, Length::PerInput(Stepped::BySourceRate(_))) {
                Accept::Upsampling
            } else {
                Accept::Any
            }
        }
        Shape::WindowedSinc { length, cutoff, .. } => {
            if matches!(length, Length::OutputSpan(_)) {
                Accept::Integer
            } else if preserve_samples
                || matches!(length, Length::PerInput(Stepped::BySourceRate(_)))
                || matches!(cutoff, Cutoff::Fraction(Stepped::BySourceRate(_)))
            {
                Accept::Upsampling
            } else {
                Accept::Any
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(untagged)]
enum WireStepped<T> {
    Fixed(T),
    BySourceRate {
        by_source_rate: Vec<(Option<u32>, T)>,
    },
}

impl<T: Serialize> Serialize for Stepped<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Fixed(v) => v.serialize(serializer),
            Self::BySourceRate(steps) => {
                #[derive(Serialize)]
                struct Obj<'a, T> {
                    by_source_rate: &'a [(Option<u32>, T)],
                }
                Obj {
                    by_source_rate: steps,
                }
                .serialize(serializer)
            }
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Stepped<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match WireStepped::<T>::deserialize(deserializer)? {
            WireStepped::Fixed(v) => Ok(Self::Fixed(v)),
            WireStepped::BySourceRate { by_source_rate } => Ok(Self::BySourceRate(by_source_rate)),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(untagged)]
enum WireSpan {
    Ladder(LadderTag),
    Taps(usize),
}

#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
enum LadderTag {
    Ladder,
}

impl Serialize for Span {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match *self {
            Self::Ladder => "ladder".serialize(serializer),
            Self::Taps(n) => n.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Span {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match WireSpan::deserialize(deserializer)? {
            WireSpan::Ladder(LadderTag::Ladder) => Ok(Self::Ladder),
            WireSpan::Taps(n) => Ok(Self::Taps(n)),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "rule", rename_all = "snake_case")]
enum WireLength {
    Fixed { taps: usize },
    PerInput { taps: Stepped<usize> },
    OutputSpan { taps: Span },
    Band,
    Auto { budget: FilterErrorBudget },
}

impl Serialize for Length {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let w = match self {
            Self::Fixed(taps) => WireLength::Fixed { taps: *taps },
            Self::PerInput(taps) => WireLength::PerInput { taps: taps.clone() },
            Self::OutputSpan(taps) => WireLength::OutputSpan { taps: *taps },
            Self::Band => WireLength::Band,
            Self::Auto(budget) => WireLength::Auto { budget: *budget },
        };
        w.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Length {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match WireLength::deserialize(deserializer)? {
            WireLength::Fixed { taps } => Self::Fixed(taps),
            WireLength::PerInput { taps } => Self::PerInput(taps),
            WireLength::OutputSpan { taps } => Self::OutputSpan(taps),
            WireLength::Band => Self::Band,
            WireLength::Auto { budget } => Self::Auto(budget),
        })
    }
}

#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "mode", rename_all = "snake_case")]
enum WireCutoff {
    Fraction { value: Stepped<f64> },
    NyquistStop,
    Band(BandSpec),
}

impl Serialize for Cutoff {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let w = match self {
            Self::Fraction(value) => WireCutoff::Fraction {
                value: value.clone(),
            },
            Self::NyquistStop => WireCutoff::NyquistStop,
            Self::Band(b) => WireCutoff::Band(*b),
        };
        w.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Cutoff {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match WireCutoff::deserialize(deserializer)? {
            WireCutoff::Fraction { value } => Self::Fraction(value),
            WireCutoff::NyquistStop => Self::NyquistStop,
            WireCutoff::Band(b) => Self::Band(b),
        })
    }
}

#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
enum WirePhase {
    Linear,
    Minimum {
        #[serde(default)]
        method: PhaseMethod,
    },
    Intermediate {
        mix: f64,
        #[serde(default)]
        method: PhaseMethod,
    },
}

impl Serialize for Phase {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let w = match *self {
            Self::Linear => WirePhase::Linear,
            Self::Minimum(method) => WirePhase::Minimum { method },
            Self::Intermediate { mix, method } => WirePhase::Intermediate { mix, method },
        };
        w.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Phase {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match WirePhase::deserialize(deserializer)? {
            WirePhase::Linear => Self::Linear,
            WirePhase::Minimum { method } => Self::Minimum(method),
            WirePhase::Intermediate { mix, method } => Self::Intermediate { mix, method },
        })
    }
}

/// Wire shape of [`Window`] (used for serialization and TypeScript generation).
#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireWindow {
    Kaiser {
        beta: Option<f64>,
        sampling: Sampling,
    },
    #[serde(rename = "gaussian")]
    GaussianAlpha {
        alpha: f64,
        sampling: Sampling,
    },
    #[serde(rename = "gaussian")]
    GaussianStopband {
        stopband_db: Option<f64>,
        sampling: Sampling,
    },
    Flattop {
        set: FlattopSet,
        sampling: Sampling,
    },
    Chebyshev {
        sidelobe_ratio: f64,
        sampling: Sampling,
    },
    Nuttall {
        sampling: Sampling,
    },
    Hann {
        sampling: Sampling,
    },
    Tukey {
        taper: f64,
        sampling: Sampling,
    },
    Dpss {
        nw: Option<f64>,
        sampling: Sampling,
    },
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum RawWindow {
    Kaiser {
        #[serde(default)]
        beta: Option<f64>,
        #[serde(default)]
        sampling: Sampling,
    },
    Gaussian {
        #[serde(default)]
        alpha: Option<f64>,
        #[serde(default)]
        stopband_db: Option<f64>,
        #[serde(default)]
        sampling: Sampling,
    },
    Flattop {
        set: FlattopSet,
        #[serde(default)]
        sampling: Sampling,
    },
    Chebyshev {
        sidelobe_ratio: f64,
        #[serde(default)]
        sampling: Sampling,
    },
    Nuttall {
        #[serde(default)]
        sampling: Sampling,
    },
    Hann {
        #[serde(default)]
        sampling: Sampling,
    },
    Tukey {
        taper: f64,
        #[serde(default)]
        sampling: Sampling,
    },
    Dpss {
        #[serde(default)]
        nw: Option<f64>,
        #[serde(default)]
        sampling: Sampling,
    },
}

impl Serialize for Window {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let out = match *self {
            Self::Kaiser { beta, sampling } => WireWindow::Kaiser { beta, sampling },
            Self::Gaussian { alpha, sampling } => WireWindow::GaussianAlpha { alpha, sampling },
            Self::GaussianStopband { beta, sampling } => WireWindow::GaussianStopband {
                stopband_db: beta.map(beta_to_stopband_db),
                sampling,
            },
            Self::Flattop { set, sampling } => WireWindow::Flattop { set, sampling },
            Self::Chebyshev {
                sidelobe_ratio,
                sampling,
            } => WireWindow::Chebyshev {
                sidelobe_ratio,
                sampling,
            },
            Self::Nuttall { sampling } => WireWindow::Nuttall { sampling },
            Self::Hann { sampling } => WireWindow::Hann { sampling },
            Self::Tukey { taper, sampling } => WireWindow::Tukey { taper, sampling },
            Self::Dpss { nw, sampling } => WireWindow::Dpss { nw, sampling },
        };
        out.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Window {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match RawWindow::deserialize(deserializer)? {
            RawWindow::Kaiser { beta, sampling } => Ok(Self::Kaiser { beta, sampling }),
            RawWindow::Gaussian {
                alpha,
                stopband_db,
                sampling,
            } => match (alpha, stopband_db) {
                (Some(_), Some(_)) => Err(de::Error::custom(
                    "gaussian window cannot set both alpha and stopband_db",
                )),
                (Some(alpha), None) => Ok(Self::Gaussian { alpha, sampling }),
                (None, stopband_db) => Ok(Self::GaussianStopband {
                    beta: stopband_db.map(stopband_db_to_beta),
                    sampling,
                }),
            },
            RawWindow::Flattop { set, sampling } => Ok(Self::Flattop { set, sampling }),
            RawWindow::Chebyshev {
                sidelobe_ratio,
                sampling,
            } => Ok(Self::Chebyshev {
                sidelobe_ratio,
                sampling,
            }),
            RawWindow::Nuttall { sampling } => Ok(Self::Nuttall { sampling }),
            RawWindow::Hann { sampling } => Ok(Self::Hann { sampling }),
            RawWindow::Tukey { taper, sampling } => Ok(Self::Tukey { taper, sampling }),
            RawWindow::Dpss { nw, sampling } => Ok(Self::Dpss { nw, sampling }),
        }
    }
}

/// The optimal designs' default numerics: the `fir` path (they are not on
/// the `standard` path), the `scaled` grid cutoff.
fn fir_numerics() -> Numerics {
    Numerics {
        path: ArithmeticPath::Fir,
        grid_cutoff: GridCutoff::Scaled,
    }
}

#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WireDesignKind {
    WindowedSinc {
        window: Window,
        length: Length,
        #[serde(default)]
        decimation: Decimation,
        cutoff: Cutoff,
        #[serde(default)]
        phase: Phase,
        #[serde(default)]
        preserve_samples: bool,
        #[serde(default)]
        rates: Option<Rates>,
        #[serde(default)]
        numerics: Numerics,
    },
    Lanczos {
        lobes: usize,
        #[serde(default)]
        decimation: Decimation,
        #[serde(default)]
        phase: Phase,
        #[serde(default)]
        preserve_samples: bool,
        #[serde(default)]
        rates: Option<Rates>,
        #[serde(default)]
        numerics: Numerics,
    },
    Optimal {
        method: OptimalMethod,
        length: Length,
        passband_end: f64,
        stopband_start: f64,
        #[serde(default)]
        decimation: Decimation,
        #[serde(default)]
        phase: Phase,
        /// Always false (an optimal low-pass is not a Nyquist filter); on
        /// the wire so the design kinds share their fields.
        #[serde(default)]
        preserve_samples: bool,
        #[serde(default)]
        rates: Option<Rates>,
        #[serde(default = "fir_numerics")]
        numerics: Numerics,
    },
    Cascade {
        stage: CascadeStage,
    },
    Interpolator {
        method: InterpMethod,
    },
    BlockFft {
        block: BlockSize,
        overlap: Overlap,
    },
    TunableCascade(TunableCascade),
}

#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
struct WireFilterDesign {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    based_on: Option<String>,
    #[serde(flatten)]
    kind: WireDesignKind,
}

impl From<&FilterDesign> for WireDesignKind {
    fn from(d: &FilterDesign) -> Self {
        match d {
            FilterDesign::Kernel(k) => match &k.shape {
                Shape::WindowedSinc {
                    window,
                    length,
                    cutoff,
                } => Self::WindowedSinc {
                    window: *window,
                    length: length.clone(),
                    decimation: k.decimation,
                    cutoff: cutoff.clone(),
                    phase: k.phase,
                    preserve_samples: k.preserve_samples,
                    rates: Some(k.rates),
                    numerics: k.numerics,
                },
                Shape::Optimal {
                    method,
                    length,
                    passband_end,
                    stopband_start,
                } => Self::Optimal {
                    method: *method,
                    length: length.clone(),
                    passband_end: *passband_end,
                    stopband_start: *stopband_start,
                    decimation: k.decimation,
                    phase: k.phase,
                    preserve_samples: k.preserve_samples,
                    rates: Some(k.rates),
                    numerics: k.numerics,
                },
                Shape::Lanczos { lobes } => Self::Lanczos {
                    lobes: *lobes,
                    decimation: k.decimation,
                    phase: k.phase,
                    preserve_samples: k.preserve_samples,
                    rates: Some(k.rates),
                    numerics: k.numerics,
                },
            },
            FilterDesign::Cascade(stage) => Self::Cascade { stage: *stage },
            FilterDesign::Interpolator(method) => Self::Interpolator { method: *method },
            FilterDesign::BlockFft(b) => Self::BlockFft {
                block: b.block,
                overlap: b.overlap,
            },
            FilterDesign::TunableCascade(t) => Self::TunableCascade(t.clone()),
        }
    }
}

impl From<WireDesignKind> for FilterDesign {
    fn from(w: WireDesignKind) -> Self {
        match w {
            WireDesignKind::WindowedSinc {
                window,
                length,
                decimation,
                cutoff,
                phase,
                preserve_samples,
                rates,
                numerics,
            } => {
                let shape = Shape::WindowedSinc {
                    window,
                    length,
                    cutoff,
                };
                let rates = rates.unwrap_or_else(|| Rates {
                    accept: default_accept(&shape, preserve_samples),
                    fallback_window: None,
                });
                FilterDesign::Kernel(KernelDesign {
                    shape,
                    decimation,
                    phase,
                    preserve_samples,
                    rates,
                    numerics,
                })
            }
            WireDesignKind::Lanczos {
                lobes,
                decimation,
                phase,
                preserve_samples,
                rates,
                numerics,
            } => {
                let shape = Shape::Lanczos { lobes };
                let rates = rates.unwrap_or_else(|| Rates {
                    accept: default_accept(&shape, preserve_samples),
                    fallback_window: None,
                });
                FilterDesign::Kernel(KernelDesign {
                    shape,
                    decimation,
                    phase,
                    preserve_samples,
                    rates,
                    numerics,
                })
            }
            WireDesignKind::Optimal {
                method,
                length,
                passband_end,
                stopband_start,
                decimation,
                phase,
                preserve_samples,
                rates,
                numerics,
            } => {
                let shape = Shape::Optimal {
                    method,
                    length,
                    passband_end,
                    stopband_start,
                };
                let rates = rates.unwrap_or_else(|| Rates {
                    accept: default_accept(&shape, false),
                    fallback_window: None,
                });
                FilterDesign::Kernel(KernelDesign {
                    shape,
                    decimation,
                    phase,
                    preserve_samples,
                    rates,
                    numerics,
                })
            }
            WireDesignKind::Cascade { stage } => FilterDesign::Cascade(stage),
            WireDesignKind::Interpolator { method } => FilterDesign::Interpolator(method),
            WireDesignKind::BlockFft { block, overlap } => {
                FilterDesign::BlockFft(BlockFftDesign { block, overlap })
            }
            WireDesignKind::TunableCascade(t) => FilterDesign::TunableCascade(t),
        }
    }
}

impl Serialize for FilterDesign {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        WireDesignKind::from(self).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for FilterDesign {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(WireDesignKind::deserialize(deserializer)?.into())
    }
}

impl Serialize for StoredDesign {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        WireFilterDesign {
            based_on: self.based_on.clone(),
            kind: WireDesignKind::from(&self.design),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for StoredDesign {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let w = WireFilterDesign::deserialize(deserializer)?;
        Ok(Self {
            based_on: w.based_on,
            design: w.kind.into(),
        })
    }
}

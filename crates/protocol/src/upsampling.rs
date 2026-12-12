//! Upsampling filter designs, targets and rate ratios.

use super::*;

// ---------------------------------------------------------------- Upsampling

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum FilterPhase {
    #[default]
    Linear,
    /// Same magnitude as the linear-phase design, zeros reflected inside the
    /// unit circle. Needs Kaiser beta 2..=20.
    Minimum,
    /// Between the two: same magnitude, phase blended by
    /// [`design::Phase::Intermediate`]'s `mix` (0 = minimum, 1 = linear), so
    /// the pre-ringing is shorter than linear phase and the delay smaller.
    /// Needs Kaiser beta 2..=20 like minimum phase.
    Intermediate,
}

/// Window of the upsampler's windowed-sinc kernel.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum WindowKind {
    /// Kaiser: the narrowest transition for a given length and stopband.
    #[default]
    Kaiser,
    /// Gaussian: an erf-shaped transition about twice as wide as Kaiser's
    /// at the same length and stopband, with no sidelobes of its own, and an
    /// impulse response whose ringing dies away like a Gaussian (much
    /// faster than Kaiser's). Its stopband is the attenuation `kaiser_beta`
    /// stands for (`A = beta / 0.1102 + 8.7` dB), or the band attenuation.
    Gaussian,
    /// Tukey: flat (the plain sinc) over the middle of the kernel, a cosine
    /// taper over the outer `taper` fraction of each half ([`design::Window`]).
    /// Most coefficients stay equal to the ideal sinc and the roll-off
    /// is steep, but the stopband slopes down instead of sitting at a floor
    /// (a larger taper trades sinc fidelity for a deeper stopband). Pairs
    /// naturally with `preserve_samples`. Linear phase and `cutoff_mode`
    /// fraction only: it has no calibrated stopband formula, so the measured
    /// response reports it. `kaiser_beta` only sets the level the response's
    /// stopband edge is reported against.
    Tukey,
}

/// What a kernel length counts ([`design::Length`]).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum TapsUnit {
    /// Taps at the output rate: the same count lasts half as long at x16 as
    /// at x8.
    #[default]
    Output,
    /// Taps per input sample: the kernel has `taps * ratio` taps at the
    /// output rate, so it lasts the same time at every ratio.
    Input,
}

/// Measured passband amplitude error and image level for automatic taps.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum FilterErrorBudget {
    /// Positive attenuation in dB (55..=200).
    Db(f64),
    /// Match the configured quantizer and dither (see `filter_error_budget_db`).
    MatchOutput,
}

/// Word length past which `match_output` stops raising its target: no DAC
/// resolves more than about 24 bits, so a 32-bit output gets the 24-bit
/// budget (146.24 dB without dither, 141.47 dB with TPDF or shaped dither).
/// An explicit [`FilterErrorBudget::Db`] may still ask for more.
pub const MATCH_OUTPUT_MAX_BITS: u32 = 24;

/// Variance of the dither noise added before rounding, in LSB², without
/// any error feedback (the unshaped reference).
pub fn dither_variance_lsb2(kind: DitherKind) -> f64 {
    match kind {
        DitherKind::None => 0.0,
        // ±1 LSB triangular: two uniforms, 2 · 1/12.
        DitherKind::Tpdf
        | DitherKind::Shaped
        | DitherKind::HeadroomTpdf
        | DitherKind::Feedback5
        | DitherKind::Resonant5
        | DitherKind::Resonant9
        | DitherKind::Integrator15 => 1.0 / 6.0,
        // Half-amplitude TPDF.
        DitherKind::Feedback1 => 1.0 / 24.0,
        // Uniform on [-1, 1).
        DitherKind::Rectangular => 1.0 / 3.0,
        // σ = 1/3 LSB truncated at ±3σ: σ² (1 − 6 φ(3) / (2 Φ(3) − 1)).
        DitherKind::Gaussian => 0.108_149,
        // TPDF through the sixth-order high-pass (measured total variance).
        DitherKind::HighpassTpdf => 0.0457,
    }
}

/// Full-scale sine / integrated quantizer noise: 1/12 LSB² of rounding plus
/// the dither's own variance ([`dither_variance_lsb2`]), capped at
/// [`MATCH_OUTPUT_MAX_BITS`]. This is a nominal broadband reference:
/// noise-shaped modes use their unshaped reference, which can be looser
/// than their audible-band floor, so ask for an explicit
/// [`FilterErrorBudget::Db`] to match one.
pub fn filter_error_budget_db(output: &OutputConfig) -> f64 {
    attenuation_for_bits(output.bits.min(MATCH_OUTPUT_MAX_BITS))
        - 10.0 * (1.0 + 12.0 * dither_variance_lsb2(output.dither)).log10()
}

/// A filter specified by its band edges and stopband attenuation, for
/// [`design::Cutoff::Band`]. The engine picks the Kaiser beta from the
/// attenuation and the shortest kernel whose transition fits between the
/// edges; other length and cutoff fields are then ignored.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct BandSpec {
    /// End of the passband, as a fraction of the source Nyquist. Up to here
    /// the response stays within the stopband's relative error of 0 dB
    /// (a Kaiser design ripples by the same amount in both bands). When
    /// [`Self::passband_end_hz`] is set, this is the fallback at a source
    /// rate where that frequency does not fit the band.
    #[serde(default = "default_passband_end")]
    pub passband_end: f64,
    /// End of the passband as an absolute frequency, Hz: converted to a
    /// fraction of the source Nyquist when the design is built, so the band
    /// does not scale with the source rate (Recommended and `craven_apod`
    /// pin 20 kHz this way; the Custom editor's "Hz" unit sets it). Like
    /// the fractions it is of the lower Nyquist, so decimating converts it
    /// at the output rate. Where
    /// the frequency does not fit the band at a source rate (it must end
    /// below the stopband start, at most at the Nyquist, and leave a
    /// transition no wider than the Nyquist), the design uses
    /// [`Self::passband_end`] there instead and the design check notes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub passband_end_hz: Option<f64>,
    /// Start of the stopband, as a fraction of the source Nyquist. 1.0 puts
    /// it at the source Nyquist (no imaging); above 1.0 lets images of the
    /// top of the band through, for a wider transition and shorter ringing.
    #[serde(default = "default_stopband_start")]
    pub stopband_start: f64,
    /// Stopband attenuation in dB (55..=225; minimum and intermediate phase
    /// up to 190). [`attenuation_for_bits`] gives the level that matches an
    /// output word length.
    #[serde(default = "default_attenuation_db")]
    pub attenuation_db: f64,
}

impl Default for BandSpec {
    fn default() -> Self {
        Self {
            passband_end: default_passband_end(),
            passband_end_hz: None,
            stopband_start: default_stopband_start(),
            attenuation_db: default_attenuation_db(),
        }
    }
}

/// Stopband attenuation that puts images at the dynamic range of an ideal
/// `bits`-bit quantizer (`6.02 bits + 1.76` dB): 98 dB at 16 bits, 146 dB at
/// 24, 194 dB at 32.
pub fn attenuation_for_bits(bits: u32) -> f64 {
    6.02 * f64::from(bits) + 1.76
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum RateTarget {
    /// Integer ratio of the source rate (1..=[`MAX_INTEGER_RATIO`]).
    Ratio(u32),
    /// Highest power-of-two multiple of the source rate that is <= this
    /// rate (e.g. 768000 → 44.1k·16 = 705600, 48k·16 = 768000). Stays in the
    /// source's rate family.
    MaxRate(u32),
    /// Resample to exactly this output rate, whatever the source rate:
    /// integer upsampling when it is a multiple of the source, otherwise a
    /// rational ratio (44.1k → 48k is 160/147), decimation included
    /// (192k → 96k). One of [`ALLOWED_RATES`] or [`HIGH_OUTPUT_RATES`].
    Rate(u32),
    /// Highest rate the device plays that is <= this rate, in either rate
    /// family: like [`Self::MaxRate`] when the device has a power-of-two
    /// multiple of the source, otherwise a rational ratio to its highest
    /// rate (a 48k-only device with a 44.1k source: 160/147). Without a
    /// device probe it resolves like [`Self::MaxRate`].
    MaxRateAny(u32),
    /// No upsampling.
    #[default]
    Off,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum CutoffMode {
    /// Use the design's cutoff as a fraction of the source Nyquist.
    #[default]
    Fraction,
    /// Place the stopband edge at the source Nyquist: every frequency from
    /// the source to the output Nyquist stays at or below the Kaiser
    /// stopband target. Needs Kaiser beta 5..=24 and enough taps for the
    /// ratio (the daemon rejects other designs); see
    /// `audivane_dsp_core::upsampling::resample::nyquist_stop_cutoff`.
    NyquistStop,
    /// Design from a [`BandSpec`]: passband end, stopband start and
    /// attenuation. The engine chooses taps, beta and cutoff.
    Band,
}

/// A named upsampling filter with a fixed recipe. A set
/// [`UpsamplerConfig::preset`] decides the whole design (kernel or runtime,
/// length, cutoff, window and phase); the manual design fields are then
/// ignored and only `target` still applies.
///
/// Lengths are per input sample unless stated, cutoffs fractions of the source
/// Nyquist. `_ip` names are intermediate phase, `_mp` minimum phase; the rest
/// linear unless stated.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum FilterPreset {
    // Gaussian-windowed sinc: ringing that dies away fast.
    GaussianShort,
    GaussianMedium,
    GaussianLong,
    GaussianXlong,
    GaussianXlongApod,
    GaussianEarly,
    GaussianEarlyIp,
    GaussianEarlyMp,
    GaussianNyquist,
    GaussianNyquistShort,
    GaussianCompact,
    GaussianHuge,
    GaussianHugeApod,
    // Flat-top (HFT) and Nuttall windows: very deep stopbands.
    Nuttall,
    Flattop,
    FlattopShort,
    FlattopMedium,
    FlattopLong,
    FlattopXlong,
    FlattopXlongApod,
    FlattopXlongStd,
    FlattopEarly,
    FlattopEarlyIp,
    FlattopEarlyMp,
    FlattopCompact,
    FlattopHuge,
    FlattopMega,
    // Dolph-Chebyshev windows.
    Chebyshev,
    ChebyshevMp,
    ChebyshevShort,
    ChebyshevShortMp,
    ChebyshevLong,
    ChebyshevLongIp,
    ChebyshevLongMp,
    // Kaiser, steep transition.
    KaiserSteep,
    KaiserSteepMp,
    KaiserSteepShort,
    KaiserSteepShortMp,
    KaiserCompact,
    // Nyquist (half-band type) filters: keep the input samples.
    HalfbandKaiser,
    HalfbandLarge,
    HalfbandMedium,
    HalfbandSmall,
    HalfbandTiny,
    HannNyquist,
    // Peter Craven's apodizing filter (JAES 52(3), 2004): fully down by the
    // source Nyquist, passband to 20 kHz at every source rate, minimum
    // phase.
    CravenApod,
    // Lanczos kernels, named by their lobe count `a`.
    Lanczos23,
    Lanczos23Mp,
    Lanczos511,
    Lanczos2047,
    Lanczos8191,
    Lanczos32767,
    Lanczos65535,
    // Short Nuttall design with an early, leaky (19 kHz at 44.1k) roll-off:
    // little ringing, some images let through.
    ShortLeaky,
    ShortLeakyMp,
    // Cascades of x2/x3 stages (even ratios only).
    CascadeElliptic,
    CascadeInverseChebyshev,
    CascadeFir,
    CascadeFirAsym,
    CascadeFirMp,
    CascadeFft,
    // Short interpolators.
    Nos,
    Cosine,
    CatmullRom,
    TableSinc,
    // Block FFT interpolation (power-of-two ratios only, not time-invariant).
    BlockFft,
    BlockFftFast,
    BlockFftLarge,
}

impl FilterPreset {
    /// Every preset, in menu order.
    pub const ALL: &'static [FilterPreset] = &[
        Self::GaussianShort,
        Self::GaussianMedium,
        Self::GaussianLong,
        Self::GaussianXlong,
        Self::GaussianXlongApod,
        Self::GaussianEarly,
        Self::GaussianEarlyIp,
        Self::GaussianEarlyMp,
        Self::GaussianNyquist,
        Self::GaussianNyquistShort,
        Self::GaussianCompact,
        Self::GaussianHuge,
        Self::GaussianHugeApod,
        Self::Nuttall,
        Self::Flattop,
        Self::FlattopShort,
        Self::FlattopMedium,
        Self::FlattopLong,
        Self::FlattopXlong,
        Self::FlattopXlongApod,
        Self::FlattopXlongStd,
        Self::FlattopEarly,
        Self::FlattopEarlyIp,
        Self::FlattopEarlyMp,
        Self::FlattopCompact,
        Self::FlattopHuge,
        Self::FlattopMega,
        Self::Chebyshev,
        Self::ChebyshevMp,
        Self::ChebyshevShort,
        Self::ChebyshevShortMp,
        Self::ChebyshevLong,
        Self::ChebyshevLongIp,
        Self::ChebyshevLongMp,
        Self::KaiserSteep,
        Self::KaiserSteepMp,
        Self::KaiserSteepShort,
        Self::KaiserSteepShortMp,
        Self::KaiserCompact,
        Self::HalfbandKaiser,
        Self::HalfbandLarge,
        Self::HalfbandMedium,
        Self::HalfbandSmall,
        Self::HalfbandTiny,
        Self::HannNyquist,
        Self::CravenApod,
        Self::Lanczos23,
        Self::Lanczos23Mp,
        Self::Lanczos511,
        Self::Lanczos2047,
        Self::Lanczos8191,
        Self::Lanczos32767,
        Self::Lanczos65535,
        Self::ShortLeaky,
        Self::ShortLeakyMp,
        Self::CascadeElliptic,
        Self::CascadeInverseChebyshev,
        Self::CascadeFir,
        Self::CascadeFirAsym,
        Self::CascadeFirMp,
        Self::CascadeFft,
        Self::Nos,
        Self::Cosine,
        Self::CatmullRom,
        Self::TableSinc,
        Self::BlockFft,
        Self::BlockFftFast,
        Self::BlockFftLarge,
    ];

    /// The preset's config name (its snake_case JSON form).
    pub fn name(self) -> &'static str {
        NAMES[Self::ALL
            .iter()
            .position(|p| *p == self)
            .expect("listed in ALL")]
    }

    /// The preset with config name `name`.
    pub fn from_name(name: &str) -> Option<Self> {
        NAMES.iter().position(|n| *n == name).map(|i| Self::ALL[i])
    }
}

/// Config names of [`FilterPreset::ALL`], same order.
pub(crate) const NAMES: &[&str] = &[
    "gaussian_short",
    "gaussian_medium",
    "gaussian_long",
    "gaussian_xlong",
    "gaussian_xlong_apod",
    "gaussian_early",
    "gaussian_early_ip",
    "gaussian_early_mp",
    "gaussian_nyquist",
    "gaussian_nyquist_short",
    "gaussian_compact",
    "gaussian_huge",
    "gaussian_huge_apod",
    "nuttall",
    "flattop",
    "flattop_short",
    "flattop_medium",
    "flattop_long",
    "flattop_xlong",
    "flattop_xlong_apod",
    "flattop_xlong_std",
    "flattop_early",
    "flattop_early_ip",
    "flattop_early_mp",
    "flattop_compact",
    "flattop_huge",
    "flattop_mega",
    "chebyshev",
    "chebyshev_mp",
    "chebyshev_short",
    "chebyshev_short_mp",
    "chebyshev_long",
    "chebyshev_long_ip",
    "chebyshev_long_mp",
    "kaiser_steep",
    "kaiser_steep_mp",
    "kaiser_steep_short",
    "kaiser_steep_short_mp",
    "kaiser_compact",
    "halfband_kaiser",
    "halfband_large",
    "halfband_medium",
    "halfband_small",
    "halfband_tiny",
    "hann_nyquist",
    "craven_apod",
    "lanczos23",
    "lanczos23_mp",
    "lanczos511",
    "lanczos2047",
    "lanczos8191",
    "lanczos32767",
    "lanczos65535",
    "short_leaky",
    "short_leaky_mp",
    "cascade_elliptic",
    "cascade_inverse_chebyshev",
    "cascade_fir",
    "cascade_fir_asym",
    "cascade_fir_mp",
    "cascade_fft",
    "nos",
    "cosine",
    "catmull_rom",
    "table_sinc",
    "block_fft",
    "block_fft_fast",
    "block_fft_large",
];

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct UpsamplerConfig {
    #[serde(default)]
    pub target: RateTarget,
    /// A catalogue preset name (any [`FilterPreset`] name or `"recommended"`).
    /// Mutually exclusive with [`Self::design`]; if neither is set, the engine
    /// uses `"recommended"`.
    #[serde(default)]
    pub preset: Option<String>,
    /// An explicit filter design. Mutually exclusive with [`Self::preset`].
    #[serde(default)]
    pub design: Option<StoredDesign>,
}

impl UpsamplerConfig {
    /// Resolve an output-dependent budget (`match_output`) inside an explicit
    /// custom design before design or response caching. A named preset (or
    /// implicit `recommended`) stays as a name; callers that resolve a preset
    /// resolve its `match_output` via [`FilterDesign::with_output`].
    pub fn with_output(&self, output: &OutputConfig) -> Self {
        let mut resolved = self.clone();
        if let Some(d) = &mut resolved.design {
            *d = d.with_output(output);
        }
        resolved
    }
}

/// Resolve an upsampling target into an output/input ratio for a source
/// rate, without knowing the device ([`RateTarget::MaxRateAny`] resolves
/// like [`RateTarget::MaxRate`] here; the engine refines it from the
/// device's rates when it opens the device).
pub fn resolve_rate_ratio(target: RateTarget, source_rate: u32) -> RateRatio {
    match target {
        RateTarget::Off => RateRatio::ONE,
        RateTarget::Ratio(r) => RateRatio::integer(r),
        RateTarget::MaxRate(max) | RateTarget::MaxRateAny(max) => {
            let mut r = 1u32;
            while u64::from(source_rate) * u64::from(r) * 2 <= u64::from(max) {
                r *= 2;
            }
            RateRatio::integer(r)
        }
        RateTarget::Rate(rate) => RateRatio::from_rates(source_rate.max(1), rate.max(1)),
    }
}

fn default_passband_end() -> f64 {
    0.9
}
fn default_stopband_start() -> f64 {
    1.0
}
fn default_attenuation_db() -> f64 {
    150.0
}

//! Spectrum, convolution and upsampler response types.

use super::*;

/// Live FFT spectrum of the pre (chain input at the graph rate) and post
/// (chain output at the output rate) taps; `post` is the chain's `f32` output
/// just before the quantizer and dither (on paths with no floating-point
/// output, Direct and bypass, the quantized output scaled back to `f32`).
///
/// Each tap runs two Hann FFTs: 8192 points (50% overlap) for every bin and
/// 32768 points (87.5% overlap) for the low band, where a 1/24-octave bin is
/// narrower than four 8192-point bins; above 88.2 kHz both run on the signal
/// decimated to 44.1/48 kHz and a third FFT (bins of at most 48 Hz) reads the
/// bins above 20 kHz. Power is averaged over the frames since the previous
/// report. Bin `k` is centred on `f_min_hz * 2^(k / bins_per_octave)` (half a
/// step either side); each tap's bins run up to its own Nyquist (less two FFT
/// bins) or 100 kHz, whichever is lower, with no bin straddling that top, so
/// `pre` (graph rate) and `post` (output rate) can differ in length.
///
/// Values are band power in dB, channel-mean, rounded to 0.1 dB: 0 dB = a
/// full-scale sine. A bin reads the signal power inside it, or a sine's
/// interpolated peak level where it holds a spectral peak, whichever is
/// higher, independent of FFT size.
///
/// No events while the engine is idle (no complete 8192-sample frame yet);
/// clients keep the last frame.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct Spectrum {
    pub f_min_hz: f64,
    pub bins_per_octave: u32,
    pub pre: Vec<f32>,
    pub post: Vec<f32>,
    /// Graph (source) rate.
    pub rate: u32,
    /// Synchronized output channels, omitted without a fresh stereo window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub stereo: Option<StereoAnalysis>,
}

/// DC-removed left and right signals from the latest 4096 post-tap frames
/// at the base FFT analysis rate. Only aggregate values leave the analyser.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct StereoAnalysis {
    /// Pearson correlation in [-1, 1], null if either channel is silent.
    pub correlation: Option<f64>,
    /// Side energy divided by mid plus side energy, null in silence.
    pub side_fraction: Option<f64>,
    /// 32 × 32 row-major intensities (0..255). Positive L+R points up,
    /// positive R-L points right. Both axes use the same gain.
    pub density: Vec<u8>,
    /// Post tap continuity tag. Clear visual history when it changes.
    pub epoch: u32,
}

/// Tonal source seconds a tuning scan needs for a result.
pub const TUNING_TONAL_SECONDS: f64 = 8.0;
/// Source seconds a tuning scan listens before it settles for what it has.
pub const TUNING_WINDOW_SECONDS: f64 = 20.0;

/// Where a tuning scan ([`Call::DetectTuning`]) stands.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum TuningState {
    /// Collecting tonal frames (`seconds` of the 8 needed so far). A
    /// reset, gap, rate change, measurement or about 2 s of silence
    /// starts the collection again.
    Listening,
    /// Finished with an estimate: `cents` is set.
    Found,
    /// Finished without a usable estimate: too little tonal material in
    /// 20 source seconds, weak or split evidence, or a tuning near ±50
    /// cents (between two semitones, so the direction is ambiguous).
    Unclear,
    /// A finished result no longer describes what plays (a reset, gap,
    /// rate change or measurement since, or 30 s passed), or a scan heard
    /// nothing for 30 s. `cents` keeps the old estimate for display only.
    Stale,
}

/// The latest tuning scan ([`Call::DetectTuning`]): how far the source's
/// tuning sits from A = 440 Hz equal temperament, folded to ±50 cents
/// (whole semitones are ambiguous).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct TuningStatus {
    /// The scan's id, as [`Call::DetectTuning`] returned it.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub scan: u64,
    pub state: TuningState,
    /// Tonal source seconds collected (8 are needed).
    pub seconds: f64,
    /// Source seconds listened to since the collection last started (a
    /// scan ends after 20).
    pub source_seconds: f64,
    /// 0..=1: how concentrated, unambiguous and steady the evidence is.
    pub confidence: f64,
    /// The estimate, cents from A = 440 Hz (A = 440 × 2^(cents / 1200)).
    /// `None` while listening, when unclear, or withheld.
    pub cents: Option<f64>,
}

/// The result of [`Call::ConvResponse`]: curves on a log grid (about 1/24
/// octave, 20 Hz to 20 kHz or Nyquist), unsmoothed.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ConvResponse {
    /// The graph rate the IRs are taken at, Hz.
    pub rate_hz: u32,
    pub side: AbSide,
    /// The follower measured (`None`: the master).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub device: Option<String>,
    /// Shared by every curve.
    pub freqs_hz: Vec<f32>,
    /// The longest entry of the combined convolution at `rate_hz`, taps (0
    /// without an enabled item): what the engine runs.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub combined_taps: u64,
    /// Each enabled item, in chain order.
    pub items: Vec<ConvResponseItem>,
    /// The whole stage per output (all enabled items in series, a matrix
    /// output summing its inputs coherently), outputs in order. Empty
    /// without an enabled item.
    pub outputs: Vec<ConvResponseCurve>,
}

/// One enabled item of a [`ConvResponse`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ConvResponseItem {
    /// Its index in the chain's `convolution` list.
    pub index: u32,
    /// Its `name`, else its file's name (`"Matrix"` for an unnamed matrix).
    pub label: String,
    /// The loaded room calibration's item.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub calibration: bool,
    /// Its longest IR at `rate_hz`, taps.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub taps: u64,
    /// A plain item: one curve per channel of its file (a mono file: one,
    /// `in`/`out` left out). A matrix: one per route.
    pub curves: Vec<ConvResponseCurve>,
}

/// One curve of a [`ConvResponse`], at its `freqs_hz`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ConvResponseCurve {
    /// The input channel (left out: every input, or a combined output).
    #[serde(rename = "in", default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub input: Option<u32>,
    /// The output channel (left out: a mono IR on every channel).
    #[serde(rename = "out", default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub output: Option<u32>,
    /// Magnitude, dB (−200 at the quietest).
    pub mag_db: Vec<f32>,
    /// Group delay, ms (`null` where the magnitude is below −120 dB).
    pub group_delay_ms: Vec<Option<f32>>,
}

/// Measured response of the engine's own upsampler.
///
/// Built by pushing a full-scale unit impulse through a real `Upsampler` for
/// the design, flushing only the impulse tail (kernel length plus block
/// latency at the output rate), and FFTing it with the next power of two at or
/// above that length (at most 2x zero padding).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct UpsamplerResponse {
    pub source_rate: u32,
    pub output_rate: u32,
    /// Integer upsampling ratio; 0 for a rational ratio (see
    /// [`Self::rate_ratio`]).
    pub ratio: u32,
    /// Output rate / source rate. For a rational ratio (`down > 1`) the
    /// response is the kernel's on the intermediate grid (source rate x
    /// `up`), which every output phase samples: the plot and the stopband
    /// then run to that grid's Nyquist, and the band edge is the lower of
    /// the two Nyquists.
    #[serde(default)]
    pub rate_ratio: crate::RateRatio,
    /// Kernel length at the output rate actually used: chosen by the engine
    /// for band designs, longer than the configured taps for intermediate
    /// phase.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub taps: usize,
    pub phase: crate::FilterPhase,
    pub filter_window: crate::WindowKind,
    /// Cutoff as a fraction of the source Nyquist actually used for the
    /// filter (`1.0` when upsampling is off).
    pub effective_cutoff: f64,
    /// Kaiser beta actually used (chosen by the engine for band designs).
    pub effective_kaiser_beta: f64,
    /// Largest |impulse| at the original sample instants (the peak plus or
    /// minus whole input periods) relative to the peak, dB. Around -250 dB
    /// or lower the filter passes the input samples through unchanged
    /// (`preserve_samples`); ordinary designs read -20 to -60 dB. -400 when
    /// upsampling is off.
    pub sample_leak_db: f64,
    /// 0 .. output Nyquist: ~600 log points plus dense linear points from
    /// 0.8x to 1.25x source Nyquist (sorted, deduplicated).
    pub freqs_hz: Vec<f64>,
    pub magnitude_db: Vec<f64>,
    /// Impulse response at the output rate around its peak (at most 256
    /// samples); [`Self::impulse_peak`] is the peak index within this slice.
    pub impulse: Vec<f64>,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub impulse_peak: usize,
    /// Max-min magnitude below 0.9x source Nyquist.
    pub passband_ripple_db: f64,
    /// First frequency where the response has fallen to -0.1 dB.
    pub minus_0_1_db_hz: f64,
    /// First frequency where the response has fallen to -3 dB.
    pub minus_3_db_hz: f64,
    /// First frequency at or above the source Nyquist after which every
    /// response point stays at or below the design's target attenuation
    /// (derived from `kaiser_beta`). The transition band between Nyquist and
    /// this point may be above that level. A `block_fft*` preset fixes it at
    /// 1.1x the source Nyquist: its brick wall keeps that bin, so the
    /// passband's own edge is not the stopband.
    pub stopband_start_hz: f64,
    /// Worst level from [`Self::stopband_start_hz`] to the output Nyquist,
    /// as a positive attenuation in dB (at least the target attenuation).
    pub stopband_atten_db: f64,
    /// The delay the live engine adds for this design, output frames: the
    /// filter's own (kernel centre or impulse peak) plus the engine's
    /// partition block at this source rate, as `status.filter_latency_ms`
    /// counts it for a chain with no other delayed stage.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub latency_samples: usize,
    /// Precise threshold crossings ([`RESPONSE_CROSSING_LEVELS_DB`]): for
    /// each level, the first frequency from 0 Hz where the response falls to
    /// it, found on the FFT grid and refined by bisection on the direct
    /// evaluation to under 0.001 Hz. Levels never reached are left out;
    /// empty when upsampling is off.
    #[serde(default)]
    pub crossings: Vec<ResponseCrossing>,
    /// The requested zoom window, evaluated directly from the measured
    /// impulse (a DFT at each frequency, no interpolation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<ResponseWindow>,
    /// Active filter preset when measured from [`UpsamplerConfig::preset`],
    /// or `None` for a manual design.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<crate::FilterPreset>,
    /// The design that was measured, resolved (a preset expanded, an
    /// automatic `match_output` budget resolved for the output), with
    /// `based_on` naming the preset it came from. Absent at x1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub design: Option<crate::StoredDesign>,
    /// Its plan once designed (an automatic length searched), with the
    /// bounded-input peak. Absent at x1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub plan: Option<crate::design::DesignPlan>,
    /// The tunable cascade stage measured alone (`stage` of the call):
    /// [`Self::source_rate`] and [`Self::output_rate`] are then that
    /// stage's input and output rates, and [`Self::design`] the whole list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub stage: Option<u32>,
    /// Where the engine plays each `rate.allowed_rates` source rate (and
    /// [`Self::source_rate`]) with this design's target on the open device,
    /// as a fresh open decides it. The response is measured at the entry
    /// for [`Self::source_rate`]: 1:1 when it is converted. Empty without a
    /// device probe (the target's ratio is measured, as
    /// `resolve_rate_ratio` gives it).
    #[serde(default)]
    pub device_landings: Vec<SourceLanding>,
}

/// One entry of [`UpsamplerResponse::device_landings`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SourceLanding {
    pub source_rate: u32,
    /// The ratio the engine opens the device at for a stream at this rate
    /// (1:1 when [`Self::converted_to`] is set).
    pub ratio: crate::RateRatio,
    /// The ratio the target asks for without the device
    /// (`resolve_rate_ratio`).
    pub requested: crate::RateRatio,
    /// The engine does not offer this rate on the device: PipeWire converts
    /// the stream to this graph rate before the engine sees it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub converted_to: Option<u32>,
    /// A "Best for DAC" target (`max_rate_any`, the same cap or 768 kHz)
    /// and the ratio it would open at here, when the target lands 1:1 or
    /// converted here and that one would upsample. Absent for `off`,
    /// `rate` and `max_rate_any` targets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub best_for_dac: Option<BestForDac>,
}

/// [`SourceLanding::best_for_dac`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct BestForDac {
    pub target: crate::RateTarget,
    pub ratio: crate::RateRatio,
}

/// The result of [`Call::CheckDesign`]: empty `errors` means the design
/// passes every check that runs before its kernel is designed.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct DesignCheck {
    /// Every refusal, each naming the field it is about. A refusal at one
    /// source rate says so in its message.
    pub errors: Vec<crate::design::FieldError>,
    /// The plan at each checked source rate where the design upsamples and
    /// passes (rates where the target resolves to x1 are left out); at a
    /// rate that plays Recommended instead ([`Self::notes`]), Recommended's.
    pub plans: Vec<RatePlan>,
    /// What the design does differently at a source rate, one per rate: a
    /// band's passband end in Hz that does not fit the band there falls
    /// back to the band's fraction of the Nyquist; a rate where the design
    /// does not build plays Recommended instead ([`RateNote::plays`]).
    #[serde(default)]
    pub notes: Vec<RateNote>,
    /// Where the design does not build at some of the rates it would play:
    /// what is wrong in plain words, the technical detail per rate and the
    /// one-click fixes. `None` when it builds everywhere it plays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub advice: Option<DesignAdvice>,
}

/// One entry of [`DesignCheck::notes`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct RateNote {
    pub source_rate: u32,
    /// The design field the note is about (`design.cutoff.passband_end_hz`,
    /// `design.length`).
    pub path: String,
    pub message: String,
    /// The design that plays at this rate instead (`recommended`, or
    /// `recommended_light` for a lighter form of it where Recommended does
    /// not fit the CPU there), when the requested one does not build there;
    /// the message is then why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub plays: Option<String>,
}

/// [`DesignCheck::advice`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct DesignAdvice {
    /// Plain sentences: what is wrong, the rates grouped by reason, and
    /// what to do (`1,279 taps is too short at 44.1k ×16 (needs about
    /// 1,600) and too long for an equiripple design at 176.4k ×4 and 352.8k
    /// ×2. Use automatic length, set taps per input sample, or allow fewer
    /// rates.`).
    pub message: String,
    /// Whether the design is applied anyway: it builds at some of the
    /// rates it would play, and the others play Recommended. `false` when
    /// it builds nowhere and is refused (then [`DesignCheck::errors`]
    /// carries [`Self::message`]).
    pub applied: bool,
    /// The engine's own refusal at each rate that does not build.
    pub details: Vec<RateDetail>,
    /// Edits that make the design build at every rate it would play.
    pub fixes: Vec<DesignFix>,
}

/// One entry of [`DesignAdvice::details`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct RateDetail {
    pub source_rate: u32,
    pub ratio: crate::RateRatio,
    pub path: String,
    pub message: String,
}

/// One entry of [`DesignAdvice::fixes`]: a label (`Set 1,601 taps`) and the
/// whole design with the edit made (its `based_on` kept).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct DesignFix {
    pub label: String,
    pub design: crate::design::StoredDesign,
}

/// One entry of [`DesignCheck::plans`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct RatePlan {
    pub source_rate: u32,
    pub ratio: crate::RateRatio,
    pub plan: crate::design::DesignPlan,
}

/// Levels reported in [`UpsamplerResponse::crossings`].
pub const RESPONSE_CROSSING_LEVELS_DB: [f64; 13] = [
    -0.0001, -0.001, -0.01, -0.1, -0.5, -1.0, -3.0, -6.0, -20.0, -60.0, -100.0, -120.0, -150.0,
];

/// Most points one [`ResponseWindowRequest`] may ask for.
pub const RESPONSE_WINDOW_MAX_POINTS: u32 = 4096;

/// Zoom window for [`Call::UpsamplerResponse`]: `points` frequencies evenly
/// spaced from `f_lo_hz` to `f_hi_hz` inclusive. Both must be finite, within
/// 0 .. output Nyquist, and `f_lo_hz < f_hi_hz`. `points` is clamped to
/// 2 ..= [`RESPONSE_WINDOW_MAX_POINTS`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ResponseWindowRequest {
    pub f_lo_hz: f64,
    pub f_hi_hz: f64,
    pub points: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ResponseWindow {
    pub f_lo_hz: f64,
    pub f_hi_hz: f64,
    pub freqs_hz: Vec<f64>,
    pub magnitude_db: Vec<f64>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ResponseCrossing {
    pub level_db: f64,
    pub freq_hz: f64,
}

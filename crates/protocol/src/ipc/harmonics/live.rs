//! Live harmonic meter frames.

use super::*;

/// How long one [`Call::HarmonicsLive`] keeps the live analysis on, ms.
pub const HARMONICS_LIVE_HOLD_MS: u32 = 3000;

/// What [`HarmonicsLive`] describes.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum HarmonicsLiveState {
    /// Starting up: the analysis was off until this call (or has not
    /// gathered one window yet).
    Waiting,
    /// No audio reaches chain A's stage (nothing playing, DSP off, bypass,
    /// or a chain without the stage running).
    Idle,
    /// Chain A has no active harmonics stage.
    Off,
    /// Audio runs through the stage but the music is below −90 dBFS.
    Silent,
    /// A blind test is running (`ab_blind`): a live readout would give the
    /// side away, so nothing is analysed or shown.
    Hidden,
    /// A frame of music.
    Playing,
}

/// How a [`HarmonicsLive`] frame splits the added content
/// ([`HarmonicsLive::parts`]).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum HarmonicsLiveSplit {
    /// One part per order: a single stage of static Chebyshev terms is
    /// a sum of polynomial terms, so each order's products on the music
    /// (its harmonics of every note plus the intermodulation it makes) are
    /// its term on each channel. The odd orders and a single even order
    /// are within about 0.1 dB; several even orders share the stage's DC
    /// blocker, so just after a sudden level change in deep bass their
    /// lines are estimates (their total is exact). Where their terms
    /// cancel each other, a frame shows `even_odd` instead, with a note.
    Orders,
    /// The even and the odd part of the stage's curve (a chain of static
    /// Chebyshev layers; cross terms mix the orders), or a single stage's
    /// even total and odd sum when its even orders cancel each other
    /// ([`HarmonicsLive::split_note`] says so). For a series chain an
    /// estimate:
    /// its DC blocker starts in a modelled steady state, which can read
    /// well off in the frames just after a sudden level change in deep
    /// bass.
    EvenOdd,
    /// The total only ([`HarmonicsLive::split_note`] says why: a layer
    /// with memory).
    Total,
}

/// One part of the added content in a [`HarmonicsLive`] frame.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsLivePart {
    /// `"h2"`..`"h9"`, `"even"` or `"odd"`.
    pub key: String,
    /// The order (with [`HarmonicsLiveSplit::Orders`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub order: Option<u32>,
    /// Relative to the music out, as [`HarmonicsLive::added_db`] and
    /// `added_peak_db`, dB.
    pub level_db: f64,
    pub peak_db: f64,
}

/// The live state of one sag/bias layer in a [`HarmonicsLive`] frame.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsLiveLayer {
    /// Its index in the config's layers.
    pub layer: u32,
    /// How far its supply rail has sagged now, dB (0 at rest; the deeper
    /// channel).
    pub sag_db: f64,
    /// Its bias operating point now, fraction of full scale.
    pub bias: f64,
}

/// The result of [`Call::HarmonicsLive`]: one analysis of the harmonics
/// stage on the music playing (the A/B side playing, the mono sum of its
/// channels at the output rate, from the device path input through its
/// loaded output, before output headroom, volume and limiting).
///
/// The stage's output `y` is split as `y = g·x + a`: `x` its input, `g` the
/// fitted gain of `y` on the latency-aligned input `x`, and `a` the
/// output difference with DC removed. It includes frequency-dependent
/// magnitude and phase, hum and nonlinear effects. The headline numbers
/// (`added_db`, `added_pct`,
/// `added_peak_db`, `level_change_db`, `parts`) cover about the last
/// second of music, one fit over it. Gain changes faster than that (sag
/// attack, envelope ripple) stay in `a` as the sidebands they make.
///
/// The tap's output includes every gain inside the path: the Source
/// voltage and its clip, the learned Source cut, device trims, the knob
/// where it sits in the path (with an A/B side's level offset when that
/// side carries the knob) and, on a single chain, the load calibration.
/// An A/B pair applies its load calibration at the mix, after the tap.
/// The quiet reference is built at the tapped volume and Source cut and
/// scaled by the tapped load calibration, so none of them reads as
/// nonlinear.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct HarmonicsLive {
    pub state: HarmonicsLiveState,
    /// Counts analysed frames (a client sees whether a frame is new).
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub seq: u64,
    /// Output rate the stage runs at (0 when unknown).
    pub rate: u32,
    /// Analysis window, ms (a Hann window of a power-of-two FFT near
    /// 1/8 s); one frame every `interval_ms` (slower while the machine is
    /// busy).
    pub window_ms: f64,
    pub interval_ms: f64,
    /// Log-spaced bins: bin `k` centred on `f_min_hz · 2^(k /
    /// bins_per_octave)`, up to Nyquist.
    pub f_min_hz: f64,
    pub bins_per_octave: u32,
    /// The music (the stage's input) by bin, band power in dB: 0 dB = a
    /// full-scale sine. Empty unless `playing`.
    pub music: Vec<f32>,
    /// The added content by bin, same scale.
    pub added: Vec<f32>,
    /// Added content relative to the music out (`a` against `g·x`), its
    /// power over the music's power through about the last second, dB
    /// (dBc) and percent.
    pub added_db: f64,
    pub added_pct: f64,
    /// RMS residual relative to the quiet linear prediction, dB. Uses the
    /// applied path's measured small-signal magnitude and phase over a
    /// Hann window, at the tapped volume and Source cut and scaled by the
    /// tapped load calibration. Includes level-dependent gain, distortion
    /// and hum. Missing while the matching reference or a window wholly at
    /// settled levels (no knob, Source cut or calibration ramp in it) is
    /// unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub nonlinear_db: Option<f64>,
    /// The same quiet-reference residual by frequency bin, on the music's
    /// log grid and absolute band-power scale (dBFS).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub nonlinear_spectrum: Option<Vec<f32>>,
    /// The loudest stretch of 1/8 window of that second's added content,
    /// relative to the music there, dB: the peak behind `added_db`.
    pub added_peak_db: f64,
    /// Level change over the quiet linear prediction, dB: the output's
    /// gain fitted on the input, over the prediction's fitted the same
    /// way (same windows and estimator), through about the last second.
    /// A linear path reads 0 dB at any volume; compression and sag read
    /// below. Missing when the newest window has no prediction (as
    /// `nonlinear_db`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub level_change_db: Option<f64>,
    /// The stage's nominal small-signal gain `G` (its layers'), dB.
    pub linear_gain_db: f64,
    /// The tapped path's drive against the readout sweeps', dB: an A/B
    /// side's level offset where it sits in the path, less the learned
    /// Source cut (the sweeps play at the master knob without either). 0:
    /// a live estimate read off the sweeps (Gm) uses the playing drive.
    #[serde(default)]
    pub drive_vs_sweep_db: f64,
    /// The music's level: RMS dBFS (a full-scale sine reads −3.01), its
    /// sine-equivalent level (RMS + 3.01, the scale of the readout
    /// sweeps), and its sample peak, dBFS. Floored at −160.
    pub music_rms_dbfs: f64,
    pub music_level_dbfs: f64,
    pub music_peak_dbfs: f64,
    /// Power-weighted mean frequency of the music, 20 Hz–20 kHz, Hz.
    pub centroid_hz: f64,
    /// Each sag/bias layer's state at the end of the window.
    pub layers: Vec<HarmonicsLiveLayer>,
    /// The added content split by order or by parity, from the stage's
    /// static curve evaluated on the windows' input (each part with its DC
    /// and what correlates with the music removed, as the total): each
    /// part's share of the windows' added content, applied to `added_db`.
    pub split: HarmonicsLiveSplit,
    /// With [`HarmonicsLiveSplit::Total`]: why no split.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub split_note: Option<String>,
    pub parts: Vec<HarmonicsLivePart>,
    /// Time the analysis thread spent on this frame, ms (its own cost).
    pub analysis_ms: f64,
}

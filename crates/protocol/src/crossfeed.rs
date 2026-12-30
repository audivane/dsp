//! Crossfeed, binaural and stereo width settings.

use super::*;

pub const CROSSFEED_CUTOFF_MIN_HZ: f64 = 300.0;
pub const CROSSFEED_CUTOFF_MAX_HZ: f64 = 2000.0;
pub const CROSSFEED_FEED_MIN_DB: f64 = 1.0;
pub const CROSSFEED_FEED_MAX_DB: f64 = 15.0;
/// Range of the binaural mode's speaker azimuth (each side of the centre),
/// degrees.
pub const BINAURAL_AZIMUTH_MIN_DEG: f64 = 5.0;
pub const BINAURAL_AZIMUTH_MAX_DEG: f64 = 90.0;
/// Range of the binaural mode's speaker elevation, degrees.
pub const BINAURAL_ELEVATION_MIN_DEG: f64 = -30.0;
pub const BINAURAL_ELEVATION_MAX_DEG: f64 = 30.0;
/// Range of each measured binaural ear trim, dB.
pub const BINAURAL_TRIM_MIN_DB: f64 = -12.0;
pub const BINAURAL_TRIM_MAX_DB: f64 = 12.0;
/// Range of the stage's stereo width (side gain `k`; 1 = unchanged).
pub const STEREO_WIDTH_MIN: f64 = 0.0;
pub const STEREO_WIDTH_MAX: f64 = 2.0;
/// Range of the `above_bass` width shape's corner.
pub const STEREO_WIDTH_CORNER_MIN_HZ: f64 = 200.0;
pub const STEREO_WIDTH_CORNER_MAX_HZ: f64 = 2000.0;
/// Range of the mono bass corner (the side's second-order high-pass).
pub const MONO_BASS_MIN_HZ: f64 = 40.0;
pub const MONO_BASS_MAX_HZ: f64 = 300.0;
/// A measured binaural set's ears within this of each other pass, dB
/// (A-weighted, a centred mono signal): the image sits centred.
pub const BINAURAL_BALANCE_WARN_DB: f64 = 3.0;
/// Beyond this the set is refused, dB: such a pair is not a measurement of
/// two ears at one position.
pub const BINAURAL_BALANCE_MAX_DB: f64 = 10.0;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum CrossfeedMode {
    #[default]
    Bs2bDefault,
    Bs2bChuMoy,
    Bs2bJanMeier,
    Bs2bCustom,
    Linkwitz,
    /// Four measured responses from a SOFA file or a HeSuVi/Impulcifer WAV
    /// (`binaural_path`), selected at the requested speaker angles.
    Binaural,
    /// No crossfeed: the stage runs for its stereo width alone.
    None,
}

/// How the stereo width's side gain depends on frequency.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum StereoWidthShape {
    /// The same side gain at every frequency (an M/S side level control).
    #[default]
    Flat,
    /// Side gain 1 in the bass, `width` above `width_corner_hz` (a
    /// first-order high-pass on the side's change).
    AboveBass,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CrossfeedConfig {
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub mode: CrossfeedMode,
    /// Low-pass cutoff frequency in Hz for `bs2b_custom` (300..=2000).
    #[serde(default = "default_crossfeed_cutoff_hz")]
    pub cutoff_hz: f64,
    /// Low-frequency crossfeed attenuation in dB for `bs2b_custom` (1..=15).
    #[serde(default = "default_crossfeed_feed_db")]
    pub feed_db: f64,
    /// Stereo width: the side (L − R) gain `k`, 0..=2; 0 is mono, 1 leaves
    /// the image as it is. The centre (L + R) is never changed by it.
    #[serde(default = "default_stereo_width")]
    pub width: f64,
    /// Where the width acts (default `flat`).
    #[serde(default)]
    pub width_shape: StereoWidthShape,
    /// Corner of the `above_bass` shape in Hz (200..=2000).
    #[serde(default = "default_stereo_width_corner_hz")]
    pub width_corner_hz: f64,
    /// Mono bass: remove the side (L − R) below `mono_bass_hz` with a
    /// second-order Butterworth high-pass; the centre is untouched.
    /// Independent of `width` and `width_shape`, and not loudness
    /// compensated.
    #[serde(default)]
    pub mono_bass: bool,
    /// Corner of the mono bass high-pass in Hz (40..=300).
    #[serde(default = "default_mono_bass_hz")]
    pub mono_bass_hz: f64,
    /// The SOFA or HeSuVi/Impulcifer WAV file the `binaural` mode loads.
    #[serde(default, skip_serializing_if = "path_is_empty")]
    pub binaural_path: PathBuf,
    /// The `binaural` mode's speaker azimuth, each side of the centre (5..=90
    /// degrees; the left speaker is at +, the right at −). Ignored by the
    /// other modes.
    #[serde(default = "default_binaural_azimuth_deg")]
    pub speaker_azimuth_deg: f64,
    /// The `binaural` mode's speaker elevation (−30..=30 degrees). Ignored
    /// by the other modes.
    #[serde(default = "default_binaural_elevation_deg")]
    pub speaker_elevation_deg: f64,
    /// Left ear output trim in dB (-12..=12), after width in binaural mode.
    #[serde(default)]
    pub binaural_left_trim_db: f64,
    /// Right ear output trim in dB (-12..=12), after width in binaural mode.
    #[serde(default)]
    pub binaural_right_trim_db: f64,
}

impl Default for CrossfeedConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: CrossfeedMode::default(),
            cutoff_hz: default_crossfeed_cutoff_hz(),
            feed_db: default_crossfeed_feed_db(),
            width: default_stereo_width(),
            width_shape: StereoWidthShape::default(),
            width_corner_hz: default_stereo_width_corner_hz(),
            mono_bass: false,
            mono_bass_hz: default_mono_bass_hz(),
            binaural_path: PathBuf::new(),
            speaker_azimuth_deg: default_binaural_azimuth_deg(),
            speaker_elevation_deg: default_binaural_elevation_deg(),
            binaural_left_trim_db: 0.0,
            binaural_right_trim_db: 0.0,
        }
    }
}

impl CrossfeedConfig {
    /// True when the stage changes the signal: on, with a crossfeed mode,
    /// a width other than 1 or mono bass.
    pub fn is_active(&self) -> bool {
        self.enabled && (self.crossfeed_active() || self.width_active() || self.mono_bass)
    }

    /// True when a crossfeed mode (not `none`) is selected.
    pub fn crossfeed_active(&self) -> bool {
        self.mode != CrossfeedMode::None
    }

    /// True when the width changes the image (`width != 1`).
    pub fn width_active(&self) -> bool {
        self.width != 1.0
    }

    /// Effective `(cutoff_hz, feed_db)` for the selected mode.
    pub fn effective_params(&self) -> (f64, f64) {
        match self.mode {
            CrossfeedMode::Bs2bDefault => (700.0, 4.5),
            CrossfeedMode::Bs2bChuMoy => (700.0, 6.0),
            CrossfeedMode::Bs2bJanMeier => (650.0, 9.5),
            CrossfeedMode::Bs2bCustom | CrossfeedMode::None => (self.cutoff_hz, self.feed_db),
            // The corner chosen for a 0.3 ms low-frequency interaural delay:
            // f_c = (1 + R) / (2π · 0.3 ms · R), R = 10^(6/20).
            CrossfeedMode::Linkwitz => (796.4, 6.0),
            // Not used by the measured-responses mode; kept in range.
            CrossfeedMode::Binaural => (self.cutoff_hz, self.feed_db),
        }
    }

    /// Ear trim fields and values for validation.
    pub fn binaural_trim_fields(&self) -> [(&'static str, f64); 2] {
        [
            ("binaural_left_trim_db", self.binaural_left_trim_db),
            ("binaural_right_trim_db", self.binaural_right_trim_db),
        ]
    }

    /// True when the stage needs loaded binaural responses.
    pub fn wants_binaural(&self) -> bool {
        self.enabled && self.mode == CrossfeedMode::Binaural
    }
}

fn default_crossfeed_cutoff_hz() -> f64 {
    700.0
}

fn default_crossfeed_feed_db() -> f64 {
    4.5
}

fn default_stereo_width() -> f64 {
    1.0
}

fn default_stereo_width_corner_hz() -> f64 {
    700.0
}

fn default_mono_bass_hz() -> f64 {
    100.0
}

fn default_binaural_azimuth_deg() -> f64 {
    30.0
}

fn default_binaural_elevation_deg() -> f64 {
    0.0
}

#[allow(clippy::ptr_arg)] // serde's skip_serializing_if takes the field's own &PathBuf
fn path_is_empty(p: &PathBuf) -> bool {
    p.as_os_str().is_empty()
}

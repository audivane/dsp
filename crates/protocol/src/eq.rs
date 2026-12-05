//! Parametric EQ, tilt and tone controls.

use super::*;

// ---------------------------------------------------------------- EQ

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum FilterType {
    /// Peaking EQ (RBJ "peakingEQ"), uses `gain_db` and `q`.
    Peaking,
    /// Low shelf (RBJ), `q` is the shelf Q (0.7071 = S of 1).
    LowShelf,
    /// High shelf (RBJ), `q` is the shelf Q.
    HighShelf,
    /// 2nd-order low pass, `q` (0.7071 = Butterworth).
    LowPass,
    /// 2nd-order high pass, `q`.
    HighPass,
    /// Band pass, constant 0 dB peak gain.
    BandPass,
    Notch,
    AllPass,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct Band {
    pub kind: FilterType,
    pub freq_hz: f64,
    #[serde(default)]
    pub gain_db: f64,
    #[serde(default = "default_q")]
    pub q: f64,
    #[serde(default = "yes")]
    pub enabled: bool,
}

pub const EQ_PROFILE_VERSION: u32 = 2;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ChannelEq {
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub preamp_db: f64,
    #[serde(default)]
    pub bands: Vec<Band>,
}

impl Default for ChannelEq {
    fn default() -> Self {
        Self {
            enabled: true,
            preamp_db: 0.0,
            bands: Vec::new(),
        }
    }
}

impl ChannelEq {
    pub fn is_active(&self) -> bool {
        self.enabled && (self.preamp_db != 0.0 || self.bands.iter().any(|b| b.enabled))
    }
}

/// Where the 0 dB pivot sits on a tilt EQ.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum TiltPivot {
    /// Anchor the flat bass below `start_hz` (exactly 0 dB at DC).
    Start,
    /// Anchor the flat treble above `end_hz` (exactly 0 dB at Nyquist).
    End,
    /// Anchor 0 dB at the geometric mean `sqrt(start_hz * end_hz)`.
    #[default]
    Center,
    /// Anchor 0 dB at an explicit frequency in Hz.
    Hz(f64),
}

/// Lowest tilt `start_hz` and highest `end_hz` (the audible band). The end
/// is also clamped to `0.45 * fs` at build time.
pub const TILT_MIN_HZ: f64 = 20.0;
pub const TILT_MAX_HZ: f64 = 20_000.0;

fn default_tilt_start_hz() -> f64 {
    TILT_MIN_HZ
}

fn default_tilt_end_hz() -> f64 {
    TILT_MAX_HZ
}

/// Constant-slope (dB/octave) tilt filter: 0 dB below `start_hz`, the slope
/// up to `end_hz`, flat above (sharp corners), shifted so the pivot is 0 dB.
/// `total_db` is the change from `start_hz` to `end_hz`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct TiltConfig {
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slope_db_per_oct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_db: Option<f64>,
    #[serde(default = "default_tilt_start_hz")]
    pub start_hz: f64,
    #[serde(default = "default_tilt_end_hz")]
    pub end_hz: f64,
    #[serde(default)]
    pub pivot: TiltPivot,
}

impl Default for TiltConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            slope_db_per_oct: Some(0.0),
            total_db: None,
            start_hz: default_tilt_start_hz(),
            end_hz: default_tilt_end_hz(),
            pivot: TiltPivot::Center,
        }
    }
}

impl TiltConfig {
    /// Effective slope in dB/oct when exactly one of `slope_db_per_oct` or
    /// `total_db` is set and the band bounds are finite with `start_hz < end_hz`.
    pub fn effective_slope_db_per_oct(&self) -> Option<f64> {
        if !self.start_hz.is_finite()
            || !self.end_hz.is_finite()
            || self.start_hz <= 0.0
            || self.end_hz <= self.start_hz
        {
            return None;
        }
        match (self.slope_db_per_oct, self.total_db) {
            (Some(s), None) if s.is_finite() => Some(s),
            (None, Some(t)) if t.is_finite() => {
                let octaves = (self.end_hz / self.start_hz).log2();
                Some(t / octaves)
            }
            _ => None,
        }
    }

    /// Effective total dB change across `[start_hz, end_hz]`.
    pub fn effective_total_db(&self) -> Option<f64> {
        if !self.start_hz.is_finite()
            || !self.end_hz.is_finite()
            || self.start_hz <= 0.0
            || self.end_hz <= self.start_hz
        {
            return None;
        }
        match (self.slope_db_per_oct, self.total_db) {
            (Some(s), None) if s.is_finite() => {
                let octaves = (self.end_hz / self.start_hz).log2();
                Some(s * octaves)
            }
            (None, Some(t)) if t.is_finite() => Some(t),
            _ => None,
        }
    }

    /// True if the tilt is enabled and has a non-zero slope.
    pub fn is_active(&self) -> bool {
        self.enabled && self.effective_slope_db_per_oct().is_some_and(|s| s != 0.0)
    }
}

/// Rules for the two tilt sections together: a pair must pass
/// [`check_tilt_pair`], and `tilt_high` alone is an error (a treble tilt
/// alone is a single `tilt` with pivot `start`).
pub fn check_tilt_sections(
    low: Option<&TiltConfig>,
    high: Option<&TiltConfig>,
) -> Result<(), String> {
    match (low, high) {
        (Some(low), Some(high)) => check_tilt_pair(low, high),
        (None, Some(_)) => Err(
            "tilt_high needs tilt (the bass section); a treble tilt alone is tilt with pivot \"start\""
                .into(),
        ),
        _ => Ok(()),
    }
}

/// A two-section tilt: the bass band ends at or below the treble band's
/// start, the bass is pivoted at its end and the treble at its start, so the
/// response is exactly 0 dB between the two.
pub fn check_tilt_pair(low: &TiltConfig, high: &TiltConfig) -> Result<(), String> {
    if low.end_hz.is_nan() || high.start_hz.is_nan() || low.end_hz > high.start_hz {
        return Err(format!(
            "tilt_high.start_hz ({}) must be at or above tilt.end_hz ({}): the two tilt bands must not overlap",
            high.start_hz, low.end_hz
        ));
    }
    if low.pivot != TiltPivot::End || high.pivot != TiltPivot::Start {
        return Err(
            "with tilt_high set, tilt.pivot must be \"end\" and tilt_high.pivot \"start\" (0 dB between the two bands)"
                .into(),
        );
    }
    Ok(())
}

/// Bass tone control: an RBJ low shelf at this corner and Q (a gentle,
/// first-order-like shelf, as on some hardware tone controls).
pub const TONE_BASS_HZ: f64 = 140.0;
pub const TONE_BASS_Q: f64 = 0.48;
/// Treble tone control: an RBJ high shelf at this corner and Q.
pub const TONE_TREBLE_HZ: f64 = 4_900.0;
pub const TONE_TREBLE_Q: f64 = 0.49;
/// Largest tone boost or cut, dB (either way). The UI steps by 0.5 dB.
pub const TONE_MAX_DB: f64 = 6.0;

/// Bass and treble knobs: two fixed shelves on every channel, run after the
/// bands of the EQ stage. Not part of the band list. A knob at 0 dB adds no
/// filter, so 0/0 is the same as no `tone` at all.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ToneConfig {
    /// Low shelf gain at [`TONE_BASS_HZ`], dB (±[`TONE_MAX_DB`]).
    #[serde(default)]
    pub bass_db: f64,
    /// High shelf gain at [`TONE_TREBLE_HZ`], dB (±[`TONE_MAX_DB`]).
    #[serde(default)]
    pub treble_db: f64,
}

impl ToneConfig {
    /// The shelves this tone adds, as bands: none for a knob at 0 dB.
    pub fn bands(&self) -> Vec<Band> {
        let mut out = Vec::new();
        if self.bass_db != 0.0 {
            out.push(Band {
                kind: FilterType::LowShelf,
                freq_hz: TONE_BASS_HZ,
                gain_db: self.bass_db,
                q: TONE_BASS_Q,
                enabled: true,
            });
        }
        if self.treble_db != 0.0 {
            out.push(Band {
                kind: FilterType::HighShelf,
                freq_hz: TONE_TREBLE_HZ,
                gain_db: self.treble_db,
                q: TONE_TREBLE_Q,
                enabled: true,
            });
        }
        out
    }

    /// True if either knob is off 0 dB.
    pub fn is_active(&self) -> bool {
        self.bass_db != 0.0 || self.treble_db != 0.0
    }
}

#[derive(Deserialize)]
struct RawEqProfile {
    #[serde(default)]
    name: String,
    #[serde(default)]
    version: u32,
    #[serde(default)]
    preamp_db: f64,
    #[serde(default = "yes")]
    linked_enabled: bool,
    #[serde(default)]
    bands: Vec<Band>,
    #[serde(default)]
    left: Option<ChannelEq>,
    #[serde(default)]
    right: Option<ChannelEq>,
    #[serde(default)]
    tilt: Option<TiltConfig>,
    #[serde(default)]
    tilt_high: Option<TiltConfig>,
    #[serde(default)]
    tone: Option<ToneConfig>,
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(from = "RawEqProfile")]
pub struct EqProfile {
    #[serde(default)]
    pub name: String,
    /// 2 = layered (this layout). Absent/0/1 = legacy (A), migrated on read.
    pub version: u32,
    #[serde(default)]
    pub preamp_db: f64,
    #[serde(default = "yes")]
    pub linked_enabled: bool,
    #[serde(default)]
    pub bands: Vec<Band>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left: Option<ChannelEq>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right: Option<ChannelEq>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tilt: Option<TiltConfig>,
    /// Optional treble section of a two-section tilt ("both"): `tilt` is the
    /// bass section, pivoted at its end, and this one starts at or above
    /// `tilt.end_hz`, pivoted at its start, so the response is exactly 0 dB
    /// between them. The two run in cascade. See [`check_tilt_pair`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tilt_high: Option<TiltConfig>,
    /// Bass and treble knobs (two fixed shelves, every channel).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone: Option<ToneConfig>,
}

impl Default for EqProfile {
    fn default() -> Self {
        Self {
            name: String::new(),
            version: EQ_PROFILE_VERSION,
            preamp_db: 0.0,
            linked_enabled: true,
            bands: Vec::new(),
            left: None,
            right: None,
            tilt: None,
            tilt_high: None,
            tone: None,
        }
    }
}

impl From<RawEqProfile> for EqProfile {
    fn from(raw: RawEqProfile) -> Self {
        if raw.version < EQ_PROFILE_VERSION {
            match raw.right {
                None => EqProfile {
                    name: raw.name,
                    version: EQ_PROFILE_VERSION,
                    preamp_db: raw.preamp_db,
                    linked_enabled: raw.linked_enabled,
                    bands: raw.bands,
                    left: raw.left,
                    right: None,
                    tilt: raw.tilt,
                    tilt_high: raw.tilt_high,
                    tone: raw.tone,
                },
                Some(right) => EqProfile {
                    name: raw.name,
                    version: EQ_PROFILE_VERSION,
                    preamp_db: 0.0,
                    linked_enabled: true,
                    bands: Vec::new(),
                    left: Some(ChannelEq {
                        enabled: true,
                        preamp_db: raw.preamp_db,
                        bands: raw.bands,
                    }),
                    right: Some(right),
                    tilt: raw.tilt,
                    tilt_high: raw.tilt_high,
                    tone: raw.tone,
                },
            }
        } else {
            EqProfile {
                name: raw.name,
                version: raw.version,
                preamp_db: raw.preamp_db,
                linked_enabled: raw.linked_enabled,
                bands: raw.bands,
                left: raw.left,
                right: raw.right,
                tilt: raw.tilt,
                tilt_high: raw.tilt_high,
                tone: raw.tone,
            }
        }
    }
}

impl Serialize for EqProfile {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Out<'a> {
            name: &'a str,
            version: u32,
            preamp_db: f64,
            linked_enabled: bool,
            bands: &'a [Band],
            #[serde(skip_serializing_if = "Option::is_none")]
            left: Option<&'a ChannelEq>,
            #[serde(skip_serializing_if = "Option::is_none")]
            right: Option<&'a ChannelEq>,
            #[serde(skip_serializing_if = "Option::is_none")]
            tilt: Option<&'a TiltConfig>,
            #[serde(skip_serializing_if = "Option::is_none")]
            tilt_high: Option<&'a TiltConfig>,
            #[serde(skip_serializing_if = "Option::is_none")]
            tone: Option<&'a ToneConfig>,
        }
        Out {
            name: &self.name,
            version: EQ_PROFILE_VERSION,
            preamp_db: self.preamp_db,
            linked_enabled: self.linked_enabled,
            bands: &self.bands,
            left: self.left.as_ref(),
            right: self.right.as_ref(),
            tilt: self.tilt.as_ref(),
            tilt_high: self.tilt_high.as_ref(),
            tone: self.tone.as_ref(),
        }
        .serialize(serializer)
    }
}

impl EqProfile {
    pub fn is_active(&self) -> bool {
        self.preamp_db != 0.0
            || (self.linked_enabled && self.bands.iter().any(|b| b.enabled))
            || self.left.as_ref().is_some_and(ChannelEq::is_active)
            || self.right.as_ref().is_some_and(ChannelEq::is_active)
            || self.tilt.as_ref().is_some_and(TiltConfig::is_active)
            || self.tilt_high.as_ref().is_some_and(TiltConfig::is_active)
            || self.tone.as_ref().is_some_and(ToneConfig::is_active)
    }

    /// The tone knobs' shelves (empty when there is no tone or it is 0/0).
    pub fn tone_bands(&self) -> Vec<Band> {
        self.tone
            .as_ref()
            .map(ToneConfig::bands)
            .unwrap_or_default()
    }
}

fn default_q() -> f64 {
    std::f64::consts::FRAC_1_SQRT_2
}

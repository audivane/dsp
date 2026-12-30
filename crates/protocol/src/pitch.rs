//! Pitch and varispeed playback settings.

use super::*;

/// Quality preset for tempo-preserving pitch shifting.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum PitchQuality {
    /// Library default STFT geometry (120 ms window, 30 ms hop) with split computation.
    Low,
    /// Higher overlap (120 ms window, 15 ms hop) with split computation.
    #[default]
    High,
    /// Longest window (240 ms window, 30 ms hop) with split computation.
    Max,
}

/// Tempo-preserving pitch shift configuration.
///
/// Off by default (`cents == 0.0` or `enabled == false`). At most one of
/// `cents` (non-zero), `semitones`, or `reference_hz` + `target_hz` should be
/// set; `effective_cents()` resolves the shift in cents.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct PitchConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Pitch shift in cents (-1200.0 ..= 1200.0).
    #[serde(default)]
    pub cents: f64,
    /// Optional pitch shift in semitones (-12.0 ..= 12.0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semitones: Option<f64>,
    /// Convenience tuning reference frequency in Hz (e.g. 440.0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_hz: Option<f64>,
    /// Convenience tuning target frequency in Hz (e.g. 432.0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_hz: Option<f64>,
    #[serde(default)]
    pub quality: PitchQuality,
    /// Keep the spectral envelope (formants, a voice's character) where it
    /// was while the pitch moves. Costs some CPU (about a sixth more on
    /// average; the worst callback is unchanged).
    #[serde(default)]
    pub preserve_formants: bool,
}

impl Default for PitchConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            cents: 0.0,
            semitones: None,
            reference_hz: None,
            target_hz: None,
            quality: PitchQuality::High,
            preserve_formants: false,
        }
    }
}

impl PitchConfig {
    /// Effective pitch shift in cents.
    pub fn effective_cents(&self) -> f64 {
        if let (Some(ref_hz), Some(tgt_hz)) = (self.reference_hz, self.target_hz)
            && ref_hz > 0.0
            && tgt_hz > 0.0
        {
            1200.0 * (tgt_hz / ref_hz).log2()
        } else if let Some(st) = self.semitones {
            st * 100.0
        } else {
            self.cents
        }
    }

    /// True when pitch shifting is enabled and the effective shift is non-zero.
    pub fn is_active(&self) -> bool {
        self.enabled && self.effective_cents() != 0.0
    }
}

//! Output format, dither and limiter settings.

use super::*;

// ---------------------------------------------------------------- Output

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum DitherKind {
    None,
    /// Triangular PDF, ±1 LSB, with the original generator and full-scale gain.
    #[default]
    Tpdf,
    /// TPDF plus error-feedback noise shaping.
    Shaped,
    /// Triangular PDF with per-channel KISS noise and 1 LSB headroom.
    HeadroomTpdf,
    /// Uniform dither, ±1 LSB; 1 LSB headroom.
    Rectangular,
    /// Gaussian σ = 1/3 LSB, rejected outside ±1 LSB; 1 LSB headroom.
    Gaussian,
    /// Sixth-order high-pass coloured TPDF; 1 LSB headroom.
    HighpassTpdf,
    /// First-order all-pole feedback with half-amplitude TPDF; 4 LSB headroom.
    Feedback1,
    /// Five-tap all-pole feedback with TPDF; 2 LSB headroom.
    Feedback5,
    /// Five integrators, two resonators and TPDF; 4 LSB headroom.
    Resonant5,
    /// Nine integrators, two resonators and TPDF; 4 LSB headroom.
    Resonant9,
    /// Fifteen integrators and TPDF; 16 LSB headroom.
    Integrator15,
}

impl DitherKind {
    /// Explicit fixed-coefficient modes also enable a quantizer-only DSP
    /// path. The original three modes retain their stage-driven bypass rule.
    pub fn enables_processing(self) -> bool {
        !matches!(self, Self::None | Self::Tpdf | Self::Shaped)
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum SampleFormat {
    S16,
    /// 24-bit in a 32-bit container (ALSA S24_LE).
    S24,
    /// Packed 3-byte 24-bit (ALSA S24_3LE).
    S24_3,
    S32,
}

impl SampleFormat {
    /// Number of significant bits the DAC receives.
    pub fn bits(self) -> u32 {
        match self {
            SampleFormat::S16 => 16,
            SampleFormat::S24 | SampleFormat::S24_3 => 24,
            SampleFormat::S32 => 32,
        }
    }

    /// Short display name ("S16", "S24", "S24_3", "S32").
    pub fn name(self) -> &'static str {
        match self {
            SampleFormat::S16 => "S16",
            SampleFormat::S24 => "S24",
            SampleFormat::S24_3 => "S24_3",
            SampleFormat::S32 => "S32",
        }
    }
}

/// Bit depth dither actually targets: the configured `output.bits`, capped at
/// the container width of the negotiated ALSA format (dithering to 24 bits
/// into an S16 device would leave the packer to truncate the low 8 bits).
pub fn effective_dither_bits(configured: u32, format: Option<SampleFormat>) -> u32 {
    match format {
        Some(f) => configured.min(f.bits()),
        None => configured,
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct OutputConfig {
    /// Effective bit depth that dither targets (<= format bits). Many
    /// "32-bit" DACs resolve ~24 bits, so 24 is a sane default.
    #[serde(default = "default_bits")]
    pub bits: u32,
    #[serde(default)]
    pub dither: DitherKind,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            bits: default_bits(),
            dither: DitherKind::Tpdf,
        }
    }
}

// ---------------------------------------------------------------- Limiter

/// The output limiter and the virtual DAC headroom.
///
/// The output limiter always runs last (after Harmonics and the A/B mix) and
/// only keeps the DAC under its ceiling. The virtual DAC headroom is a gain
/// held down for overs from EQ, room correction and the upsampler, learned
/// from the music in 0.5 dB steps (never released mid-stream). It sits where
/// the virtual DAC is: at the start of a Harmonics path (its Source point),
/// or at the chain's end without Harmonics. Where the volume sits before
/// the virtual DAC (no Harmonics, or a Harmonics volume `digital`) the
/// volume covers it: with the volume at least the held amount down, nothing
/// is cut. With a Harmonics volume at a pot, a device's pot or after the
/// path it is a cut that stays, whatever the volume.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum LimiterMode {
    /// No limiter, no virtual DAC headroom (the bit-exact path's setting).
    #[default]
    Off,
    /// The output limiter alone.
    Limit,
    /// The output limiter and the virtual DAC headroom.
    AutoHeadroom,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(default)]
pub struct LimiterConfig {
    pub mode: LimiterMode,
    /// Post-volume ceiling immediately before quantization, -6..=0 dBFS.
    pub ceiling_dbfs: f64,
    /// Total stage delay, 5..=20 ms (rounded up to whole frames).
    pub lookahead_ms: f64,
    /// Gain release time constant, 10..=2000 ms.
    pub release_ms: f64,
}

impl Default for LimiterConfig {
    fn default() -> Self {
        Self {
            mode: LimiterMode::AutoHeadroom,
            ceiling_dbfs: -0.5,
            lookahead_ms: 5.0,
            release_ms: 100.0,
        }
    }
}

impl LimiterConfig {
    pub fn validate(&self) -> Result<(), String> {
        for (name, value, min, max) in [
            ("ceiling_dbfs", self.ceiling_dbfs, -6.0, 0.0),
            ("lookahead_ms", self.lookahead_ms, 5.0, 20.0),
            ("release_ms", self.release_ms, 10.0, 2000.0),
        ] {
            if !value.is_finite() || !(min..=max).contains(&value) {
                return Err(format!(
                    "limiter.{name} must be finite and in {min}..={max}"
                ));
            }
        }
        Ok(())
    }
}

/// Limiter telemetry. From the engine, per block: events since the last
/// block (headroom steps in `auto_headroom`, limiting onsets in `limit`) and
/// the largest gain reduction of that block. In `meters` the daemon reports
/// the running event total and the largest reduction of the report window.
/// `headroom_db` is the virtual DAC headroom applied now, the cut heard
/// (after what the volume covers where it sits before the virtual DAC; the
/// whole need with a Harmonics volume after the Source point);
/// `learned_db` is what the music asked for before the volume.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(default)]
pub struct LimiterStatus {
    pub active: bool,
    pub headroom_db: f64,
    pub learned_db: f64,
    pub gain_reduction_db: f64,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub events: u64,
}

fn default_bits() -> u32 {
    24
}

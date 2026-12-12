//! Chain configuration: convolution stages and DC blocking.

use super::*;

// ---------------------------------------------------------------- Convolution

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ConvolutionConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// WAV impulse response: mono (applied to every channel) or one channel
    /// per output channel. Resampled offline when its rate differs. Empty
    /// (and may be left out) for a `matrix` item.
    #[serde(default)]
    pub ir_path: PathBuf,
    #[serde(default)]
    pub gain_db: f64,
    /// A FIR matrix in place of `ir_path`: `out_j = Σ_i F_ji * in_i` over
    /// the chain's channels, one entry per non-zero filter (an output with
    /// no entry is silent). `gain_db` above scales every entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matrix: Option<Vec<MatrixEntry>>,
    /// The item the loaded room calibration installed (`bundle_load`; left
    /// out when `false`). The daemon keeps it in place across convolution
    /// edits and preset loads, and only `bundle_unload` removes it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
    pub calibration: bool,
    /// Shared start removed from the native WAVs of a calibration item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub ir_lead: Option<CalibrationIrLead>,
}

/// A bundle's common IR advance, in frames on the common native grid.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct CalibrationIrLead {
    pub frames: u32,
    pub rate: u32,
}

impl CalibrationIrLead {
    pub fn frames_exact(self, rate: u32) -> Option<usize> {
        let num = u64::from(self.frames) * u64::from(rate);
        let den = u64::from(self.rate);
        (den != 0 && num.is_multiple_of(den))
            .then(|| usize::try_from(num / den).ok())
            .flatten()
    }

    pub fn seconds(self) -> f64 {
        f64::from(self.frames) / f64::from(self.rate.max(1))
    }
}

/// One filter of a convolution matrix: `ir_path` from input channel `in`
/// to output channel `out`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct MatrixEntry {
    #[serde(rename = "in")]
    pub input: usize,
    #[serde(rename = "out")]
    pub output: usize,
    /// WAV impulse response, resampled offline when its rate differs.
    pub ir_path: PathBuf,
    /// Which channel of the WAV to use (0-based); left out, the file must
    /// be mono.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<usize>,
    #[serde(default)]
    pub gain_db: f64,
    /// Digest of the decoded WAV used to calculate a calibration IR lead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub ir_digest: Option<String>,
}

// ---------------------------------------------------------------- DC block

pub const DC_BLOCK_CUTOFF_MIN_HZ: f64 = 1.0;
pub const DC_BLOCK_CUTOFF_MAX_HZ: f64 = 20.0;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct DcBlockConfig {
    #[serde(default = "yes")]
    pub enabled: bool,
    /// High-pass cutoff frequency in Hz (1..=20).
    #[serde(default = "default_dc_block_cutoff_hz")]
    pub cutoff_hz: f64,
}

impl Default for DcBlockConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            cutoff_hz: default_dc_block_cutoff_hz(),
        }
    }
}

impl DcBlockConfig {
    pub fn is_active(&self) -> bool {
        self.enabled
    }
}

fn default_dc_block_cutoff_hz() -> f64 {
    5.0
}

// ---------------------------------------------------------------- Chain

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ChainConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dc_block: Option<DcBlockConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crossfeed: Option<CrossfeedConfig>,
    #[serde(default)]
    pub limiter: LimiterConfig,
    #[serde(default)]
    pub eq: Option<EqProfile>,
    #[serde(default, deserialize_with = "deserialize_conv_list")]
    pub convolution: Vec<ConvolutionConfig>,
    #[serde(default)]
    pub pitch: PitchConfig,
    #[serde(default)]
    pub upsampler: UpsamplerConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harmonics: Option<HarmonicsConfig>,
    #[serde(default)]
    pub output: OutputConfig,
}

/// Deserialize a convolution list from `null`, a single [`ConvolutionConfig`]
/// object, or an array of [`ConvolutionConfig`] objects.
pub fn deserialize_conv_list<'de, D>(deserializer: D) -> Result<Vec<ConvolutionConfig>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct ConvListVisitor;

    impl<'de> serde::de::Visitor<'de> for ConvListVisitor {
        type Value = Vec<ConvolutionConfig>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("null, a convolution config object, or an array of convolution configs")
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }

        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }

        fn visit_some<D2: serde::Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> Result<Self::Value, D2::Error> {
            deserializer.deserialize_any(self)
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0));
            while let Some(item) = seq.next_element()? {
                out.push(item);
            }
            Ok(out)
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
            let one =
                ConvolutionConfig::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
            Ok(vec![one])
        }
    }

    deserializer.deserialize_any(ConvListVisitor)
}

impl ChainConfig {
    /// Whether the output limiter runs: always, unless `mode` is `off`.
    pub fn limiter_runs(&self) -> bool {
        self.limiter.mode != crate::LimiterMode::Off
    }

    /// Every stage off and the limiter off: a chain that changes nothing
    /// ([`Self::is_passthrough`]). The default config instead runs the
    /// limiter in `auto_headroom`.
    pub fn neutral() -> Self {
        Self {
            limiter: LimiterConfig {
                mode: LimiterMode::Off,
                ..LimiterConfig::default()
            },
            ..Self::default()
        }
    }

    /// True when no stage changes the signal (DC block/crossfeed/EQ/
    /// convolution/pitch/harmonics absent or disabled, no upsampling,
    /// explicit fixed-coefficient dither). The engine then
    /// uses the bit-exact path.
    pub fn is_passthrough(&self) -> bool {
        let dc_block_active = self.dc_block.as_ref().is_some_and(DcBlockConfig::is_active);
        let crossfeed_active = self
            .crossfeed
            .as_ref()
            .is_some_and(CrossfeedConfig::is_active);
        let eq_active = self.eq.as_ref().is_some_and(EqProfile::is_active);
        let conv_active = self.convolution.iter().any(|c| c.enabled);
        let harmonics_active = self
            .harmonics
            .as_ref()
            .is_some_and(HarmonicsConfig::is_active);
        !dc_block_active
            && !crossfeed_active
            && !eq_active
            && !conv_active
            && !self.pitch.is_active()
            && !harmonics_active
            && self.limiter.mode == LimiterMode::Off
            && matches!(self.upsampler.target, RateTarget::Off)
            && !self.output.dither.enables_processing()
    }
}

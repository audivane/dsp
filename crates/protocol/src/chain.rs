//! Chain configuration and convolution stages.

use super::*;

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

/// Desktop Speaker Lab playback. The daemon derives `compensated` from
/// the coefficient file so a baked destination cannot be applied twice.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SpeakerConfig {
    pub enabled: bool,
    pub path: String,
    pub drive_db: f64,
    pub trim_db: f64,
    #[serde(default, skip_serializing_if = "unity_db")]
    #[cfg_attr(feature = "ts", ts(as = "Option<f64>", optional))]
    pub woofer_db: f64,
    #[serde(default, skip_serializing_if = "unity_db")]
    #[cfg_attr(feature = "ts", ts(as = "Option<f64>", optional))]
    pub tweeter_db: f64,
    #[serde(default)]
    pub compensated: bool,
}

fn unity_db(db: &f64) -> bool {
    *db == 0.0
}

impl SpeakerConfig {
    pub fn validate_driver_gains(woofer_db: f64, tweeter_db: f64) -> Result<(), String> {
        for (driver, db) in [("woofer", woofer_db), ("tweeter", tweeter_db)] {
            if !(-24.0..=6.0).contains(&db) {
                return Err(format!(
                    "Speaker {driver} gain must be between -24 and +6 dB"
                ));
            }
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.path.trim().is_empty() || self.path.contains('\0') {
            return Err("Select a Speaker Lab coefficient file".into());
        }
        if !(-36.0..=0.0).contains(&self.drive_db) {
            return Err("Speaker drive must be between -36 and 0 dB".into());
        }
        if !(-60.0..=0.0).contains(&self.trim_db) {
            return Err("Speaker trim must be between -60 and 0 dB".into());
        }
        Self::validate_driver_gains(self.woofer_db, self.tweeter_db)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct ChainConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub codec: Option<CodecConfig>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub speaker: Option<SpeakerConfig>,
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

    /// True when no stage changes the signal (crossfeed/EQ/
    /// convolution/pitch/codec/speaker/harmonics absent or disabled, no upsampling,
    /// explicit fixed-coefficient dither). The engine then
    /// uses the bit-exact path.
    pub fn is_passthrough(&self) -> bool {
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
        !self.codec.is_some_and(|c| c.enabled)
            && !crossfeed_active
            && !eq_active
            && !conv_active
            && !self.pitch.is_active()
            && !self.speaker.as_ref().is_some_and(|s| s.enabled)
            && !harmonics_active
            && self.limiter.mode == LimiterMode::Off
            && matches!(self.upsampler.target, RateTarget::Off)
            && !self.output.dither.enables_processing()
    }
}

#[cfg(test)]
mod speaker_tests {
    use super::*;
    use crate::ipc::Call;
    use serde_json::json;

    #[test]
    fn speaker_driver_gains_are_optional_compact_and_bounded() {
        let legacy = json!({"enabled":true,"path":"fit.json","drive_db":0.0,"trim_db":0.0,"compensated":false});
        let mut model: SpeakerConfig = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!((model.woofer_db, model.tweeter_db), (0., 0.));
        assert_eq!(serde_json::to_value(&model).unwrap(), legacy);
        model.woofer_db = -24.;
        model.tweeter_db = 6.;
        model.validate().unwrap();
        let wire = serde_json::to_value(&model).unwrap();
        assert_eq!(
            serde_json::from_value::<SpeakerConfig>(wire).unwrap(),
            model
        );
        for bad in [-24.01, 6.01, f64::NAN, f64::INFINITY] {
            assert!(SpeakerConfig::validate_driver_gains(bad, 0.).is_err());
            assert!(SpeakerConfig::validate_driver_gains(0., bad).is_err());
        }
    }

    #[test]
    fn local_speaker_is_opt_in_and_clearable() {
        let mut chain = ChainConfig::neutral();
        assert!(chain.is_passthrough());
        assert!(
            serde_json::to_value(&chain)
                .unwrap()
                .get("speaker")
                .is_none()
        );
        let path = "monitor.json";
        let params = json!({"enabled":true,"path":path,"drive_db":-6.0,"trim_db":-24.0});
        let call: Call =
            serde_json::from_value(json!({"method":"set_speaker","params":params})).unwrap();
        let Call::SetSpeaker(Some(mut model)) = call else {
            panic!()
        };
        assert!(!model.compensated);
        assert!(model.validate().is_ok());
        chain.speaker = Some(model.clone());
        assert!(!chain.is_passthrough());
        chain.speaker.as_mut().unwrap().enabled = false;
        assert!(chain.is_passthrough());
        model.trim_db = f64::NAN;
        assert!(model.validate().is_err());
        model.trim_db = 0.;
        model.drive_db = 0.5;
        assert!(model.validate().is_err());
        assert_eq!(
            serde_json::from_value::<Call>(json!({"method":"set_speaker","params":null})).unwrap(),
            Call::SetSpeaker(None)
        );
    }
}

#[cfg(test)]
mod codec_tests {
    use super::*;
    use crate::ipc::{Call, Preset, PresetPart};
    use serde_json::json;

    #[test]
    fn codec_wire_bounds_passthrough_and_output_preset() {
        let default = ChainConfig::neutral();
        let legacy = serde_json::to_value(&default).unwrap();
        assert!(legacy.get("codec").is_none());
        let mut chain: ChainConfig = serde_json::from_value(legacy).unwrap();
        assert!(chain.is_passthrough());
        let mut codec = CodecConfig {
            kind: LiveCodec::Opus,
            enabled: true,
            kbps: 128,
        };
        for kbps in [31, 32, 256, 257] {
            codec.kbps = kbps;
            assert_eq!(codec.validate().is_ok(), matches!(kbps, 32 | 256));
        }
        codec.kbps = 128;
        let wire = json!({"method":"set_codec","params":{"enabled":true,"kbps":128}});
        assert_eq!(
            serde_json::from_value::<Call>(wire).unwrap(),
            Call::SetCodec(Some(codec))
        );
        let clear = json!({"method":"set_codec","params":null});
        assert_eq!(
            serde_json::from_value::<Call>(clear).unwrap(),
            Call::SetCodec(None)
        );
        chain.codec = Some(codec);
        assert!(!chain.is_passthrough());
        let preset = Preset::for_part("Opus", PresetPart::Output, chain.clone());
        assert!(!preset.matches(&default));
        assert_eq!(preset.apply_to(&default), chain);
        chain.codec.as_mut().unwrap().enabled = false;
        assert!(chain.is_passthrough());
    }
}

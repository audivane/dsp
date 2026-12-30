use serde::{Deserialize, Serialize};

/// In-process stereo loopback at the input of each 48 kHz chain.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum LiveCodec {
    #[default]
    Opus,
    Lc3,
    Pcm16,
    Sbc,
    Aptx,
    AptxHd,
    Ldac,
    Aac,
    Mp3,
    Mp2,
    OggVorbis,
}

impl LiveCodec {
    fn is_default(&self) -> bool {
        *self == Self::Opus
    }

    /// IDs in the private Linux codec library. Only these use a worker.
    pub const fn worker_id(self) -> Option<i32> {
        match self {
            Self::Aac => Some(1),
            Self::Mp3 => Some(2),
            Self::Mp2 => Some(3),
            Self::OggVorbis => Some(4),
            _ => None,
        }
    }

    /// Frames per inline packet. Other stages have no inline encoder burst.
    pub const fn packet_frames(self) -> Option<usize> {
        match self {
            Self::Opus => Some(240),
            Self::Lc3 => Some(480),
            Self::Pcm16 | Self::Aac | Self::Mp3 | Self::Mp2 | Self::OggVorbis => None,
            Self::Aptx | Self::AptxHd => Some(4),
            Self::Sbc | Self::Ldac => Some(128),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(deny_unknown_fields)]
pub struct CodecConfig {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "LiveCodec::is_default")]
    #[cfg_attr(feature = "ts", ts(as = "Option<LiveCodec>", optional))]
    pub kind: LiveCodec,
    /// Total stereo bitrate, including both LC3 channels.
    pub kbps: u32,
}

impl CodecConfig {
    pub fn validate(&self) -> Result<(), String> {
        use LiveCodec::*;
        let valid = match self.kind {
            Opus => (32..=256).contains(&self.kbps),
            Lc3 => matches!(self.kbps, 32 | 48 | 64 | 96 | 128 | 160 | 192 | 256 | 320),
            Pcm16 => self.kbps == 1536,
            Sbc => matches!(self.kbps, 96 | 128 | 160 | 192 | 256 | 320),
            Aptx => self.kbps == 384,
            AptxHd => self.kbps == 576,
            Ldac => matches!(self.kbps, 330 | 660 | 990),
            Aac => matches!(self.kbps, 48 | 64 | 80 | 96 | 128 | 160 | 192 | 256 | 320),
            Mp3 | OggVorbis => matches!(self.kbps, 64 | 96 | 128 | 160 | 192 | 256 | 320),
            Mp2 => matches!(self.kbps, 64 | 96 | 128 | 160 | 192 | 224 | 256 | 320 | 384),
        };
        if valid {
            Ok(())
        } else {
            Err(format!(
                "Unsupported {:?} stereo bitrate: {} kbps",
                self.kind, self.kbps
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::AbB;
    use serde_json::json;

    #[test]
    fn legacy_complete_patch_stays_opus_while_partial_patches_follow_a() {
        for fields in [
            json!({"enabled":true,"kbps":96}),
            json!({"enabled":false}),
            json!({"kbps":192}),
            json!({"kind":"lc3","enabled":true,"kbps":128}),
        ] {
            let wire = serde_json::to_value(AbB::Patch(json!({"codec":fields}))).unwrap();
            let AbB::Patch(patch) = serde_json::from_value(wire).unwrap() else {
                panic!()
            };
            if fields.get("enabled").is_some()
                && fields.get("kbps").is_some()
                && fields.get("kind").is_none()
            {
                assert_eq!(patch["codec"]["kind"], "opus");
            } else {
                assert_eq!(patch["codec"], fields);
            }
        }
    }

    #[test]
    fn reject_invalid_rate_for_each_kind() {
        use LiveCodec::*;
        for (kind, kbps) in [
            (Opus, 96),
            (Pcm16, 1536),
            (Lc3, 128),
            (Sbc, 320),
            (Aptx, 384),
            (AptxHd, 576),
            (Ldac, 990),
            (Aac, 80),
            (Mp3, 128),
            (Mp2, 384),
            (OggVorbis, 160),
        ] {
            let cfg = CodecConfig {
                enabled: true,
                kind,
                kbps,
            };
            cfg.validate().unwrap();
            assert!(CodecConfig { kbps: 0, ..cfg }.validate().is_err());
            assert_eq!(
                serde_json::from_value::<CodecConfig>(serde_json::to_value(cfg).unwrap()).unwrap(),
                cfg
            );
        }
    }
}

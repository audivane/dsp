//! Stored presets and preset state.

use super::*;

// ---------------------------------------------------------------- presets

/// A part of chain A that a page's preset picker saves and loads on its own,
/// one per page of the app's signal path.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum PresetPart {
    /// `chain.eq`: bands, L/R sections, preamp, tilt and tone.
    Eq,
    /// `chain.convolution`.
    Convolution,
    /// Stereo image: `chain.crossfeed` (crossfeed and width).
    Stereo,
    /// `chain.harmonics`.
    Harmonics,
    /// `chain.upsampler` (target, filter preset or design).
    Upsampling,
    /// The output-side pages together: `chain.dc_block`, `chain.pitch`,
    /// `chain.limiter` and `chain.output` (headroom, bits and dither).
    Output,
}

impl PresetPart {
    /// Every part, in signal-path order of the app's pages.
    pub const ALL: [PresetPart; 6] = [
        Self::Stereo,
        Self::Eq,
        Self::Convolution,
        Self::Upsampling,
        Self::Harmonics,
        Self::Output,
    ];

    /// The wire name (`eq`, `output`, …).
    pub fn name(self) -> &'static str {
        match self {
            Self::Eq => "eq",
            Self::Convolution => "convolution",
            Self::Stereo => "stereo",
            Self::Harmonics => "harmonics",
            Self::Upsampling => "upsampling",
            Self::Output => "output",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|part| part.name() == name)
    }

    /// The chain JSON this part owns: `(key, None)` for a whole top-level
    /// key, `(key, Some(field))` for one field of it.
    pub fn json_paths(self) -> &'static [(&'static str, Option<&'static str>)] {
        match self {
            Self::Eq => &[("eq", None)],
            Self::Convolution => &[("convolution", None)],
            Self::Stereo => &[("crossfeed", None)],
            Self::Harmonics => &[("harmonics", None)],
            Self::Upsampling => &[("upsampler", None)],
            Self::Output => &[
                ("dc_block", None),
                ("pitch", None),
                ("limiter", None),
                ("output", None),
            ],
        }
    }

    /// Copy this part of `from` into `to`, leaving the rest of `to` alone.
    pub fn copy(self, from: &ChainConfig, to: &mut ChainConfig) {
        match self {
            Self::Eq => to.eq = from.eq.clone(),
            Self::Convolution => {
                // The room calibration's item stays: it belongs to the
                // room, not to the preset.
                let kept = to.convolution.iter().filter(|c| c.calibration).cloned();
                let mut list: Vec<_> = from
                    .convolution
                    .iter()
                    .filter(|c| !c.calibration)
                    .cloned()
                    .collect();
                list.extend(kept);
                to.convolution = list;
            }
            Self::Stereo => to.crossfeed = from.crossfeed.clone(),
            Self::Harmonics => to.harmonics = from.harmonics.clone(),
            Self::Upsampling => to.upsampler = from.upsampler.clone(),
            Self::Output => {
                to.dc_block = from.dc_block;
                to.pitch = from.pitch.clone();
                to.limiter = from.limiter.clone();
                to.output = from.output;
            }
        }
    }

    /// Whether `a` and `b` agree on this part.
    pub fn same(self, a: &ChainConfig, b: &ChainConfig) -> bool {
        match self {
            Self::Eq => a.eq == b.eq,
            Self::Convolution => {
                let own = |c: &&ConvolutionConfig| !c.calibration;
                a.convolution
                    .iter()
                    .filter(own)
                    .eq(b.convolution.iter().filter(own))
            }
            Self::Stereo => a.crossfeed == b.crossfeed,
            Self::Harmonics => a.harmonics == b.harmonics,
            Self::Upsampling => a.upsampler == b.upsampler,
            Self::Output => {
                a.dc_block == b.dc_block
                    && a.pitch == b.pitch
                    && a.limiter == b.limiter
                    && a.output == b.output
            }
        }
    }
}

/// Preset envelope, on disk and on the wire:
/// `{ "version": 1, "name": …, "part"?: …, "parts"?: […], "chain": … }`.
///
/// A preset holds parts of chain A's signal path. A page's preset has
/// `part` (and only that part's keys in `chain`); a global preset has
/// `parts`, the parts it holds, or none for every part (every file written
/// before parts existed). Device, routing, rate policy and A/B are machine
/// settings and never part of a preset. Keys of `chain` outside the parts
/// held are left out of the file and read back as defaults: only
/// [`Preset::covers`] is ever applied.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct Preset {
    #[serde(default = "preset_version")]
    pub version: u32,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub part: Option<PresetPart>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub parts: Option<Vec<PresetPart>>,
    pub chain: ChainConfig,
}

fn preset_version() -> u32 {
    1
}

impl Preset {
    /// A global preset holding every part.
    pub fn new(name: impl Into<String>, chain: ChainConfig) -> Self {
        Self {
            version: preset_version(),
            name: name.into(),
            part: None,
            parts: None,
            chain,
        }
    }

    /// A page's preset holding `part` only.
    pub fn for_part(name: impl Into<String>, part: PresetPart, chain: ChainConfig) -> Self {
        Self {
            part: Some(part),
            ..Self::new(name, chain)
        }
    }

    /// The parts this preset holds, in [`PresetPart::ALL`] order.
    pub fn covers(&self) -> Vec<PresetPart> {
        match (&self.part, &self.parts) {
            (Some(part), _) => vec![*part],
            (None, Some(parts)) => PresetPart::ALL
                .into_iter()
                .filter(|part| parts.contains(part))
                .collect(),
            (None, None) => PresetPart::ALL.to_vec(),
        }
    }

    /// `chain` with this preset's parts applied, the rest as it was.
    pub fn apply_to(&self, chain: &ChainConfig) -> ChainConfig {
        let mut out = chain.clone();
        for part in self.covers() {
            part.copy(&self.chain, &mut out);
        }
        out
    }

    /// Whether `chain` matches this preset on every part it holds.
    pub fn matches(&self, chain: &ChainConfig) -> bool {
        self.covers()
            .into_iter()
            .all(|part| part.same(&self.chain, chain))
    }
}

/// One entry of [`Call::ListPresets`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct PresetInfo {
    pub name: String,
    /// The page this preset belongs to; absent for a global preset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub part: Option<PresetPart>,
    /// The parts it holds (one for a page's preset).
    #[serde(default)]
    pub parts: Vec<PresetPart>,
    /// File modification time, unix seconds (0 when unknown).
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub modified_unix: u64,
    /// Number of EQ bands in the preset.
    pub bands: u32,
    /// Number of convolution impulse responses in the preset.
    pub convolution: u32,
}

/// The active preset, as reported by [`Status::preset`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct PresetState {
    pub name: String,
    /// Chain A differs from the saved preset on a part it holds.
    pub modified: bool,
}

/// A page's active preset, as reported by [`Status::part_presets`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct PartPresetState {
    pub part: PresetPart,
    pub name: String,
    /// Chain A's part differs from the saved one.
    pub modified: bool,
}

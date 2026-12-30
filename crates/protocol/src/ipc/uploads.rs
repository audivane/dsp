//! Uploaded files in `<data>/files/` and what keeps them needed.

use super::*;
use std::path::PathBuf;

/// The uploads folders under `<data>/files/`.
pub const UPLOAD_KINDS: [&str; 3] = ["ir", "binaural", "room"];

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum UploadKind {
    Ir,
    Binaural,
    Room,
}

impl UploadKind {
    pub const ALL: [Self; 3] = [Self::Ir, Self::Binaural, Self::Room];

    pub fn name(self) -> &'static str {
        match self {
            Self::Ir => "ir",
            Self::Binaural => "binaural",
            Self::Room => "room",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }
}

/// Why an upload is needed: a live configuration reference or a preset.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum UploadUseKind {
    /// A chain convolution item (`ir_path` or a matrix entry).
    Convolution,
    /// A crossfeed binaural file.
    Crossfeed,
    /// A/B side B's materialized chain.
    AbB,
    /// A follower's materialized chain (`detail`: the device).
    Follower,
    /// The loaded room calibration (manifest, parts and saved restores).
    Calibration,
    /// A/B side B's own room calibration (manifest and master part).
    CalibrationB,
    /// A stored preset names the file (`detail`: the preset name).
    Preset,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct UploadUse {
    pub kind: UploadUseKind,
    /// The device of a follower use, or the name of a preset use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub detail: Option<String>,
}

/// One finished upload: a file in `ir` or `binaural`, or a room bundle
/// folder in `room` (`files` counts its files and `label` is the manifest's).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct UploadEntry {
    pub kind: UploadKind,
    pub name: String,
    pub path: PathBuf,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub bytes: u64,
    pub files: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub label: Option<String>,
    pub uses: Vec<UploadUse>,
}

/// `uploads_list`: the uploads folder and everything finished in it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct UploadsList {
    pub folder: PathBuf,
    pub entries: Vec<UploadEntry>,
}

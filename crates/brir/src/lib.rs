//! Binaural impulse response loading for the crossfeed's `binaural` mode.
//!
//! Two file families, both read here (off the audio thread, at chain build):
//!
//! - **SOFA** (AES69, netCDF4/HDF5), read with the pure-Rust
//!   [`hdf5_reader`] (no libhdf5). Conventions handled:
//!   `SimpleFreeFieldHRIR` (a grid of source positions, one HRIR pair each),
//!   `SingleRoomSRIR` (a grid of source positions, exactly two receivers: the
//!   two ears) and `MultiSpeakerBRIR` (several emitters, one head orientation
//!   each; the two speakers are the emitters nearest the requested angles, the
//!   measurement is the listener facing front). The measurement nearest each
//!   requested speaker angle is used; the positions used and their angular
//!   distance are reported.
//! - **WAV**: a four-channel BRIR or HRIR pair in LL, LR, RL, RR order
//!   (source first, ear second), a 14-channel HeSuVi `hesuvi.wav` (the order
//!   HeSuVi documents: FL-L, FL-R, SL-L, SL-R, BL-L, BL-R, FC-L, FR-R, FR-L,
//!   SR-R, SR-L, BR-R, BR-L, FC-R) or Impulcifer's 16-channel `hrir.wav`
//!   (FL-L, FL-R, FR-L, FR-R, FC-L, FC-R, LFE-L, LFE-R, BL-L, BL-R, BR-L,
//!   BR-R, SL-L, SL-R, SR-L, SR-R). Only the front left/right pair is used for
//!   stereo; the other speakers' responses are ignored.
//!
//! The result is a [`BinauralSet`] at the file's rate; dsp-core resamples it
//! to the stream rate (the same `resample_ir` as the convolution IRs) and
//! applies the level rule. No headphone compensation is applied in this step.
//!
//! Refused, with the reason: a set whose left and right speakers both pick
//! the same measurement (the image would collapse to mono), a pick more than
//! [`MAX_PICK_DEG`] from the angle asked for, a `SingleRoomSRIR` without
//! exactly two receivers (its two ears would be a guess), and a response with
//! a non-finite tap (a NaN or an infinity would poison the stage's output).

mod sofa;
mod wav;

use audivane_dsp_core::stereo::binaural::BinauralSet;
use std::fmt;
use std::path::{Path, PathBuf};

/// The most a chosen position may miss the angle asked for, degrees: past
/// it the set has nothing like a pair of speakers at that angle.
pub const MAX_PICK_DEG: f64 = 15.0;

/// Which speaker angles to pick from a set, degrees. The left speaker is at
/// `+azimuth` (SOFA azimuths run counterclockwise from the front).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Angles {
    pub azimuth_deg: f64,
    pub elevation_deg: f64,
}

impl Default for Angles {
    fn default() -> Self {
        Self {
            azimuth_deg: 30.0,
            elevation_deg: 0.0,
        }
    }
}

/// Why a file could not be loaded.
#[derive(Clone, Debug, PartialEq)]
pub struct BrirError {
    pub path: PathBuf,
    pub message: String,
}

impl BrirError {
    fn new(path: &Path, message: impl Into<String>) -> Self {
        Self {
            path: path.to_path_buf(),
            message: message.into(),
        }
    }
}

impl fmt::Display for BrirError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.message)
    }
}

impl std::error::Error for BrirError {}

pub type Result<T> = std::result::Result<T, BrirError>;

/// Load the four responses at `angles` from a SOFA or binaural WAV file.
/// Off the audio thread.
pub fn load(path: &Path, angles: Angles) -> Result<BinauralSet> {
    if !angles.azimuth_deg.is_finite() || angles.azimuth_deg <= 0.0 {
        return Err(BrirError::new(
            path,
            "the speaker azimuth must be positive (each side of the centre)",
        ));
    }
    if !angles.elevation_deg.is_finite() {
        return Err(BrirError::new(path, "the speaker elevation must be finite"));
    }
    if !std::fs::metadata(path)
        .map_err(|e| BrirError::new(path, format!("could not open the file: {e}")))?
        .is_file()
    {
        return Err(BrirError::new(path, "expected a regular file"));
    }
    let mut head = [0u8; 8];
    let file = std::fs::File::open(path)
        .map_err(|e| BrirError::new(path, format!("could not open the file: {e}")))?;
    use std::io::Read;
    let mut file = file;
    let n = file
        .read(&mut head)
        .map_err(|e| BrirError::new(path, format!("could not read the file: {e}")))?;
    if n >= 8 && head == [0x89, b'H', b'D', b'F', 0x0D, 0x0A, 0x1A, 0x0A] {
        return sofa::load(path, angles);
    }
    if n >= 4 && &head[..4] == b"RIFF" {
        return wav::load(path, angles);
    }
    Err(BrirError::new(
        path,
        "not a SOFA (HDF5) or WAV file; expected one of those",
    ))
}

/// The native sample rate and response length (taps) of a SOFA or WAV file,
/// from its header only: what the CPU admission prices. For a SOFA file the
/// `Data.IR` time dimension (N); for a WAV its frame count.
pub fn taps(path: &Path) -> Result<(u32, usize)> {
    let mut head = [0u8; 8];
    let mut file = std::fs::File::open(path)
        .map_err(|e| BrirError::new(path, format!("could not open the file: {e}")))?;
    use std::io::Read;
    let n = file
        .read(&mut head)
        .map_err(|e| BrirError::new(path, format!("could not read the file: {e}")))?;
    if n >= 8 && head == [0x89, b'H', b'D', b'F', 0x0D, 0x0A, 0x1A, 0x0A] {
        return sofa::taps(path);
    }
    if n >= 4 && &head[..4] == b"RIFF" {
        return wav::taps(path);
    }
    Err(BrirError::new(
        path,
        "not a SOFA (HDF5) or WAV file; expected one of those",
    ))
}

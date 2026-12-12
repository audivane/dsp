use super::{Angles, BrirError, Result};
use audivane_dsp_core::stereo::binaural::{BinauralPosition, BinauralSet};
use hound::{SampleFormat, WavReader};
use std::path::Path;

pub(super) fn taps(path: &Path) -> Result<(u32, usize)> {
    let reader = WavReader::open(path)
        .map_err(|e| BrirError::new(path, format!("could not open the WAV: {e}")))?;
    let spec = reader.spec();
    let frames = reader.duration() as usize;
    Ok((spec.sample_rate, frames))
}

/// HeSuVi's front left speaker is in channels 0 and 1 (left and right ear).
/// The front right speaker is in channels 8 and 7 (left and right ear).
const HESUVI_14: (usize, usize, usize, usize) = (0, 1, 8, 7);
/// Impulcifer's 16-channel `hrir.wav`: FL-L, FL-R, FR-L, FR-R.
const IMPULCIFER_16: (usize, usize, usize, usize) = (0, 1, 2, 3);

pub(super) fn load(path: &Path, angles: Angles) -> Result<BinauralSet> {
    let mut reader = WavReader::open(path)
        .map_err(|e| BrirError::new(path, format!("could not open the WAV: {e}")))?;
    let spec = reader.spec();
    let channels = spec.channels as usize;
    let (order, source) = match channels {
        14 => (HESUVI_14, "HeSuVi 14-channel WAV".to_string()),
        16 => (IMPULCIFER_16, "Impulcifer 16-channel WAV".to_string()),
        n => {
            return Err(BrirError::new(
                path,
                format!(
                    "the WAV has {n} channels; expected 14 (HeSuVi hesuvi.wav) or 16 \
                     (Impulcifer hrir.wav)"
                ),
            ));
        }
    };
    if spec.sample_rate == 0 {
        return Err(BrirError::new(path, "the WAV has a 0 Hz sample rate"));
    }
    let mut all: Vec<Vec<f64>> = vec![Vec::new(); channels];
    match spec.sample_format {
        SampleFormat::Float => {
            for (idx, sample) in reader.samples::<f32>().enumerate() {
                let s = sample
                    .map_err(|e| BrirError::new(path, format!("could not read the WAV: {e}")))?;
                let v = f64::from(s);
                if !v.is_finite() {
                    return Err(BrirError::new(
                        path,
                        format!(
                            "the WAV has a non-finite sample (channel {}, frame {}): a NaN or an \
                             infinity in a response would poison the stage's output",
                            idx % channels,
                            idx / channels
                        ),
                    ));
                }
                all[idx % channels].push(v);
            }
        }
        SampleFormat::Int => {
            let bits = spec.bits_per_sample.clamp(1, 32);
            let denom = if bits == 32 {
                2_147_483_648.0_f64
            } else {
                f64::from(1u32 << (bits - 1))
            };
            for (idx, sample) in reader.samples::<i32>().enumerate() {
                let s = sample
                    .map_err(|e| BrirError::new(path, format!("could not read the WAV: {e}")))?;
                all[idx % channels].push(f64::from(s) / denom);
            }
        }
    }
    if all.iter().any(Vec::is_empty) {
        return Err(BrirError::new(path, "the WAV holds no samples"));
    }
    let irs = [
        all[order.0].clone(),
        all[order.1].clone(),
        all[order.2].clone(),
        all[order.3].clone(),
    ];
    let nominal = |az: f64| BinauralPosition {
        azimuth_deg: az,
        elevation_deg: angles.elevation_deg,
        requested_azimuth_deg: az,
        requested_elevation_deg: angles.elevation_deg,
        distance_deg: 0.0,
        distance_m: 0.0,
    };
    Ok(BinauralSet {
        irs,
        sample_rate: spec.sample_rate,
        left: nominal(angles.azimuth_deg),
        right: nominal(-angles.azimuth_deg),
        source,
        note: Some(
            "a WAV carries no positions: the front left and right pair is used at the \
             requested angles"
                .into(),
        ),
    })
}

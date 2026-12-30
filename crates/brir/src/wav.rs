use super::{Angles, BrirError, Result};
use audivane_dsp_core::convolution::conv::MAX_COMBINED_IR_TAPS;
use audivane_dsp_core::stereo::binaural::{BinauralPosition, BinauralSet};
use hound::{SampleFormat, WavReader};
use std::path::Path;

pub(super) fn taps(path: &Path) -> Result<(u32, usize)> {
    let reader = open(path)?;
    Ok((reader.spec().sample_rate, reader.duration() as usize))
}

fn open(path: &Path) -> Result<WavReader<std::io::BufReader<std::fs::File>>> {
    // Hound also rejects data chunks that declare a partial sample or frame.
    let reader = WavReader::open(path)
        .map_err(|e| BrirError::new(path, format!("could not open the WAV: {e}")))?;
    if reader.spec().sample_rate == 0 {
        return Err(BrirError::new(path, "the WAV has a 0 Hz sample rate"));
    }
    let frames = reader.duration() as usize;
    if frames == 0 {
        return Err(BrirError::new(path, "the WAV holds no samples"));
    }
    if frames > MAX_COMBINED_IR_TAPS {
        return Err(BrirError::new(
            path,
            format!("the WAV has {frames} frames, exceeding the limit of {MAX_COMBINED_IR_TAPS}"),
        ));
    }
    Ok(reader)
}

/// HeSuVi's front left speaker is in channels 0 and 1 (left and right ear).
/// The front right speaker is in channels 8 and 7 (left and right ear).
const HESUVI_14: [usize; 4] = [0, 1, 8, 7];
/// Four-path WAV and Impulcifer's first four channels: FL-L, FL-R, FR-L, FR-R.
const FRONT_PAIR: [usize; 4] = [0, 1, 2, 3];

pub(super) fn load(path: &Path, angles: Angles) -> Result<BinauralSet> {
    let mut reader = open(path)?;
    let spec = reader.spec();
    let channels = spec.channels as usize;
    let (order, source) = match channels {
        4 => (FRONT_PAIR, "4-channel WAV (LL, LR, RL, RR)".to_string()),
        14 => (HESUVI_14, "HeSuVi 14-channel WAV".to_string()),
        16 => (FRONT_PAIR, "Impulcifer 16-channel WAV".to_string()),
        n => {
            return Err(BrirError::new(
                path,
                format!(
                    "the WAV has {n} channels; expected 4 (LL, LR, RL, RR), 14 (HeSuVi hesuvi.wav) or 16 \
                     (Impulcifer hrir.wav)"
                ),
            ));
        }
    };
    // Decode every sample (including unused speakers) to catch malformed
    // data and short reads, but retain only the four front responses.
    let frames = reader.duration() as usize;
    let mut irs = std::array::from_fn(|_| Vec::with_capacity(frames));
    let mut routes = [None; 16];
    for (output, input) in order.into_iter().enumerate() {
        routes[input] = Some(output);
    }
    let mut push = |idx: usize, sample: hound::Result<f64>| -> Result<()> {
        let value =
            sample.map_err(|e| BrirError::new(path, format!("could not read the WAV: {e}")))?;
        let channel = idx % channels;
        if !value.is_finite() {
            return Err(BrirError::new(
                path,
                format!(
                    "the WAV has a non-finite sample (channel {channel}, frame {}): a NaN or an \
                     infinity in a response would poison the stage's output",
                    idx / channels
                ),
            ));
        }
        if let Some(output) = routes[channel] {
            irs[output].push(value);
        }
        Ok(())
    };
    match spec.sample_format {
        SampleFormat::Float => {
            for (idx, sample) in reader.samples::<f32>().enumerate() {
                push(idx, sample.map(f64::from))?;
            }
        }
        SampleFormat::Int => {
            let bits = spec.bits_per_sample.clamp(1, 32);
            let denom = f64::from(1u32 << (bits - 1));
            for (idx, sample) in reader.samples::<i32>().enumerate() {
                push(idx, sample.map(|s| f64::from(s) / denom))?;
            }
        }
    }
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

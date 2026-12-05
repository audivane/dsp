//! The file a run plays: its header, its rate and its planar channels.

use super::limits::{MAX_SAMPLES, MAX_SECONDS};

/// A loaded WAV: its rate and planar channels in `[-1, 1]`.
#[derive(Debug)]
pub struct Wav {
    pub rate: u32,
    pub channels: Vec<Vec<f64>>,
}

/// Read a 16/24/32-bit integer or 32-bit float WAV (exact: every sample
/// maps to an `f64` that is the left-justified `i32` over 2³¹).
pub fn read_wav(path: &str) -> Result<Wav, String> {
    let mut r = hound::WavReader::open(path).map_err(|e| format!("{path}: {e}"))?;
    let spec = r.spec();
    let ch = usize::from(spec.channels);
    if ch == 0 {
        return Err(format!("{path}: no channels"));
    }
    if spec.sample_rate < 8_000 || spec.sample_rate > audivane_protocol::MAX_OUTPUT_RATE {
        return Err(format!(
            "{path}: rate {} Hz is out of range",
            spec.sample_rate
        ));
    }
    let frames = r.duration() as usize;
    if frames as f64 / f64::from(spec.sample_rate) > MAX_SECONDS {
        return Err(format!(
            "{path}: {:.0} s is longer than {MAX_SECONDS:.0} s",
            frames as f64 / f64::from(spec.sample_rate)
        ));
    }
    if frames.saturating_mul(ch) > MAX_SAMPLES {
        return Err(format!(
            "{path}: {frames} frames x {ch} channels is more than {} M samples",
            MAX_SAMPLES >> 20
        ));
    }
    let mut out = vec![Vec::with_capacity(frames); ch];
    match (spec.sample_format, spec.bits_per_sample) {
        (hound::SampleFormat::Float, 32) => {
            for (i, s) in r.samples::<f32>().enumerate() {
                let s = s.map_err(|e| format!("{path}: {e}"))?;
                if !s.is_finite() {
                    return Err(format!(
                        "{path}: sample {} (channel {}) is not a finite number",
                        i / ch,
                        i % ch
                    ));
                }
                if i >= frames * ch {
                    return Err(format!("{path}: more samples than its header says"));
                }
                out[i % ch].push(f64::from(s));
            }
        }
        (hound::SampleFormat::Int, b @ (16 | 24 | 32)) => {
            let scale = 1.0 / f64::from(1u32 << (b - 1));
            let scale = if b == 32 {
                1.0 / 2_147_483_648.0
            } else {
                scale
            };
            for (i, s) in r.samples::<i32>().enumerate() {
                let s = s.map_err(|e| format!("{path}: {e}"))?;
                if i >= frames * ch {
                    return Err(format!("{path}: more samples than its header says"));
                }
                out[i % ch].push(f64::from(s) * scale);
            }
        }
        (f, b) => {
            return Err(format!(
                "{path}: {b}-bit {} samples are not supported (16/24/32-bit integer or 32-bit float)",
                if f == hound::SampleFormat::Float {
                    "float"
                } else {
                    "integer"
                }
            ));
        }
    }
    let n = out.iter().map(Vec::len).min().unwrap_or(0);
    for c in &mut out {
        c.truncate(n);
    }
    if n == 0 {
        return Err(format!("{path}: no samples"));
    }
    Ok(Wav {
        rate: spec.sample_rate,
        channels: out,
    })
}

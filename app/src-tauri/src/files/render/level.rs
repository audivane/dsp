//! Offline source matching for virtual speakers. One stereo gain for the
//! entire render preserves dynamics and channel balance. Live playback,
//! measurement signals and manually trimmed profiles never use this path.
#[path = "meter.rs"]
pub(super) mod meter;
use audivane_protocol::{LimiterConfig, LimiterMode};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default, Clone, Copy)]
pub(super) struct Level {
    energy: f64,
    peak: f64,
}

impl Level {
    pub(super) fn push(&mut self, sample: f32) {
        let v = f64::from(sample);
        self.energy += v * v;
        self.peak = self.peak.max(v.abs());
    }

    fn gain(self, input: Self, input_rate: u32, rate: u32, limiter: &LimiterConfig) -> f64 {
        // Integrate in seconds so a rate change or a silent convolution tail
        // cannot change the target. Do not normalize a near-silent residual.
        let target = if input.peak < 1e-6 || self.peak < 1e-6 {
            1.0
        } else {
            (input.energy * f64::from(rate) / (self.energy * f64::from(input_rate))).sqrt()
        };
        let peak = input.peak.min(ceiling(limiter));
        if self.peak == 0. {
            return 1.;
        }
        target.min(10_f64.powf(48. / 20.)).min(peak / self.peak)
    }
}

fn ceiling(limiter: &LimiterConfig) -> f64 {
    let db = if limiter.mode == LimiterMode::Limit {
        limiter.ceiling_dbfs.min(-1.)
    } else {
        -1.
    };
    // Leave room for the final f32 rounding and integer dither.
    10_f64.powf(db / 20.) * (1. - 1e-6)
}

fn visit(
    file: &mut File,
    start: u64,
    cancel: &AtomicBool,
    gain: Option<f64>,
) -> std::io::Result<Level> {
    file.seek(SeekFrom::Start(start))?;
    let mut left = file
        .metadata()?
        .len()
        .checked_sub(start)
        .filter(|n| *n > 0 && n.is_multiple_of(8))
        .ok_or_else(|| std::io::Error::other("Incomplete stereo render"))?;
    let mut level = Level::default();
    let mut meter = meter::Meter::new();
    let mut buf = vec![0u8; 256 * 1024];
    while left > 0 {
        if cancel.load(Ordering::Relaxed) {
            return Err(std::io::Error::other("Render cancelled."));
        }
        let n = left.min(buf.len() as u64) as usize;
        file.read_exact(&mut buf[..n])?;
        for bytes in buf[..n].as_chunks_mut::<4>().0 {
            let sample = f32::from_le_bytes(*bytes);
            if !sample.is_finite() {
                return Err(std::io::Error::other("Non-finite render"));
            }
            if let Some(factor) = gain {
                *bytes = ((f64::from(sample) * factor) as f32).to_le_bytes();
            } else {
                level.push(sample);
                meter.push(f64::from(sample));
            }
        }
        if gain.is_some() {
            file.seek(SeekFrom::Current(-(n as i64)))?;
            file.write_all(&buf[..n])?;
        }
        left -= n as u64;
    }
    if gain.is_none() {
        level.peak = meter.finish();
    }
    Ok(level)
}

pub(super) fn match_source(
    file: &mut File,
    start: u64,
    source: Level,
    input_rate: u32,
    rate: u32,
    limiter: &LimiterConfig,
    cancel: &AtomicBool,
) -> std::io::Result<()> {
    let gain = visit(file, start, cancel, None)?.gain(source, input_rate, rate, limiter);
    if gain != 1. {
        visit(file, start, cancel, Some(gain))?;
    }
    Ok(())
}

// Lossy round trips after the matched speaker can add peaks. Apply
// attenuation only so codec artifacts never trigger another gain boost.
#[cfg(not(target_family = "wasm"))]
#[allow(dead_code)]
pub(super) fn guard_codec(
    file: &mut File,
    limiter: &LimiterConfig,
    cancel: &AtomicBool,
) -> std::io::Result<()> {
    let actual = visit(file, 0, cancel, None)?.peak;
    let limit = ceiling(limiter);
    if actual > limit {
        visit(file, 0, cancel, Some(limit / actual))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn match_bounds_intersample_peaks_and_preserves_the_header() {
        let mut file = tempfile::tempfile().unwrap();
        let cancel = AtomicBool::new(false);
        let limiter = LimiterConfig::default();
        file.write_all(b"header").unwrap();
        let mut input = Level::default();
        for x in [1f32, 1., -1., -1.].into_iter().cycle().take(1024) {
            for _ in 0..2 {
                input.push(x);
                file.write_all(&(x * 0.05).to_le_bytes()).unwrap();
            }
        }
        match_source(&mut file, 6, input, 48000, 48000, &limiter, &cancel).unwrap();
        let peak = visit(&mut file, 6, &cancel, None).unwrap().peak;
        assert!((0.89..=10_f64.powf(-1. / 20.)).contains(&peak));
        file.rewind().unwrap();
        let mut header = [0; 6];
        file.read_exact(&mut header).unwrap();
        assert_eq!(&header, b"header");
        cancel.store(true, Ordering::Relaxed);
        assert!(match_source(&mut file, 6, input, 48000, 48000, &limiter, &cancel).is_err());
    }

    #[test]
    fn linked_gain_respects_rate_silence_and_peak_limits() {
        let limiter = LimiterConfig::default();
        let input = Level {
            energy: 1.,
            peak: 0.5,
        };
        let mut out = Level {
            energy: 0.02,
            peak: 0.04,
        };
        assert!((out.gain(input, 48000, 96000, &limiter) - 10.).abs() < 1e-9);
        out.peak = 0.1;
        assert_eq!(out.gain(input, 48000, 96000, &limiter), 5.);
        assert_eq!(out.gain(Level::default(), 48000, 48000, &limiter), 0.);
        assert_eq!(Level::default().gain(input, 48000, 48000, &limiter), 1.);
        let limiter = LimiterConfig {
            mode: LimiterMode::Limit,
            ceiling_dbfs: -6.,
            ..limiter
        };
        let loud = Level {
            energy: 1.,
            peak: 1.,
        };
        assert!((loud.gain(loud, 48000, 48000, &limiter) - 0.501187).abs() < 1e-6);
    }
}

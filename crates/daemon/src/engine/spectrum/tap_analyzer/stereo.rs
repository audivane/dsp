//! Stereo statistics on the post tap's existing base-rate rolling buffer.

use super::{HOP, TapAnalyzer};
use audivane_protocol::ipc::StereoAnalysis;

const SIZE: usize = 32;
/// Gate each channel at -100 dBFS RMS after removing its DC offset.
const SILENT_ENERGY: f64 = HOP as f64 * 1e-10;

impl TapAnalyzer {
    pub(crate) fn expire_stereo(&mut self) {
        self.stereo_start = self.fill;
    }

    /// Only a pending post report can supply a new stereo window. The
    /// rolling buffer keeps at least one hop even after it slides.
    pub(crate) fn stereo(&self) -> Option<StereoAnalysis> {
        if self.channels != 2 || self.frames() == 0 || self.fill < self.stereo_start + HOP {
            return None;
        }
        let window = &self.buf[(self.fill - HOP) * 2..self.fill * 2];
        analyze(window, self.epoch)
    }
}

fn analyze(window: &[f32], epoch: u32) -> Option<StereoAnalysis> {
    let pairs = window
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&[l, r]| (f64::from(l), f64::from(r)));
    let (sum_l, sum_r) = pairs
        .clone()
        .fold((0.0, 0.0), |(l, r), (x, y)| (l + x, r + y));
    if !sum_l.is_finite() || !sum_r.is_finite() {
        return None;
    }
    let dc_l = sum_l / HOP as f64;
    let dc_r = sum_r / HOP as f64;
    let centered = pairs.map(|(l, r)| (l - dc_l, r - dc_r));

    let (mut ll, mut rr, mut lr) = (0.0, 0.0, 0.0);
    let (mut mid_energy, mut side_energy) = (0.0, 0.0);
    let mut peak = 0.0_f64;
    for (l, r) in centered.clone() {
        ll += l * l;
        rr += r * r;
        lr += l * r;
        let mid = l + r;
        let side = r - l;
        mid_energy += mid * mid;
        side_energy += side * side;
        peak = peak.max(mid.abs()).max(side.abs());
    }

    let correlation = (ll > SILENT_ENERGY && rr > SILENT_ENERGY)
        .then(|| (lr / (ll * rr).sqrt()).clamp(-1.0, 1.0));
    let side_fraction =
        (ll.max(rr) > SILENT_ENERGY).then(|| side_energy / (mid_energy + side_energy));

    let mut density = vec![0; SIZE * SIZE];
    if side_fraction.is_some() {
        // A single scale preserves the image angle, including hard pans.
        let half = SIZE as f64 / 2.0;
        let gain = half / peak;
        let cell = |x: f64| ((half + gain * x) as usize).min(SIZE - 1);
        let mut counts = [0_u16; SIZE * SIZE];
        for (l, r) in centered {
            counts[cell(-(l + r)) * SIZE + cell(r - l)] += 1;
        }
        // Compress the count range to keep sparse parts of a trace visible.
        let max = f64::from(*counts.iter().max().unwrap());
        for (intensity, count) in density.iter_mut().zip(counts) {
            *intensity = (255.0 * (f64::from(count) / max).sqrt()).round() as u8;
        }
    }
    Some(StereoAnalysis {
        correlation,
        side_fraction,
        density,
        epoch,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measure(pair: impl Fn(f32) -> [f32; 2]) -> StereoAnalysis {
        let samples: Vec<_> = [1.0, -1.0]
            .into_iter()
            .cycle()
            .take(HOP)
            .flat_map(pair)
            .collect();
        analyze(&samples, 7).unwrap()
    }

    #[test]
    fn mono_and_antiphase_are_orthogonal_after_dc_removal() {
        let mono = measure(|x| [0.5 + x, -0.25 + x]);
        assert_eq!(mono.correlation, Some(1.0));
        assert_eq!(mono.side_fraction, Some(0.0));
        assert_eq!(mono.density.len(), 1024);
        assert_eq!(mono.density[16], 255);
        assert_eq!(mono.density[31 * SIZE + 16], 255);

        let anti = measure(|x| [x, -x]);
        assert_eq!(anti.correlation, Some(-1.0));
        assert_eq!(anti.side_fraction, Some(1.0));
        assert_eq!(anti.density[16 * SIZE], 255);
        assert_eq!(anti.density[16 * SIZE + 31], 255);
    }

    #[test]
    fn quadrature_splits_energy_evenly() {
        let samples: Vec<_> = (0..HOP)
            .flat_map(|i| {
                let phase = std::f64::consts::TAU * i as f64 / 64.0;
                [phase.sin() as f32, phase.cos() as f32]
            })
            .collect();
        let result = analyze(&samples, 1).unwrap();
        assert!(result.correlation.unwrap().abs() < 1e-10);
        assert!((result.side_fraction.unwrap() - 0.5).abs() < 1e-10);
    }

    #[test]
    fn silent_channels_do_not_report_correlation() {
        for quiet in [0.0, 1e-7] {
            let silent = measure(|x| [0.25, quiet * x]);
            assert_eq!(silent.correlation, None);
            assert_eq!(silent.side_fraction, None);
            assert_eq!(silent.density, vec![0; 1024]);
        }

        let right = measure(|x| [0.0, x]);
        assert_eq!(right.correlation, None);
        assert_eq!(right.side_fraction, Some(0.5));
        assert_eq!(right.density[31], 255);
        assert_eq!(right.density[31 * SIZE], 255);
        let left = measure(|x| [x, 0.0]);
        assert_eq!(left.correlation, None);
        assert_eq!(left.side_fraction, Some(0.5));
        assert_eq!(left.density[0], 255);
        assert_eq!(left.density[1023], 255);
    }

    #[test]
    fn common_gain_preserves_unequal_channel_levels() {
        let result = measure(|x| [x, 3.0 * x]);
        assert_eq!(result.correlation, Some(1.0));
        assert_eq!(result.side_fraction, Some(0.2));
        assert_eq!(result.density[24], 255);
        assert_eq!(result.density[31 * SIZE + 8], 255);
    }

    #[test]
    fn nonfinite_pairs_invalidate_the_window() {
        let mut samples = vec![0.0; HOP * 2];
        for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            samples[5] = invalid;
            assert!(analyze(&samples, 1).is_none());
        }
    }
}

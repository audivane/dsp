//! The measurement's constants and small maths helpers.

use std::f64::consts::PI;

/// The stop fade of the file, ms.
pub const STOP_FADE_MS: f64 = 5.0;
/// The mute ramp of the other streams, ms.
pub const MUTE_RAMP_MS: f64 = 10.0;
/// The crossfade between what a routed channel carried and the
/// measurement, at both ends, ms.
pub const XFADE_MS: f64 = 10.0;
/// The highest sample a measurement sends a DAC, linear (−1 dBFS).
pub const CEILING: f64 = 0.891_250_938_133_745_6;
/// [`CEILING`] as a left-justified `i32`.
pub(super) const CEILING_I32: f64 = CEILING * 2_147_483_648.0;

/// Raised cosine of `t` in `[0, 1]`.
#[inline]
pub(super) fn rc(t: f64) -> f64 {
    0.5 - 0.5 * (PI * t.clamp(0.0, 1.0)).cos()
}

/// The magnitude of the PCM sample the device receives, including packing
/// to the top bits on devices that take a narrower word.
fn pcm_sample(sample: i32, shift: u32) -> i32 {
    (sample >> shift) << shift
}

impl super::MeasureDevice {
    pub(super) fn guard_output(
        &self,
        explicit: Option<i32>,
        out: &mut [i32],
        first: u64,
        channels: usize,
        bits: u32,
    ) {
        use std::sync::atomic::Ordering::{Relaxed, Release};

        if !self.live() || out.is_empty() {
            return;
        }
        let shift = 32 - bits.clamp(1, 32);
        let limit = explicit.map_or(CEILING_I32 as i32, |c| pcm_sample(c, shift));
        let mut clamps = 0;
        let mut peak = 0;
        let mut pre_cap = 0;
        let mut first_crossing = None;
        let mut started = self.first_output.load(Relaxed);
        if started == u64::MAX {
            started = first;
            self.first_output.store(first, Relaxed);
        }
        for (i, sample) in out.iter_mut().enumerate() {
            let packed = pcm_sample(*sample, shift);
            let before = if explicit.is_some() { packed } else { *sample };
            let played = if before > limit || before < -limit {
                clamps += 1;
                first_crossing.get_or_insert(i);
                *sample = before.clamp(-limit, limit);
                pcm_sample(*sample, shift)
            } else {
                packed
            };
            peak = peak.max(played.unsigned_abs());
            pre_cap = pre_cap.max(packed.unsigned_abs());
        }
        self.peak.fetch_max(peak, Relaxed);
        self.count_clamps(clamps);
        if explicit.is_some()
            && let Some(i) = first_crossing
            && self.over_at.load(Relaxed) == u64::MAX
        {
            self.over_peak.store(pre_cap, Relaxed);
            self.over_at.store(
                first.saturating_sub(started) + (i / channels.max(1)) as u64,
                Release,
            );
            self.set_fault(super::MeasureFault::OverCeiling);
        }
    }

    pub(crate) fn peak_dbfs(&self) -> Option<f64> {
        dbfs(self.peak.load(std::sync::atomic::Ordering::Relaxed))
    }

    pub(crate) fn over_ceiling(
        &self,
        ceiling_dbfs: Option<f64>,
    ) -> Option<audivane_protocol::ipc::MeasureOverCeiling> {
        use std::sync::atomic::Ordering::{Acquire, Relaxed};

        let frame = self.over_at.load(Acquire);
        if frame == u64::MAX {
            return None;
        }
        Some(audivane_protocol::ipc::MeasureOverCeiling {
            ceiling_dbfs: ceiling_dbfs?,
            pre_cap_peak_dbfs: dbfs(self.over_peak.load(Relaxed))?,
            at_s: frame as f64 / f64::from(self.device_rate.max(1)),
        })
    }
}

fn dbfs(peak: u32) -> Option<f64> {
    (peak > 0).then(|| 20.0 * (f64::from(peak) / 2_147_483_648.0).log10())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::measure::{MeasureDevice, MeasureFault};
    use std::sync::atomic::Ordering::Relaxed;

    #[test]
    fn ceiling_accounts_for_the_device_word_and_preserves_first_fault() {
        for bits in [16, 24, 32] {
            let d = MeasureDevice::new(None, 48_000, 48_000, vec![], 0);
            let limit = (10.0_f64.powf(-12.0 / 20.0) * 2_147_483_648.0) as i32;
            let shift = 32 - bits;
            let edge = pcm_sample(limit, shift);
            d.started.store(true, Relaxed);
            let mut valid = [edge, -edge];
            d.guard_output(Some(limit), &mut valid, 0, 2, bits);
            assert_eq!(valid, [edge, -edge]);
            assert_eq!(d.fault(), MeasureFault::None);

            // The chain's tail can cross the cap after the file is fed.
            d.fed.store(true, Relaxed);
            let mut fault = [edge, -edge - 1, i32::MAX, -edge];
            d.guard_output(Some(limit), &mut fault, 96, 2, bits);
            assert_eq!(d.fault(), MeasureFault::OverCeiling);
            assert_eq!(fault, [edge, -edge, edge, -edge]);
            assert!(d.peak_dbfs().unwrap() <= -12.0);
            let detail = d.over_ceiling(Some(-12.0)).unwrap();
            assert_eq!(detail.ceiling_dbfs, -12.0);
            assert!(detail.pre_cap_peak_dbfs > -0.001);
            assert_eq!(detail.at_s, 0.002);
            assert_eq!(d.clamped.load(Relaxed), 2);
            d.guard_output(Some(limit), &mut [i32::MIN], 192, 1, bits);
            assert_eq!(d.over_ceiling(Some(-12.0)).unwrap(), detail);
        }
    }
}

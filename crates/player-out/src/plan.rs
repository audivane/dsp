//! Buffer sizes, queue targets and sample conversion: the driver's
//! arithmetic, kept free of Windows so it is tested everywhere.

use audivane_win_player_out_contract::{EP_DSP, RING_FRAMES};

pub const MIN_BUFFER: i32 = 64;
pub const MAX_BUFFER: i32 = 8192;

/// The engine's period in frames at `rate`: the DAC's, or its own 10 ms
/// clock without a DAC.
pub fn period_frames(period_ns: u64, rate: u32) -> usize {
    let ns = if period_ns == 0 {
        10_000_000
    } else {
        period_ns
    };
    (u128::from(ns) * u128::from(rate)).div_ceil(1_000_000_000) as usize
}

/// Frames the driver keeps queued for the engine: one engine period (two
/// on DSP, whose varispeed may pull ahead), two host buffers, and 5 ms
/// for the host thread's wakeup. At most half the ring.
pub fn target_frames(ep: usize, rate: u32, buffer: usize, period_ns: u64) -> usize {
    let p = period_frames(period_ns, rate);
    let engine = if ep == EP_DSP { 2 * p } else { p };
    (engine + 2 * buffer + rate as usize / 200).min(RING_FRAMES / 2)
}

/// The buffer size offered to hosts: about 10 ms, a power of two.
pub fn preferred_buffer(rate: u32) -> i32 {
    let frames = (u64::from(rate) / 100).max(1);
    (frames.next_power_of_two() as i32).clamp(MIN_BUFFER * 4, MAX_BUFFER)
}

pub fn valid_buffer(size: i32) -> bool {
    (MIN_BUFFER..=MAX_BUFFER).contains(&size)
}

/// A 32-bit integer sample as the engine's `f32` (exact up to 24 bits).
pub fn from_i32(s: i32) -> f32 {
    s as f32 / 2_147_483_648.0
}

/// A host's `f32` sample (non-finite values become silence).
pub fn from_f32(s: f32) -> f32 {
    if s.is_finite() { s } else { 0.0 }
}

/// Whether integer samples carry bits below 24 (the engine's `f32` path
/// rounds them).
pub fn below_24_bits(samples: &[i32]) -> bool {
    samples.iter().fold(0, |acc, s| acc | s) & 0xff != 0
}

/// An exact rate the drivers accept, from a host's `double`.
pub fn exact_rate(rate: f64) -> Option<u32> {
    (rate.is_finite() && rate > 0.0 && rate.fract() == 0.0 && rate <= f64::from(u32::MAX))
        .then_some(rate as u32)
}

/// The time stamps of the host's buffer switches: an even clock at the
/// stream's rate, steered slowly toward the times the blocks are handed
/// over. Handovers come in bursts (the engine frees ring space once per
/// DAC period, and the system time has 1 ms steps), so raw times are
/// uneven, but on average they follow the DAC. The clock never goes
/// back and moves at most 1 % off its nominal step per block. A stall
/// longer than `slack_ns` (an underrun, the engine away) re-anchors it to
/// the handover time, as does the system time wrapping around.
#[derive(Clone, Copy, Debug, Default)]
pub struct BlockClock {
    last: Option<(u64, u64)>,
}

impl BlockClock {
    /// How much of the remaining error one block corrects.
    const GAIN: i64 = 64;

    /// The time of the block that starts at `position` (frames since the
    /// run started), handed over at `now_ns`.
    pub fn stamp(&mut self, position: u64, rate: u32, now_ns: u64, slack_ns: u64) -> u64 {
        let t = match self.last {
            Some((p, t)) if position > p && rate > 0 => {
                let step = ((u128::from(position - p) * 1_000_000_000) / u128::from(rate)) as u64;
                let nominal = t + step;
                let err = now_ns as i128 - nominal as i128;
                if err.unsigned_abs() > u128::from(slack_ns) {
                    now_ns
                } else {
                    let limit = (step / 100).max(1) as i64;
                    let fix = (err as i64 / Self::GAIN).clamp(-limit, limit);
                    nominal.saturating_add_signed(fix).max(t + 1)
                }
            }
            _ => now_ns,
        };
        self.last = Some((position, t));
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audivane_win_player_out_contract::EP_DIRECT;

    #[test]
    fn targets_cover_an_engine_period_and_two_buffers() {
        // 10 ms DAC period at 48 kHz, 512-frame buffers.
        assert_eq!(period_frames(10_000_000, 48_000), 480);
        assert_eq!(
            target_frames(EP_DIRECT, 48_000, 512, 10_000_000),
            480 + 1024 + 240
        );
        assert_eq!(
            target_frames(EP_DSP, 48_000, 512, 10_000_000),
            960 + 1024 + 240
        );
        // No DAC: the engine's 10 ms clock.
        assert_eq!(period_frames(0, 44_100), 441);
        assert_eq!(
            target_frames(EP_DIRECT, 384_000, 8192, 1_000_000_000),
            RING_FRAMES / 2
        );
    }

    #[test]
    fn preferred_buffers_are_about_ten_ms() {
        assert_eq!(preferred_buffer(44_100), 512);
        assert_eq!(preferred_buffer(48_000), 512);
        assert_eq!(preferred_buffer(96_000), 1024);
        assert_eq!(preferred_buffer(192_000), 2048);
        assert_eq!(preferred_buffer(384_000), 4096);
        assert!(valid_buffer(64) && valid_buffer(8192) && !valid_buffer(32));
    }

    #[test]
    fn integer_samples_up_to_24_bits_are_exact() {
        for s in [i32::MIN, -1 << 8, 0x7fff_ff00, 0x1234_5600, -0x0080_0000] {
            assert_eq!((from_i32(s) * 2_147_483_648.0) as i64, i64::from(s));
        }
        assert!(!below_24_bits(&[0x7fff_ff00, -256, 0]));
        assert!(below_24_bits(&[0x100, 0x7fff_ffff]));
        assert_eq!(from_f32(f32::NAN), 0.0);
        assert_eq!(exact_rate(88_200.0), Some(88_200));
        assert_eq!(exact_rate(44_100.5), None);
    }

    #[test]
    fn block_times_are_even_monotonic_and_follow_the_handovers() {
        // 64-frame blocks at 48 kHz (1.333 ms), handed over 7 at a time
        // every 9.333 ms in 1 ms system time steps, on a DAC 100 ppm fast.
        let mut c = BlockClock::default();
        let slack = 100_000_000;
        let mut times = Vec::new();
        for k in 0..20_000u64 {
            let burst = k / 7;
            let handover = 5_000_000_000 + burst * 9_332_400;
            let now = handover / 1_000_000 * 1_000_000;
            times.push(c.stamp(k * 64, 48_000, now, slack));
        }
        let step = 1_333_333i64;
        for w in times.windows(2).skip(1) {
            let d = w[1] as i64 - w[0] as i64;
            assert!((d - step).abs() <= step / 100 + 1, "step {d}");
        }
        // Settled: the clock runs at the handovers' average rate.
        let span = (times[19_999] - times[10_000]) as f64;
        let expect = 9_999.0 / 7.0 * 9_332_400.0;
        assert!((span / expect - 1.0).abs() < 1e-4, "rate {}", span / expect);
        // An underrun of 200 ms: re-anchored, still going forward.
        let last = *times.last().unwrap();
        let after = c.stamp(20_000 * 64, 48_000, last + 200_000_000, slack);
        assert_eq!(after, last + 200_000_000);
        // A live rate change: the step follows the new rate.
        let next = c.stamp(20_001 * 64, 96_000, after + 666_667, slack);
        assert_eq!(next, after + 666_666);
    }
}

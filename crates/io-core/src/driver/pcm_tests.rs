//! Tests for the period planner and the prefill carry.

use super::*;

/// A device buffer of `capacity` frames with auto-start off: before
/// `start` nothing frees room; afterwards each `play` frees frames, and
/// a write waits while the device plays.
struct FakePcm {
    capacity: usize,
    filled: usize,
    channels: usize,
    running: bool,
    received: Vec<i32>,
    timeouts: usize,
    /// The next write underruns: recovery prepares the device and
    /// the write returns 0.
    underrun_next: bool,
    restart: bool,
}

impl FakePcm {
    fn play(&mut self, frames: usize) {
        self.filled = self.filled.saturating_sub(frames);
    }
}

impl PcmSink for FakePcm {
    fn room(&mut self) -> Option<usize> {
        Some(self.capacity - self.filled)
    }

    fn needs_restart(&self) -> bool {
        self.restart
    }

    fn write_silence(&mut self, frames: usize) -> Option<usize> {
        self.write_all(&vec![0; frames * self.channels], &|| false)
    }

    fn write_all(&mut self, samples: &[i32], _stop: &dyn Fn() -> bool) -> Option<usize> {
        if self.underrun_next {
            self.underrun_next = false;
            self.restart = true;
            self.running = false;
            self.filled = 0;
            return Some(0);
        }
        let frames = samples.len() / self.channels;
        if self.running {
            // Waiting while the device plays frees what is missing.
            self.play((self.filled + frames).saturating_sub(self.capacity));
        }
        let n = frames.min(self.capacity - self.filled);
        self.received
            .extend_from_slice(&samples[..n * self.channels]);
        self.filled += n;
        if n < frames {
            // `write_i32_all_until` waits for room that never comes
            // (about 200 ms) and gives up: the rest is lost.
            self.timeouts += 1;
            return None;
        }
        Some(n)
    }
}

#[test]
fn rational_prefill_fits_the_buffer_and_loses_no_frame() {
    // 44.1 -> 96 kHz, 512-frame periods, a 1536-frame buffer: the three
    // prefill periods plan 512 + 512 + 513 frames.
    let ratio = RateRatio::from_rates(44_100, 96_000);
    let (period_out, ch) = (512u32, 2usize);
    let mut pcm = FakePcm {
        capacity: 1536,
        filled: 0,
        channels: ch,
        running: false,
        received: Vec::new(),
        timeouts: 0,
        underrun_next: false,
        restart: false,
    };
    let mut carry = OutCarry::with_capacity(ratio.max_frames_out(4096) * ch);
    let mut planner = PeriodPlanner::default();
    let mut sent = Vec::new();
    let mut frame = 0i32;
    let mut period = |planner: &mut PeriodPlanner, sent: &mut Vec<i32>| {
        let (n_in, n_out) = planner.plan(ratio, period_out);
        let out: Vec<i32> = (0..n_out)
            .flat_map(|_| {
                frame += 1;
                [frame, -frame]
            })
            .collect();
        planner.commit(n_in, n_out, period_out);
        sent.extend_from_slice(&out);
        out
    };
    let stop = || false;
    let mut planned = 0;
    for _ in 0..3 {
        let out = period(&mut planner, &mut sent);
        planned += out.len() / ch;
        carry.prime_write(&mut pcm, &out, ch, &stop);
    }
    assert_eq!(planned, 1537);
    assert_eq!(pcm.timeouts, 0, "a prefill write waited for room");
    assert_eq!(pcm.filled, 1536);
    // Started: each period played frees room; the carried frame goes
    // out first.
    pcm.running = true;
    for _ in 0..4 {
        pcm.play(period_out as usize);
        let out = period(&mut planner, &mut sent);
        assert_eq!(carry.write_ahead(&mut pcm, ch, &stop).1, CarryNext::Block);
        pcm.write_all(&out, &stop).unwrap();
    }
    assert_eq!(pcm.timeouts, 0);
    assert!(carry.is_empty());
    assert_eq!(pcm.received, sent, "frames lost or reordered");
}

/// Prefill `periods` periods of `period_out` planned frames at `ratio`
/// into a stopped device of `buffer` frames through a carry of the
/// RT thread's size, then run it: `(frames dropped, whether the
/// prefill left frames carried, whether every frame played in order)`.
fn prefill_and_run(ratio: RateRatio, period_out: u32, buffer: usize) -> (usize, bool, bool) {
    prefill_and_run_after_silence(ratio, period_out, buffer, 0)
}

/// [`prefill_and_run`] whose first `silent` primes find no source data
/// and write silence, as the RT thread does ([`prime_silence`]).
fn prefill_and_run_after_silence(
    ratio: RateRatio,
    period_out: u32,
    buffer: usize,
    silent: usize,
) -> (usize, bool, bool) {
    let ch = 2usize;
    let mut pcm = FakePcm {
        capacity: buffer,
        filled: 0,
        channels: ch,
        running: false,
        received: Vec::new(),
        timeouts: 0,
        underrun_next: false,
        restart: false,
    };
    let mut carry = OutCarry::with_capacity(CARRY_MAX_FRAMES * ch);
    let mut planner = PeriodPlanner::default();
    let mut sent = Vec::new();
    let mut frame = 0i32;
    let mut period = |planner: &mut PeriodPlanner, sent: &mut Vec<i32>| {
        let (n_in, n_out) = planner.plan(ratio, period_out);
        let out: Vec<i32> = (0..n_out)
            .flat_map(|_| {
                frame += 1;
                [frame, -frame]
            })
            .collect();
        planner.commit(n_in, n_out, period_out);
        sent.extend_from_slice(&out);
        out
    };
    let stop = || false;
    let mut dropped = 0;
    for p in 0..prefill_periods(buffer as u32, period_out) as usize {
        if p < silent {
            let (_, prime_out) = planner.plan(ratio, period_out);
            assert!(carry.is_empty());
            let n = prime_silence(&mut pcm, &mut planner, prime_out, period_out).unwrap();
            sent.extend(std::iter::repeat_n(0, n * ch));
            continue;
        }
        let out = period(&mut planner, &mut sent);
        dropped += carry.prime_write(&mut pcm, &out, ch, &stop).1;
    }
    assert_eq!(pcm.timeouts, 0, "a prefill write waited for room");
    assert!(pcm.filled <= buffer);
    let carried = !carry.is_empty();
    pcm.running = true;
    for _ in 0..4 {
        pcm.play(period_out as usize);
        let out = period(&mut planner, &mut sent);
        assert_eq!(carry.write_ahead(&mut pcm, ch, &stop).1, CarryNext::Block);
        pcm.write_all(&out, &stop).unwrap();
    }
    (dropped, carried, pcm.received == sent)
}

#[test]
fn a_prefill_never_writes_more_periods_than_the_buffer_holds() {
    // x64: a 65,536-frame period in a 98,304-frame buffer (1.5
    // periods, as a byte-capped USB buffer gives at 3.072 MHz). Two
    // prefill periods lost 32,704 frames to the carry; one fits.
    let x64 = RateRatio::integer(64);
    assert_eq!(prefill_periods(98_304, 65_536), 1);
    assert_eq!(prefill_and_run(x64, 65_536, 98_304), (0, false, true));
    // The same short buffer at any rate (44.1 -> 96 kHz, 512-frame
    // periods, a 928-frame buffer), and a rational x64-range pair.
    let r96 = RateRatio::from_rates(44_100, 96_000);
    assert_eq!(prefill_and_run(r96, 512, 928).0, 0);
    let r2822 = RateRatio::from_rates(48_000, 2_822_400);
    assert_eq!(prefill_and_run(r2822, 60_211, 98_304).0, 0);
    // Buffers of whole periods keep their prefill depth: as many
    // periods as fit, the rational overshoot carried, never dropped.
    assert_eq!(prefill_periods(3 * 512, 512), 3);
    assert_eq!(prefill_periods(2 * 65_536, 65_536), 2);
    assert_eq!(prefill_periods(65_536, 65_536), 1);
    assert_eq!(prefill_and_run(r96, 512, 1536).0, 0);
    assert_eq!(prefill_and_run(r2822, 60_211, 2 * 60_211).0, 0);
}

#[test]
fn the_carry_bound_covers_every_rational_pair() {
    // The prefill carries fewer than ceil(up / down) frames, for any
    // graph rate and any output rate the driver opens: at most 70
    // (44.1 kHz to 3.072 MHz is 10240/147).
    let mut worst = 0;
    for &from in audivane_protocol::ALLOWED_RATES {
        for to in crate::lifecycle::MASK_OUTPUT_RATES {
            let r = RateRatio::from_rates(from, to);
            if !r.is_integer() && audivane_protocol::ratio::rational_geometry(from, r) {
                let bound = (r.up as usize).div_ceil(r.down as usize);
                assert!(bound <= CARRY_MAX_FRAMES, "{from} -> {to}: {bound}");
                worst = worst.max(bound);
                // Silent primes (no source data yet) followed by audio
                // stay within it too, in whole and short buffers.
                for buffer in [3 * 4096, 4096 * 3 / 2] {
                    for silent in 0..=3 {
                        let (dropped, _, in_order) =
                            prefill_and_run_after_silence(r, 4096, buffer, silent);
                        assert!(
                            dropped == 0 && in_order,
                            "{from} -> {to}, buffer {buffer}, {silent} silent: {dropped} dropped"
                        );
                    }
                }
            }
        }
    }
    assert_eq!(worst, 70);
}

#[test]
fn period_planner_fills_every_period_at_the_exact_rate() {
    for (ratio, period) in [
        (RateRatio::from_rates(44_100, 48_000), 1024u32),
        (RateRatio::from_rates(48_000, 44_100), 1024),
        (RateRatio::from_rates(96_000, 48_000), 512),
        (RateRatio::from_rates(192_000, 44_100), 441),
        (RateRatio::from_rates(44_100, 192_000), 4096),
        (RateRatio::integer(4), 4096),
    ] {
        let mut p = PeriodPlanner::default();
        let (mut total_in, mut total_out) = (0u64, 0u64);
        for _ in 0..2_000 {
            let (n_in, n_out) = p.plan(ratio, period);
            assert_eq!(n_out, ratio.frames_out(p.pos, n_in), "{ratio}");
            // Each period is filled; the overshoot stays below one
            // input frame's worth of output frames.
            assert!(p.credit + n_out >= period as usize, "{ratio} underrun");
            p.commit(n_in, n_out, period);
            assert!(
                p.credit < (ratio.up as usize).div_ceil(ratio.down as usize).max(1),
                "{ratio} credit {}",
                p.credit
            );
            total_in += n_in as u64;
            total_out += n_out as u64;
        }
        assert_eq!(total_out, ratio.frames_out_total(total_in), "{ratio}");
        if ratio.is_integer() {
            assert_eq!(p.credit, 0);
        }
        p.reset();
        assert_eq!(p, PeriodPlanner::default());
    }
}

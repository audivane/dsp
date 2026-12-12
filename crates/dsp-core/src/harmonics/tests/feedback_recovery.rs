//! The class AB overload release returns to the uninterrupted render.
use super::super::*;
use crate::chain::workers::LanePool;
use std::f64::consts::{PI, TAU};
use std::sync::Arc;
use std::time::Duration;

const BLOCK: usize = 128;
const SETTLE_MS: usize = 500;
const OBSERVE_MS: usize = 100;
const TRACE_MS: usize = 10;
const SEED: u64 = 0xd1b5_4a32_d192_ed03;

fn ramp(x: f64) -> f64 {
    0.5 - 0.5 * (PI * x.clamp(0.0, 1.0)).cos()
}

struct Burst {
    from: f64,
    until: f64,
    taper: f64,
    hz: usize,
    gain: f64,
}

struct Sequence {
    bursts: Vec<Burst>,
    hz: usize,
    gain: f64,
}

impl Sequence {
    fn new(case: usize) -> Self {
        if case == 0 {
            return Self {
                bursts: [
                    (0.050, 0.118, 0.010),
                    (0.144, 0.178, 0.005),
                    (0.190, 0.222, 0.001),
                ]
                .into_iter()
                .map(|(from, until, taper)| Burst {
                    from,
                    until,
                    taper,
                    hz: 4000,
                    gain: 10_f64.powf(0.6),
                })
                .collect(),
                hz: 4000,
                gain: 10_f64.powf(-0.5 / 20.0),
            };
        }
        if case == 1 {
            return Self {
                bursts: (0..3)
                    .map(|i| Burst {
                        from: (50 + 41 * i) as f64 / 1000.0,
                        until: (82 + 41 * i) as f64 / 1000.0,
                        taper: 0.002,
                        hz: 4000,
                        gain: 10_f64.powf(0.6),
                    })
                    .collect(),
                hz: 1000,
                gain: 10_f64.powf(2.0 / 20.0),
            };
        }
        let mut state = SEED ^ case as u64;
        let mut draw = |range: usize| {
            // xorshift64* with an explicit seed and integer choices.
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            (state.wrapping_mul(0x2545_f491_4f6c_dd1d) % range as u64) as usize
        };
        let tail_frequencies = [100, 1000, 4000];
        let (hz, tail_db) = match case {
            2 => (100, -20.0),
            3 => (100, 3.0),
            4 => (4000, 3.0),
            14 => (4000, 1.0),
            15 => (1000, 3.0),
            _ => (
                tail_frequencies[draw(tail_frequencies.len())],
                -20.0 + draw(231) as f64 * 0.1,
            ),
        };
        let burst_frequencies = [1000, 4000, 10_000];
        let gain = 10_f64.powf(tail_db / 20.0);
        let mut at = 42 + draw(17);
        let bursts = (0..1 + (case - 1) % 5)
            .map(|_| {
                let from = at;
                let until = from + 15 + draw(51);
                let taper = 1 + draw(12);
                let gap = match case {
                    2 => 1,
                    3 => 50,
                    _ => 1 + draw(50),
                };
                at = until + taper + gap;
                Burst {
                    from: from as f64 * 0.001,
                    until: until as f64 * 0.001,
                    taper: taper as f64 * 0.001,
                    hz: burst_frequencies[draw(burst_frequencies.len())],
                    gain: 10_f64.powf((6.0 + draw(61) as f64 * 0.1) / 20.0),
                }
            })
            .collect();
        Self { bursts, hz, gain }
    }

    fn check_frames(&self, rate: usize) -> usize {
        rate.div_ceil(self.hz)
            .max(rate * TRACE_MS / 1000)
            .div_ceil(BLOCK)
            * BLOCK
    }

    fn input(&self, i: usize, rate: usize, phase: f64, with_bursts: bool) -> f64 {
        let t = i as f64 / rate as f64;
        let carrier = |hz| (TAU * ((i * hz) % rate) as f64 / rate as f64 + phase).cos();
        let steady = carrier(self.hz);
        let mut mixed = self.gain * steady;
        if with_bursts
            && let Some(burst) = self
                .bursts
                .iter()
                .find(|b| t >= b.from && t < b.until + b.taper)
        {
            let weight =
                ramp((t - burst.from) / 0.003) * (1.0 - ramp((t - burst.until) / burst.taper));
            mixed = if burst.hz == self.hz {
                (self.gain + (burst.gain - self.gain) * weight) * steady
            } else {
                mixed * (1.0 - weight) + weight * burst.gain * carrier(burst.hz)
            };
        }
        f64::from((mixed * ramp(t / 0.035)) as f32)
    }
}

struct Render {
    tail: Vec<f64>,
    misses: u64,
    skips: u64,
    audible_cycles: bool,
}

impl Render {
    fn converged(&self) -> bool {
        self.misses == 0 && self.skips == 0 && self.audible_cycles
    }
}

/// The tests assert no misses or skips, so the exchange waits for the
/// worker's real reply instead of the callback's deadline (in workspace
/// runs, where the daemon's dev-dependency enables `test-worker-sync`; a
/// crate-only run needs `--features test-worker-sync` for the same).
fn pool() -> Arc<LanePool> {
    let pool = LanePool::spawn(1, |_| ()).unwrap();
    assert!(pool.wait_started(Duration::from_secs(1)));
    #[cfg(feature = "test-worker-sync")]
    pool.synchronize_test_workers();
    pool
}

fn stage(rate: usize, channels: usize, worker: Option<&Arc<LanePool>>) -> Harmonics {
    let config = crate::harmonics::calibration::class_ab_as_tuned();
    let mut stage = Harmonics::try_new(&config, rate as f64, channels).unwrap();
    if let Some(pool) = worker {
        stage.attach_feedback_workers(pool, BLOCK);
    }
    stage.set_master_volume_db(0.0);
    stage
}

fn render(
    stage: &mut Harmonics,
    sequence: &Sequence,
    rate: usize,
    channels: usize,
    with_bursts: bool,
) -> Render {
    render_with(
        stage,
        sequence,
        rate,
        channels,
        with_bursts,
        SETTLE_MS,
        OBSERVE_MS,
    )
}

fn render_with(
    stage: &mut Harmonics,
    sequence: &Sequence,
    rate: usize,
    channels: usize,
    with_bursts: bool,
    settle_ms: usize,
    observe_ms: usize,
) -> Render {
    stage.reset();
    let last = sequence.bursts.last().unwrap();
    let release = ((last.until + last.taper) * rate as f64).ceil() as usize;
    let settle =
        (release + rate * settle_ms / 1000 + stage.latency_frames()).div_ceil(BLOCK) * BLOCK;
    let end = settle + (rate * observe_ms / 1000).div_ceil(BLOCK) * BLOCK;
    let trace_end = settle + sequence.check_frames(rate);
    let [mut left, mut right] = [0.0, PI / 2.0].map(|phase| {
        (0..end)
            .map(|i| sequence.input(i, rate, phase, with_bursts))
            .collect::<Vec<_>>()
    });
    let mut before = stage.last_circuit().unwrap().solve_stats();
    for (index, (l, r)) in left
        .chunks_mut(BLOCK)
        .zip(right.chunks_mut(BLOCK))
        .enumerate()
    {
        if channels == 1 {
            stage.process(&mut [l]);
        } else {
            stage.process(&mut [l, r]);
        }
        if (index + 1) * BLOCK == settle {
            before = stage.last_circuit().unwrap().solve_stats();
        }
    }
    let after = stage.last_circuit().unwrap().solve_stats();
    // The baseline can remain muted during a recovery ramp without
    // reporting another skip or miss. Check complete cycles as well.
    let lanes = [left, right];
    let observation = &lanes[..channels];
    let audible_cycles = observation.iter().all(|channel| {
        channel[settle..]
            .chunks_exact(rate / sequence.hz)
            .all(|cycle| {
                let min = cycle.iter().copied().fold(f64::INFINITY, f64::min);
                let max = cycle.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                max - min > 0.001
            })
    });
    Render {
        tail: observation
            .iter()
            .flat_map(|channel| channel[settle..trace_end].iter().copied())
            .collect(),
        audible_cycles,
        misses: after.failed - before.failed,
        skips: after.skipped - before.skipped,
    }
}

#[test]
fn clipping_tail_releases_the_checked_lane() {
    // +1.5 dBFS: still clipping, and within what the realistic device law
    // converges on in budget (a sustained +2 dBFS tail misses at 48 kHz
    // with or without the bursts). A steady tone past the clip outruns the
    // real-time work cap (it falls back by design), so the cap is lifted:
    // this checks the release, not the cap.
    let mut sequence = Sequence::new(1);
    sequence.gain = 10_f64.powf(1.5 / 20.0);
    assert_sequence_recovery(&sequence, 48_000, 1);
}

fn assert_sequence_recovery(sequence: &Sequence, rate: usize, channels: usize) {
    let mut stage = stage(rate, channels, None);
    stage.lift_work_cap();
    // A clipping tail takes longer to settle than the fuzz cases.
    let steady = render_with(&mut stage, sequence, rate, channels, false, 1_200, 500);
    let burst = render_with(&mut stage, sequence, rate, channels, true, 1_200, 500);
    assert_eq!((steady.skips, steady.misses), (0, 0));
    assert_eq!((burst.skips, burst.misses), (0, 0));
    let error = burst
        .tail
        .iter()
        .zip(&steady.tail)
        .map(|(a, b)| (a - b).abs())
        .fold(0.0, f64::max);
    assert!(error <= 0.0001, "settled repeated burst error {error}");
}

/// Seeded burst sequences whose tails stay under the clip: the fixed
/// three-burst sequence (case 0), a 100 Hz tail behind back-to-back
/// bursts (case 2) and four drawn sequences. Their tails null within
/// 1e-4 FS (at most about 6e-5) after 500 ms; tails at the clip settle
/// for longer (`clipping_tail_releases_the_checked_lane`).
#[cfg(feature = "qualification")]
const FUZZ_CASES: [usize; 6] = [0, 2, 5, 7, 12, 13];

/// After each sequence of overload bursts the release returns to the
/// render without them: no skips or misses once settled, audible cycles,
/// and the tails null within 1e-4 FS. Stereo on a channel worker and mono
/// inline take turns (the worker's stereo output is the inline output).
fn fuzz(rate: usize, cases: &[(usize, bool)]) {
    let worker = pool();
    let mut failures = Vec::new();
    for &(case, parallel) in cases {
        let sequence = Sequence::new(case);
        let channels = if parallel { 2 } else { 1 };
        let mut stage = stage(rate, channels, parallel.then_some(&worker));
        let steady = render(&mut stage, &sequence, rate, channels, false);
        let burst = render(&mut stage, &sequence, rate, channels, true);
        let error = burst
            .tail
            .iter()
            .zip(&steady.tail)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f64::max);
        if !steady.converged() || !burst.converged() || error > 0.0001 {
            failures.push(format!(
                "{rate} Hz, {channels}ch, worker={parallel}, case {case}: {error:.9} FS, \
                 {} skips, {} misses, audible cycles={}",
                burst.skips, burst.misses, burst.audible_cycles
            ));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn repeated_feedback_burst_fuzz_44k1() {
    fuzz(44_100, &[(0, true), (2, false)]);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_repeated_feedback_burst_fuzz() {
    let cases = std::array::from_fn::<_, { FUZZ_CASES.len() }, _>(|i| (FUZZ_CASES[i], i % 2 == 0));
    for rate in [44_100, 96_000, 192_000] {
        fuzz(rate, &cases);
    }
}

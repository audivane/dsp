//! Every limiter path against the original frame loop, bit for bit. The
//! original is [`Limiter::run`] with `INTERPOLATE` and `HOLD` in portable
//! code: the mirrored history and phase loop, the pending ring and the hold
//! queue that every rate ran before the detector was dispatched (at factor
//! one over no phases and no support). Outputs, onset frames and ages,
//! drained status, the scheduled minimum and the final gain state must match
//! across rates, modes, block partitions, resets and nonfinite input.

use super::*;

/// A compiled form of the frame loop, forced whatever the CPU picks.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Path {
    /// What [`Limiter::process_with`] selects on this CPU.
    Dispatch,
    /// The original loop: portable, with the history at every rate.
    Original,
    /// The original loop compiled for AVX2.
    #[cfg(target_arch = "x86_64")]
    Avx2,
    /// The samples alone with the pending ring and hold queue (factor one).
    Held,
}

impl Path {
    /// The forced paths this CPU runs at `factor`, the original first.
    fn all(factor: usize) -> Vec<Self> {
        let mut paths = vec![Self::Original, Self::Dispatch];
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") {
            paths.push(Self::Avx2);
        }
        if factor == 1 {
            paths.push(Self::Held);
        }
        paths
    }

    /// A limiter with the state its path needs: the history and queues that
    /// a limiter without support leaves out.
    fn build(self, config: &LimiterConfig, rate: u32, channels: usize) -> Limiter {
        let mut limiter = Limiter::new(config, rate, channels).unwrap();
        if self != Self::Dispatch {
            if limiter.history.is_empty() {
                limiter.history = vec![[0.0; TAPS * 2]; channels];
            }
            if limiter.pending.is_empty() {
                limiter.pending = vec![1.0; limiter.attack];
                limiter.hold = Minimum::new(limiter.delay[0].len() + 2, 0.0);
            }
        }
        limiter
    }

    fn process(
        self,
        limiter: &mut Limiter,
        chans: &mut [&mut [f64]],
        on_event: impl FnMut(usize, usize),
    ) {
        if self == Self::Dispatch || limiter.mode == LimiterMode::Off {
            limiter.process_with(chans, on_event);
            return;
        }
        assert_eq!(chans.len(), limiter.delay.len());
        match self {
            Self::Original => limiter.run::<true, true>(chans, on_event),
            #[cfg(target_arch = "x86_64")]
            Self::Avx2 => {
                // SAFETY: listed by `all` only after detecting AVX2.
                unsafe { limiter.run_avx2(chans, on_event) }
            }
            Self::Held => {
                assert!(limiter.phases.is_empty());
                limiter.run::<false, true>(chans, on_event);
            }
            Self::Dispatch => unreachable!(),
        }
    }
}

/// How a render is fed: block sizes in turn, resets before the first block
/// at or after each frame, and frames with onset counting off.
struct Schedule<'a> {
    chunks: &'a [usize],
    resets: &'a [usize],
    quiet: std::ops::Range<usize>,
}

/// Everything observable, as bits.
#[derive(Debug, PartialEq)]
struct Render {
    output: Vec<Vec<u64>>,
    events: Vec<(usize, usize)>,
    /// Per block: active, gain reduction bits, events.
    status: Vec<(bool, u64, u64)>,
    future: Vec<(u64, u64)>,
    /// Gain, applied, least applied (bits), time, last over, events,
    /// armed, delay position.
    state: [u64; 8],
}

fn render(
    path: Path,
    config: &LimiterConfig,
    rate: u32,
    input: &[Vec<f64>],
    schedule: &Schedule,
) -> Render {
    let mut limiter = path.build(config, rate, input.len());
    let mut data = input.to_vec();
    let frames = data[0].len();
    let mut events = Vec::new();
    let mut status = Vec::new();
    let mut resets = schedule.resets.iter().peekable();
    let (mut pos, mut block) = (0, 0);
    while pos < frames {
        if resets.next_if(|&&frame| frame <= pos).is_some() {
            limiter.reset();
        }
        limiter.set_learning(!schedule.quiet.contains(&pos));
        let n = schedule.chunks[block % schedule.chunks.len()].min(frames - pos);
        let mut chans: Vec<&mut [f64]> = data.iter_mut().map(|c| &mut c[pos..pos + n]).collect();
        path.process(&mut limiter, &mut chans, |frame, age| {
            assert!(frame < n);
            events.push((pos + frame, age));
        });
        let s = limiter.take_status();
        assert_eq!((s.headroom_db, s.learned_db), (0.0, 0.0));
        status.push((s.active, s.gain_reduction_db.to_bits(), s.events));
        pos += n;
        block += 1;
    }
    Render {
        output: data
            .iter()
            .map(|c| c.iter().map(|x| x.to_bits()).collect())
            .collect(),
        events,
        status,
        future: limiter
            .future
            .entries
            .iter()
            .map(|&(end, v)| (end, v.to_bits()))
            .collect(),
        state: [
            limiter.gain.to_bits(),
            limiter.applied.to_bits(),
            limiter.min_applied.to_bits(),
            limiter.time,
            limiter.last_over,
            limiter.events,
            u64::from(limiter.armed),
            limiter.delay_pos as u64,
        ],
    }
}

/// Panics at the first difference, with its context.
fn assert_same(expected: &Render, actual: &Render, context: &str) {
    for (c, (e, a)) in expected.output.iter().zip(&actual.output).enumerate() {
        if let Some(i) = e.iter().zip(a).position(|(e, a)| e != a) {
            panic!(
                "{context}: channel {c} frame {i}: {:#018x} != {:#018x}",
                e[i], a[i]
            );
        }
    }
    assert_eq!(expected.events, actual.events, "{context}: events");
    if let Some(b) = expected
        .status
        .iter()
        .zip(&actual.status)
        .position(|(e, a)| e != a)
    {
        panic!(
            "{context}: status of block {b}: {:?} != {:?}",
            expected.status[b], actual.status[b]
        );
    }
    assert_eq!(expected.status.len(), actual.status.len(), "{context}");
    assert_eq!(
        expected.future, actual.future,
        "{context}: scheduled minimum"
    );
    assert_eq!(expected.state, actual.state, "{context}: state");
}

/// Frames of the look-ahead, attack and release time constant.
fn geometry(config: &LimiterConfig, rate: u32) -> (usize, usize, usize) {
    let limiter = Limiter::new(config, rate, 1).unwrap();
    let release = (f64::from(rate) * config.release_ms / 1000.0).ceil() as usize;
    (limiter.delay[0].len(), limiter.attack, release)
}

/// A program for the first channel: unity noise, single overs a few ulps
/// either side of the detector and sample ceilings, pairs exactly an attack
/// or a look-ahead apart (requirements expiring as others mature), rising
/// adjacent overs, loud noise, near-Nyquist intersample overs, nonfinite and
/// extreme values, then silence long enough to release to unity.
fn program(config: &LimiterConfig, rate: u32) -> Vec<f64> {
    let (latency, attack, release) = geometry(config, rate);
    let detector = db_to_lin(config.ceiling_dbfs - DETECTOR_MARGIN_DB);
    let ceiling = db_to_lin(config.ceiling_dbfs);
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut noise = move || {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 11) as f64 / (1_u64 << 53) as f64 * 2.0 - 1.0
    };
    let gap = |x: &mut Vec<f64>, n: usize| x.resize(x.len() + n, 0.0);
    let mut x = Vec::new();
    for _ in 0..latency {
        x.push(0.3 * noise());
    }
    for v in [
        detector.next_down(),
        detector,
        detector.next_up(),
        ceiling.next_down(),
        ceiling,
        ceiling.next_up(),
    ] {
        x.push(-v);
        gap(&mut x, latency + 3);
    }
    for spacing in [1, 2, attack - 1, attack, attack + 1, latency - 1, latency] {
        for v in [1.2, 1.25, 1.1] {
            x.push(v * ceiling);
            gap(&mut x, spacing - 1);
        }
        gap(&mut x, 2 * latency);
    }
    x.extend([1.015_833_533_515_246, 1.016_416_432_090_755_8, 1.017]);
    gap(&mut x, latency + 7);
    for _ in 0..latency {
        x.push(1.8 * noise());
    }
    for i in 0..2 * latency {
        x.push(ceiling * 0.97 * (0.49 * std::f64::consts::TAU * i as f64 + 0.4).sin());
    }
    x.extend([
        f64::NAN,
        0.5,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::MAX,
        -f64::MAX,
        f64::MIN_POSITIVE / 3.0,
        -0.0,
        1e300,
        -1e300,
        f64::MAX,
        f64::MAX,
    ]);
    gap(&mut x, latency);
    for _ in 0..latency / 2 {
        x.push(noise() * 1.4);
    }
    if config.mode != LimiterMode::Off {
        gap(&mut x, 30 * release + 2 * latency);
    }
    x
}

/// `channels` linked channels: the program offset and scaled per channel,
/// so peaks alternate and coincide between them.
fn channels(x: &[f64], channels: usize) -> Vec<Vec<f64>> {
    (0..channels)
        .map(|c| {
            let scale = [1.0, -0.97, 0.5][c % 3];
            let shift = 5 * c;
            (0..x.len())
                .map(|i| if i < shift { 0.0 } else { x[i - shift] * scale })
                .collect()
        })
        .collect()
}

fn configs() -> [LimiterConfig; 4] {
    [
        LimiterConfig {
            mode: LimiterMode::Limit,
            release_ms: 10.0,
            ..Default::default()
        },
        LimiterConfig {
            mode: LimiterMode::AutoHeadroom,
            ceiling_dbfs: 0.0,
            lookahead_ms: 20.0,
            release_ms: 10.0,
        },
        LimiterConfig {
            mode: LimiterMode::Limit,
            ceiling_dbfs: -6.0,
            lookahead_ms: 7.3,
            release_ms: 25.0,
        },
        LimiterConfig {
            mode: LimiterMode::Off,
            ..Default::default()
        },
    ]
}

/// The release reaches unity or, for slow releases at high rates, the
/// last value where another step rounds back to the same gain. Every
/// path must still match the reference exactly.
fn assert_settled(bits: u64, config: &LimiterConfig, rate: u32) {
    let gain = f64::from_bits(bits);
    let step = Limiter::new(config, rate, 1).unwrap().release;
    assert!(gain > 0.999_999_999 && gain <= 1.0);
    assert_eq!(gain + step * (1.0 - gain), gain, "{rate} Hz {config:?}");
}

/// Every forced path against the original for `rates`, across configs,
/// partitions, resets and quiet stretches.
fn check_rates(rates: &[u32], channel_count: usize) {
    for rate in rates.iter().copied() {
        for config in configs() {
            if config.lookahead_ms > 5.0 && rate > 768_000 {
                continue;
            }
            let (latency, ..) = geometry(&config, rate);
            let input = channels(&program(&config, rate), channel_count);
            let frames = input[0].len();
            let irregular = [0, 1, 17, 257, 63];
            let odd = [latency - 1, 0, latency, latency + 1, 2, 4096];
            let mut chunkings: Vec<&[usize]> = vec![&irregular[..], &odd[..]];
            if rate <= 192_000 {
                chunkings.push(&[1]);
            }
            let resets = [frames / 3, frames / 3 + 1, 2 * frames / 3];
            for (k, chunks) in chunkings.into_iter().enumerate() {
                let schedule = Schedule {
                    chunks,
                    resets: if k == 1 { &resets[..] } else { &[] },
                    quiet: frames / 4..frames / 2,
                };
                let original = render(Path::Original, &config, rate, &input, &schedule);
                if config.mode == LimiterMode::Limit {
                    assert!(!original.events.is_empty(), "{rate} {config:?}");
                }
                if config.mode != LimiterMode::Off {
                    assert!(original.status.iter().any(|s| s.1 != 0));
                    assert_settled(original.state[0], &config, rate);
                }
                for path in Path::all(detection_factor(rate)).into_iter().skip(1) {
                    let context = format!("{path:?} {rate} Hz {config:?} chunking {k}");
                    let actual = render(path, &config, rate, &input, &schedule);
                    assert_same(&original, &actual, &context);
                }
            }
        }
    }
}

#[test]
fn base_rate_paths_match_original() {
    check_rates(&[44_100, 48_000], 2);
}

#[test]
fn double_and_quadruple_rate_paths_match_original() {
    check_rates(&[88_200, 96_000, 176_400, 192_000], 2);
}

#[test]
fn high_rate_paths_match_original() {
    check_rates(&[352_800, 384_000, 705_600, 768_000, 1_536_000], 2);
}

/// Detector sums that overflow (finite samples near the largest double)
/// stay out of the peak on every path, as `max` drops the NaN.
#[test]
fn overflowing_detector_sums_match_original() {
    let config = LimiterConfig {
        mode: LimiterMode::Limit,
        ..Default::default()
    };
    let mut x = vec![0.0; 2_000];
    for (i, v) in x.iter_mut().enumerate().skip(300).take(400) {
        *v = if i % 2 == 0 { f64::MAX } else { -f64::MAX };
    }
    for rate in [48_000, 96_000, 192_000] {
        let input = channels(&x, 2);
        let schedule = Schedule {
            chunks: &[0, 1, 17, 257, 63],
            resets: &[],
            quiet: 0..0,
        };
        let original = render(Path::Original, &config, rate, &input, &schedule);
        assert!(
            original
                .output
                .iter()
                .flatten()
                .all(|&b| f64::from_bits(b).is_finite())
        );
        for path in Path::all(detection_factor(rate)).into_iter().skip(1) {
            let actual = render(path, &config, rate, &input, &schedule);
            assert_same(&original, &actual, &format!("{path:?} {rate} Hz"));
        }
    }
}

/// Clusters of rising adjacent overs whose requirements fall by the attack
/// slope give or take an ulp, spaced around the attack, alternating between
/// two channels.
fn clusters(config: &LimiterConfig, rate: u32, mut seed: u64) -> Vec<Vec<f64>> {
    let (latency, attack, release) = geometry(config, rate);
    let detector = db_to_lin(config.ceiling_dbfs - DETECTOR_MARGIN_DB);
    let slope = 1.0 / attack as f64;
    let mut uniform = move || {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 11) as f64 / (1_u64 << 53) as f64
    };
    let mut x = vec![Vec::new(), Vec::new()];
    for _ in 0..60 {
        let c = usize::from(uniform() < 0.5);
        let mut required = 0.3 + 0.65 * uniform();
        for _ in 0..2 + (uniform() * 5.0) as usize {
            x[c].push(detector / required);
            x[1 - c].push(0.1 * (uniform() - 0.5));
            // Within an ulp of the slope: each requirement may dominate the
            // last, at the edge of rounding.
            required -= slope;
            required =
                [required.next_down(), required, required.next_up()][(uniform() * 3.0) as usize];
        }
        let gap = [1, 2, attack - 1, attack, attack + 1][(uniform() * 5.0) as usize];
        for chan in &mut x {
            chan.resize(chan.len() + gap - 1, 0.0);
        }
    }
    for chan in &mut x {
        chan.resize(chan.len() + 30 * release + 2 * latency, 0.0);
    }
    x
}

/// Frames where the future minimum, read before the frame, lies above the
/// requirement maturing: the queue-free path depends on recomputing it.
fn rounded_frames(config: &LimiterConfig, rate: u32, input: &[Vec<f64>]) -> usize {
    let mut limiter = Path::Held.build(config, rate, input.len());
    let mut data = input.to_vec();
    let mut rounded = 0;
    for i in 0..data[0].len() {
        let delayed_peak = limiter
            .delay
            .iter()
            .fold(0.0_f64, |p, d| p.max(d[limiter.delay_pos].abs()));
        let future = limiter.future.get(limiter.time);
        if delayed_peak > limiter.detector_ceiling
            && future > limiter.detector_ceiling / delayed_peak
        {
            rounded += 1;
        }
        let mut chans: Vec<&mut [f64]> = data.iter_mut().map(|c| &mut c[i..=i]).collect();
        Path::Held.process(&mut limiter, &mut chans, |_, _| {});
    }
    rounded
}

/// Without support, the requirement recomputed from the frame leaving the
/// delay schedules exactly the gain the pending ring and hold queue did,
/// through dominating overs, coincident expiry and release.
#[test]
fn queue_free_scheduling_matches_held_queues() {
    let mut rounded = 0;
    let rates = [352_800, 384_000, 705_600, 768_000, 1_536_000, 3_072_000];
    for (k, rate) in rates.into_iter().enumerate() {
        for (j, (ceiling_dbfs, lookahead_ms)) in [(-0.5, 5.0), (-3.7, 9.1)].into_iter().enumerate()
        {
            let config = LimiterConfig {
                mode: LimiterMode::Limit,
                ceiling_dbfs,
                lookahead_ms,
                release_ms: 10.0,
            };
            let input = clusters(&config, rate, (2 * k + j + 1) as u64);
            rounded += rounded_frames(&config, rate, &input);
            let schedule = Schedule {
                chunks: &[0, 1, 17, 257, 63, 4096],
                resets: &[],
                quiet: 0..0,
            };
            let held = render(Path::Held, &config, rate, &input, &schedule);
            assert!(!held.events.is_empty());
            assert_settled(held.state[0], &config, rate);
            for path in Path::all(1).into_iter().filter(|&p| p != Path::Held) {
                let context = format!("{path:?} {rate} Hz {config:?}");
                assert_same(
                    &held,
                    &render(path, &config, rate, &input, &schedule),
                    &context,
                );
            }
        }
    }
    assert!(rounded > 0, "no frame needed the recomputed requirement");
}

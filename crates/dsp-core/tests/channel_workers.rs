//! Channel workers ([`Chain::attach_workers`]): the output is bit for bit
//! the single-threaded chain's, for every kind of stage after crossfeed and
//! every upsampler runtime; a late worker makes the chain silent (and the
//! wait bounded), then it resets and plays on exactly as a reset chain.

#[path = "common/harmonics_wiring.rs"]
mod wiring;

use audivane_dsp_core::chain::{AbChain, Chain, ChainSpec, Side};
use audivane_dsp_core::harmonics::HarmonicsAnalysisConfig;
use audivane_dsp_core::presets::FilterPreset;
use audivane_dsp_core::workers::LanePool;
use audivane_protocol::{
    Band, ChainConfig, ChannelEq, ConvolutionConfig, CrossfeedConfig, CrossfeedMode, DcBlockConfig,
    DitherKind, EqProfile, FilterType, HarmonicsBias, HarmonicsLayer, HarmonicsSag, LimiterConfig,
    LimiterMode, OutputConfig, PitchConfig, RateTarget, TiltConfig, TiltPivot, UpsamplerConfig,
};
use std::sync::Arc;
use std::time::{Duration, Instant};

const RATE: u32 = 44_100;
const MAX_BLOCK: usize = 512;

/// A harmonics output stage into an inline speaker-like curve (the
/// built-in loads are data, not needed here).
fn output_stage() -> audivane_protocol::OutputStage {
    use audivane_protocol::output_stage::{ImpedanceCurve, ImpedancePoint, LoadRef};
    let points = (0..120)
        .map(|i| {
            let hz = 10.0 * 10f64.powf(4.0 * f64::from(i) / 119.0);
            // 6 ohms plus a bass peak and a rising top.
            let x = (hz / 60.0).ln();
            ImpedancePoint {
                hz,
                ohm: 6.0 + 20.0 * (-x * x * 4.0).exp() + hz / 4_000.0,
                deg: None,
            }
        })
        .collect();
    audivane_protocol::OutputStage {
        feedback: None,
        enabled: true,
        preset: None,
        source_ohm: 2.0,
        nominal_ohm: 8.0,
        low_hz: Some(12.0),
        high: Some(audivane_protocol::OutputResonance {
            hz: 45_000.0,
            q: 0.7,
        }),
        load: Some(LoadRef::Curve(ImpedanceCurve {
            name: "test".into(),
            points,
        })),
    }
}

fn lcg(seed: &mut u64) -> f64 {
    *seed = seed
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    ((*seed >> 11) as f64) / ((1u64 << 53) as f64) * 2.0 - 1.0
}

/// A pool that waits up to a minute for a lane: the output tests do not
/// depend on how busy the machine is (the late-worker test uses
/// [`late_pool`]).
fn pool(workers: usize) -> Arc<LanePool> {
    let p = late_pool(workers);
    p.set_min_wait(Duration::from_secs(60));
    p
}

/// A pool with the engine's deadline (two blocks), its workers started.
fn late_pool(workers: usize) -> Arc<LanePool> {
    let p = LanePool::spawn(workers, |_| {}).unwrap();
    assert!(p.wait_started(Duration::from_secs(10)));
    p
}

fn band(kind: FilterType, freq_hz: f64, gain_db: f64, q: f64) -> Band {
    Band {
        kind,
        freq_hz,
        gain_db,
        q,
        enabled: true,
    }
}

/// Every stage on, the EQ different per channel, a manual kernel at `target`.
fn full(target: RateTarget, taps: usize) -> ChainConfig {
    ChainConfig {
        dc_block: Some(DcBlockConfig::default()),
        crossfeed: Some(CrossfeedConfig {
            enabled: true,
            mode: CrossfeedMode::Bs2bDefault,
            ..Default::default()
        }),
        eq: Some(EqProfile {
            name: "test".into(),
            preamp_db: -3.0,
            bands: vec![
                band(FilterType::Peaking, 1000.0, 3.0, 1.0),
                band(FilterType::LowShelf, 100.0, -2.0, 0.7),
            ],
            left: Some(ChannelEq {
                enabled: true,
                preamp_db: -1.0,
                bands: vec![band(FilterType::Peaking, 250.0, -1.5, 1.5)],
            }),
            right: Some(ChannelEq {
                enabled: true,
                preamp_db: -2.0,
                bands: vec![band(FilterType::Peaking, 500.0, 2.0, 1.0)],
            }),
            tilt: Some(TiltConfig {
                enabled: true,
                slope_db_per_oct: Some(-0.7),
                total_db: None,
                start_hz: 20.0,
                end_hz: 1000.0,
                pivot: TiltPivot::End,
            }),
            ..Default::default()
        }),
        convolution: vec![ConvolutionConfig {
            name: Some("test-ir".into()),
            enabled: true,
            ir_path: "unused.wav".into(),
            gain_db: -1.0,
            matrix: None,
            calibration: false,
        }],
        upsampler: audivane_dsp_core::resample::ManualConfig {
            target,
            taps,
            ..Default::default()
        }
        .into_upsampler_config()
        .unwrap(),
        harmonics: Some({
            let mut h = HarmonicsAnalysisConfig::default();
            h.layers.push(
                HarmonicsAnalysisConfig::from_preset("output_transformer")
                    .unwrap()
                    .layers[0]
                    .clone(),
            );
            h.layers.push(
                HarmonicsAnalysisConfig::from_preset("tape_studio")
                    .unwrap()
                    .layers[0]
                    .clone(),
            );
            // A layer with sag and bias (its own envelope state per channel).
            let mut dynamic = HarmonicsAnalysisConfig::from_preset("pentode")
                .unwrap()
                .layers[0]
                .clone();
            if let HarmonicsLayer::Chebyshev(l) = &mut dynamic {
                l.sag = Some(HarmonicsSag::new(3.0, 2.0, 30.0));
                l.bias = Some(HarmonicsBias::new(0.1, 5.0, 80.0));
            }
            h.layers.push(dynamic);
            // A tilted layer with sag and bias (per-order filter state).
            let mut tilted = HarmonicsAnalysisConfig::from_preset("pp_pentode_feedback")
                .unwrap()
                .layers[0]
                .clone();
            if let HarmonicsLayer::Chebyshev(l) = &mut tilted {
                assert!(l.tilt.is_some());
                l.sag = Some(HarmonicsSag::new(2.0, 1.0, 20.0));
                l.bias = Some(HarmonicsBias::new(-0.1, 3.0, 60.0));
            }
            h.layers.push(tilted);
            h.output_stage = Some(output_stage());
            wiring::fitted(h)
        }),
        output: OutputConfig {
            bits: 24,
            dither: DitherKind::Shaped,
        },
        limiter: LimiterConfig {
            mode: LimiterMode::Limit,
            ..Default::default()
        },
        ..ChainConfig::neutral()
    }
}

/// Per-channel IRs (different), or one mono IR for both.
fn irs(channels: usize, taps: usize, seed: u64) -> Vec<Vec<f64>> {
    let mut seed = seed;
    (0..channels)
        .map(|_| {
            (0..taps)
                .map(|i| lcg(&mut seed) * (-(i as f64) / 8_000.0).exp() * 0.02)
                .collect()
        })
        .collect()
}

fn spec(config: ChainConfig, irs: Option<Vec<Vec<f64>>>) -> ChainSpec {
    ChainSpec {
        config,
        sample_rate: RATE,
        channels: 2,
        max_block: MAX_BLOCK,
        irs: irs.map(Into::into),
    }
}

/// Uneven call sizes up to the max block, 0 and 1 included.
fn blocks(total: usize) -> Vec<usize> {
    let pattern = [MAX_BLOCK, 1, 0, 300, 37, MAX_BLOCK - 1, 128, 511, 2];
    let mut out = Vec::new();
    let mut sum = 0;
    for i in 0.. {
        if sum >= total {
            break;
        }
        let n = pattern[i % pattern.len()];
        out.push(n);
        sum += n;
    }
    out
}

/// Loud stereo noise with a different signal per channel, some samples
/// over full scale (the limiter and the quantizer's clips run).
fn input(frames: usize) -> Vec<f32> {
    let mut seed = 77;
    (0..frames * 2)
        .map(|i| {
            let x = lcg(&mut seed) * 0.6;
            let burst = if (i / 2) % 9000 < 300 { 2.2 } else { 1.0 };
            (x * burst) as f32
        })
        .collect()
}

/// Something that processes interleaved f32 blocks.
trait Run {
    fn run(&mut self, input: &[f32], out: &mut [i32], tap: &mut [f32]) -> String;
    fn out_frames(&self, frames: usize) -> usize;
}

impl Run for Chain {
    fn run(&mut self, input: &[f32], out: &mut [i32], tap: &mut [f32]) -> String {
        let mut gain = audivane_dsp_core::gain::StereoGainRamp::unity(self.output_rate());
        format!(
            "{:?}",
            self.process_f32_with_gain_tapped(input, out, &mut gain, Some(tap))
        )
    }
    fn out_frames(&self, frames: usize) -> usize {
        self.output_frames(frames)
    }
}

impl Run for AbChain {
    fn run(&mut self, input: &[f32], out: &mut [i32], tap: &mut [f32]) -> String {
        let mut gain = audivane_dsp_core::gain::StereoGainRamp::unity(self.output_rate());
        format!(
            "{:?}",
            self.process_f32_with_gain_tapped(input, out, &mut gain, Some(tap))
        )
    }
    fn out_frames(&self, frames: usize) -> usize {
        self.output_frames(frames)
    }
}

/// Run both over the same blocks; every output sample, tap sample and
/// clip statistic must agree. `each` runs before every block on both.
fn assert_identical<C: Run>(
    what: &str,
    single: &mut C,
    multi: &mut C,
    total: usize,
    mut each: impl FnMut(usize, &mut C),
) {
    let x = input(total);
    let max_out = single.out_frames(MAX_BLOCK).max(MAX_BLOCK) * 64;
    let (mut o1, mut o2) = (vec![0i32; max_out * 2], vec![0i32; max_out * 2]);
    let (mut t1, mut t2) = (vec![0f32; max_out * 2], vec![0f32; max_out * 2]);
    let mut pos = 0;
    let mut nonzero = false;
    for (i, n) in blocks(total).into_iter().enumerate() {
        let n = n.min(total - pos);
        each(i, single);
        each(i, multi);
        let k = single.out_frames(n);
        assert_eq!(k, multi.out_frames(n), "{what}: output frames, block {i}");
        let block = &x[pos * 2..(pos + n) * 2];
        let s1 = single.run(block, &mut o1, &mut t1);
        let s2 = multi.run(block, &mut o2, &mut t2);
        assert_eq!(s1, s2, "{what}: clip statistics, block {i}");
        if let Some(j) = (0..k * 2).find(|&j| o1[j] != o2[j]) {
            panic!(
                "{what}: block {i}, sample {j} (channel {}): {} vs {}",
                j % 2,
                o1[j],
                o2[j]
            );
        }
        assert!(
            t1[..k * 2]
                .iter()
                .zip(&t2[..k * 2])
                .all(|(a, b)| a.to_bits() == b.to_bits()),
            "{what}: tap differs, block {i}"
        );
        nonzero |= o1[..k * 2].iter().any(|&v| v != 0);
        pos += n;
    }
    assert!(nonzero, "{what}: the test signal reached the output");
}

fn pair(
    config: ChainConfig,
    irs: Option<Vec<Vec<f64>>>,
    workers: &Arc<LanePool>,
) -> (Chain, Chain) {
    let single = Chain::new(spec(config.clone(), irs.clone()));
    let mut multi = Chain::new(spec(config, irs));
    assert!(multi.attach_workers(workers), "the chain splits");
    assert!(multi.uses_workers() && !single.uses_workers());
    (single, multi)
}

fn assert_crossfeed_workers(
    what: &str,
    config: ChainConfig,
    irs: Option<Vec<Vec<f64>>>,
    frames: usize,
) {
    let workers = pool(1);
    let (mut single, mut multi) = pair(config, irs, &workers);
    assert_identical(what, &mut single, &mut multi, frames, |_, _| {});
    single.reset();
    multi.reset();
    assert_identical(what, &mut single, &mut multi, 6_000, |_, _| {});
    assert_eq!(
        workers
            .stats()
            .late_blocks
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
}

#[test]
fn crossfeed_workers_match_with_stereo_ir() {
    assert_crossfeed_workers(
        "x4 kernel, stereo IRs",
        full(RateTarget::Ratio(4), 8191),
        Some(irs(2, 40_000, 5)),
        40_000,
    );
}

#[test]
fn crossfeed_workers_match_with_mono_ir() {
    assert_crossfeed_workers(
        "x2 kernel, mono IR",
        full(RateTarget::Ratio(2), 4096),
        Some(irs(1, 20_000, 6)),
        24_000,
    );
}

#[test]
fn crossfeed_workers_match_with_tail_stages() {
    // 40000 taps per branch. All non-uniform partitions are heard in the run.
    let mut c = full(RateTarget::Ratio(4), 160_000);
    c.convolution.clear();
    assert_crossfeed_workers("x4 long kernel", c, None, 40_000);
}

#[test]
fn crossfeed_workers_match_at_a_rational_rate() {
    assert_crossfeed_workers(
        "44.1 -> 96 kHz",
        full(RateTarget::Rate(96_000), 4096),
        Some(irs(2, 3_000, 7)),
        8_000,
    );
}

#[test]
fn crossfeed_workers_match_without_upsampling() {
    let mut c = full(RateTarget::Ratio(2), 64);
    c.upsampler.target = RateTarget::Off;
    assert_crossfeed_workers("x1", c, Some(irs(2, 5_000, 8)), 8_000);
}

#[test]
fn crossfeed_workers_match_with_harmonics_in_series() {
    let mut c = full(RateTarget::Ratio(4), 1024);
    c.convolution.clear();
    assert_crossfeed_workers("harmonics in series", c, None, 8_000);
}

#[test]
fn crossfeed_workers_match_with_pitch_before_the_split() {
    let mut c = full(RateTarget::Ratio(2), 1024);
    c.pitch = PitchConfig {
        enabled: true,
        cents: 23.0,
        ..Default::default()
    };
    c.convolution.clear();
    assert_crossfeed_workers("pitch before the split", c, None, 8_000);
}

fn assert_upsampler_workers(preset: FilterPreset, ratio: u32, frames: usize) {
    let workers = pool(1);
    let mut config = full(RateTarget::Ratio(ratio), 64);
    config.upsampler = UpsamplerConfig {
        target: RateTarget::Ratio(ratio),
        preset: Some(preset.name().to_string()),
        ..Default::default()
    };
    config.convolution.clear();
    let (mut single, mut multi) = pair(config, None, &workers);
    assert_identical(preset.name(), &mut single, &mut multi, frames, |_, _| {});
}

// One default witness per runtime. Large FFT blocks need a longer record
// to reach steady playback. Keep the other runtimes on the same odd blocks.
macro_rules! upsampler_worker_cases {
    ($($name:ident: $preset:ident, $ratio:literal, $frames:literal;)*) => {
        $(
            #[test]
            fn $name() {
                assert_upsampler_workers(FilterPreset::$preset, $ratio, $frames);
            }
        )*
    };
}

upsampler_worker_cases! {
    upsampler_workers_block_fft_fast: BlockFftFast, 4, 12_000;
    upsampler_workers_block_fft: BlockFft, 2, 40_000;
    upsampler_workers_elliptic: CascadeElliptic, 4, 3_000;
    upsampler_workers_inverse_chebyshev: CascadeInverseChebyshev, 6, 3_000;
    upsampler_workers_cascade_fir: CascadeFir, 8, 3_000;
    upsampler_workers_cascade_fft: CascadeFft, 4, 3_000;
    upsampler_workers_nos: Nos, 4, 3_000;
    upsampler_workers_cosine: Cosine, 4, 3_000;
    upsampler_workers_catmull_rom: CatmullRom, 2, 3_000;
    upsampler_workers_table_sinc: TableSinc, 4, 3_000;
    upsampler_workers_gaussian: GaussianShort, 8, 3_000;
    upsampler_workers_kaiser: KaiserSteep, 2, 3_000;
}

/// A filter matrix couples the channels: it and the EQ before it stay
/// whole (on the audio thread), the stages after it split; the output is
/// bit for bit the single-threaded chain's.
#[test]
fn a_filter_matrix_chain_is_bit_identical_on_workers() {
    assert_filter_matrix_worker_identity(8_000);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_filter_matrix_worker_identity_over_the_long_record() {
    assert_filter_matrix_worker_identity(30_000);
}

fn assert_filter_matrix_worker_identity(frames: usize) {
    use audivane_dsp_core::matrix::{ConvIrs, FilterMatrix};
    let workers = pool(1);
    let f = irs(2, 3_000, 9);
    let g = irs(2, 1_500, 10);
    let mut m = FilterMatrix::new(2);
    m.set(0, 0, f[0].clone());
    m.set(0, 1, g[0].clone());
    m.set(1, 1, f[1].clone());
    let mut sub = FilterMatrix::new(2);
    sub.set(0, 0, g[1].clone());
    sub.set(0, 1, f[0].clone());
    for (what, config, m) in [
        ("x4 kernel, 2x2 matrix", full(RateTarget::Ratio(4), 4096), m),
        (
            "x2 kernel, 2 -> 1 sum",
            full(RateTarget::Ratio(2), 1024),
            sub,
        ),
    ] {
        let irs = Some(ConvIrs::Matrix(m));
        let mk = |irs: Option<ConvIrs>| ChainSpec {
            config: config.clone(),
            sample_rate: RATE,
            channels: 2,
            max_block: MAX_BLOCK,
            irs,
        };
        let mut single = Chain::new(mk(irs.clone()));
        let mut multi = Chain::new(mk(irs));
        assert!(
            multi.attach_workers(&workers) && multi.uses_workers(),
            "{what}: the chain splits"
        );
        assert_identical(what, &mut single, &mut multi, frames, |_, _| {});
        single.reset();
        multi.reset();
        assert_identical(what, &mut single, &mut multi, 6_000, |_, _| {});
    }
}

#[test]
fn ab_pairs_are_bit_identical_on_workers() {
    assert_mixed_ab_worker_identity(24_000, false);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_mixed_ab_worker_identity_over_repeated_fades() {
    assert_mixed_ab_worker_identity(60_000, true);
}

fn assert_mixed_ab_worker_identity(frames: usize, repeated_fades: bool) {
    let workers = pool(1);
    let level = audivane_dsp_core::ab_level::AbLevel::from_config(
        &audivane_protocol::ipc::LevelMatch::default(),
        audivane_protocol::ipc::AbHeadroom::Auto,
    );
    let a = full(RateTarget::Ratio(4), 8191);
    let mut b = full(RateTarget::Ratio(4), 2047);
    b.eq = None;
    b.harmonics = None;
    b.convolution.clear();
    // B's own quantizer: the output compare's cut.
    b.output.bits = 16;
    b.output.dither = DitherKind::Tpdf;
    let a = spec(a, Some(irs(2, 20_000, 9)));
    let b = spec(b, None);
    let build = || AbChain::new(a.clone(), b.clone(), level).unwrap();
    let (mut single, mut multi) = (build(), build());
    assert!(multi.attach_workers(&workers) && multi.uses_workers());
    assert_identical(
        "A/B",
        &mut single,
        &mut multi,
        frames,
        |i, ab: &mut AbChain| {
            if i % 40 == 5 && (repeated_fades || i <= 45) {
                let side = if (i / 40) % 2 == 0 { Side::B } else { Side::A };
                ab.select(side, 700);
            }
            if i == 20 {
                assert_eq!(ab.current(), Side::B);
            } else if i == 60 {
                assert_eq!(ab.current(), Side::A);
            }
        },
    );
    assert_eq!(single.current(), multi.current());
    single.reset();
    multi.reset();
    assert!(multi.uses_workers());
    assert_identical("A/B after reset", &mut single, &mut multi, 6_000, |_, _| {});
}

fn stat(p: &LanePool, which: fn(&audivane_dsp_core::workers::PoolStats) -> u64) -> u64 {
    which(p.stats())
}

fn panics(s: &audivane_dsp_core::workers::PoolStats) -> u64 {
    s.panics.load(std::sync::atomic::Ordering::Relaxed)
}

/// A lane that panics on its worker: that block and every later one are
/// digital silence, never the lane's stale or half-written buffers (which
/// still hold the last block's sound).
#[test]
fn a_panicking_lane_gives_silence_never_its_buffers() {
    let workers = pool(1);
    let mut config = full(RateTarget::Ratio(2), 2048);
    config.convolution.clear();
    let mut chain = Chain::new(spec(config, None));
    assert!(chain.attach_workers(&workers));
    let x = input(40 * MAX_BLOCK);
    let n = MAX_BLOCK;
    let block = |i: usize| &x[(i % 40) * n * 2..(i % 40 + 1) * n * 2];
    let out_n = chain.output_frames(n) * 2;
    let (mut out, mut tap) = (vec![0i32; out_n], vec![0f32; out_n]);
    for i in 0..10 {
        chain.run(block(i), &mut out, &mut tap);
    }
    assert!(out.iter().any(|&v| v != 0));
    workers.panic_next(0);
    for i in 10..30 {
        chain.run(block(i), &mut out, &mut tap);
        assert!(out.iter().all(|&v| v == 0), "block {i} after the panic");
        assert!(tap.iter().all(|&v| v == 0.0), "tap, block {i}");
    }
    assert_eq!(stat(&workers, panics), 1);
}

/// A late worker: the block is silent and the wait bounded; the chain stays
/// silent while the lane is out, then resets and plays on exactly as a
/// chain reset at the same point.
#[test]
fn a_late_worker_gives_silence_then_a_reset_never_a_hang() {
    let workers = late_pool(1);
    let config = full(RateTarget::Ratio(4), 4096);
    let ir = Some(irs(2, 10_000, 3));
    let mut chain = Chain::new(spec(config.clone(), ir.clone()));
    assert!(chain.attach_workers(&workers));
    // The warm-up must not depend on the machine's load; the stall below
    // runs against the engine's own deadline.
    workers.set_min_wait(Duration::from_secs(60));
    let x = input(200 * MAX_BLOCK);
    let n = MAX_BLOCK;
    let block = |i: usize| &x[(i % 200) * n * 2..(i % 200 + 1) * n * 2];
    let out_n = chain.output_frames(n) * 2;
    let mut out = vec![0i32; out_n];
    let mut tap = vec![0f32; out_n];
    for i in 0..20 {
        chain.run(block(i), &mut out, &mut tap);
    }
    assert!(out.iter().any(|&v| v != 0));

    // The worker sleeps a second before its next lane: far past the
    // deadline (two 512-frame blocks at 44.1 kHz, 23 ms), and longer than
    // the few blocks below take.
    workers.set_min_wait(Duration::ZERO);
    workers.stall_next(0, Duration::from_millis(1000));
    let t0 = Instant::now();
    chain.run(block(20), &mut out, &mut tap);
    assert!(out.iter().all(|&v| v == 0), "a late block is silent");
    assert!(tap.iter().all(|&v| v == 0.0));
    let late = |p: &LanePool| {
        p.stats()
            .late_blocks
            .load(std::sync::atomic::Ordering::Relaxed)
    };
    assert_eq!(late(&workers), 1);

    // While the lane is out: silence.
    let mut i = 21;
    for _ in 0..4 {
        chain.run(block(i), &mut out, &mut tap);
        assert!(out.iter().all(|&v| v == 0));
        i += 1;
    }
    assert!(!workers.is_idle(0), "the stalled lane was still out");
    // Wait for the stalled job to end; then the chain is back, reset at
    // its grid position: it matches a fresh chain from here on.
    // From here on the comparison must not depend on the machine's load.
    workers.set_min_wait(Duration::from_secs(60));
    while !workers.is_idle(0) {
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "the stalled job never ended"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let mut fresh = Chain::new(spec(config, ir));
    for j in i..i + 60 {
        let mut o2 = vec![0i32; out_n];
        let mut t2 = vec![0f32; out_n];
        chain.run(block(j), &mut out, &mut tap);
        fresh.run(block(j), &mut o2, &mut t2);
        assert_eq!(out, o2, "block {j} after the recovery");
    }
    assert!(out.iter().any(|&v| v != 0));
    assert_eq!(late(&workers), 1);
}

/// A late lane that panics: when it comes back the chain does not recover
/// (which would play it), it stays silent.
#[test]
fn a_late_lane_that_panicked_stays_silent_when_it_is_back() {
    let workers = late_pool(1);
    let mut config = full(RateTarget::Ratio(2), 2048);
    config.convolution.clear();
    let mut chain = Chain::new(spec(config, None));
    assert!(chain.attach_workers(&workers));
    workers.set_min_wait(Duration::from_secs(60));
    let x = input(40 * MAX_BLOCK);
    let n = MAX_BLOCK;
    let block = |i: usize| &x[(i % 40) * n * 2..(i % 40 + 1) * n * 2];
    let out_n = chain.output_frames(n) * 2;
    let (mut out, mut tap) = (vec![0i32; out_n], vec![0f32; out_n]);
    for i in 0..10 {
        chain.run(block(i), &mut out, &mut tap);
    }
    assert!(out.iter().any(|&v| v != 0));
    workers.set_min_wait(Duration::ZERO);
    workers.stall_next(0, Duration::from_millis(500));
    workers.panic_next(0);
    chain.run(block(10), &mut out, &mut tap);
    assert!(out.iter().all(|&v| v == 0), "the late block");
    let t = Instant::now();
    while stat(&workers, panics) == 0 || !workers.is_idle(0) {
        assert!(t.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(1));
    }
    for i in 11..30 {
        chain.run(block(i), &mut out, &mut tap);
        assert!(
            out.iter().all(|&v| v == 0),
            "block {i} after the late panic"
        );
    }
}

#[test]
fn stage_overlap_keeps_pcm_and_live_tap_on_the_rational_grid() {
    let mut config = full(RateTarget::Rate(192_000), 2048);
    config.output.dither = DitherKind::None;
    config.limiter.mode = LimiterMode::Off;
    let make = || Chain::new(spec(config.clone(), Some(irs(2, 1024, 4))));
    let channels = pool(1);
    let upsamplers = pool(2);
    let mut serial = make();
    let mut overlap = make();
    assert!(serial.attach_workers(&channels));
    assert!(overlap.attach_workers(&channels));
    assert!(overlap.enable_stage_overlap(&upsamplers, MAX_BLOCK));
    let delay = overlap.latency_out_frames() - serial.latency_out_frames();
    assert_eq!(delay, overlap.max_output_frames());
    assert_eq!(overlap.tail_out_frames(), serial.tail_out_frames() + delay);
    for chain in [&mut serial, &mut overlap] {
        chain.set_harmonics_tap(true);
        chain.reset_to(19);
    }

    let mut actual = Vec::new();
    let mut expected = Vec::new();
    let mut input_actual = Vec::new();
    let mut input_expected = Vec::new();
    let mut output_actual = Vec::new();
    let mut output_expected = Vec::new();
    let frames = blocks(6400);
    let x = input(frames.iter().sum());
    let mut at = 0;
    let mut y = vec![0; serial.max_output_frames() * 2];
    for n in frames {
        for (chain, pcm, tap_in, tap_out) in [
            (
                &mut serial,
                &mut expected,
                &mut input_expected,
                &mut output_expected,
            ),
            (
                &mut overlap,
                &mut actual,
                &mut input_actual,
                &mut output_actual,
            ),
        ] {
            let samples = chain.output_frames(n) * 2;
            chain.process_f32(&x[at..at + n * 2], &mut y[..samples]);
            pcm.extend_from_slice(&y[..samples]);
            if n != 0 {
                let tap = chain.harmonics_tap().unwrap();
                assert_eq!(tap.input.len() * 2, samples);
                tap_in.extend_from_slice(tap.input);
                tap_out.extend_from_slice(tap.output);
            }
        }
        at += n * 2;
    }
    assert!(actual[..delay * 2].iter().all(|&v| v == 0));
    assert!(input_actual[..delay].iter().all(|&v| v == 0.0));
    assert!(output_actual[..delay].iter().all(|&v| v == 0.0));
    assert_eq!(
        &actual[delay * 2..],
        &expected[..expected.len() - delay * 2]
    );
    assert_eq!(
        &input_actual[delay..],
        &input_expected[..input_expected.len() - delay]
    );
    assert_eq!(
        &output_actual[delay..],
        &output_expected[..output_expected.len() - delay]
    );
}

#[test]
fn stage_overlap_handover_keeps_queued_samples() {
    let channels = pool(1);
    let upsamplers = pool(2);
    let make = || {
        let mut c = Chain::new(spec(
            full(RateTarget::Ratio(2), 1024),
            Some(irs(2, 1024, 4)),
        ));
        assert!(c.attach_workers(&channels));
        assert!(c.enable_stage_overlap(&upsamplers, 173));
        c
    };
    let mut reference = make();
    let mut outgoing = make();
    let mut incoming = make();
    let x = input(4096);
    let mut expected = vec![0; reference.max_output_frames() * 2];
    let mut actual = expected.clone();

    for (i, block) in x.chunks(173 * 2).enumerate() {
        if i == 10 {
            assert!(incoming.take_over_upstream(&mut outgoing, usize::MAX));
        }
        let playing = if i < 10 { &mut outgoing } else { &mut incoming };
        let len = block.len() * 2;
        reference.process_f32(block, &mut expected[..len]);
        playing.process_f32(block, &mut actual[..len]);
        assert_eq!(&actual[..len], &expected[..len]);
    }
}

#[test]
fn late_harmonics_worker_silences_and_reprimes_both_channels() {
    const BLOCK: usize = 128;
    let channels = pool(1);
    let upsamplers = pool(2);
    let mut config = full(RateTarget::Ratio(2), 1024);
    config.output.dither = DitherKind::None;
    config.limiter.mode = LimiterMode::Off;
    let make = || {
        let mut c = Chain::new(spec(config.clone(), Some(irs(2, 1024, 4))));
        assert!(c.attach_workers(&channels));
        assert!(c.enable_stage_overlap(&upsamplers, BLOCK));
        c
    };
    let mut chain = make();
    let mut fresh = make();
    let x = input(BLOCK);
    let mut out = [0; BLOCK * 4];
    chain.process_f32(&x, &mut out);
    assert_eq!(chain.worker_late_blocks(), 0, "prime the overlap");
    // The split's channel pool sets the single deadline used for both
    // pools. Give the upsampler lanes room to finish during the injected
    // miss, while the Harmonics job is still blocked.
    channels.set_min_wait(Duration::from_millis(250));
    channels.stall_next(0, Duration::from_secs(1));
    out.fill(7);
    chain.process_f32(&x, &mut out);
    assert_eq!(chain.worker_late_blocks(), 1);
    assert!(out.iter().all(|&v| v == 0));
    // Once the stalled job ends the chain reprimes both channels.
    let start = Instant::now();
    assert!(upsamplers.is_idle(0) && upsamplers.is_idle(1));
    while !channels.is_idle(0) {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "the stalled job never ended"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    channels.set_min_wait(Duration::from_secs(60));
    let mut expected = out;
    let mut audible = [false; 2];
    for _ in 0..12 {
        chain.process_f32(&x, &mut out);
        fresh.process_f32(&x, &mut expected);
        assert_eq!(out, expected);
        for frame in out.as_chunks::<2>().0 {
            audible[0] |= frame[0] != 0;
            audible[1] |= frame[1] != 0;
        }
    }
    assert_eq!(chain.worker_late_blocks(), 1);
    assert_eq!(fresh.worker_late_blocks(), 0);
    assert_eq!(audible, [true; 2]);
}

#[test]
fn stage_overlap_compatible_edit_preserves_a_rectified_set_under_sag() {
    use audivane_dsp_core::resample::ManualConfig;
    use audivane_protocol::{CircuitModel, circuit_preset};

    const FRAMES: usize = 128;
    const SOURCE: u32 = 24_000;
    let channels = pool(1);
    let upsamplers = pool(2);
    let CircuitModel::SeTriode(model) = circuit_preset("se_triode_tube_clc").unwrap().circuit.model
    else {
        unreachable!("rectified SET preset");
    };
    let mut config = ChainConfig::neutral();
    config.output.dither = DitherKind::None;
    config.upsampler = ManualConfig {
        target: RateTarget::Ratio(2),
        taps: 1024,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    let wired = wiring::native(
        CircuitModel::SeTriode(model),
        audivane_protocol::CircuitSolverRate::Standard,
    );
    config.harmonics = Some(wired);
    let build = |config| {
        let mut chain = Chain::new(ChainSpec {
            config,
            sample_rate: SOURCE,
            max_block: FRAMES,
            channels: 2,
            irs: None,
        });
        assert!(chain.attach_workers(&channels));
        assert!(chain.enable_stage_overlap(&upsamplers, FRAMES));
        chain.set_harmonics_master_volume(-4.0);
        chain.set_harmonics_tap(true);
        chain
    };
    let mut playing = build(config.clone());
    let mut uninterrupted = build(config.clone());
    assert_eq!(uninterrupted.stage_overlap_delay_out_frames(), FRAMES * 2);
    let mut disabled = audivane_protocol::harmonics_preset("pentode")
        .unwrap()
        .to_layer();
    let HarmonicsLayer::Chebyshev(layer) = &mut disabled else {
        unreachable!();
    };
    layer.enabled = false;
    let graph = config.harmonics.as_mut().unwrap();
    let source = graph
        .devices
        .iter()
        .find(|device| matches!(device.kind, audivane_protocol::HarmonicsDeviceKind::Source))
        .unwrap()
        .id
        .clone();
    let insert = audivane_protocol::HarmonicsDevice::fitted_line("disabled", vec![disabled]);
    wiring::insert_after(graph, &source, insert, None);
    let mut incoming = build(config.clone());
    let mut cold = build(config);
    let mut actual = [0; FRAMES * 4];
    let mut expected = actual;
    for block in 0..72 {
        let x: [f32; FRAMES * 2] = std::array::from_fn(|i| {
            let phase =
                std::f64::consts::TAU * 127.0 * (block * FRAMES + i / 2) as f64 / f64::from(SOURCE);
            (phase.sin() * if i % 2 == 0 { 0.94 } else { -0.72 }) as f32
        });
        playing.process_f32(&x, &mut actual);
        uninterrupted.process_f32(&x, &mut expected);
        assert!(
            actual == expected,
            "overlap render diverged before handover"
        );
    }
    let warm = incoming
        .take_stage_overlap_input_state(&mut playing)
        .unwrap();
    assert!(warm < FRAMES * 2, "compatible input queue was re-primed");
    let x = [0.0; FRAMES * 2];
    let mut cold_differs = false;
    for _ in 0..10 {
        incoming.process_f32(&x, &mut actual);
        uninterrupted.process_f32(&x, &mut expected);
        assert!(actual == expected, "overlap render diverged after handover");
        let actual_tap = incoming.harmonics_tap().unwrap();
        let expected_tap = uninterrupted.harmonics_tap().unwrap();
        assert_eq!(actual_tap.input, expected_tap.input);
        assert!(
            actual_tap.output == expected_tap.output,
            "loaded tap lost continuity"
        );
        cold.process_f32(&x, &mut actual);
        cold_differs |= actual != expected;
    }
    assert!(
        cold_differs,
        "the charged-stage control must differ from a cold start"
    );
}

#[test]
fn changing_stage_overlap_delay_preserves_a_rectified_set_under_sag() {
    use audivane_dsp_core::resample::ManualConfig;
    use audivane_protocol::{CircuitModel, circuit_preset};

    const BLOCK: usize = 128;
    const SOURCE: u32 = 48_000;
    const UP: usize = 4;
    const OUT: usize = BLOCK * UP;
    const CHECK_BLOCKS: usize = 6;
    let channels = pool(1);
    let upsamplers = pool(2);
    let CircuitModel::SeTriode(model) = circuit_preset("se_triode_tube_clc").unwrap().circuit.model
    else {
        unreachable!("rectified SET preset");
    };
    let mut config = ChainConfig::neutral();
    config.output.dither = DitherKind::None;
    config.upsampler = ManualConfig {
        target: RateTarget::Ratio(UP as u32),
        taps: 1024,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    let wired = wiring::native(
        CircuitModel::SeTriode(model),
        audivane_protocol::CircuitSolverRate::Standard,
    );
    config.harmonics = Some(wired);
    let build = |span| {
        let mut chain = Chain::new(ChainSpec {
            config: config.clone(),
            sample_rate: SOURCE,
            max_block: BLOCK * 2,
            channels: 2,
            irs: None,
        });
        assert!(chain.attach_workers(&channels));
        if span != 0 {
            assert!(chain.enable_stage_overlap(&upsamplers, span * BLOCK));
        }
        chain.set_harmonics_master_volume(-4.0);
        chain
    };

    // A whole period per callback gives the same drive to the continued
    // solver when the old queue's pending callbacks are discarded.
    let x: [f32; BLOCK * 2] = std::array::from_fn(|i| {
        let phase = std::f64::consts::TAU * (i / 2) as f64 / BLOCK as f64;
        (phase.sin() * if i % 2 == 0 { 0.94 } else { -0.72 }) as f32
    });
    let residuals = [(0, 1), (1, 0), (1, 2)].map(|(old_span, new_span)| {
        let mut playing = build(old_span);
        let mut reference = build(old_span);
        let mut incoming = build(new_span);
        let mut actual = [0; OUT * 2];
        let mut expected = [[0; OUT * 2]; CHECK_BLOCKS];
        for _ in 0..72 {
            playing.process_f32(&x, &mut actual);
            reference.process_f32(&x, &mut expected[0]);
        }

        let warm = incoming
            .take_stage_overlap_input_state(&mut playing)
            .unwrap();
        let padding = new_span * OUT;
        assert!((padding..padding + OUT).contains(&warm), "warmup {warm}");
        for block in &mut expected {
            reference.process_f32(&x, block);
        }
        for _ in 0..new_span {
            incoming.process_f32(&x, &mut actual);
            assert!(actual.iter().all(|&sample| sample == 0));
        }

        // Compare on the stage's timeline after the fresh queue padding
        // and the solver's settling margin have passed.
        let settle_blocks = (warm - padding + 1024).div_ceil(OUT);
        let mut peak = 0;
        for (i, block) in expected.iter().enumerate() {
            incoming.process_f32(&x, &mut actual);
            if i >= settle_blocks {
                for (&actual, &expected) in actual.iter().zip(block) {
                    peak = peak.max(actual.abs_diff(expected));
                }
            }
        }
        (
            old_span,
            new_span,
            20.0 * (f64::from(peak) / 2f64.powi(31)).log10(),
        )
    });
    assert!(
        residuals.iter().all(|&(_, _, dbfs)| dbfs < -80.0),
        "charged-stage residuals (old span, new span, dBFS): {residuals:?}"
    );
}

#[test]
fn shared_rail_workers_and_overlap_match_the_joint_stereo_reference() {
    use audivane_dsp_core::resample::ManualConfig;

    const BLOCK: usize = 128;
    const DELAY: usize = BLOCK * 2;
    let channels = pool(1);
    let upsamplers = pool(2);
    let mut config = ChainConfig::neutral();
    config.output.dither = DitherKind::None;
    config.upsampler = ManualConfig {
        target: RateTarget::Ratio(2),
        taps: 1024,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    config.harmonics = Some(
        audivane_protocol::harmonics_system("set_amp_rectified")
            .unwrap()
            .to_config(),
    );
    let build = || {
        let mut chain = Chain::new(ChainSpec {
            config: config.clone(),
            sample_rate: 48_000,
            max_block: BLOCK,
            channels: 2,
            irs: None,
        });
        chain.set_harmonics_tap(true);
        chain
    };
    let mut joint = build();
    let mut workers = build();
    let mut overlap = build();
    assert!(workers.attach_workers(&channels));
    assert!(overlap.attach_workers(&channels));
    assert!(overlap.enable_stage_overlap(&upsamplers, BLOCK));
    assert_eq!(
        overlap.latency_out_frames(),
        joint.latency_out_frames() + DELAY
    );

    let samples = input(4096);
    let mut pcm = [0; BLOCK * 4];
    let mut actual = pcm;
    let mut delayed_pcm = Vec::new();
    let mut delayed_in = Vec::new();
    let mut delayed_out = Vec::new();
    let mut offset = 0;
    for frames in [57, BLOCK, 19, 96].into_iter().cycle().take(48) {
        let n = frames * 4;
        let signal = &samples[offset..offset + frames * 2];
        offset += frames * 2;
        joint.process_f32(signal, &mut pcm[..n]);
        workers.process_f32(signal, &mut actual[..n]);
        assert!(
            actual[..n] == pcm[..n],
            "channel workers changed joint stereo playback"
        );
        let reference = joint.harmonics_tap().unwrap();
        let observed = workers.harmonics_tap().unwrap();
        assert_eq!(observed.input0, reference.input0);
        assert_eq!(observed.input1, reference.input1);
        assert_eq!(observed.output, reference.output);

        overlap.process_f32(signal, &mut actual[..n]);
        let tap = overlap.harmonics_tap().unwrap();
        assert_eq!(tap.input.len(), frames * 2);
        delayed_pcm.extend_from_slice(&pcm[..n]);
        delayed_in.extend_from_slice(reference.input);
        delayed_out.extend_from_slice(reference.output);
        let end = delayed_in.len();
        for (i, (&input, &output)) in tap.input.iter().zip(tap.output).enumerate() {
            let position = end - tap.input.len() + i;
            let (expected_in, expected_out, expected_pcm) =
                position
                    .checked_sub(DELAY)
                    .map_or((0.0, 0.0, &[0, 0][..]), |j| {
                        (
                            delayed_in[j],
                            delayed_out[j],
                            &delayed_pcm[j * 2..j * 2 + 2],
                        )
                    });
            assert_eq!(input, expected_in, "tap input at frame {position}");
            assert_eq!(output, expected_out, "tap output at frame {position}");
            assert_eq!(
                &actual[i * 2..i * 2 + 2],
                expected_pcm,
                "PCM at frame {position}"
            );
        }
    }
    assert_eq!(workers.worker_late_blocks(), 0);
    assert_eq!(overlap.worker_late_blocks(), 0);

    // A failed upsampler lane must suppress the stereo block the joint
    // Harmonics stage may already have rendered.
    upsamplers.panic_next(1);
    for _ in 0..2 {
        actual.fill(7);
        overlap.process_f32(&samples[..BLOCK * 2], &mut actual);
        assert!(actual.iter().all(|&sample| sample == 0));
        assert!(overlap.harmonics_tap().is_none());
    }
    assert_eq!(stat(&upsamplers, panics), 1);
}

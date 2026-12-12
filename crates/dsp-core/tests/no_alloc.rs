//! Every real-time entry point of dsp-core (`process`, `push`, `reset`,
//! `select`) must not touch the heap. A counting global allocator, armed
//! per thread around the calls under test, enforces it.

#[path = "common/mod.rs"]
mod common;

use common::harmonics_wiring as wiring;

#[path = "../../../test-support/no_alloc.rs"]
mod no_alloc;

use audivane_dsp_core::Stage;
use audivane_dsp_core::chain::{AbChain, Chain, ChainSpec, Side};
use audivane_dsp_core::convolution::conv::Convolver;
use audivane_dsp_core::eq::dc_block::DcBlock;
use audivane_dsp_core::harmonics::HarmonicsAnalysisConfig;
use audivane_dsp_core::level::loudness::{AWeightedMeter, LufsMeter};
use audivane_dsp_core::output::dither::Quantizer;
use audivane_dsp_core::stereo::binaural::{BinauralPosition, BinauralSet};
use audivane_dsp_core::stereo::crossfeed::Crossfeed;
use audivane_dsp_core::time::adaptive::{AdaptiveCore, Segment, Step};
use audivane_dsp_core::time::drift::{
    DriftLoop, EpsilonTrack, FRAME, LoopConfig, PhaseDetector, PositionMap, RateEstimator, Reading,
};
use audivane_dsp_core::time::pitch::PitchShifter;
use audivane_dsp_core::time::tempo::{TempoSpec, TempoStretch};
use audivane_dsp_core::time::varispeed::{MAX_FRAMES, Varispeed, VarispeedSpec};
use audivane_dsp_core::upsampling::resample::{Upsampler, UpsamplerDesign};
use audivane_protocol::{
    Band, ChainConfig, ChannelEq, ChebyshevLayer, ConvolutionConfig, CrossfeedConfig,
    CrossfeedMode, DcBlockConfig, DitherKind, EqProfile, FilterPhase, FilterType,
    HARMONICS_DEFAULT_SIGNS, HarmonicsBias, HarmonicsLayer, HarmonicsSag, OutputConfig,
    PitchConfig, PitchQuality, RateTarget, TiltConfig, TiltPivot, UpsamplerConfig,
};
use std::cell::Cell;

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

thread_local! {
    /// A channel worker's thread: everything it does after its start hook
    /// counts in [`WORKER_COUNT`].
    static WORKER: Cell<bool> = const { Cell::new(false) };
}

/// Heap operations on channel worker threads since their start.
static WORKER_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn note_worker_operation() {
    let _ = WORKER.try_with(|worker| {
        if worker.get() {
            WORKER_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    });
}

/// A pool whose workers count their heap operations.
fn counted_pool(workers: usize) -> std::sync::Arc<audivane_dsp_core::chain::workers::LanePool> {
    let pool = audivane_dsp_core::chain::workers::LanePool::spawn(workers, |_| {
        WORKER.with(|w| w.set(true))
    })
    .unwrap();
    // Started: the lanes go to the workers, not inline.
    assert!(pool.wait_started(std::time::Duration::from_secs(10)));
    pool
}

/// Holds its worker between jobs while the flag is set, spinning so the
/// hold itself allocates nothing on the counted worker. A test sets the
/// flag with [`hold_worker`] and clears it to release the worker.
struct CountedGate(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl audivane_dsp_core::chain::workers::WorkerHook for CountedGate {
    fn between_jobs(&mut self) {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while self.0.load(std::sync::atomic::Ordering::Acquire) && std::time::Instant::now() < until
        {
            std::thread::yield_now();
        }
    }
}

/// A job that sets a flag (or nothing): queued behind earlier jobs, its
/// return shows they have given their lanes back.
struct Marker(Option<std::sync::Arc<std::sync::atomic::AtomicBool>>);

impl audivane_dsp_core::chain::workers::LaneWork for Marker {
    fn run(&mut self) {
        if let Some(flag) = &self.0 {
            flag.store(true, std::sync::atomic::Ordering::Release);
        }
    }
}

/// One counted worker that [`hold_worker`] can hold between jobs.
fn counted_gated_pool() -> (
    std::sync::Arc<audivane_dsp_core::chain::workers::LanePool>,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let hold = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker_hold = std::sync::Arc::clone(&hold);
    let pool = audivane_dsp_core::chain::workers::LanePool::spawn(1, move |_| {
        WORKER.with(|w| w.set(true));
        CountedGate(std::sync::Arc::clone(&worker_hold))
    })
    .unwrap();
    assert!(pool.wait_started(std::time::Duration::from_secs(10)));
    (pool, hold)
}

/// Run `marker` on worker 0 and wait for it (no allocation: submit and wait
/// only), so every job queued before it is back.
fn worker_fence(
    pool: &audivane_dsp_core::chain::workers::LanePool,
    marker: &mut audivane_dsp_core::chain::workers::Lane<Marker>,
) {
    assert!(pool.submit(0, marker));
    assert!(pool.wait(
        0,
        marker,
        std::time::Instant::now() + std::time::Duration::from_secs(10)
    ));
}

/// Hold worker 0 from its next job on: earlier jobs are back first.
fn hold_worker(
    pool: &audivane_dsp_core::chain::workers::LanePool,
    hold: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let mut arm =
        audivane_dsp_core::chain::workers::Lane::new(Marker(Some(std::sync::Arc::clone(hold))));
    worker_fence(pool, &mut arm);
}

/// [`assert_no_alloc`] on this thread and on every channel worker.
fn assert_no_alloc_with_workers<R>(what: &str, f: impl FnOnce() -> R) -> R {
    use std::sync::atomic::Ordering;
    let before = WORKER_COUNT.load(Ordering::SeqCst);
    let result = assert_no_alloc(what, f);
    let count = WORKER_COUNT.load(Ordering::SeqCst) - before;
    assert_eq!(
        count, 0,
        "{what}: {count} heap operations on channel workers"
    );
    result
}

#[global_allocator]
static ALLOCATOR: no_alloc::Counting = no_alloc::Counting::new(Some(note_worker_operation));

fn assert_no_alloc<R>(what: &str, f: impl FnOnce() -> R) -> R {
    no_alloc::arm();
    let result = f();
    let count = no_alloc::disarm();
    assert_eq!(
        count, 0,
        "{what}: {count} heap operations on the audio path"
    );
    result
}

fn lcg(seed: &mut u64) -> f64 {
    *seed = seed
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    ((*seed >> 11) as f64) / ((1u64 << 53) as f64) * 2.0 - 1.0
}

/// Varying call sizes up to `max`, including 0 and 1.
fn sizes(max: usize, total: usize) -> Vec<usize> {
    let pattern = [max, 1, 0, max / 2 + 1, 37 % max.max(1), max - 1];
    let mut out = Vec::new();
    let mut sum = 0;
    let mut i = 0;
    while sum < total {
        let n = pattern[i % pattern.len()].min(max);
        out.push(n);
        sum += n;
        i += 1;
    }
    out
}

fn full_config(dither: DitherKind) -> ChainConfig {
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
                Band {
                    kind: FilterType::Peaking,
                    freq_hz: 1000.0,
                    gain_db: 3.0,
                    q: 1.0,
                    enabled: true,
                },
                Band {
                    kind: FilterType::LowShelf,
                    freq_hz: 100.0,
                    gain_db: -2.0,
                    q: 0.7,
                    enabled: true,
                },
            ],
            left: Some(ChannelEq {
                enabled: true,
                preamp_db: -1.0,
                bands: vec![Band {
                    kind: FilterType::Peaking,
                    freq_hz: 250.0,
                    gain_db: -1.5,
                    q: 1.5,
                    enabled: true,
                }],
            }),
            right: Some(ChannelEq {
                enabled: true,
                preamp_db: -2.0,
                bands: vec![Band {
                    kind: FilterType::Peaking,
                    freq_hz: 500.0,
                    gain_db: 2.0,
                    q: 1.0,
                    enabled: true,
                }],
            }),
            // A two-section tilt: bass below 1 kHz, treble above 4 kHz.
            tilt: Some(TiltConfig {
                enabled: true,
                slope_db_per_oct: Some(-0.7),
                total_db: None,
                start_hz: 20.0,
                end_hz: 1000.0,
                pivot: TiltPivot::End,
            }),
            tilt_high: Some(TiltConfig {
                enabled: true,
                slope_db_per_oct: Some(1.0),
                total_db: None,
                start_hz: 4000.0,
                end_hz: 20_000.0,
                pivot: TiltPivot::Start,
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
            ir_lead: None,
        }],
        upsampler: audivane_dsp_core::upsampling::resample::ManualConfig {
            target: RateTarget::Ratio(2),
            taps: 4096,
            ..Default::default()
        }
        .into_upsampler_config()
        .unwrap(),
        pitch: PitchConfig {
            enabled: true,
            cents: -31.77,
            ..Default::default()
        },
        // Every order up to H9, so the whole term-by-term loop runs, a
        // tilted layer (the filtered loop), plus two flux layers.
        harmonics: Some(wiring::fitted(HarmonicsAnalysisConfig {
            output_stage: Some(output_stage()),
            system: None,
            enabled: true,
            layers: vec![
                HarmonicsLayer::Chebyshev(ChebyshevLayer {
                    enabled: true,
                    preset: None,
                    levels_db: [
                        Some(-40.0),
                        Some(-58.0),
                        Some(-70.0),
                        Some(-75.0),
                        Some(-80.0),
                        Some(-85.0),
                        Some(-90.0),
                        Some(-95.0),
                    ],
                    signs: HARMONICS_DEFAULT_SIGNS,
                    invert_even: false,
                    drive_db: -3.0,
                    amount: 0.8,
                    tilt: None,
                    sag: None,
                    shared_supply: None,
                    bias: None,
                    load_law: None,
                    clip: None,
                    crossover: None,
                }),
                // A layer with sag and bias whose distortion follows the
                // load (its own run, an emphasis before the curve).
                HarmonicsLayer::Chebyshev(ChebyshevLayer {
                    load_law: Some(audivane_protocol::HarmonicsLoadLaw::new(0.5)),
                    sag: Some(HarmonicsSag::new(3.0, 1.0, 20.0)),
                    shared_supply: None,
                    bias: Some(HarmonicsBias::new(-0.1, 5.0, 50.0)),
                    ..match HarmonicsAnalysisConfig::from_preset("se_triode_high_mu")
                        .unwrap()
                        .layers
                        .remove(0)
                    {
                        HarmonicsLayer::Chebyshev(l) => l,
                        _ => unreachable!(),
                    }
                }),
                // A tilted layer with sag and bias (per-order filters in
                // its own run).
                HarmonicsLayer::Chebyshev(ChebyshevLayer {
                    sag: Some(HarmonicsSag::new(2.0, 1.0, 20.0)),
                    shared_supply: None,
                    bias: Some(HarmonicsBias::new(0.1, 5.0, 50.0)),
                    ..match HarmonicsAnalysisConfig::from_preset("pp_pentode_feedback")
                        .unwrap()
                        .layers
                        .remove(0)
                    {
                        HarmonicsLayer::Chebyshev(l) => l,
                        _ => unreachable!(),
                    }
                }),
                HarmonicsAnalysisConfig::from_preset("solid_state_feedback")
                    .unwrap()
                    .layers[0]
                    .clone(),
                HarmonicsAnalysisConfig::from_preset("output_transformer")
                    .unwrap()
                    .layers[0]
                    .clone(),
                HarmonicsAnalysisConfig::from_preset("tape").unwrap().layers[0].clone(),
                HarmonicsAnalysisConfig::from_preset("tape_studio")
                    .unwrap()
                    .layers[0]
                    .clone(),
            ],
            dc_block: true,
            drive_follows_volume: None,
            volume_position: None,
        })),
        output: OutputConfig { bits: 16, dither },
        limiter: Default::default(),
    }
}

fn long_irs(channels: usize, taps: usize) -> Vec<Vec<f64>> {
    let mut seed = 3;
    (0..channels)
        .map(|_| {
            (0..taps)
                .map(|i| lcg(&mut seed) * (-(i as f64) / 20_000.0).exp() * 0.01)
                .collect()
        })
        .collect()
}

const ALLOCATION_CHANNELS: usize = 2;
const ALLOCATION_BLOCK: usize = 256;

fn long_allocation_chain(dither: DitherKind) -> ChainSpec {
    ChainSpec {
        config: full_config(dither),
        sample_rate: 48_000,
        channels: ALLOCATION_CHANNELS,
        max_block: ALLOCATION_BLOCK,
        // Long enough for every non-uniform stage, including the capped one.
        irs: Some(long_irs(ALLOCATION_CHANNELS, 100_000).into()),
    }
}

fn playback_allocation_buffers() -> (Vec<f32>, Vec<i32>) {
    let mut seed = 9;
    let input = (0..ALLOCATION_BLOCK * ALLOCATION_CHANNELS)
        .map(|_| (lcg(&mut seed) * 0.5) as f32)
        .collect();
    let out = vec![0i32; ALLOCATION_BLOCK * ALLOCATION_CHANNELS * 2];
    (input, out)
}

/// A pair's gains as the audio thread sees them: a fixed offset with auto
/// headroom. An analytic match only computes these scalars on the builder
/// thread before playback, so the pair tests skip its renders.
fn fixed_pair_level() -> audivane_dsp_core::level::ab_level::AbLevel {
    audivane_dsp_core::level::ab_level::AbLevel {
        offset: audivane_dsp_core::level::ab_level::AbOffset::Fixed(-1.5),
        headroom: audivane_protocol::ipc::AbHeadroom::Auto,
    }
}

/// [`long_allocation_chain`] with a short room: the pair's boundaries do not
/// depend on the room's length, and the long stages run in
/// [`long_convolution_chain_does_not_allocate`].
fn pair_allocation_chain(config: ChainConfig) -> ChainSpec {
    ChainSpec {
        config,
        irs: Some(long_irs(ALLOCATION_CHANNELS, 8_192).into()),
        ..long_allocation_chain(DitherKind::Shaped)
    }
}

#[test]
fn long_convolution_chain_does_not_allocate() {
    let mut chain = Chain::new(long_allocation_chain(DitherKind::Shaped));
    let (input, mut out) = playback_allocation_buffers();
    // ~2.2 s of audio: several periods of the largest convolution stage.
    let plan = sizes(ALLOCATION_BLOCK, 105_000);
    assert_no_alloc("Chain::process_f32", || {
        for &n in &plan {
            chain.process_f32(&input[..n * ALLOCATION_CHANNELS], &mut out);
        }
        chain.reset();
        for &n in &plan[..6] {
            chain.process_f32(&input[..n * ALLOCATION_CHANNELS], &mut out);
        }
    });
}

#[test]
fn analytic_ab_pair_does_not_allocate() {
    // Analytic K offset and auto headroom, as the daemon builds a pair.
    // Without Harmonics, so the match's renders stay short: the pair's
    // Harmonics runs in the tap and worker tests.
    let level = audivane_dsp_core::level::ab_level::AbLevel::from_config(
        &audivane_protocol::ipc::LevelMatch::default(),
        audivane_protocol::ipc::AbHeadroom::Auto,
    );
    let mut a_config = full_config(DitherKind::Shaped);
    a_config.harmonics = None;
    let mut b_config = a_config.clone();
    b_config.eq = None;
    let mut ab = AbChain::new(
        pair_allocation_chain(a_config),
        pair_allocation_chain(b_config),
        level,
    )
    .unwrap();
    let (input, mut out) = playback_allocation_buffers();
    let plan = sizes(ALLOCATION_BLOCK, 40_000);
    // The pair's own boundaries (sides, a level ramp, measure epochs) come
    // within the first 300 blocks.
    let pair_plan = &plan[..300];
    assert_no_alloc("AbChain::process_f32", || {
        for (i, &n) in pair_plan.iter().enumerate() {
            if i % 100 == 0 {
                let side = if (i / 100) % 2 == 0 { Side::B } else { Side::A };
                ab.select(side, 480);
            }
            if i == 150 {
                // A level change ramps on the audio thread.
                ab.set_level_offset_db(-1.0);
            }
            // A measured level match: start, a new epoch, stop.
            match i {
                30 => ab.set_measure_epoch(1),
                130 => ab.set_measure_epoch(2),
                260 => ab.set_measure_epoch(0),
                _ => {}
            }
            ab.process_f32(&input[..n * ALLOCATION_CHANNELS], &mut out);
            while ab.pop_measure_hop().is_some() {}
        }
        let _ = ab.overs();
        ab.reset();
    });
}

#[test]
fn two_quantizer_ab_pair_does_not_allocate() {
    let (input, mut out) = playback_allocation_buffers();
    let plan = sizes(ALLOCATION_BLOCK, 40_000);
    let pair_plan = &plan[..300];
    // An output compare: B's own quantizer (16-bit, a fixed-coefficient
    // shaper) and the cut between the two quantized streams, with fades and
    // hard cuts landing inside blocks.
    let mut b_output = full_config(DitherKind::Resonant5);
    b_output.eq = None;
    b_output.output.bits = 16;
    let mut ab = AbChain::new(
        pair_allocation_chain(full_config(DitherKind::Shaped)),
        pair_allocation_chain(b_output),
        fixed_pair_level(),
    )
    .unwrap();
    assert!(ab.compares_output());
    assert_no_alloc("AbChain::process_f32 with two quantizers", || {
        for (i, &n) in pair_plan.iter().enumerate() {
            if i % 100 == 0 {
                let side = if (i / 100) % 2 == 0 { Side::B } else { Side::A };
                ab.select(side, if (i / 100) % 3 == 0 { 0 } else { 333 });
            }
            ab.process_f32(&input[..n * ALLOCATION_CHANNELS], &mut out);
        }
        let _ = ab.overs();
        ab.reset();
        ab.process_f32(&input[..ALLOCATION_BLOCK * ALLOCATION_CHANNELS], &mut out);
    });
}

#[test]
fn the_meter_and_bypass_do_not_allocate() {
    let (input, mut out) = playback_allocation_buffers();
    let plan = sizes(ALLOCATION_BLOCK, 12_000);
    // A NaN reaching the meter clears its filters on the audio thread.
    let mut meter = audivane_dsp_core::level::ab_measure::AbHopMeter::new(48_000.0, 2);
    meter.set_epoch(1);
    let clean = vec![vec![0.25; 4800]; 2];
    let mut bad = clean.clone();
    bad[1][100] = f64::NAN;
    assert_no_alloc("AbHopMeter with a NaN", || {
        for b in [&clean, &bad, &clean] {
            meter.push(&clean, b, 4800);
            while meter.pop().is_some() {}
        }
    });

    // The bit-exact bypass path too.
    let mut bypass = Chain::new(ChainSpec {
        config: ChainConfig::neutral(),
        sample_rate: 48_000,
        channels: ALLOCATION_CHANNELS,
        max_block: ALLOCATION_BLOCK,
        irs: None,
    });
    assert_no_alloc("Chain bypass", || {
        for &n in &plan[..100] {
            bypass.process_f32(&input[..n * ALLOCATION_CHANNELS], &mut out);
        }
    });
}

#[test]
fn wired_master_steps_and_drags_do_not_allocate_inline() {
    assert_wired_master_no_alloc(false);
}

#[test]
fn wired_master_steps_and_drags_do_not_allocate_on_workers() {
    assert_wired_master_no_alloc(true);
}

fn assert_wired_master_no_alloc(workers: bool) {
    use audivane_protocol::{HarmonicsConfig, HarmonicsDevice, HarmonicsInputJack};
    use std::sync::atomic::Ordering;

    const CHANNELS: usize = 2;
    const MAX_BLOCK: usize = 256;
    const KEY: u64 = 7;
    let valve = |id, preset| {
        let mut curve = audivane_protocol::harmonics_preset(preset)
            .unwrap()
            .to_layer();
        let HarmonicsLayer::Chebyshev(parts) = &mut curve else {
            unreachable!("tube curve")
        };
        parts.drive_db = -18.0;
        HarmonicsDevice::fitted_line(id, vec![curve])
    };
    let mut devices = vec![valve("first", "se_triode_high_mu")];
    if workers {
        devices.push(valve("second", "triode"));
    }
    let mut config = full_config(DitherKind::Shaped);
    config.harmonics = Some(HarmonicsConfig {
        volume_db: Some(-12.0),
        ..HarmonicsConfig::linear(devices, HarmonicsInputJack::line(), 0.35)
    });
    let pool = workers.then(|| counted_pool(1));
    let mut chain = Chain::new(ChainSpec {
        config,
        sample_rate: 48_000,
        channels: CHANNELS,
        max_block: MAX_BLOCK,
        irs: Some(long_irs(CHANNELS, 4_096).into()),
    });
    if let Some(pool) = &pool {
        pool.set_min_wait(std::time::Duration::from_secs(60));
        assert!(chain.attach_workers(pool));
    }
    chain.set_load_calibration(KEY, 0.0);
    let mut seed = 3;
    let input: Vec<f32> = (0..MAX_BLOCK * CHANNELS)
        .map(|_| (lcg(&mut seed) * 0.5) as f32)
        .collect();
    let mut out = vec![0i32; chain.max_output_frames() * CHANNELS];
    let plan = sizes(MAX_BLOCK, 12_000);
    let mut audible = false;
    let run = || {
        for (i, &n) in plan.iter().enumerate() {
            let v = match i / 12 {
                0 => -30.0,
                1 => -10.0,
                2 => -60.0,
                3 => 0.0,
                _ => -40.0 + 0.1 * (i - 48) as f64,
            };
            if i == 50 {
                assert!(chain.land_load_calibration(KEY, -3.0));
            }
            chain.set_harmonics_master_volume(v);
            let samples = chain.output_frames(n) * CHANNELS;
            chain.process_f32(&input[..n * CHANNELS], &mut out);
            audible |= out[..samples].iter().any(|&s| s != 0);
        }
    };
    if let Some(pool) = pool {
        assert_no_alloc_with_workers("master and live calibration on workers", run);
        assert_eq!(pool.stats().late_blocks.load(Ordering::Relaxed), 0);
        let nonempty = plan.iter().filter(|&&frames| frames != 0).count() as u64;
        assert!(pool.stats().inline_runs.load(Ordering::Relaxed) < nonempty);
    } else {
        assert_no_alloc("master and live calibration inline", run);
    }
    assert!(audible);
    assert_eq!(chain.load_calibration_db(), -3.0);
    assert!(
        (chain.live_load_db() + 3.0).abs() < 0.01,
        "the live calibration settled"
    );
}

#[test]
fn harmonics_shared_supply_does_not_allocate() {
    use audivane_dsp_core::harmonics::{Harmonics, LiveLayer};
    let mut cfg = wiring::fitted_system("set_amp_cancel");
    let HarmonicsLayer::Chebyshev(power) = &mut cfg.layers[1] else {
        unreachable!();
    };
    power.sag = Some(HarmonicsSag::new(3.0, 5.0, 25.0));
    cfg.drive_follows_volume = Some(audivane_protocol::DriveFollow::new(-15.0));
    let mut stage = Harmonics::try_analysis(&cfg, 48_000.0, 2).unwrap();
    let mut new = stage.clone();
    stage.set_master_volume_db(-25.0);
    stage.set_master_volume_db(0.0);
    let mut l = [0.8; 256];
    let mut r = [-0.7; 137];
    let mut live = [LiveLayer::default(); 2];
    assert_no_alloc("shared plate processing and live state", || {
        stage.process(&mut [&mut l[..13], &mut r[..13]]);
        stage.process(&mut [&mut l[13..], &mut r[13..]]);
        assert_eq!(stage.live_layers(&mut live), 2);
        new.reset();
        stage.reset();
        new.process(&mut [&mut l[..1], &mut r[..1]]);
    });
}

#[test]
fn set_quiet_bass_does_not_allocate() {
    use audivane_dsp_core::harmonics::Harmonics;

    let mut cfg = wiring::fitted_system("set_amp_cancel");
    let mut fixed = Harmonics::try_analysis(&cfg, 44_100.0, 2).unwrap();
    cfg.drive_follows_volume = Some(audivane_protocol::DriveFollow::new(-20.0));
    let mut followed = Harmonics::try_analysis(&cfg, 48_000.0, 2).unwrap();
    let mut l = [0.0; 256];
    let mut r = [0.0; 256];
    for stage in [&mut fixed, &mut followed] {
        assert_no_alloc("SET quiet bass processing and drive ramp", || {
            stage.set_master_volume_db(-26.0);
            for block in 0..16 {
                for (i, (l, r)) in l.iter_mut().zip(&mut r).enumerate() {
                    let phase = std::f64::consts::TAU * (256 * block + i) as f64 / 2400.0;
                    *l = 0.5 * phase.cos();
                    *r = 0.5 * phase.sin();
                }
                stage.process(&mut [&mut l, &mut r]);
            }
            stage.set_master_volume_db(-15.0);
            stage.process(&mut [&mut l, &mut r]);
            stage.reset();
        });
    }
}

#[test]
fn harmonics_magnetic_series_overs_do_not_allocate() {
    use audivane_dsp_core::harmonics::Harmonics;
    let mut cfg = HarmonicsAnalysisConfig::from_preset("interstage_transformer").unwrap();
    cfg.layers.extend(
        HarmonicsAnalysisConfig::from_preset("tape_master")
            .unwrap()
            .layers,
    );
    let mut stage = Harmonics::try_analysis(&cfg, 48_000.0, 2).unwrap();
    let mut l = [1.125; 256];
    let mut r = [-1.125; 257];
    assert_no_alloc("magnetic series overload and reset", || {
        stage.process(&mut [&mut l, &mut r]);
        stage.reset();
    });
}

/// The harmonics stage running its circuit (the SE triode amp, with and
/// without the drive follow, with mains ripple), on the audio thread and on
/// channel workers: the solver, the load port, the resampling and a reset
/// to rest after hostile input allocate nothing.
#[test]
fn harmonics_circuit_does_not_allocate() {
    use audivane_protocol::circuit::{
        CircuitSupply, FollowerSupply, LINE_STAGE_REFERENCE, MOSFET_FOLLOWER_REFERENCE,
        MosfetFollowerCircuit, OTL_REFERENCE, SE_TRIODE_REFERENCE, SeTriodeCircuit, SupplyKind,
    };
    use audivane_protocol::{CircuitModel, LoadRef};
    let channels = 2;
    let max_block = 256;
    let mains = CircuitSupply {
        kind: SupplyKind::TubeRectifier,
        mains_hz: Some(50.0),
        ..SE_TRIODE_REFERENCE.supply
    };
    let models = [
        (
            "circuit",
            CircuitModel::SeTriode(SeTriodeCircuit {
                supply: mains,
                ..SE_TRIODE_REFERENCE
            }),
        ),
        (
            "circuit, line stage",
            CircuitModel::LineStage(LINE_STAGE_REFERENCE),
        ),
        ("circuit, otl", CircuitModel::LineStage(OTL_REFERENCE)),
        // The follower on a mains-fed unregulated supply and the servo.
        (
            "circuit, mosfet",
            CircuitModel::MosfetFollower(MosfetFollowerCircuit {
                supply: FollowerSupply {
                    regulated: false,
                    mains_hz: Some(50.0),
                    ..MOSFET_FOLLOWER_REFERENCE.supply
                },
                ..MOSFET_FOLLOWER_REFERENCE
            }),
        ),
    ];
    let mut seed = 5;
    // Loud, with a few non-finite and huge samples.
    let input: Vec<f32> = (0..max_block * channels)
        .map(|i| match i % 97 {
            0 => f32::NAN,
            1 => 1e30,
            _ => (lcg(&mut seed) * 2.0) as f32,
        })
        .collect();
    let mut out = vec![0i32; max_block * channels * 2];
    let plan = sizes(max_block, 9_600);
    for (name, model) in models {
        let mut config = full_config(DitherKind::Shaped);
        let mut graph = wiring::native(model, Default::default());
        graph.devices[0].outputs[0].nominal_peak_v = match name {
            "circuit" => 1.75,
            "circuit, line stage" => 0.5,
            "circuit, otl" => 0.24,
            "circuit, mosfet" => 1.7,
            _ => unreachable!("circuit test case"),
        };
        if name == "circuit, line stage" {
            // A +23 dBu full-scale line termination has ample input headroom.
            graph.devices[1].outputs[0].nominal_peak_v = 16.0;
            graph.devices.last_mut().unwrap().inputs[0].nominal_peak_v = 16.0;
        }
        if name == "circuit, otl" {
            graph.devices[1].outputs[0].nominal_peak_v = 6.0;
            let jack = &mut graph.devices.last_mut().unwrap().inputs[0];
            jack.nominal_peak_v = 6.0;
            jack.impedance = LoadRef::Archetype {
                id: "headphone_dynamic_300".into(),
            };
        }
        config.harmonics = Some(graph);
        let mut follow = config.clone();
        if let Some(h) = &mut follow.harmonics {
            h.volume_db = Some(-12.0);
        }
        let mut cases = vec![
            (name.to_string(), config.clone(), None),
            (format!("{name}, knob down"), follow.clone(), None),
            (format!("{name} on workers"), config, Some(counted_pool(1))),
        ];
        if name == "circuit" {
            use audivane_protocol::{HarmonicsCircuitModel, HarmonicsDevice};
            let graph = follow.harmonics.as_mut().unwrap();
            wiring::insert_after(
                graph,
                "source",
                HarmonicsDevice::fitted_line(
                    "tape",
                    vec![
                        audivane_protocol::harmonics_preset("tape_studio")
                            .unwrap()
                            .to_layer(),
                    ],
                ),
                None,
            );
            cases.push((
                "tape into circuit on workers".into(),
                follow.clone(),
                Some(counted_pool(1)),
            ));
            let graph = follow.harmonics.as_mut().unwrap();
            let line = HarmonicsDevice::with_circuit(
                "line",
                HarmonicsCircuitModel {
                    model: CircuitModel::LineStage(
                        audivane_protocol::circuit::LINE_STAGE_REFERENCE,
                    ),
                    solver_rate: Default::default(),
                    input_network: None,
                },
                2.8,
            );
            // A recording device stays in the Recording slot: the line
            // stage plays after it.
            wiring::insert_after(graph, "tape", line, Some(900_000.0));
            cases.push((
                "tape into line and circuit on workers".into(),
                follow,
                Some(counted_pool(1)),
            ));
        }
        for (what, cfg, pool) in cases {
            let mut chain = Chain::try_new(ChainSpec {
                config: cfg,
                sample_rate: 44_100,
                channels,
                max_block,
                irs: Some(long_irs(channels, 4_096).into()),
            })
            .unwrap_or_else(|error| panic!("{what}: {error}"));
            if let Some(pool) = &pool {
                // Shared-rail circuits can use upstream workers without splitting their solver.
                assert!(chain.attach_workers(pool));
            }
            let run = |chain: &mut Chain, out: &mut [i32]| {
                for (i, &n) in plan.iter().enumerate() {
                    chain.set_harmonics_master_volume(if i % 20 < 10 { -30.0 } else { 0.0 });
                    chain.process_f32(&input[..n * channels], out);
                }
            };
            if pool.is_some() {
                assert_no_alloc_with_workers(&what, || run(&mut chain, &mut out));
            } else {
                assert_no_alloc(&what, || run(&mut chain, &mut out));
            }
        }
    }
}

/// The full chain and pair on channel workers:
/// the handoff, the waits, the lanes, a late worker's silence and the
/// recovery reset allocate nothing, on the audio thread or the workers.
#[test]
fn chains_on_channel_workers_do_not_allocate() {
    let channels = 2;
    let max_block = 256;
    let (workers, hold) = counted_gated_pool();
    let spec = |config| ChainSpec {
        config,
        sample_rate: 48_000,
        channels,
        max_block,
        irs: Some(long_irs(channels, 100_000).into()),
    };
    let mut chain = Chain::new(spec(full_config(DitherKind::Shaped)));
    assert!(chain.attach_workers(&workers));
    let mut b_config = full_config(DitherKind::Resonant5);
    b_config.eq = None;
    b_config.output.bits = 16;
    let pair_spec = |config| ChainSpec {
        irs: Some(long_irs(channels, 8_192).into()),
        ..spec(config)
    };
    let mut ab = AbChain::new(
        pair_spec(full_config(DitherKind::Shaped)),
        pair_spec(b_config),
        fixed_pair_level(),
    )
    .unwrap();
    assert!(ab.attach_workers(&workers));
    let mut seed = 19;
    let input: Vec<f32> = (0..max_block * channels)
        .map(|_| (lcg(&mut seed) * 0.5) as f32)
        .collect();
    let mut out = vec![0i32; max_block * channels * 2];
    let plan = sizes(max_block, 105_000);
    assert_no_alloc_with_workers("Chain on workers", || {
        for &n in &plan {
            chain.process_f32(&input[..n * channels], &mut out);
        }
        chain.reset();
        for &n in &plan[..200] {
            chain.process_f32(&input[..n * channels], &mut out);
        }
    });
    assert_no_alloc_with_workers("AbChain on workers", || {
        for (i, &n) in plan[..300].iter().enumerate() {
            if i % 100 == 0 {
                let side = if (i / 100) % 2 == 0 { Side::B } else { Side::A };
                ab.select(side, 480);
            }
            ab.process_f32(&input[..n * channels], &mut out);
        }
        ab.reset();
    });
    // A late worker (held, not slept, past the deadline): silence, then
    // the reset when its lane is back.
    let mut back = audivane_dsp_core::chain::workers::Lane::new(Marker(None));
    hold_worker(&workers, &hold);
    workers.set_min_wait(std::time::Duration::ZERO);
    assert_no_alloc_with_workers("Chain with a late worker", || {
        for _ in 0..5 {
            chain.process_f32(&input[..max_block * channels], &mut out);
        }
        hold.store(false, std::sync::atomic::Ordering::Release);
        worker_fence(&workers, &mut back);
        for _ in 0..50 {
            chain.process_f32(&input[..max_block * channels], &mut out);
        }
    });
    assert!(
        workers
            .stats()
            .late_blocks
            .load(std::sync::atomic::Ordering::Relaxed)
            >= 1
    );
}

/// A split tube chassis on its worker, in a chain with no per-channel
/// stages: the sub-block exchange, the lane hand-backs, a stalled worker's
/// inline fallback and the reset allocate nothing, on the audio thread or
/// the worker.
#[test]
fn split_tube_chassis_workers_do_not_allocate() {
    let workers = counted_pool(1);
    let system = audivane_protocol::harmonics_system("set_amp_cathode_bias").unwrap();
    let mut chain = Chain::try_new(ChainSpec {
        config: ChainConfig {
            harmonics: Some(system.to_config()),
            ..ChainConfig::neutral()
        },
        sample_rate: 48_000,
        channels: 2,
        max_block: 256,
        irs: None,
    })
    .unwrap();
    assert!(chain.attach_workers(&workers));
    let mut seed = 23;
    let input: Vec<f32> = (0..512).map(|_| (lcg(&mut seed) * 1.5) as f32).collect();
    let mut out = vec![0i32; 1024];
    let plan = sizes(256, 6_000);
    assert_no_alloc_with_workers("split tube chassis", || {
        for &n in &plan {
            chain.process_f32(&input[..n * 2], &mut out);
        }
    });
    workers.stall_next(0, std::time::Duration::from_millis(20));
    assert_no_alloc_with_workers("split tube chassis with a late worker", || {
        for _ in 0..20 {
            chain.process_f32(&input, &mut out);
        }
        chain.reset();
        for &n in &plan[..40] {
            chain.process_f32(&input[..n * 2], &mut out);
        }
    });
}

/// The live harmonics tap ([`Chain::set_harmonics_tap`]): the copies of
/// the stage's input and output, the sag/bias reads and the tap's view, on
/// one thread and on channel workers, in a single chain and chain A of a
/// pair, allocate nothing.
#[test]
fn inline_harmonics_tap_does_not_allocate() {
    assert_harmonics_tap_does_not_allocate(false);
}

#[test]
fn worker_harmonics_tap_does_not_allocate() {
    assert_harmonics_tap_does_not_allocate(true);
}

fn assert_harmonics_tap_does_not_allocate(on_workers: bool) {
    let channels = 2;
    let max_block = 256;
    let spec = |config| ChainSpec {
        config,
        sample_rate: 48_000,
        channels,
        max_block,
        // The tap's boundaries do not depend on the room's length.
        irs: Some(long_irs(channels, 8_192).into()),
    };
    let mut seed = 29;
    let input: Vec<f32> = (0..max_block * channels)
        .map(|_| (lcg(&mut seed) * 0.5) as f32)
        .collect();
    let mut out = vec![0i32; max_block * channels * 2];
    let plan = sizes(max_block, 6_000);
    let workers = on_workers.then(|| counted_pool(1));
    let mut chain = Chain::new(spec(full_config(DitherKind::Shaped)));
    let mut ab = AbChain::new(
        spec(full_config(DitherKind::Shaped)),
        spec(full_config(DitherKind::Shaped)),
        fixed_pair_level(),
    )
    .unwrap();
    if let Some(workers) = &workers {
        assert!(chain.attach_workers(workers));
        assert!(ab.attach_workers(workers));
    }
    assert!(chain.has_harmonics() && ab.has_harmonics());
    let mut single_views = 0;
    let mut pair_sides = [false; 2];
    assert_no_alloc_with_workers("harmonics tap", || {
        for (i, &n) in plan.iter().enumerate() {
            // Two enabled windows with an off/on transition between them.
            // Each has enough input to finish the 480-frame A/B fade.
            let on = !(12..24).contains(&i);
            chain.set_harmonics_tap(on);
            ab.set_harmonics_tap(on);
            if i == 0 {
                ab.select(Side::B, 480);
            } else if i == 24 {
                ab.select(Side::A, 480);
            }
            chain.process_f32(&input[..n * channels], &mut out);
            ab.process_f32(&input[..n * channels], &mut out);
            let (single, pair) = (chain.harmonics_tap(), ab.harmonics_tap());
            if !on {
                assert!(single.is_none() && pair.is_none());
            }
            if let Some(tap) = single {
                single_views += 1;
                assert_eq!(tap.input.len(), tap.output.len());
                assert!(!tap.layers.is_empty());
            }
            if let Some(tap) = pair {
                pair_sides[tap.side as usize] = true;
                assert_eq!(tap.input.len(), tap.output.len());
                assert!(!tap.layers.is_empty());
            }
        }
    });
    assert!(single_views > 2, "first and subsequent tap copies");
    assert_eq!(pair_sides, [true, true], "tap copied audio from both sides");
}

/// A binaural crossfeed runs four convolvers, the width's filter and the
/// state handover without touching the heap.
#[test]
fn binaural_crossfeed_does_not_allocate() {
    let max_block = 512;
    let mut seed = 11;
    let irs: [Vec<f64>; 4] = std::array::from_fn(|i| {
        (0..120 + i * 13)
            .map(|n| lcg(&mut seed) * (-(n as f64) / 60.0).exp())
            .collect()
    });
    let pos = |az: f64| BinauralPosition {
        azimuth_deg: az,
        elevation_deg: 0.0,
        requested_azimuth_deg: az,
        requested_elevation_deg: 0.0,
        distance_deg: 0.0,
        distance_m: 1.4,
    };
    let set = BinauralSet {
        irs,
        sample_rate: 48_000,
        left: pos(30.0),
        right: pos(-30.0),
        source: "test".into(),
        note: None,
    };
    let cfg = CrossfeedConfig {
        enabled: true,
        mode: CrossfeedMode::Binaural,
        width: 1.3,
        width_shape: audivane_protocol::StereoWidthShape::AboveBass,
        ..Default::default()
    };
    let mut cf = Crossfeed::try_new_with(&cfg, 48_000.0, 2, max_block, Some(&set)).unwrap();
    let mut fresh = Crossfeed::try_new_with(&cfg, 48_000.0, 2, max_block, Some(&set)).unwrap();
    let mut l = vec![0.0; max_block];
    let mut r = vec![0.0; max_block];
    let plan = sizes(max_block, 60_000);
    assert_no_alloc("Crossfeed::process (binaural)", || {
        for &n in &plan {
            for x in l[..n].iter_mut() {
                *x = lcg(&mut seed) * 0.2;
            }
            r[..n].copy_from_slice(&l[..n]);
            cf.process(&mut [&mut l[..n], &mut r[..n]]);
        }
        assert!(fresh.inherit_state(&cf, true));
        cf.reset();
    });
}

#[test]
fn stages_and_meters_do_not_allocate() {
    let max_block = 512;
    let mut seed = 5;
    let mut a: Vec<f64> = (0..max_block).map(|_| lcg(&mut seed) * 0.3).collect();
    let mut b = a.clone();

    let mut dc = DcBlock::try_new(&DcBlockConfig::default(), 48_000.0, 2).unwrap();
    let mut dc_next = DcBlock::try_new(&DcBlockConfig::default(), 48_000.0, 2).unwrap();
    let plan = sizes(max_block, 140_000);
    assert_no_alloc("DcBlock::process", || {
        for &n in &plan {
            dc.process(&mut [&mut a[..n], &mut b[..n]]);
        }
        assert!(dc_next.inherit_state(&dc));
        dc.reset();
    });

    let mut conv = Convolver::new(&long_irs(2, 200_000), 2, max_block);
    assert_no_alloc("Convolver::process", || {
        for &n in &plan {
            conv.process(&mut [&mut a[..n], &mut b[..n]]);
        }
        conv.reset();
    });

    let mut m = audivane_dsp_core::convolution::matrix::FilterMatrix::new(2);
    let taps = long_irs(2, 100_000);
    m.set(0, 0, taps[0].clone());
    m.set(0, 1, taps[1].clone());
    m.set(1, 1, taps[0].clone());
    let mut matrix = audivane_dsp_core::convolution::matrix::MatrixConvolver::new(&m, max_block);
    assert_no_alloc("MatrixConvolver::process", || {
        for &n in &plan {
            matrix.process(&mut [&mut a[..n], &mut b[..n]]);
        }
        matrix.reset();
    });

    let design = UpsamplerDesign {
        ratio: 4,
        taps: 8192,
        phase: FilterPhase::Minimum,
        kaiser_beta: 12.0,
        cutoff: 0.95,
        phase_mix: 1.0,
        preserve_samples: false,
        window: audivane_protocol::WindowKind::Kaiser,
        taper: 0.25,
    };
    let mut up = Upsampler::new(&design, 2, max_block);
    let mut o0 = vec![0.0; max_block * 4];
    let mut o1 = vec![0.0; max_block * 4];
    assert_no_alloc("Upsampler::process", || {
        for &n in &plan[..200] {
            up.process(
                &[&a[..n], &b[..n]],
                &mut [&mut o0[..n * 4], &mut o1[..n * 4]],
            );
        }
        up.reset();
    });

    // A long kernel: non-uniform partitions (four-step tail stages up to
    // 32768 frames), over a few periods of the largest stage, then the
    // channels split as the workers run them.
    let kernel = long_irs(1, 4 * 70_000).pop().unwrap();
    let mut up = Upsampler::from_kernel(&kernel, 4, 0, 2, max_block);
    assert!(up.stages().len() > 2, "{:?}", up.stages());
    assert_no_alloc("Upsampler::process (tail stages)", || {
        for &n in &plan {
            up.process(
                &[&a[..n], &b[..n]],
                &mut [&mut o0[..n * 4], &mut o1[..n * 4]],
            );
        }
        up.reset();
    });
    let mut lanes = up.split_channels();
    assert_no_alloc("split Upsampler::process (tail stages)", || {
        for &n in &plan[..400] {
            lanes[1].process(&[&b[..n]], &mut [&mut o1[..n * 4]]);
        }
        lanes[1].reset();
    });

    for kind in [
        DitherKind::None,
        DitherKind::Tpdf,
        DitherKind::Shaped,
        DitherKind::HeadroomTpdf,
        DitherKind::Rectangular,
        DitherKind::Gaussian,
        DitherKind::HighpassTpdf,
        DitherKind::Feedback1,
        DitherKind::Feedback5,
        DitherKind::Resonant5,
        DitherKind::Resonant9,
        DitherKind::Integrator15,
    ] {
        let mut q = Quantizer::with_sample_rate(
            &OutputConfig {
                bits: 24,
                dither: kind,
            },
            2,
            1,
            96_000,
        );
        let mut out = vec![0i32; max_block * 2];
        assert_no_alloc("Quantizer::process", || {
            for &n in &plan[..200] {
                q.process(&[&a[..n], &b[..n]], &mut out[..n * 2]);
            }
            q.reset();
        });
    }

    // Two minutes of loudness metering: 1200 gating blocks.
    let mut lufs = LufsMeter::new(48_000.0, 2);
    let mut aw = AWeightedMeter::new(48_000.0, 2);
    let minute = sizes(max_block, 48_000 * 120);
    assert_no_alloc("LufsMeter::push", || {
        for &n in &minute {
            lufs.push(&[&a[..n], &b[..n]]);
        }
        let _ = lufs.integrated_lufs();
        lufs.reset();
    });
    assert_no_alloc("AWeightedMeter::push", || {
        for &n in &minute[..2000] {
            aw.push(&[&a[..n], &b[..n]]);
        }
        let _ = aw.rms_db();
        aw.reset();
    });
}

#[test]
fn volume_gain_on_the_direct_path_does_not_allocate() {
    use audivane_dsp_core::level::gain::StereoGainRamp;
    let input = vec![0.25_f32; 512 * 2];
    let mut out = vec![0_i32; 512 * 4];
    let mut ramp = StereoGainRamp::unity(48_000);
    ramp.set_volume_targets(-20.0, 3.0, false, false, false, true);
    let mut tpdf = audivane_dsp_core::output::dither::TpdfDither::new(1);
    assert_no_alloc("StereoGainRamp::process_f32_to_i32_repeat", || {
        ramp.process_f32_to_i32_repeat(&input, &mut out, 2, 2, None);
        ramp.process_f32_to_i32_repeat(&input, &mut out[..512 * 2], 2, 1, None);
        ramp.process_f32_to_i32_repeat(&input, &mut out, 2, 2, Some((&mut tpdf, 16)));
        ramp.process_f32_to_i32_repeat(&input, &mut out[..512 * 2], 2, 1, Some((&mut tpdf, 24)));
    });
}

#[test]
#[should_panic(expected = "heap operations on the audio path")]
fn detector_catches_an_allocation() {
    assert_no_alloc("Vec::with_capacity", || {
        std::hint::black_box(Vec::<f64>::with_capacity(64))
    });
}

#[test]
fn cascade_presets_do_not_allocate() {
    assert_cascade_allocation_free(&[18]);
}

#[cfg(feature = "qualification")]
#[test]
fn qualification_cascade_presets_do_not_allocate_at_every_ratio() {
    assert_cascade_allocation_free(&[2, 6, 18, 32, 64]);
}

fn assert_cascade_allocation_free(ratios: &[usize]) {
    use audivane_dsp_core::upsampling::design::{BuildContext, Named, upsampler};
    use audivane_dsp_core::upsampling::presets::FilterPreset::*;

    let max_block = 257;
    let mut seed = 23;
    let left: Vec<f64> = (0..max_block).map(|_| lcg(&mut seed) * 0.2).collect();
    let right: Vec<f64> = (0..max_block).map(|_| lcg(&mut seed) * 0.2).collect();
    let plan = sizes(max_block, 4000);
    for preset in [
        CascadeElliptic,
        CascadeInverseChebyshev,
        CascadeFir,
        CascadeFirAsym,
        CascadeFirMp,
        CascadeFft,
    ] {
        for &ratio in ratios {
            let cx = BuildContext {
                source_rate: 44_100,
                ratio: audivane_protocol::RateRatio::integer(ratio as u32),
                channels: 2,
                max_block,
                pipelines: 2,
                output: Default::default(),
                workspace: audivane_dsp_core::upsampling::design::budget::DESIGN_WORKSPACE_FLOOR,
            };
            let mut up = upsampler(&Named::preset(preset), &cx, 0.0)
                .unwrap()
                .unwrap();
            let mut o0 = vec![0.0; max_block * ratio];
            let mut o1 = vec![0.0; max_block * ratio];
            assert_no_alloc(preset.name(), || {
                up.scale_output(1.0);
                for &n in &plan {
                    up.process(
                        &[&left[..n], &right[..n]],
                        &mut [&mut o0[..n * ratio], &mut o1[..n * ratio]],
                    );
                }
                up.reset();
                up.process(
                    &[&left[..1], &right[..1]],
                    &mut [&mut o0[..ratio], &mut o1[..ratio]],
                );
                up.reset();
            });
        }
    }
}

fn assert_rational_chain_does_not_allocate(rate: u32, target: RateTarget, dither: DitherKind) {
    use audivane_protocol::TapsUnit;

    let channels = 2;
    let max_block = 300;
    let mut seed = 31;
    let input: Vec<f32> = (0..max_block * channels)
        .map(|_| (lcg(&mut seed) * 0.5) as f32)
        .collect();
    // Odd sizes up to the block cover every block-size and resampling path
    // within 2,000 frames (the reset below starts them again).
    let plan = sizes(max_block, 2_000);
    // Every stage (pitch, crossfeed, EQ with a two-section tilt, convolution, harmonics
    // at the output rate, the limiter and the noise shapers at the real
    // output rate) at fractional and decimating ratios.
    let mut config = full_config(dither);
    config.limiter = audivane_protocol::LimiterConfig {
        mode: audivane_protocol::LimiterMode::AutoHeadroom,
        ..Default::default()
    };
    config.upsampler = audivane_dsp_core::upsampling::resample::ManualConfig {
        target,
        taps: 64,
        taps_unit: TapsUnit::Input,
        phase: FilterPhase::Minimum,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    let spec = || ChainSpec {
        config: config.clone(),
        sample_rate: rate,
        channels,
        max_block,
        irs: Some(long_irs(channels, 5_000).into()),
    };
    let mut chain = Chain::new(spec());
    let mut ab = AbChain::new(
        spec(),
        spec(),
        audivane_dsp_core::level::ab_level::AbLevel::fixed(-0.5),
    )
    .unwrap();
    let mut out = vec![0i32; chain.max_output_frames() * channels];
    assert_no_alloc("rational Chain::process_f32", || {
        for &n in &plan {
            let _ = chain.output_frames(n);
            chain.process_f32(&input[..n * channels], &mut out);
        }
        chain.reset_to(17);
    });
    assert_no_alloc("rational AbChain::process_f32", || {
        for (i, &n) in plan.iter().enumerate() {
            // B, A, B: each fade (100 frames) ends before the next.
            if i % 5 == 0 {
                ab.select(if (i / 5) % 2 == 0 { Side::B } else { Side::A }, 100);
            }
            ab.process_f32(&input[..n * channels], &mut out);
        }
        ab.reset_to(5);
    });
}

#[test]
fn rational_upsampling_chain_does_not_allocate() {
    assert_rational_chain_does_not_allocate(44_100, RateTarget::Rate(48_000), DitherKind::Shaped);
}

#[test]
fn rational_decimating_chain_does_not_allocate() {
    assert_rational_chain_does_not_allocate(
        48_000,
        RateTarget::Rate(44_100),
        DitherKind::Resonant9,
    );
}

#[test]
fn integer_decimating_chain_does_not_allocate() {
    assert_rational_chain_does_not_allocate(
        96_000,
        RateTarget::Rate(48_000),
        DitherKind::Integrator15,
    );
}

#[test]
fn long_ratio_decimating_chain_does_not_allocate() {
    assert_rational_chain_does_not_allocate(
        192_000,
        RateTarget::Rate(44_100),
        DitherKind::Feedback5,
    );
}

#[test]
fn rational_resampler_does_not_allocate() {
    use audivane_dsp_core::upsampling::rational::RationalResampler;
    use audivane_protocol::RateRatio;

    let max_block = 300;
    // Preserve the state of the original generator after preparing stereo
    // chain input so the kernel is the same independent fixture.
    let mut seed = 31;
    for _ in 0..max_block * 2 {
        lcg(&mut seed);
    }
    let plan = sizes(max_block, 15_000);
    let ratio = RateRatio::new(160, 147);
    let kernel: Vec<f64> = (0..160 * 31).map(|_| lcg(&mut seed)).collect();
    for ch in [1usize, 2, 3] {
        let mut rs = RationalResampler::from_kernel(&kernel, ratio, 0.0, ch, max_block);
        let x: Vec<Vec<f64>> = (0..ch).map(|_| vec![0.1; max_block]).collect();
        let mut y: Vec<Vec<f64>> = (0..ch)
            .map(|_| vec![0.0; ratio.max_frames_out(max_block)])
            .collect();
        assert_no_alloc("RationalResampler::process", || {
            for &n in &plan {
                let k = rs.output_frames(n);
                let ins: [&[f64]; 3] =
                    std::array::from_fn(|c| if c < ch { &x[c][..n] } else { &[] });
                let mut it = y.iter_mut();
                let mut outs: [&mut [f64]; 3] = std::array::from_fn(|_| match it.next() {
                    Some(v) => &mut v[..k],
                    None => &mut [],
                });
                rs.process(&ins[..ch], &mut outs[..ch]);
            }
            rs.reset_to(1);
        });
    }
}

#[test]
fn pitch_shifter_does_not_allocate() {
    let max_block = 512;
    let mut seed = 99;
    let mut l: Vec<f64> = (0..max_block).map(|_| lcg(&mut seed) * 0.25).collect();
    let mut r: Vec<f64> = (0..max_block).map(|_| lcg(&mut seed) * 0.25).collect();
    let plan = sizes(max_block, 16_384);

    for quality in [PitchQuality::Low, PitchQuality::High, PitchQuality::Max] {
        let mut shifter = PitchShifter::try_new(48_000, 2, max_block, -31.77, quality).unwrap();
        assert_no_alloc("PitchShifter::process", || {
            for &n in &plan {
                shifter.process(&mut [&mut l[..n], &mut r[..n]]);
            }
            shifter.set_cents(100.0).unwrap();
            shifter.process(&mut [&mut l[..64], &mut r[..64]]);
            shifter.reset();
            shifter.process(&mut [&mut l[..1], &mut r[..1]]);
        });
    }
}

#[test]
fn limiter_and_post_volume_chain_do_not_allocate() {
    use audivane_dsp_core::output::limiter::Limiter;
    use audivane_protocol::{LimiterConfig, LimiterMode};
    let mut left = vec![1.5; 257];
    let mut right = vec![-0.5; 257];
    for ratio in [1, 2, 4, 8, 16, 32, 64] {
        for mode in [LimiterMode::Limit, LimiterMode::AutoHeadroom] {
            let config = LimiterConfig {
                mode,
                ..Default::default()
            };
            let mut limiter = Limiter::new(&config, 48_000 * ratio, 2).unwrap();
            assert_no_alloc("Limiter::process/reset/status", || {
                for n in [0, 1, 257, 63, 0, 17] {
                    limiter.process(&mut [&mut left[..n], &mut right[..n]]);
                    std::hint::black_box(limiter.take_status());
                }
                limiter.reset();
            });
        }
    }
    let config = ChainConfig {
        limiter: LimiterConfig {
            mode: LimiterMode::AutoHeadroom,
            ..Default::default()
        },
        ..ChainConfig::neutral()
    };
    let spec = ChainSpec {
        config,
        sample_rate: 48_000,
        channels: 2,
        max_block: 257,
        irs: None,
    };
    let mut chain = Chain::new(spec.clone());
    let mut ab = AbChain::new(
        spec.clone(),
        spec,
        audivane_dsp_core::level::ab_level::AbLevel::fixed(6.0),
    )
    .unwrap();
    // Limit mode with a hot B: onsets and quantizer clips are attributed
    // to the sides through the limiter's delay.
    let limit = |preamp_db: f64| ChainSpec {
        config: ChainConfig {
            limiter: LimiterConfig {
                mode: LimiterMode::Limit,
                ..Default::default()
            },
            eq: Some(audivane_protocol::EqProfile {
                preamp_db,
                ..Default::default()
            }),
            ..Default::default()
        },
        sample_rate: 48_000,
        channels: 2,
        max_block: 257,
        irs: None,
    };
    let mut limited_ab = AbChain::new(
        limit(0.0),
        limit(6.0),
        audivane_dsp_core::level::ab_level::AbLevel::fixed(0.0),
    )
    .unwrap();
    let input = vec![1.5_f32; 514];
    let pulses: Vec<f32> = (0..514)
        .map(|i| if i % 90 < 2 { 0.8 } else { 0.0 })
        .collect();
    let mut output = vec![0; 514];
    // One output's virtual DAC headroom shared by a chain and a pair, as
    // the processor attaches it at a swap (the chain's own store kept).
    let store = audivane_dsp_core::output::dac_headroom::DacHeadroom::new_shared();
    let mut gain = audivane_dsp_core::level::gain::StereoGainRamp::unity(48_000);
    assert_no_alloc("limited Chain/AbChain", || {
        chain.attach_headroom(&store);
        ab.attach_headroom(&store);
        chain.set_learning(false);
        chain.set_learning(true);
        ab.set_learning(false);
        ab.set_learning(true);
        for (k, n) in [0, 1, 257, 63, 17].into_iter().enumerate() {
            gain.set_targets([if k % 2 == 0 { 0.5 } else { 1.0 }; 3], true);
            chain.process_f32_with_gain(&input[..n * 2], &mut output[..n * 2], &mut gain);
        }
        for n in [0, 1, 257, 63, 17] {
            chain.process_f32(&input[..n * 2], &mut output[..n * 2]);
            ab.process_f32(&input[..n * 2], &mut output[..n * 2]);
        }
        for (k, n) in [257, 1, 63, 257, 17, 200, 257].into_iter().enumerate() {
            if k % 2 == 1 {
                limited_ab.select(if k % 4 == 1 { Side::B } else { Side::A }, 96);
            }
            limited_ab.process_f32(&pulses[..n * 2], &mut output[..n * 2]);
        }
        std::hint::black_box(limited_ab.overs());
        chain.reset();
        ab.reset();
        limited_ab.reset();
    });
}

#[test]
fn automatically_designed_chain_does_not_allocate() {
    let mut config = ChainConfig {
        upsampler: audivane_dsp_core::upsampling::resample::ManualConfig {
            target: RateTarget::Ratio(2),
            phase: FilterPhase::Intermediate,
            phase_mix: 0.5,
            auto_taps: Some(audivane_protocol::FilterErrorBudget::MatchOutput),
            ..Default::default()
        }
        .into_upsampler_config()
        .unwrap(),
        ..ChainConfig::neutral()
    };
    config.output.bits = 16;
    let mut chain = Chain::try_new(ChainSpec {
        config,
        sample_rate: 44_100,
        channels: 1,
        max_block: 257,
        irs: None,
    })
    .unwrap();
    let input = [0.25_f32; 257];
    let mut out = [0_i32; 514];
    let plan = sizes(257, 4000);
    assert_no_alloc("automatic kernel process/reset", || {
        for &n in &plan {
            chain.process_f32(&input[..n], &mut out);
        }
        chain.reset();
    });
}

/// The top ratio, 44.1 kHz x64 = 2.8224 MHz: the full chain (every stage
/// after the upsampler runs at the output rate, the limiter included), A/B,
/// and the presets of each runtime kind, at any block size. The presets run
/// without Harmonics and convolution, which the manual case covers at x64
/// and which do not depend on the upsampler's runtime.
fn assert_x64_chain_does_not_allocate(
    preset: Option<audivane_dsp_core::upsampling::presets::FilterPreset>,
) {
    use audivane_protocol::{LimiterConfig, LimiterMode};

    let channels = 2;
    let max_block = 512;
    let mut seed = 31;
    let input: Vec<f32> = (0..max_block * channels)
        .map(|_| (lcg(&mut seed) * 0.5) as f32)
        .collect();
    let plan = sizes(max_block, 4_000);
    let full = preset.is_none();
    let spec = |upsampler: UpsamplerConfig| {
        let mut config = full_config(DitherKind::Shaped);
        config.upsampler = upsampler;
        config.limiter = LimiterConfig {
            mode: LimiterMode::Limit,
            ..Default::default()
        };
        if !full {
            config.harmonics = None;
            config.convolution.clear();
        }
        ChainSpec {
            config,
            sample_rate: 44_100,
            channels,
            max_block,
            irs: full.then(|| long_irs(channels, 4_096).into()),
        }
    };
    if let Some(preset) = preset {
        let mut chain = Chain::try_new(spec(UpsamplerConfig {
            target: RateTarget::MaxRate(audivane_protocol::MAX_OUTPUT_RATE),
            preset: Some(preset.name().to_string()),
            ..Default::default()
        }))
        .unwrap_or_else(|e| panic!("{} at x64: {e}", preset.name()));
        assert_eq!(chain.ratio().as_integer(), Some(64), "{}", preset.name());
        let mut out = vec![0i32; chain.max_output_frames() * channels];
        assert_no_alloc(preset.name(), || {
            for &n in &plan {
                chain.process_f32(&input[..n * channels], &mut out);
            }
            chain.reset();
        });
        return;
    }

    let manual = audivane_dsp_core::upsampling::resample::ManualConfig {
        target: RateTarget::Ratio(64),
        taps: 65_536,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    let mut chain = Chain::try_new(spec(manual.clone())).unwrap();
    assert_eq!(chain.ratio().as_integer(), Some(64));
    let mut out = vec![0i32; chain.max_output_frames() * channels];
    assert_no_alloc("x64 Chain::process_f32", || {
        for &n in &plan {
            assert_eq!(chain.output_frames(n), n * 64);
            chain.process_f32(&input[..n * channels], &mut out);
        }
        chain.reset();
    });
    let mut ab = AbChain::new(
        spec(manual.clone()),
        spec(manual),
        audivane_dsp_core::level::ab_level::AbLevel::fixed(-0.5),
    )
    .unwrap();
    assert_no_alloc("x64 AbChain::process_f32", || {
        for (i, &n) in plan.iter().enumerate() {
            if i % 8 == 0 {
                ab.select(if (i / 8) % 2 == 0 { Side::B } else { Side::A }, 4_800);
            }
            ab.process_f32(&input[..n * channels], &mut out);
        }
        ab.reset();
    });
}

macro_rules! x64_allocation_cases {
    ($($name:ident: $preset:ident;)*) => {
        $(
            #[test]
            fn $name() {
                assert_x64_chain_does_not_allocate(Some(
                    audivane_dsp_core::upsampling::presets::FilterPreset::$preset,
                ));
            }
        )*
    };
}

x64_allocation_cases! {
    x64_gaussian_does_not_allocate: GaussianLong;
    x64_kaiser_does_not_allocate: KaiserSteepMp;
    x64_cascade_does_not_allocate: CascadeFir;
    x64_block_fft_does_not_allocate: BlockFftFast;
    x64_nos_does_not_allocate: Nos;
    x64_catmull_rom_does_not_allocate: CatmullRom;
}

#[test]
fn x64_manual_chain_and_pair_do_not_allocate() {
    assert_x64_chain_does_not_allocate(None);
}

/// The adaptive core: `plan`, `process` and `reset`, with jumps, ramps
/// (pieces), holds, zero calls, abandoned and refused plans between calls.
#[test]
fn adaptive_core_does_not_allocate() {
    let max_out = 16_384;
    for channels in [1usize, 2, 3] {
        let mut core = AdaptiveCore::new(channels, max_out, Step::ONE).unwrap();
        let mut seed = 31;
        let len = core.max_in();
        let input: Vec<Vec<f64>> = (0..channels)
            .map(|_| (0..len).map(|_| lcg(&mut seed)).collect())
            .collect();
        let mut out = vec![vec![0.0; max_out]; channels];
        let plan = sizes(max_out, 200_000);
        let s = |v: f64| Step::from_f64(v).unwrap();
        assert_no_alloc("AdaptiveCore", || {
            for (i, &n) in plan.iter().enumerate() {
                let seg = match i % 6 {
                    0 => Segment::Jump(s(0.5 + 1.5 * ((i * 37) % 100) as f64 / 100.0)),
                    1 | 2 => Segment::Piece {
                        slope0: 0.0,
                        end: s(1.0 + 0.5 * ((i * 13) % 10) as f64 / 10.0),
                        slope1: 0.0,
                    },
                    3 => {
                        // abandoned, then refused, then the real one
                        let _ = core.plan(n / 2, Segment::Jump(s(2.0)));
                        let _ = core.plan(max_out + 1, Segment::Hold);
                        Segment::Hold
                    }
                    _ => Segment::Hold,
                };
                let need = core.plan(n, seg).unwrap();
                let n_in = need + usize::from(need > 0 && i % 2 == 0);
                let mut ins = [&input[0][..0]; 3];
                for (c, x) in input.iter().enumerate() {
                    ins[c] = &x[..n_in];
                }
                let mut outs: [&mut [f64]; 3] = [&mut [], &mut [], &mut []];
                for (o, b) in outs.iter_mut().zip(out.iter_mut()) {
                    *o = &mut b[..n];
                }
                core.process(&ins[..channels], &mut outs[..channels]);
                if i % 50 == 49 {
                    core.reset(s(0.75));
                }
            }
        });
    }
}

/// The varispeed stage: `plan`, `process`, `reset`, `max_source_frames`
/// and the commands (speeds with ramps, retargets mid-ramp, speed limits),
/// with zero calls, abandoned plans and every call size up to the largest.
#[test]
fn varispeed_stage_does_not_allocate() {
    // Plain, and in follower mode (ε on every step).
    for (channels, follower) in [(1usize, false), (2, false), (3, false), (2, true)] {
        let mut vs = Varispeed::new(VarispeedSpec {
            sample_rate: 48_000,
            channels,
            max_frames: MAX_FRAMES,
            speed: 1.0,
        })
        .unwrap();
        vs.set_follower(follower);
        let mut seed = 41;
        let input: Vec<Vec<f64>> = (0..channels)
            .map(|_| (0..2 * MAX_FRAMES + 1).map(|_| lcg(&mut seed)).collect())
            .collect();
        let mut out = vec![vec![0.0; MAX_FRAMES]; channels];
        let plan = sizes(MAX_FRAMES, 400_000);
        assert_no_alloc("Varispeed", || {
            for (i, &n) in plan.iter().enumerate() {
                match i % 7 {
                    0 => vs
                        .set_speed(
                            0.5 + ((i * 37) % 150) as f64 / 100.0,
                            [0.0, 50.0, 400.0][i % 3],
                        )
                        .unwrap(),
                    3 => vs.set_speed_limit(if i % 2 == 0 { 1.3 } else { f64::INFINITY }),
                    5 => {
                        let _ = vs.plan(n / 2); // abandoned
                        let _ = vs.plan(MAX_FRAMES + 1); // refused
                    }
                    _ => {}
                }
                vs.set_epsilon_target(1e-4 * ((i % 13) as f64 - 6.0), 1e-6);
                let bound = vs.max_source_frames(n);
                let n_src = vs.plan(n).unwrap();
                assert!(n_src <= bound);
                let mut ins = [&input[0][..0]; 3];
                for (c, x) in input.iter().enumerate() {
                    ins[c] = &x[..n_src];
                }
                let mut outs: [&mut [f64]; 3] = [&mut [], &mut [], &mut []];
                for (o, b) in outs.iter_mut().zip(out.iter_mut()) {
                    *o = &mut b[..n];
                }
                vs.process(&ins[..channels], &mut outs[..channels]);
                if i % 61 == 60 {
                    vs.reset();
                }
            }
        });
        assert_eq!(vs.fallbacks(), 0);
    }
}

/// The tempo stage: `plan`, `process`, `reset`, `max_source_frames`,
/// `peak_until_settled` and the commands (speeds with ramps, retargets
/// mid-ramp, cap drops under the applied speed), with zero calls,
/// abandoned plans and every call size up to the largest, at 1 to 3
/// channels and at a rate where the geometry steps down.
#[test]
fn tempo_stage_does_not_allocate() {
    for (rate, channels) in [(48_000, 1usize), (48_000, 2), (384_000, 3)] {
        let mut st = TempoStretch::new(TempoSpec {
            sample_rate: rate,
            channels,
            max_frames: MAX_FRAMES,
            speed: 1.0,
        })
        .unwrap();
        let mut seed = 43;
        let input: Vec<Vec<f64>> = (0..channels)
            .map(|_| (0..2 * MAX_FRAMES + 1).map(|_| lcg(&mut seed)).collect())
            .collect();
        let mut out = vec![vec![0.0; MAX_FRAMES]; channels];
        let plan = sizes(MAX_FRAMES, 300_000);
        assert_no_alloc("TempoStretch", || {
            for (i, &n) in plan.iter().enumerate() {
                match i % 7 {
                    0 => st
                        .set_speed(
                            0.5 + ((i * 37) % 150) as f64 / 100.0,
                            [0.0, 50.0, 400.0][i % 3],
                        )
                        .unwrap(),
                    3 => st.set_speed_limit(if i % 2 == 0 { 0.9 } else { f64::INFINITY }),
                    5 => {
                        let _ = st.plan(n / 2); // abandoned
                        let _ = st.plan(MAX_FRAMES + 1); // refused
                    }
                    _ => {}
                }
                let _ = st.peak_until_settled();
                let bound = st.max_source_frames(n);
                let n_src = st.plan(n).unwrap();
                assert!(n_src <= bound);
                let mut ins = [&input[0][..0]; 3];
                for (c, x) in input.iter().enumerate() {
                    ins[c] = &x[..n_src];
                }
                let mut outs: [&mut [f64]; 3] = [&mut [], &mut [], &mut []];
                for (o, b) in outs.iter_mut().zip(out.iter_mut()) {
                    *o = &mut b[..n];
                }
                st.process(&ins[..channels], &mut outs[..channels]);
                if i % 61 == 60 {
                    st.reset();
                }
            }
        });
        assert_eq!(st.fallbacks(), 0);
    }
}

/// The drift estimator's per-period calls: the maps, the detector, the
/// loop (with skips, clamps and holds), the pieces and the rate estimate.
#[test]
fn drift_estimator_does_not_allocate() {
    let mut mm = PositionMap::new();
    let mut fm = PositionMap::new();
    let mut det = PhaseDetector::new(48_000.0);
    let mut lp = DriftLoop::new(LoopConfig::default(), 48_000.0, 0.05).unwrap();
    let mut track = EpsilonTrack::new(96_000.0);
    let mut est = RateEstimator::new();
    let mut seed = 5;
    assert_no_alloc("drift", || {
        for k in 0..5_000u64 {
            let w = k * 1024;
            mm.push(w, i128::from(w) * FRAME);
            mm.push(w + 1023, i128::from(w + 1023) * FRAME);
            fm.push(w, i128::from(w + 7) * FRAME);
            fm.push(w + 1023, i128::from(w + 1030) * FRAME);
            let t = (k as i64) * 21_333_333;
            let m = Reading {
                written: w + 1024,
                delay: 2000,
                time_ns: t,
            };
            det.master(m, &mm);
            let f = Reading {
                written: w + 1024,
                delay: 2000 + (lcg(&mut seed) * 30.0) as i64,
                time_ns: t + 100_000,
            };
            let e = det.follower(f, &fm).unwrap_or(f64::NAN);
            let e = if k % 997 == 0 { e + 5000.0 } else { e };
            let from = track.state();
            let c = lp.update(e, 0.021_333);
            let seg = track
                .piece(Segment::Hold, Step::ONE, (c.eps, c.eps_slope))
                .unwrap_or(Segment::Hold);
            let _ = seg;
            est.push(e, 48_000.0);
            est.advance(0.021_333, from, track.state());
            let _ = est.ppm(48_000.0);
            if k % 1500 == 1499 {
                lp.reset();
                fm.clear();
                det.reset();
                est.reset();
            }
        }
    });
}

#[test]
fn tube_dynamics_does_not_allocate() {
    use audivane_dsp_core::harmonics::layer::tube_dynamics::{
        BiasConfig, SagConfig, TubeDynamics, TubeDynamicsConfig,
    };

    let max_block = 512;
    let mut seed = 131;
    let mut l: Vec<f64> = (0..max_block).map(|_| lcg(&mut seed) * 1.1).collect();
    let mut r: Vec<f64> = (0..max_block).map(|_| lcg(&mut seed) * 1.1).collect();
    let plan = sizes(max_block, 100_000);
    let layer = ChebyshevLayer {
        enabled: true,
        preset: None,
        levels_db: [
            Some(-30.0),
            Some(-40.0),
            Some(-50.0),
            None,
            None,
            None,
            None,
            Some(-80.0),
        ],
        signs: HARMONICS_DEFAULT_SIGNS,
        invert_even: false,
        drive_db: 0.0,
        amount: 1.0,
        tilt: None,
        sag: None,
        shared_supply: None,
        bias: None,
        load_law: None,
        clip: None,
        crossover: None,
    };
    for (sag, bias) in [
        (SagConfig::default(), BiasConfig::default()),
        (
            SagConfig::default(),
            BiasConfig {
                depth: 0.0,
                ..BiasConfig::default()
            },
        ),
    ] {
        // Untilted, and tilted (per-order filters).
        let tilted = ChebyshevLayer {
            tilt: Some(Box::new(audivane_protocol::HarmonicsTilt {
                low: audivane_protocol::TiltShelf::new(80.0, 12.0),
                high: audivane_protocol::TiltShelf::new(4_000.0, 6.0),
                low_even: true,
                ..Default::default()
            })),
            ..layer.clone()
        };
        for (curve, rate) in [&layer, &tilted]
            .into_iter()
            .flat_map(|c| [44_100.0, 192_000.0, 768_000.0].map(|r| (c, r)))
        {
            let cfg = TubeDynamicsConfig::from_layer(curve, true, sag, bias).unwrap();
            let mut st = TubeDynamics::try_new(&cfg, rate, 2).unwrap();
            assert_no_alloc("TubeDynamics::process/reset", || {
                for &n in &plan {
                    st.process(&mut [&mut l[..n], &mut r[..n]]);
                }
                st.reset();
                st.process(&mut [&mut l[..1], &mut r[..1]]);
            });
        }
    }
}

#[test]
fn stage_overlap_does_not_allocate() {
    let channels = counted_pool(1);
    let upsamplers = counted_pool(2);
    channels.set_min_wait(std::time::Duration::from_secs(60));
    upsamplers.set_min_wait(std::time::Duration::from_secs(60));
    let independent = full_config(DitherKind::None);
    let mut joint = independent.clone();
    joint.harmonics = Some(
        audivane_protocol::harmonics_system("set_amp_rectified")
            .unwrap()
            .to_config(),
    );
    for config in [independent, joint] {
        let build = || {
            let mut chain = Chain::new(ChainSpec {
                config: config.clone(),
                sample_rate: 48_000,
                channels: 2,
                max_block: 256,
                irs: Some(long_irs(2, 4096).into()),
            });
            assert!(chain.attach_workers(&channels));
            assert!(chain.enable_stage_overlap(&upsamplers, 127));
            chain.set_harmonics_tap(true);
            chain
        };
        let mut chain = build();
        let mut next = build();
        let input = [0.1; 127 * 2];
        let mut out = vec![0; chain.max_output_frames() * 2];
        assert_no_alloc_with_workers("overlap render, handover and reset", || {
            for i in 0..128 {
                let frames = if i % 2 == 0 { 127 } else { 77 };
                chain.set_harmonics_master_volume(if i % 7 == 0 { -30.0 } else { -10.0 });
                chain.process_f32(&input[..frames * 2], &mut out);
                assert!(chain.harmonics_tap().is_some());
            }
            assert!(next.take_stage_overlap_input_state(&mut chain).is_some());
            next.process_f32(&input, &mut out);
            assert!(next.harmonics_tap().is_some());
            next.reset();
            next.process_f32(&input, &mut out);
        });
    }
}

#[test]
fn wired_stereo_chassis_does_not_allocate() {
    use audivane_dsp_core::Stage;
    use audivane_dsp_core::harmonics::Harmonics;
    use audivane_dsp_core::harmonics::HarmonicsAnalysisConfig;
    use audivane_protocol::{
        CircuitModel, LoadRef, circuit::PP_TRIODE_REFERENCE, output_stage::output_stage_preset,
    };

    let native = wiring::native(
        CircuitModel::PpTriode(PP_TRIODE_REFERENCE),
        Default::default(),
    );
    let mut fitted = wiring::fitted(HarmonicsAnalysisConfig {
        output_stage: Some(
            output_stage_preset("pp_pentode_feedback")
                .or_else(|| output_stage_preset("set_triode"))
                .unwrap()
                .to_stage(Some(LoadRef::Resistor { ohm: 8.0 })),
        ),
        ..HarmonicsAnalysisConfig::from_preset("pp_pentode_feedback").unwrap()
    });
    fitted.devices[1].outputs[0].nominal_peak_v = 20.0;
    fitted.devices.last_mut().unwrap().inputs[0].nominal_peak_v = 20.0;
    let audivane_protocol::HarmonicsDeviceKind::Amplifier(amp) = &mut fitted.devices[1].kind else {
        unreachable!()
    };
    amp.approximation.as_mut().unwrap().pp_supply =
        Some(audivane_protocol::circuit::PP_TUBE_SUPPLY);
    let mut line = audivane_protocol::circuit::LINE_STAGE_REFERENCE;
    line.supply.kind = audivane_protocol::circuit::SupplyKind::TubeRectifier;
    line.supply.mains_hz = Some(50.0);
    let mut line = wiring::native(CircuitModel::LineStage(line), Default::default());
    line.devices[0].outputs[0].nominal_peak_v = 0.5;
    line.devices.last_mut().unwrap().inputs[0].nominal_peak_v = 16.0;

    let mut follower = audivane_protocol::circuit::MOSFET_FOLLOWER_REFERENCE;
    follower.supply.regulated = false;
    follower.supply.mains_hz = Some(50.0);
    let mut follower = wiring::native(CircuitModel::MosfetFollower(follower), Default::default());
    follower.devices[0].outputs[0].nominal_peak_v = 1.7;
    let feedback = audivane_protocol::harmonics_system("class_ab_ss_amp")
        .unwrap()
        .to_config();
    for config in [native, fitted, line, follower, feedback] {
        let mut stage = Harmonics::try_new(&config, 48_000.0, 2).unwrap();
        assert!(stage.split_channels().is_empty());
        let mut left = [0.8; 256];
        let mut right = [-0.7; 137];
        for _ in 0..3 {
            assert_no_alloc("shared stereo supply", || {
                stage.process(&mut [&mut left, &mut right]);
                stage.process(&mut [&mut left]);
                stage.reset();
            });
        }
    }
}

/// A circuit chain on a channel worker whose lane comes back late: the
/// worker is held at its next lane (stalled a second, far past the
/// two-block deadline). Armed on the audio thread and the workers around
/// each step: the block that misses the deadline (silent), the blocks
/// while the lane is out (silent), the lane's return (the worker finishes
/// the late job), and the blocks that take its state back and play until
/// the chain is heard again.
#[test]
fn a_late_circuit_worker_allocates_nothing_at_each_step() {
    use std::time::Duration;
    const BLOCK: usize = 128;
    let (channels, hold) = counted_gated_pool();
    let mut config = full_config(DitherKind::None);
    // Its channels' circuits on their own lanes (no shared rail).
    config.harmonics = Some(
        audivane_protocol::harmonics_system("tube_output_stage")
            .unwrap()
            .to_config(),
    );
    let build = || {
        let mut chain = Chain::new(ChainSpec {
            config: config.clone(),
            sample_rate: 48_000,
            channels: 2,
            max_block: BLOCK,
            irs: Some(long_irs(2, 4096).into()),
        });
        assert!(chain.attach_workers(&channels));
        chain
    };
    let mut chain = build();
    let mut seed = 23;
    let input: Vec<f32> = (0..BLOCK * 2)
        .map(|_| (lcg(&mut seed) * 0.3) as f32)
        .collect();
    let out_len = chain.max_output_frames() * 2;
    let mut out = vec![0i32; out_len];
    channels.set_min_wait(Duration::from_secs(60));
    // Past the convolution's and the circuit's start: heard.
    for _ in 0..100 {
        chain.process_f32(&input, &mut out);
    }
    let heard = |o: &[i32]| o.iter().any(|&v| v.unsigned_abs() > 1 << 24);
    assert!(heard(&out));
    assert_eq!(chain.worker_late_blocks(), 0);

    // Held (not slept) from the next job on, until released below.
    let mut back = audivane_dsp_core::chain::workers::Lane::new(Marker(None));
    hold_worker(&channels, &hold);
    channels.set_min_wait(Duration::ZERO);
    assert_no_alloc_with_workers("the block that misses the deadline", || {
        chain.process_f32(&input, &mut out);
    });
    assert_eq!(chain.worker_late_blocks(), 1);
    assert!(out.iter().all(|&v| v == 0), "a late block is silent");
    assert_no_alloc_with_workers("the blocks while the lane is out", || {
        for _ in 0..4 {
            chain.process_f32(&input, &mut out);
            assert!(out.iter().all(|&v| v == 0));
        }
    });
    assert!(!channels.is_idle(0), "the lane was still out");
    assert_no_alloc_with_workers("the lane's return", || {
        hold.store(false, std::sync::atomic::Ordering::Release);
        worker_fence(&channels, &mut back);
    });
    assert!(channels.is_idle(0));
    channels.set_min_wait(Duration::from_secs(60));
    assert_no_alloc_with_workers("taking the state back and playing on", || {
        for _ in 0..100 {
            chain.process_f32(&input, &mut out);
        }
    });
    assert_eq!(chain.worker_late_blocks(), 1);
    assert!(heard(&out), "heard again after the return");
}

#[test]
fn fractional_bridge_process_and_reset_do_not_allocate() {
    let source_rate = 44_100;
    let output_rate = 3_072_000;
    let max_block = 128;
    let ratio = audivane_protocol::RateRatio::from_rates(source_rate, output_rate);
    let build = || {
        let mut config = ChainConfig::neutral();
        config.upsampler.target = RateTarget::Rate(output_rate);
        Chain::try_new(ChainSpec {
            config,
            sample_rate: source_rate,
            channels: 2,
            max_block,
            irs: None,
        })
        .unwrap()
    };
    let mut inline = build();
    let mut split = build();
    let workers = counted_pool(1);
    assert!(split.attach_workers(&workers));
    let input = [0.1; 256];
    let mut output = vec![0; 2 * ratio.max_frames_out(max_block)];
    let mut split_out = output.clone();
    // A worker can legitimately miss its deadline. Sample parity is
    // covered by the split runtime test.
    assert_no_alloc_with_workers("fractional bridge process and reset", || {
        for pos in [0, u64::MAX / 2] {
            inline.reset_to(pos);
            split.reset_to(pos);
            for n in [0, 1, 128, 89, 3, 128] {
                assert_eq!(inline.output_frames(n), split.output_frames(n));
                inline.process_f32(&input[..2 * n], &mut output);
                split.process_f32(&input[..2 * n], &mut split_out);
            }
        }
    });
}

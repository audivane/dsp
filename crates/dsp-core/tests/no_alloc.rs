//! Every real-time entry point of dsp-core (`process`, `push`, `reset`,
//! `select`) must not touch the heap. A counting global allocator, armed
//! per thread around the calls under test, enforces it.

#[path = "common/mod.rs"]
mod common;

use common::harmonics_wiring as wiring;
use common::lcg;

#[path = "../../../test-support/no_alloc.rs"]
mod no_alloc;

use audivane_dsp_core::Stage;
use audivane_dsp_core::chain::{AbChain, Chain, ChainSpec, Side};
use audivane_dsp_core::convolution::conv::Convolver;
use audivane_dsp_core::eq::biquad::Eq;
use audivane_dsp_core::harmonics::HarmonicsAnalysisConfig;
use audivane_dsp_core::level::loudness::{AWeightedMeter, LufsMeter};
use audivane_dsp_core::output::dither::Quantizer;
use audivane_dsp_core::time::pitch::PitchShifter;
use audivane_dsp_core::upsampling::resample::{Upsampler, UpsamplerDesign};
use audivane_protocol::{
    Band, ChainConfig, ChannelEq, ChebyshevLayer, ConvolutionConfig, CrossfeedConfig,
    CrossfeedMode, DitherKind, EqProfile, FilterPhase, FilterType, HARMONICS_DEFAULT_SIGNS,
    HarmonicsBias, HarmonicsLayer, HarmonicsSag, OutputConfig, PitchConfig, PitchQuality,
    RateTarget, TiltConfig, TiltPivot,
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
        codec: None,
        speaker: None,
        crossfeed: Some(CrossfeedConfig {
            enabled: true,
            mode: CrossfeedMode::Bs2bDefault,
            mono_bass: true,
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
            preserve_formants: true,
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

/// A live swap on a stereo custom stage with its line worker: the block
/// boundary takes the post on both lanes, the right channel renders
/// inline while it swaps, then hands the new revision to the job (whose
/// old player retires) and the job renders again. Nothing allocates on the
/// callback or the worker.
#[test]
fn custom_live_swap_with_the_line_worker_does_not_allocate() {
    use audivane_dsp_core::harmonics::circuit::custom::fixtures;
    use audivane_dsp_core::harmonics::circuit::custom::play::live::{bench_stage, offer};
    use audivane_protocol::LoadRef;
    let rate = 48_000.0;
    let frames = 256;
    let deck = |r2: f64| fixtures::trimmed_output_stage(r2, 1e-9).unwrap();
    let pool = counted_pool(1);
    let device = "no-alloc-live-stage";
    let mut stage = bench_stage(
        device,
        &deck(27e3),
        &LoadRef::Resistor { ohm: 10e3 },
        rate,
        &pool,
        frames,
    )
    .unwrap();
    let peak = 0.5 * 0.5;
    let w = std::f64::consts::TAU * 1000.0 / rate;
    let mut t = 0usize;
    let mut left = vec![0.0; frames];
    let mut right = vec![0.0; frames];
    let mut blocks = |stage: &mut audivane_dsp_core::harmonics::circuit::CircuitStage, n: usize| {
        for _ in 0..n {
            for (i, (l, r)) in left.iter_mut().zip(right.iter_mut()).enumerate() {
                let x = peak * (w * (t + i) as f64).sin();
                (*l, *r) = (x, -x);
            }
            stage.process(&mut [&mut left, &mut right]);
            t += frames;
        }
    };
    // Warm: the job has rendered and its buffers are in place.
    blocks(&mut stage, 8);
    for (revision, r2) in [(1, 22e3), (2, 18e3)] {
        offer(device, &deck(r2), revision == 2, revision).unwrap();
        // Warm and crossfade (15 ms), or out and in (10 ms), at the solver
        // rate, then the hand over and the retirement: 30 blocks of 5.3 ms.
        assert_no_alloc_with_workers("custom live swap with the line worker", || {
            blocks(&mut stage, 30);
        });
    }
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

#[test]
fn stages_and_meters_do_not_allocate() {
    let max_block = 512;
    let mut seed = 5;
    let mut a: Vec<f64> = (0..max_block).map(|_| lcg(&mut seed) * 0.3).collect();
    let mut b = a.clone();

    let profile = full_config(DitherKind::None).eq.unwrap();
    let mut eq = Eq::new(&profile, 48_000.0, 2).unwrap();
    let mut eq_next = Eq::new(&profile, 48_000.0, 2).unwrap();
    let plan = sizes(max_block, 140_000);
    assert_no_alloc("Eq::process", || {
        for &n in &plan {
            eq.process(&mut [&mut a[..n], &mut b[..n]]);
        }
        assert!(eq_next.inherit_state(&eq));
        eq.reset();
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
#[should_panic(expected = "heap operations on the audio path")]
fn detector_catches_an_allocation() {
    assert_no_alloc("Vec::with_capacity", || {
        std::hint::black_box(Vec::<f64>::with_capacity(64))
    });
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
fn pitch_shifter_does_not_allocate() {
    let max_block = 512;
    let mut seed = 99;
    let mut l: Vec<f64> = (0..max_block).map(|_| lcg(&mut seed) * 0.25).collect();
    let mut r: Vec<f64> = (0..max_block).map(|_| lcg(&mut seed) * 0.25).collect();
    let plan = sizes(max_block, 16_384);

    for quality in [PitchQuality::Low, PitchQuality::High, PitchQuality::Max] {
        for formants in [false, true] {
            let mut shifter =
                PitchShifter::try_new(48_000, 2, max_block, -31.77, quality, formants).unwrap();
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

#[test]
fn expert_sparse_tick_retry_restore_and_copy_do_not_allocate() {
    use audivane_dsp_core::harmonics::circuit::custom::{Lane, compile, terminal_load, text};
    use audivane_protocol::CustomCircuitExpert;
    let deck = text::parse_expert(
        include_str!("fixtures/expert-bank.txt"),
        CustomCircuitExpert::Full,
    )
    .unwrap()
    .deck;
    let load = terminal_load(&output_stage().load.unwrap()).unwrap();
    let c = compile(&deck, &load, 192_000.).unwrap();
    assert!(c.uses_sparse());
    let mut lane = Lane::new(&c);
    let mut retry = Lane::new(&c).with_caps(1, 64);
    let mut copy = Lane::new(&c);
    assert_no_alloc("Expert sparse playback", || {
        for i in 0..1024 {
            let x = 1.5 * (0.025 * i as f64).sin();
            lane.tick(x);
            retry.tick(x);
        }
        copy.copy_state_from(&lane);
        copy.tick(0.0);
        lane.restore();
        lane.reset();
        retry.restore();
        copy.reset();
    });
    assert!(retry.stats.half > 0);
}

#[test]
fn parallel_ab_circuit_does_not_allocate() {
    use audivane_dsp_core::level::ab_level::AbLevel;
    let main = counted_pool(1);
    let aux = counted_pool(2);
    for p in [&main, &aux] {
        p.set_min_wait(std::time::Duration::from_secs(60));
    }
    let spec = || {
        let mut config = ChainConfig::neutral();
        config.upsampler.target = RateTarget::Ratio(1);
        config.harmonics = Some(
            audivane_protocol::harmonics_system("tube_output_stage")
                .unwrap()
                .to_config(),
        );
        ChainSpec {
            config,
            sample_rate: 48_000,
            channels: 2,
            max_block: 256,
            irs: None,
        }
    };
    let mut pair = AbChain::new(spec(), spec(), AbLevel::fixed(-1.0)).unwrap();
    assert!(pair.attach_parallel_workers(&main, &aux));
    let mut out = [0; 512];
    assert_no_alloc_with_workers("four-core circuit A/B", || {
        pair.set_harmonics_tap(true);
        pair.process_f32(&[0.1; 512], &mut out);
        pair.select(Side::B, 128);
        pair.process_f32(&[0.2; 512], &mut out);
        pair.reset();
    });
    assert_eq!(pair.worker_late_blocks(), 0);
}

// Disable dither so a silent block after reset exposes any stale packet.
fn opus_spec(kbps: u32) -> ChainSpec {
    ChainSpec {
        config: ChainConfig {
            codec: Some(audivane_protocol::CodecConfig {
                kind: audivane_protocol::LiveCodec::Opus,
                enabled: true,
                kbps,
            }),
            output: OutputConfig {
                bits: 32,
                dither: DitherKind::None,
            },
            ..ChainConfig::neutral()
        },
        sample_rate: 48_000,
        channels: 2,
        max_block: 257,
        irs: None,
    }
}

#[test]
fn opus_packets_and_reset_do_not_allocate() {
    let mut chain = Chain::new(opus_spec(96));
    let mut out = [0; 514];
    assert_no_alloc("live Opus", || {
        for _ in 0..8 {
            chain.process_f32(&[0.125; 514], &mut out);
        }
        chain.reset();
        chain.process_f32(&[0.; 514], &mut out);
    });
    assert!(!chain.codec_fault());
    assert_eq!(out, [0; 514]);
}

#[test]
fn live_ab_opus_flips_and_reset_do_not_allocate() {
    use audivane_dsp_core::level::ab_level::AbLevel;
    let mut pair = AbChain::new(opus_spec(64), opus_spec(192), AbLevel::fixed(0.)).unwrap();
    let mut out = [0; 514];
    pair.process_f32(&[0.125; 514], &mut out);
    assert_no_alloc("live A/B Opus", || {
        for side in [Side::B, Side::A, Side::B] {
            pair.select(side, 311);
            for _ in 0..4 {
                pair.process_f32(&[0.125; 514], &mut out);
            }
        }
        pair.reset();
        pair.process_f32(&[0.; 514], &mut out);
    });
    assert_eq!(out, [0; 514]);
}

#[test]
fn all_inline_codec_roundtrips_and_resets_do_not_allocate() {
    use audivane_protocol::LiveCodec::*;
    for (kind, kbps) in [
        (Lc3, 128),
        (Sbc, 320),
        (Aptx, 384),
        (AptxHd, 576),
        (Ldac, 660),
        (Pcm16, 1536),
    ] {
        let mut spec = opus_spec(kbps);
        spec.config.codec.as_mut().unwrap().kind = kind;
        let mut chain = Chain::new(spec);
        let mut output = [0; 514];
        assert_no_alloc("live codec", || {
            for _ in 0..8 {
                chain.process_f32(&[0.125; 514], &mut output);
            }
            chain.reset();
            chain.process_f32(&[0.; 514], &mut output);
        });
        assert!(!chain.codec_fault(), "{kind:?}");
    }
}

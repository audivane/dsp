//! Fixed-block Harmonics timing through the playback chain at unity rate.
//! Run under `laptop-run` for timing comparisons; see `--help`.

#[path = "../../../test-support/callback_signal.rs"]
mod callback_signal;

use audivane_dsp_core::Stage;
use audivane_dsp_core::chain::workers::LanePool;
use audivane_dsp_core::chain::{Chain, ChainSpec};
use audivane_dsp_core::harmonics::Harmonics;
use audivane_dsp_core::level::gain::StereoGainRamp;
use audivane_protocol::{
    ChainConfig, CircuitSolverRate, EqProfile, HarmonicsConfig, HarmonicsDeviceKind,
    HarmonicsModelKind, harmonics_system,
};
use callback_signal::{music, quadrature};
use std::f64::consts::TAU;
use std::hint::black_box;
use std::process::ExitCode;
use std::time::{Duration, Instant};

const HELP: &str = "Usage: bench_harmonics_callback [options]
  --preset ID                    Repeatable catalog system ID
                                 Default: class_ab_ss_amp and tube_pre_ss_power
  --circuit                      Select Circuit on all amplifiers (default: catalog)
  --tier low|standard|high|highest|auto
                                 Default: preset tier (Auto starts at Standard)
  --rate 44100|48000|88200|96000|176400|192000
                                 Default: 48000
  --block FRAMES                 Default: 128
  --signal music|asymmetric|tone1k|overload|budget
                                 Default: music
  --over DB                      Repeatable: the Source's voltage raised so
                                 full scale drives the amp DB over its clip
                                 (the stock amps clip at full scale with the
                                 knob at the top). Default: none
  --stereo mono|inphase|quadrature
                                 Default: quadrature
  --mode inline|worker|both      Default: both (mono runs inline only)
  --seconds SECONDS              Default: 10, rounded up to full blocks
  --runs COUNT                   Default: 3
  --paced                        Wait for the next playback deadline

Asymmetric drives the left channel at +12 dBFS and the right at -12 dBFS
with a 1 kHz tone. Overload runs separate 20 Hz, 400 Hz, 4 kHz and 10 kHz tones at +12 dBFS,
plus 3.7 FS at 20 Hz mixed with 0.25 FS at 4 kHz. Budget runs full-scale
100 Hz, 1 kHz and 6 kHz tones and music, for the overload budget at each
--over (the reference benchmark: --tier standard --signal budget --over 2 --over 4.5
--over 6 --over 12 at --rate 48000 and --rate 176400). Timed blocks run back
to back by default. Solver counts are from an untimed inline replay of the final
circuit. worker_cpu_ms measures the entire lane thread including EQ and waiting
overhead on Linux, or - when unavailable. inline_runs counts busy-worker fallbacks.";

struct Options {
    presets: Vec<String>,
    circuit: bool,
    tier: Option<CircuitSolverRate>,
    rate: u32,
    block: usize,
    signal: String,
    stereo: String,
    mode: String,
    seconds: f64,
    runs: usize,
    paced: bool,
    over: Vec<f64>,
}

impl Options {
    fn parse(args: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut opts = Self {
            presets: Vec::new(),
            circuit: false,
            tier: None,
            rate: 48_000,
            block: 128,
            signal: "music".into(),
            stereo: "quadrature".into(),
            mode: "both".into(),
            seconds: 10.0,
            runs: 3,
            paced: false,
            over: Vec::new(),
        };
        let mut args = args;
        while let Some(flag) = args.next() {
            if flag == "--circuit" {
                opts.circuit = true;
                continue;
            }
            if flag == "--paced" {
                opts.paced = true;
                continue;
            }
            let value = args.next().ok_or_else(|| format!("{flag} needs a value"))?;
            let invalid = || format!("invalid value for {flag}: {value}");
            match flag.as_str() {
                "--preset" => opts.presets.push(value),
                "--tier" => {
                    opts.tier = Some(match value.as_str() {
                        "low" => CircuitSolverRate::Low,
                        "standard" => CircuitSolverRate::Standard,
                        "high" => CircuitSolverRate::High,
                        "highest" => CircuitSolverRate::Highest,
                        "auto" => CircuitSolverRate::Auto,
                        _ => return Err(invalid()),
                    });
                }
                "--rate"
                    if matches!(
                        value.as_str(),
                        "44100" | "48000" | "88200" | "96000" | "176400" | "192000"
                    ) =>
                {
                    opts.rate = value.parse().unwrap();
                }
                "--block" => opts.block = value.parse().map_err(|_| invalid())?,
                "--signal"
                    if matches!(
                        value.as_str(),
                        "music" | "asymmetric" | "tone1k" | "overload" | "budget"
                    ) =>
                {
                    opts.signal = value;
                }
                "--stereo" if matches!(value.as_str(), "mono" | "inphase" | "quadrature") => {
                    opts.stereo = value;
                }
                "--mode" if matches!(value.as_str(), "inline" | "worker" | "both") => {
                    opts.mode = value;
                }
                "--seconds" => opts.seconds = value.parse().map_err(|_| invalid())?,
                "--runs" => opts.runs = value.parse().map_err(|_| invalid())?,
                "--over" => opts.over.push(value.parse().map_err(|_| invalid())?),
                _ => return Err(format!("unknown option or {}", invalid())),
            }
        }
        if opts.block == 0 || opts.runs == 0 || !opts.seconds.is_finite() || opts.seconds <= 0.0 {
            return Err("block, runs and seconds must be positive".into());
        }
        if opts.stereo == "mono" && opts.signal == "asymmetric" {
            return Err("asymmetric signal requires stereo playback".into());
        }
        if opts.stereo == "mono" && opts.mode == "worker" {
            return Err("worker mode requires stereo playback".into());
        }
        if opts.presets.is_empty() {
            opts.presets = vec!["class_ab_ss_amp".into(), "tube_pre_ss_power".into()];
        }
        Ok(opts)
    }
}

#[derive(Clone, Copy)]
enum Signal {
    Music,
    Tone(u32, f64),
    MixedBass,
    Asymmetric,
}

fn source(opts: &Options, frames: usize, channels: usize, signal: Signal) -> Vec<f32> {
    let rate = f64::from(opts.rate);
    let use_quadrature = opts.stereo == "quadrature";
    let mut interleaved = Vec::with_capacity(frames * channels);
    let tone = match signal {
        Signal::Tone(hz, db) => Some((hz, 10f64.powf(db / 20.0), false)),
        Signal::Asymmetric => Some((1_000, 10f64.powf(12.0 / 20.0), false)),
        Signal::MixedBass => Some((20, 3.7, true)),
        Signal::Music => None,
    };
    if let Some((hz, amplitude, mixed)) = tone {
        let phase = |i: usize, hz| {
            TAU * f64::from((i as u64 * u64::from(hz) % u64::from(opts.rate)) as u32) / rate
        };
        for i in 0..frames {
            let (sin, cos) = phase(i, hz).sin_cos();
            let (left, quadrature) = if mixed {
                let treble = 0.25 * phase(i, 4_000).cos();
                (amplitude * cos + treble, -amplitude * sin + treble)
            } else {
                (amplitude * sin, amplitude * cos)
            };
            interleaved.push(left as f32);
            if channels == 2 {
                let right = if use_quadrature { quadrature } else { left };
                let gain = if matches!(signal, Signal::Asymmetric) {
                    1.0 / (amplitude * amplitude)
                } else {
                    1.0
                };
                interleaved.push((right * gain) as f32);
            }
        }
    } else {
        let left = music(rate, frames);
        let right = if use_quadrature {
            quadrature(&left)
        } else {
            Vec::new()
        };
        for (i, &sample) in left.iter().enumerate() {
            interleaved.push(sample as f32);
            if channels == 2 {
                interleaved.push(right.get(i).copied().unwrap_or(sample) as f32);
            }
        }
    }
    interleaved
}

/// The untimed replay's solver counts: failed and skipped samples, and the
/// device evaluations per solver sample of each callback (per lane: the
/// median, p99 and largest callback).
struct Replay {
    failed: u64,
    skipped: u64,
    evals: [f64; 3],
}

fn replay_solver(spec: &ChainSpec, input: &[f32]) -> Result<Replay, String> {
    let config = spec.config.harmonics.as_ref().unwrap();
    let mut stage = Harmonics::try_new(config, f64::from(spec.sample_rate), spec.channels)
        .map_err(|e| e.to_string())?;
    stage.set_master_volume_db(0.0);
    let mut planar = vec![vec![0.0; spec.max_block]; spec.channels];
    let mut per_callback = Vec::with_capacity(input.len() / (spec.max_block * spec.channels));
    let iters = |stage: &Harmonics| stage.last_circuit().map_or(0, |c| c.solve_stats().iters);
    let solver_samples = stage.last_circuit().map_or(1.0, |c| {
        c.circuit_rate() / f64::from(spec.sample_rate) * spec.max_block as f64
    }) * spec.channels as f64;
    for input in input.chunks_exact(spec.max_block * spec.channels) {
        let before = iters(&stage);
        for (frame, samples) in input.chunks_exact(spec.channels).enumerate() {
            for (channel, &sample) in planar.iter_mut().zip(samples) {
                channel[frame] = f64::from(sample);
            }
        }
        let mut block = [&mut [][..], &mut [][..]];
        for (lane, channel) in block.iter_mut().zip(&mut planar) {
            *lane = channel;
        }
        stage.process(&mut block[..spec.channels]);
        per_callback.push((iters(&stage) - before) as f64 / solver_samples);
    }
    per_callback.sort_unstable_by(f64::total_cmp);
    let n = per_callback.len().max(1);
    let at = |q: usize| per_callback.get((q * n).div_ceil(100).max(1) - 1).copied();
    let (failed, skipped) = stage.last_circuit().map_or((0, 0), |circuit| {
        let stats = circuit.solve_stats();
        (stats.failed, stats.skipped)
    });
    Ok(Replay {
        failed,
        skipped,
        evals: [
            at(50).unwrap_or(0.0),
            at(99).unwrap_or(0.0),
            per_callback.last().copied().unwrap_or(0.0),
        ],
    })
}

// Resolve thread-self on the worker. Sample outside the timed loop so
// even short callbacks pay no instrumentation cost.
fn worker_cpu_ns(path: &std::path::Path) -> Option<u64> {
    std::fs::read_to_string(path)
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

struct Timing {
    worker_cpu_ms: Option<f64>,
    inline_runs: u64,
    median: f64,
    p99: f64,
    worst: f64,
    over_period: usize,
    late: u64,
    pending_handbacks: u64,
}

fn measure(spec: &ChainSpec, input: &[f32], worker: bool, paced: bool) -> Result<Timing, String> {
    let mut chain = Chain::try_new(spec.clone()).map_err(|e| e.to_string())?;
    chain.set_harmonics_master_volume(0.0);
    let mut pool = None;
    let mut clock = None;
    if worker {
        let (tx, rx) = std::sync::mpsc::channel();
        let workers = LanePool::spawn(1, move |_| {
            if let Ok(dir) = std::fs::canonicalize("/proc/thread-self") {
                let _ = tx.send(dir.join("schedstat"));
            }
        })
        .map_err(|e| e.to_string())?;
        if !workers.wait_started(Duration::from_secs(1)) || !chain.attach_workers(&workers) {
            return Err("could not attach the playback worker".into());
        }
        clock = rx
            .try_recv()
            .ok()
            .and_then(|path| Some((worker_cpu_ns(&path)?, path)));
        pool = Some(workers);
    }
    let samples = spec.max_block * spec.channels;
    let mut output = vec![0; samples];
    let mut gain = StereoGainRamp::unity(spec.sample_rate);
    let mut times = Vec::with_capacity(input.len() / samples);
    let block_seconds = spec.max_block as f64 / f64::from(spec.sample_rate);
    let scale = 100.0 / block_seconds;
    let period = Duration::from_secs_f64(block_seconds);
    let mut deadline = Instant::now();
    for block in input.chunks_exact(samples) {
        if paced {
            let wait = deadline.saturating_duration_since(Instant::now());
            if !wait.is_zero() {
                std::thread::sleep(wait);
            }
            deadline += period;
        }
        let start = Instant::now();
        chain.process_f32_with_gain_tapped(
            black_box(block),
            black_box(&mut output),
            &mut gain,
            None,
        );
        times.push(start.elapsed().as_secs_f64() * scale);
    }
    let worker_cpu_ms = clock
        .and_then(|(start, path)| Some(worker_cpu_ns(&path)?.checked_sub(start)? as f64 / 1e6));
    times.sort_unstable_by(f64::total_cmp);
    let n = times.len();
    Ok(Timing {
        worker_cpu_ms,
        inline_runs: pool.as_ref().map_or(0, |pool| {
            pool.stats()
                .inline_runs
                .load(std::sync::atomic::Ordering::Relaxed)
        }),
        median: (times[(n - 1) / 2] + times[n / 2]) * 0.5,
        p99: times[(99 * n).div_ceil(100) - 1],
        worst: times[n - 1],
        over_period: times.iter().filter(|&&time| time > 100.0).count(),
        late: chain.worker_late_blocks(),
        pending_handbacks: pool.map_or(0, |pool| {
            pool.stats()
                .pending_handbacks
                .load(std::sync::atomic::Ordering::Relaxed)
        }),
    })
}

fn catalog_config(
    id: &str,
    circuit: bool,
    tier: Option<CircuitSolverRate>,
    over: Option<f64>,
) -> Result<HarmonicsConfig, String> {
    let mut config = harmonics_system(id)
        .ok_or_else(|| format!("unknown Harmonics system preset: {id}"))?
        .to_config();
    if circuit {
        for device in &mut config.devices {
            if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind {
                if amp.circuit.is_none() {
                    return Err(format!("{id} has no Circuit for {}", device.id));
                }
                amp.active_model = HarmonicsModelKind::Circuit;
            }
        }
    }
    if let Some(db) = over {
        let source = config
            .devices
            .iter_mut()
            .find(|device| device.id == "source")
            .ok_or_else(|| format!("{id} has no Source to raise"))?;
        for output in &mut source.outputs {
            output.nominal_peak_v *= 10f64.powf(db / 20.0);
        }
    }
    if let Some(tier) = tier {
        for circuit in config.active_circuits_mut() {
            circuit.solver_rate = tier;
        }
    }
    Ok(config)
}

fn run(opts: Options) -> Result<(), String> {
    let overs: Vec<Option<f64>> = if opts.over.is_empty() {
        vec![None]
    } else {
        opts.over.iter().copied().map(Some).collect()
    };
    let configs = opts
        .presets
        .iter()
        .flat_map(|id| overs.iter().map(move |&over| (id, over)))
        .map(|(id, over)| Ok((id, over, catalog_config(id, opts.circuit, opts.tier, over)?)))
        .collect::<Result<Vec<_>, String>>()?;
    let channels = if opts.stereo == "mono" { 1 } else { 2 };
    let blocks = (opts.seconds * f64::from(opts.rate) / opts.block as f64).ceil() as usize;
    let frames = blocks
        .max(1)
        .checked_mul(opts.block)
        .filter(|&frames| frames <= isize::MAX as usize / 128)
        .ok_or("requested signal is too long")?;
    let signals: &[(&str, Signal)] = match opts.signal.as_str() {
        "asymmetric" => &[("asymmetric", Signal::Asymmetric)],
        "tone1k" => &[("tone1k", Signal::Tone(1_000, -6.0))],
        "overload" => &[
            ("overload20", Signal::Tone(20, 12.0)),
            ("overload400", Signal::Tone(400, 12.0)),
            ("overload4k", Signal::Tone(4_000, 12.0)),
            ("overload10k", Signal::Tone(10_000, 12.0)),
            ("overloadMixed", Signal::MixedBass),
        ],
        "budget" => &[
            ("tone100", Signal::Tone(100, -0.001)),
            ("tone1k", Signal::Tone(1_000, -0.001)),
            ("tone6k", Signal::Tone(6_000, -0.001)),
            ("music", Signal::Music),
        ],
        _ => &[("music", Signal::Music)],
    };
    let modes: &[(&str, bool)] = match (opts.mode.as_str(), channels) {
        ("worker", _) => &[("worker", true)],
        ("both", 2) => &[("inline", false), ("worker", true)],
        _ => &[("inline", false)],
    };

    println!(
        "preset\tover_db\ttier\trate\tblock\tsignal\tstereo\tmode\trun\tcallbacks\tmedian_pct\tp99_pct\tworst_pct\tover_100\treplay_failed\treplay_skipped\treplay_evals_median\treplay_evals_p99\treplay_evals_max\tlate_worker_blocks\tpending_handbacks\tcadence\tworker_cpu_ms\tinline_runs"
    );
    let cadence = if opts.paced { "paced" } else { "back_to_back" };
    for &(label, signal) in signals {
        let input = source(&opts, frames, channels, signal);
        for (id, over, config) in &configs {
            let over = over.map_or("-".into(), |db| format!("{db}"));
            let tier =
                config
                    .active_circuit()
                    .map_or("none", |circuit| match circuit.solver_rate {
                        CircuitSolverRate::Low => "low",
                        CircuitSolverRate::Standard => "standard",
                        CircuitSolverRate::High => "high",
                        CircuitSolverRate::Highest => "highest",
                        CircuitSolverRate::Auto => "auto",
                        CircuitSolverRate::Output => "output",
                        CircuitSolverRate::Reduced => "reduced",
                    });
            let spec = ChainSpec {
                config: ChainConfig {
                    harmonics: Some(config.clone()),
                    // Unity EQ supplies a per-channel tail so playback can attach
                    // its worker when Harmonics owns shared stereo state.
                    eq: Some(EqProfile::default()),
                    ..ChainConfig::neutral()
                },
                sample_rate: opts.rate,
                channels,
                max_block: opts.block,
                irs: None,
            };
            let replay = replay_solver(&spec, &input)?;
            let (failed, skipped) = (replay.failed, replay.skipped);
            let [evals_median, evals_p99, evals_max] = replay.evals;
            for run in 1..=opts.runs {
                for &(mode, worker) in modes {
                    let timing = measure(&spec, &input, worker, opts.paced)?;
                    println!(
                        "{id}\t{over}\t{tier}\t{}\t{}\t{label}\t{}\t{mode}\t{run}\t{}\t{:.2}\t{:.2}\t{:.2}\t{}\t{failed}\t{skipped}\t{evals_median:.2}\t{evals_p99:.2}\t{evals_max:.2}\t{}\t{}\t{cadence}\t{}\t{}",
                        opts.rate,
                        opts.block,
                        opts.stereo,
                        frames / opts.block,
                        timing.median,
                        timing.p99,
                        timing.worst,
                        timing.over_period,
                        timing.late,
                        timing.pending_handbacks,
                        timing
                            .worker_cpu_ms
                            .map_or_else(|| "-".into(), |ms| format!("{ms:.3}")),
                        timing.inline_runs,
                    );
                }
            }
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{HELP}");
        return ExitCode::SUCCESS;
    }
    match Options::parse(args.into_iter()).and_then(run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}\n\n{HELP}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pentodes_keep_catalog_default_and_apply_tier_after_circuit_selection() {
        for id in ["pp_amp", "pp_amp_tube_rectifier"] {
            let defaults = Options::parse(["--preset", id].map(String::from).into_iter()).unwrap();
            let catalog = catalog_config(id, defaults.circuit, None, None).unwrap();
            assert_eq!(catalog, harmonics_system(id).unwrap().to_config());
            assert!(catalog.active_circuit().is_none());

            let explicit = Options::parse(
                ["--preset", id, "--circuit", "--tier", "high"]
                    .map(String::from)
                    .into_iter(),
            )
            .unwrap();
            let config = catalog_config(id, explicit.circuit, explicit.tier, None).unwrap();
            let circuit = config.active_circuit().unwrap();
            assert_eq!(circuit.solver_rate, CircuitSolverRate::High);
            let expected = catalog
                .devices
                .iter()
                .find_map(|device| match &device.kind {
                    HarmonicsDeviceKind::Amplifier(amp) => amp.circuit.as_deref(),
                    _ => None,
                })
                .unwrap();
            assert_eq!(circuit.model, expected.model);
        }
    }

    #[test]
    fn missing_circuit_is_an_error() {
        assert!(catalog_config("class_d_amp", true, None, None).is_err());
    }

    #[test]
    fn asymmetric_tone_overdrives_only_the_left_lane() {
        let opts =
            Options::parse(["--signal", "asymmetric"].map(String::from).into_iter()).unwrap();
        let input = source(&opts, 48, 2, Signal::Asymmetric);
        assert_eq!(input[0], 0.0);
        assert!((input[1] - 10_f32.powf(-0.6)).abs() < 1e-6);
        assert!((input[24] - 10_f32.powf(0.6)).abs() < 1e-6);
        assert!(input[25].abs() < 1e-6);
        assert!(
            Options::parse(
                ["--signal", "asymmetric", "--stereo", "mono"]
                    .map(String::from)
                    .into_iter()
            )
            .is_err()
        );
    }
}

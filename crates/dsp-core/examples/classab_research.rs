//! Class AB research tool: offline renders and paced callback timing of the
//! stock Class AB amplifier, for reproducing the measurements described in
//! docs/classab-research.md. Built only with the `classab-research` feature
//! (timing, admission arms, exchange length) or `classab-research-solver`
//! (adds the solver ablations and the trace, for offline renders):
//!
//! ```sh
//! cargo build --release -p audivane-dsp-core --features classab-research-solver \
//!     --example classab_research
//! ```
//!
//! Run with `--help` for the commands and flags.

#[allow(
    dead_code,
    reason = "shared signal helpers; this example uses only music"
)]
#[path = "../../../test-support/callback_signal.rs"]
mod callback_signal;

use audivane_dsp_core::harmonics::circuit::research::{
    self, Admission, Budget, Cap, Charge, LaneCounts, Settings, Solver, WorkerOutcome,
};
use audivane_dsp_core::math::vector_fit::{OMEGA_REF, vector_fit};
use audivane_dsp_core::{
    Complex64, Stage,
    harmonics::{Harmonics, output_stage::Load},
};
use audivane_protocol::{
    CircuitSolverRate, HarmonicsConfig, HarmonicsDeviceKind, ImpedanceCurve, ImpedancePoint,
    LoadRef, harmonics_system,
};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{env, fs, process, thread};

/// Source peak for digital full scale: input files hold physical volts.
const SOURCE_V: f64 = 8.0;
/// The worker stall of `--thread stall`: every 7th callback, 6 ms.
const STALL_EVERY: usize = 7;
const STALL: Duration = Duration::from_millis(6);

const HELP: &str = "\
classab_research: Class AB measurements of the stock amplifier (research only)

USAGE:
    classab_research <COMMAND> [FLAGS] [INPUT OUTPUT]...
    classab_research <COMMAND> --help

COMMANDS:
    render   Offline renders of input files with one arm's settings
    time     Callback timing of input files (paced by default)
    load     Print the load's admittance fit at the solver rate (JSON)
    music    Write the deterministic program-like test signal
    help     Print this help

Input files are little-endian f64 in physical source volts (8 V is digital
full scale): one sample per frame for one channel, interleaved left and right
for two. See docs/classab-research.md for the paper's arms and tables.

Build with the classab-research feature for timing, or with
classab-research-solver for the SOLVER flags, --budget unweighted, --trace
and --recovery-only (their hooks slow the solver, so do not time that build).
";

const COMMON: &str = "\
CIRCUIT:
    --system <ID>            Stock system [default: class_ab_ss_amp]
    --load <LOAD>            stock (loudspeaker curve), r4 (4 ohm), r8 (8 ohm),
                             series-rl (8 ohm + 100 uH) [default: stock]
    --rate <HZ>              Audio (input and output) rate
    --solver-rate <RATE>     standard, high, highest, auto or output
                             [default: standard]
    --highest-factor <F>     Multiply the Highest solver rate (2, 4, 8: the
                             fine grids at 1.536, 3.072, 6.144 MHz)
    --any-solver-rate        Allow a rate below the circuit's floor (diagnostic)
    --build-threads <N>      Threads for build-time simulations
    --miller-scale <F>       Scale the damped Miller companion capacitance

ARMS (presets; explicit flags override them):
    --arm base               The base cap (span 6, sustained 3.75, bucket 2,560)
    --arm extended           The larger cap, playback's default (1.5 x base)
    --arm gate-lift          No span gate and no sustained bucket
    --arm budget-lift        No cross-sample budget (credit, cap, overload)
    --arm electrical         Fine electrical output: budget lift, accepted
                             voltages, 192-evaluation ceiling, Highest x 4
                             (classab-research-solver builds)

ADMISSION:
    --cap <CAP>              base, extended or base*<F> [default: extended]
    --budget <MODE>          production, gate-lift, budget-lift, span-off,
                             bucket-off, unweighted, tighter [default: production]
    --credit-off             Lift the credit gate
    --overload-off           Lift the overload allowance

SOLVER (classab-research-solver builds; applied after the build unless
--activate-before-build):
    --output-path <PATH>     rendered (playback) or accepted (commit accepted
                             node voltages, hold the last on a failure)
    --ceiling <N>            Per-sample evaluation ceiling
    --solver <MODE>          production, plain, limited, predictor, release,
                             substeps, no-borrow, no-release, no-substeps
    --charge <MODE>          full, no-depletion, no-diffusion, static
    --companions <MODE>      damped (production) or ordinary
    --rails <MODE>           local (production) or sync (mono only)
    --activate-before-build  Apply the solver settings during the build too
                             (the early renderer's initialization order)

PLAYBACK:
    --channels <N>           1 or 2
    --frames <N>             Callback size in frames [default: 128]
    --thread <MODE>          inline, worker (right Class AB lane on a worker
                             thread) or stall (worker stalled 6 ms on every
                             7th callback); stereo only
    --classab-exchange <N>   Stereo supply exchange length in solver samples:
                             1, 2, 4, 8 or 16 [default: 16, as playback]
";

const RENDER_HELP: &str = "\
classab_research render: offline renders

USAGE:
    classab_research render [FLAGS] <INPUT> <OUTPUT> [<INPUT> <OUTPUT>]...

Each OUTPUT gets the emitted speaker volts (f64, same layout as the input,
aligned by the reported latency) and OUTPUT.json with counters. With
--trace, OUTPUT.trace holds 16 f64 columns per solver sample (mono only).

Defaults: --rate 192000 --channels 1 --thread inline.

RENDER:
    --trace                  Write the per-sample solver trace
    --recovery-only          Count recovery-active samples instead of
                             writing the trace (JSON recovery_ticks)
";

const TIME_HELP: &str = "\
classab_research time: callback timing

USAGE:
    classab_research time [FLAGS] <INPUT> <OUTPUT> [<INPUT> <OUTPUT>]...

Each OUTPUT.json gets p50, p99 and maximum times per steady callback for the
whole callback, the circuit stage and the Class AB lanes (zero where no
stereo Class AB chassis runs at the floor rate), in ns and periods, with
service overruns, schedule misses, worker timeouts and inline callbacks, and
per-lane counters. Callbacks before the warm-up and a short last callback
are excluded from the statistics. Run under an exclusive CPU reservation (rigpace exclusive --).

Defaults: --rate 48000 --channels 2 --thread worker --pacing paced.

TIME:
    --pacing <MODE>          paced (one callback per period) or unpaced
    --warmup-s <S>           Leading seconds left out of the statistics
                             [default: 0.125]
    --per-callback           Also write OUTPUT.callbacks.csv
";

const LOAD_HELP: &str = "\
classab_research load: print the load's admittance fit (JSON) at the solver
rate, as the SPICE decks realise it. Takes the CIRCUIT flags; mono.
";

const MUSIC_HELP: &str = "\
classab_research music: write the deterministic program-like signal

USAGE:
    classab_research music [--rate <HZ>] <OUTPUT> <FRAMES>

Mono f64 at digital scale (RMS-scaled), [default rate: 192000].
";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Command {
    Render,
    Time,
    Load,
    Music,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Threading {
    Inline,
    Worker,
    Stall,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Arm {
    Base,
    Extended,
    GateLift,
    BudgetLift,
    Electrical,
}

#[derive(Default)]
struct Flags {
    system: Option<String>,
    load: Option<String>,
    rate: Option<f64>,
    solver_rate: Option<CircuitSolverRate>,
    highest_factor: Option<f64>,
    any_solver_rate: bool,
    build_threads: Option<usize>,
    miller_scale: Option<f64>,
    arm: Option<Arm>,
    cap: Option<Cap>,
    budget: Option<Budget>,
    credit_off: bool,
    overload_off: bool,
    accepted: Option<bool>,
    ceiling: Option<usize>,
    solver: Option<Solver>,
    charge: Option<Charge>,
    damped_companions: Option<bool>,
    sync_rails: Option<bool>,
    activate_before_build: bool,
    channels: Option<usize>,
    frames: Option<usize>,
    threading: Option<Threading>,
    exchange: Option<usize>,
    trace: bool,
    recovery_only: bool,
    paced: Option<bool>,
    warmup_s: Option<f64>,
    per_callback: bool,
    positional: Vec<String>,
}

/// Everything one run uses, after presets and defaults.
struct Run {
    command: Command,
    system: String,
    load: String,
    rate: f64,
    solver_rate: CircuitSolverRate,
    settings: Settings,
    admission: Admission,
    activate_before_build: bool,
    channels: usize,
    frames: usize,
    threading: Threading,
    exchange: usize,
    recovery_only: bool,
    paced: bool,
    warmup_s: f64,
    per_callback: bool,
    pairs: Vec<(String, String)>,
}

fn parse<T: std::str::FromStr>(flag: &str, value: &str) -> Result<T, String> {
    value
        .parse()
        .map_err(|_| format!("{flag}: invalid value {value:?}"))
}

fn positive(flag: &str, value: &str) -> Result<f64, String> {
    let x: f64 = parse(flag, value)?;
    if x.is_finite() && x > 0.0 {
        Ok(x)
    } else {
        Err(format!("{flag}: must be positive, got {value}"))
    }
}

fn choice<T: Copy>(flag: &str, value: &str, options: &[(&str, T)]) -> Result<T, String> {
    options
        .iter()
        .find(|(name, _)| *name == value)
        .map(|(_, v)| *v)
        .ok_or_else(|| {
            let names: Vec<_> = options.iter().map(|(name, _)| *name).collect();
            format!("{flag}: {value:?} is not one of {}", names.join(", "))
        })
}

fn parse_cap(value: &str) -> Result<Cap, String> {
    match value {
        "base" => Ok(Cap::Base),
        "extended" => Ok(Cap::Extended),
        _ => match value.strip_prefix("base*") {
            Some(factor) => Ok(Cap::BaseTimes(positive("--cap", factor)?)),
            None => Err(format!(
                "--cap: {value:?} is not base, extended or base*<F>"
            )),
        },
    }
}

fn parse_flags(command: Command, args: &[String]) -> Result<Flags, String> {
    let mut f = Flags::default();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        i += 1;
        if !arg.starts_with("--") {
            f.positional.push(arg.clone());
            continue;
        }
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (arg.as_str(), None),
        };
        let switch = |inline: &Option<String>| match inline {
            Some(_) => Err(format!("{name} takes no value")),
            None => Ok(true),
        };
        match name {
            "--any-solver-rate" => f.any_solver_rate = switch(&inline)?,
            "--credit-off" => f.credit_off = switch(&inline)?,
            "--overload-off" => f.overload_off = switch(&inline)?,
            "--activate-before-build" => f.activate_before_build = switch(&inline)?,
            "--trace" => f.trace = switch(&inline)?,
            "--recovery-only" => f.recovery_only = switch(&inline)?,
            "--per-callback" => f.per_callback = switch(&inline)?,
            _ => {
                let value = match inline {
                    Some(value) => value,
                    None => {
                        let value = args.get(i).ok_or(format!("{name} needs a value"))?;
                        i += 1;
                        value.clone()
                    }
                };
                let v = value.as_str();
                match name {
                    "--system" => f.system = Some(value.clone()),
                    "--load" => {
                        choice(
                            name,
                            v,
                            &[("stock", ()), ("r4", ()), ("r8", ()), ("series-rl", ())],
                        )?;
                        f.load = Some(value.clone());
                    }
                    "--rate" => f.rate = Some(positive(name, v)?),
                    "--solver-rate" => {
                        f.solver_rate = Some(choice(
                            name,
                            v,
                            &[
                                ("standard", CircuitSolverRate::Standard),
                                ("high", CircuitSolverRate::High),
                                ("highest", CircuitSolverRate::Highest),
                                ("auto", CircuitSolverRate::Auto),
                                ("output", CircuitSolverRate::Output),
                            ],
                        )?)
                    }
                    "--highest-factor" => f.highest_factor = Some(positive(name, v)?),
                    "--build-threads" => f.build_threads = Some(parse(name, v)?),
                    "--miller-scale" => f.miller_scale = Some(positive(name, v)?),
                    "--arm" => {
                        f.arm = Some(choice(
                            name,
                            v,
                            &[
                                ("base", Arm::Base),
                                ("extended", Arm::Extended),
                                ("gate-lift", Arm::GateLift),
                                ("budget-lift", Arm::BudgetLift),
                                ("electrical", Arm::Electrical),
                            ],
                        )?)
                    }
                    "--cap" => f.cap = Some(parse_cap(v)?),
                    "--budget" => {
                        f.budget = Some(choice(
                            name,
                            v,
                            &[
                                ("production", Budget::Production),
                                ("gate-lift", Budget::GateLift),
                                ("budget-lift", Budget::BudgetLift),
                                ("span-off", Budget::SpanOff),
                                ("bucket-off", Budget::BucketOff),
                                ("unweighted", Budget::Unweighted),
                                ("tighter", Budget::Tighter),
                            ],
                        )?)
                    }
                    "--output-path" => {
                        f.accepted =
                            Some(choice(name, v, &[("rendered", false), ("accepted", true)])?)
                    }
                    "--ceiling" => {
                        let n: usize = parse(name, v)?;
                        if n == 0 {
                            return Err("--ceiling: must be at least 1".into());
                        }
                        f.ceiling = Some(n);
                    }
                    "--solver" => {
                        f.solver = Some(choice(
                            name,
                            v,
                            &[
                                ("production", Solver::Production),
                                ("plain", Solver::Plain),
                                ("limited", Solver::Limited),
                                ("predictor", Solver::Predictor),
                                ("release", Solver::Release),
                                ("substeps", Solver::Substeps),
                                ("no-borrow", Solver::NoBorrow),
                                ("no-release", Solver::NoRelease),
                                ("no-substeps", Solver::NoSubsteps),
                            ],
                        )?)
                    }
                    "--charge" => {
                        f.charge = Some(choice(
                            name,
                            v,
                            &[
                                ("full", Charge::Full),
                                ("no-depletion", Charge::NoDepletion),
                                ("no-diffusion", Charge::NoDiffusion),
                                ("static", Charge::Static),
                            ],
                        )?)
                    }
                    "--companions" => {
                        f.damped_companions =
                            Some(choice(name, v, &[("damped", true), ("ordinary", false)])?)
                    }
                    "--rails" => {
                        f.sync_rails = Some(choice(name, v, &[("local", false), ("sync", true)])?)
                    }
                    "--channels" => f.channels = Some(choice(name, v, &[("1", 1), ("2", 2)])?),
                    "--frames" => {
                        let n: usize = parse(name, v)?;
                        if n == 0 {
                            return Err("--frames: must be at least 1".into());
                        }
                        f.frames = Some(n);
                    }
                    "--thread" => {
                        f.threading = Some(choice(
                            name,
                            v,
                            &[
                                ("inline", Threading::Inline),
                                ("worker", Threading::Worker),
                                ("stall", Threading::Stall),
                            ],
                        )?)
                    }
                    "--classab-exchange" => {
                        f.exchange = Some(choice(
                            name,
                            v,
                            &[("1", 1), ("2", 2), ("4", 4), ("8", 8), ("16", 16)],
                        )?)
                    }
                    "--pacing" => {
                        f.paced = Some(choice(name, v, &[("paced", true), ("unpaced", false)])?)
                    }
                    "--warmup-s" => {
                        let s: f64 = parse(name, v)?;
                        if !(s.is_finite() && s >= 0.0) {
                            return Err("--warmup-s: must be zero or positive".into());
                        }
                        f.warmup_s = Some(s);
                    }
                    _ => return Err(format!("unknown flag {name} (see --help)")),
                }
            }
        }
    }
    let only = |ok: bool, flag: &str, commands: &str| {
        if ok {
            Ok(())
        } else {
            Err(format!("{flag} applies to {commands} only"))
        }
    };
    let timed = command == Command::Time;
    only(!f.trace || command == Command::Render, "--trace", "render")?;
    only(
        !f.recovery_only || command == Command::Render,
        "--recovery-only",
        "render",
    )?;
    only(f.paced.is_none() || timed, "--pacing", "time")?;
    only(f.warmup_s.is_none() || timed, "--warmup-s", "time")?;
    only(!f.per_callback || timed, "--per-callback", "time")?;
    Ok(f)
}

fn resolve(command: Command, f: Flags) -> Result<Run, String> {
    let render = command != Command::Time;
    // Arm presets, then explicit flags.
    let (mut cap, mut budget, mut accepted, mut ceiling) =
        (Cap::Extended, Budget::Production, false, None);
    let (mut solver_rate, mut highest_factor) = (CircuitSolverRate::Standard, 1.0);
    match f.arm {
        Some(Arm::Base) => cap = Cap::Base,
        Some(Arm::Extended) | None => {}
        Some(Arm::GateLift) => budget = Budget::GateLift,
        Some(Arm::BudgetLift) => budget = Budget::BudgetLift,
        Some(Arm::Electrical) => {
            budget = Budget::BudgetLift;
            accepted = true;
            ceiling = Some(192);
            solver_rate = CircuitSolverRate::Highest;
            highest_factor = 4.0;
        }
    }
    let cap = f.cap.unwrap_or(cap);
    let budget = f.budget.unwrap_or(budget);
    if budget == Budget::Unweighted && !research::SOLVER_HOOKS {
        return Err("--budget unweighted needs the classab-research-solver feature".into());
    }
    let accepted = f.accepted.unwrap_or(accepted);
    let ceiling = f.ceiling.or(ceiling);
    let solver_rate = f.solver_rate.unwrap_or(solver_rate);
    let highest_factor = f.highest_factor.unwrap_or(highest_factor);
    if highest_factor != 1.0 && solver_rate != CircuitSolverRate::Highest {
        return Err("--highest-factor needs --solver-rate highest".into());
    }
    let channels = f.channels.unwrap_or(if render { 1 } else { 2 });
    let threading = f.threading.unwrap_or(if render {
        Threading::Inline
    } else {
        Threading::Worker
    });
    if channels == 1 && threading != Threading::Inline {
        return Err("--thread worker and stall need --channels 2".into());
    }
    let sync_rails = f.sync_rails.unwrap_or(false);
    let trace = f.trace || f.recovery_only;
    if channels == 2 && (trace || sync_rails) {
        return Err("--trace, --recovery-only and --rails sync are mono only".into());
    }
    let settings = Settings {
        highest_factor,
        any_solver_rate: f.any_solver_rate,
        build_threads: f.build_threads,
        miller_scale: f.miller_scale.unwrap_or(1.0),
        ceiling,
        accepted,
        trace,
        sync_rails,
        charge: f.charge.unwrap_or_default(),
        damped_companions: f.damped_companions.unwrap_or(true),
        solver: f.solver.unwrap_or_default(),
    };
    let positional = f.positional;
    let pairs = match command {
        Command::Render | Command::Time => {
            let (pairs, rest) = positional.as_chunks::<2>();
            if !rest.is_empty() || pairs.is_empty() {
                return Err("expected one or more INPUT OUTPUT pairs".into());
            }
            pairs.iter().map(|[a, b]| (a.clone(), b.clone())).collect()
        }
        Command::Load => {
            if !positional.is_empty() {
                return Err("load takes no files".into());
            }
            Vec::new()
        }
        Command::Music => match positional.as_slice() {
            [out, frames] => vec![(out.clone(), frames.clone())],
            _ => return Err("expected OUTPUT FRAMES".into()),
        },
    };
    Ok(Run {
        command,
        system: f.system.unwrap_or_else(|| "class_ab_ss_amp".into()),
        load: f.load.unwrap_or_else(|| "stock".into()),
        rate: f.rate.unwrap_or(if render { 192_000.0 } else { 48_000.0 }),
        solver_rate,
        settings,
        admission: Admission {
            cap,
            budget,
            credit_off: f.credit_off,
            overload_off: f.overload_off,
        },
        activate_before_build: f.activate_before_build,
        channels: if command == Command::Load {
            1
        } else {
            channels
        },
        frames: f.frames.unwrap_or(128),
        threading,
        exchange: f.exchange.unwrap_or(16),
        recovery_only: f.recovery_only,
        paced: f.paced.unwrap_or(true),
        warmup_s: f.warmup_s.unwrap_or(0.125),
        per_callback: f.per_callback,
        pairs,
    })
}

/// The stock system with the paper's fixture: an ideal 8 V source, 0 dB
/// amplifier input gain, the circuit itself (no fitted approximation), the
/// selected load and solver rate. Returns the config and the load's peak
/// volts for digital full scale.
fn fixture(run: &Run) -> Result<(HarmonicsConfig, f64), String> {
    let system =
        harmonics_system(&run.system).ok_or(format!("unknown stock system {}", run.system))?;
    let mut config = system.to_config();
    let mut volts = None;
    for device in &mut config.devices {
        device.channels.count = run.channels as u32;
        match &mut device.kind {
            HarmonicsDeviceKind::Source => {
                device.outputs[0].nominal_peak_v = SOURCE_V;
                device.outputs[0].impedance_ohm = 0.0;
            }
            HarmonicsDeviceKind::Amplifier(amp) => {
                amp.input_gain_db = 0.0;
                amp.approximation = None;
                if let Some(circuit) = amp.circuit.as_mut() {
                    circuit.solver_rate = run.solver_rate;
                }
            }
            HarmonicsDeviceKind::Load { .. } => {
                let input = &mut device.inputs[0];
                input.impedance = match run.load.as_str() {
                    "stock" => input.impedance.clone(),
                    "r4" => LoadRef::Resistor { ohm: 4.0 },
                    "r8" => LoadRef::Resistor { ohm: 8.0 },
                    "series-rl" => LoadRef::Curve(series_rl()),
                    load => return Err(format!("unknown load {load}")),
                };
                volts = Some(input.nominal_peak_v);
            }
            _ => {}
        }
    }
    let volts = volts.ok_or("the system has no load")?;
    Ok((config, volts))
}

/// 8 ohm in series with 100 uH, 2 Hz to 200 kHz.
fn series_rl() -> ImpedanceCurve {
    ImpedanceCurve {
        name: "8 ohm + 100 uH".into(),
        points: (0..161)
            .map(|i| {
                let hz = 2.0 * 100_000_f64.powf(f64::from(i) / 160.0);
                let x = std::f64::consts::TAU * hz * 100e-6;
                ImpedancePoint {
                    hz,
                    ohm: 8.0_f64.hypot(x),
                    deg: Some((x / 8.0).atan().to_degrees()),
                }
            })
            .collect(),
    }
}

fn read_f64(path: &str) -> Result<Vec<f64>, String> {
    let bytes = fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    let (words, rest) = bytes.as_chunks::<8>();
    if !rest.is_empty() {
        return Err(format!("{path}: not whole f64 samples"));
    }
    Ok(words.iter().copied().map(f64::from_le_bytes).collect())
}

fn write_f64(path: &Path, samples: impl Iterator<Item = f64>) -> Result<(), String> {
    let bytes: Vec<u8> = samples.flat_map(f64::to_le_bytes).collect();
    fs::write(path, bytes).map_err(|e| format!("{}: {e}", path.display()))
}

/// Channels of an input file at digital scale.
fn read_input(path: &str, channels: usize) -> Result<Vec<Vec<f64>>, String> {
    let samples = read_f64(path)?;
    if let Some(x) = samples
        .iter()
        .find(|x| !(x.is_finite() && x.abs() <= SOURCE_V))
    {
        return Err(format!("{path}: sample {x} is outside +-{SOURCE_V} V"));
    }
    if samples.len() % channels != 0 {
        return Err(format!("{path}: not whole {channels}-channel frames"));
    }
    Ok((0..channels)
        .map(|c| {
            samples
                .iter()
                .skip(c)
                .step_by(channels)
                .map(|x| x / SOURCE_V)
                .collect()
        })
        .collect())
}

fn sidecar(path: &str, extension: &str) -> std::path::PathBuf {
    Path::new(path).with_extension(extension)
}

/// Refuse a run whose outputs or sidecars (which replace the output's
/// extension) would overwrite one another.
fn check_outputs(pairs: &[(String, String)], sidecars: &[&str]) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    for (_, output) in pairs {
        let files = std::iter::once(Path::new(output).to_path_buf())
            .chain(sidecars.iter().map(|ext| sidecar(output, ext)));
        for file in files {
            if !seen.insert(file.clone()) {
                return Err(format!(
                    "{}: written twice (outputs and their sidecars must not collide)",
                    file.display()
                ));
            }
        }
    }
    Ok(())
}

fn build(run: &Run) -> Result<(Harmonics, f64), String> {
    research::configure(run.settings)?;
    if run.activate_before_build {
        research::activate();
    }
    let (config, volts) = fixture(run)?;
    let stage = Harmonics::try_new(&config, run.rate, run.channels)
        .map_err(|e| format!("build {}: {e}", run.system))?;
    if stage.last_circuit().is_none() {
        return Err(format!("{} has no circuit stage", run.system));
    }
    Ok((stage, volts))
}

/// A fresh copy of the built stage with the arm's admission and exchange.
fn prepare(
    run: &Run,
    base: &Harmonics,
    pool: Option<&Arc<audivane_dsp_core::chain::workers::LanePool>>,
) -> Result<Harmonics, String> {
    let mut stage = base.clone();
    research::apply_admission(&mut stage, run.admission)?;
    research::set_exchange(&mut stage, run.exchange)?;
    if let Some(pool) = pool {
        research::attach_worker(&mut stage, pool, run.frames);
    }
    Ok(stage)
}

fn worker_pool(
    run: &Run,
) -> Result<Option<Arc<audivane_dsp_core::chain::workers::LanePool>>, String> {
    if run.threading == Threading::Inline {
        return Ok(None);
    }
    research::spawn_worker()
        .map(Some)
        .map_err(|e| format!("worker: {e}"))
}

fn lanes_json(before: &[LaneCounts], after: &[LaneCounts]) -> Value {
    let delta = |now: u64, then: u64| now.checked_sub(then).unwrap_or(now);
    after
        .iter()
        .zip(
            before
                .iter()
                .copied()
                .chain(std::iter::repeat(LaneCounts::default())),
        )
        .map(|(a, b)| {
            json!({
                "iters": delta(a.iters, b.iters),
                "skipped": delta(a.skipped, b.skipped),
                "failed": delta(a.failed, b.failed),
                "clipped": delta(a.clipped, b.clipped),
                "denials": delta(a.denials, b.denials),
                "work": delta(a.work, b.work),
            })
        })
        .collect()
}

fn settings_json(run: &Run) -> Value {
    let s = &run.settings;
    json!({
        "system": run.system,
        "load": run.load,
        "rate": run.rate,
        "solver_rate": format!("{:?}", run.solver_rate),
        "highest_factor": s.highest_factor,
        "any_solver_rate": s.any_solver_rate,
        "miller_scale": s.miller_scale,
        "cap": format!("{:?}", run.admission.cap),
        "budget": format!("{:?}", run.admission.budget),
        "credit_off": run.admission.credit_off,
        "overload_off": run.admission.overload_off,
        "accepted": s.accepted,
        "ceiling": s.ceiling,
        "solver": format!("{:?}", s.solver),
        "charge": format!("{:?}", s.charge),
        "damped_companions": s.damped_companions,
        "sync_rails": s.sync_rails,
        "activate_before_build": run.activate_before_build,
        "channels": run.channels,
        "frames": run.frames,
        "thread": format!("{:?}", run.threading).to_lowercase(),
        "classab_exchange": run.exchange,
    })
}

fn rails_json(stage: &Harmonics) -> (Value, Value) {
    match research::rails(stage) {
        Some(r) => (json!(r), json!([r[0].to_bits(), r[1].to_bits()])),
        None => (Value::Null, Value::Null),
    }
}

fn render(run: &Run) -> Result<(), String> {
    check_outputs(&run.pairs, &["json", "trace"])?;
    let (base, volts) = build(run)?;
    let circuit = base.last_circuit().expect("built with a circuit");
    let latency = circuit.latency_frames();
    let solver_rate = circuit.circuit_rate();
    research::activate();
    let pool = worker_pool(run)?;
    for (input, output) in &run.pairs {
        let mut chans = read_input(input, run.channels)?;
        let n = chans[0].len();
        for chan in &mut chans {
            chan.resize(n + latency, 0.0);
        }
        let mut stage = prepare(run, &base, pool.as_ref())?;
        let _ = research::take_trace();
        let stats_before = stage.last_circuit().unwrap().solve_stats();
        let lanes_before = research::lane_counts(&stage);
        let (mut timeouts, mut inline, mut callbacks) = (0u64, 0u64, 0u64);
        let start = Instant::now();
        let total = n + latency;
        let mut at = 0;
        while at < total {
            let end = (at + run.frames).min(total);
            if run.threading == Threading::Stall && callbacks as usize % STALL_EVERY == 3 {
                research::stall_worker(pool.as_ref().unwrap(), STALL);
            }
            let mut blocks: Vec<&mut [f64]> = chans.iter_mut().map(|c| &mut c[at..end]).collect();
            stage.process(&mut blocks);
            match research::take_worker_outcome(&mut stage) {
                WorkerOutcome::TimedOut => timeouts += 1,
                WorkerOutcome::Inline => inline += 1,
                WorkerOutcome::Normal => {}
            }
            callbacks += 1;
            at = end;
        }
        let seconds = start.elapsed().as_secs_f64();
        let after = stage.last_circuit().unwrap().solve_stats();
        let lanes_after = research::lane_counts(&stage);
        for chan in &mut chans {
            chan.drain(..latency);
            chan.iter_mut().for_each(|x| *x *= volts);
            if chan.iter().any(|x| !x.is_finite()) {
                return Err(format!("{input}: non-finite output"));
            }
        }
        write_f64(
            Path::new(output),
            (0..n).flat_map(|i| chans.iter().map(move |c| c[i])),
        )?;
        let trace = research::take_trace();
        let mut recovery_ticks = None;
        if run.recovery_only {
            if trace.is_empty() {
                return Err(format!(
                    "{input}: no solver trace (is it a Class AB circuit?)"
                ));
            }
            recovery_ticks = Some(trace.iter().filter(|row| row[10] != 0.0).count());
        } else if run.settings.trace && !trace.is_empty() {
            write_f64(&sidecar(output, "trace"), trace.into_iter().flatten())?;
        }
        let weighted_work: u64 = lanes_after
            .iter()
            .zip(&lanes_before)
            .map(|(a, b)| a.work.checked_sub(b.work).unwrap_or(a.work))
            .sum();
        let (rails, rails_bits) = rails_json(&stage);
        let mut stats = json!({
            "evals": after.iters - stats_before.iters,
            "max_evals": after.max_iter,
            "weighted_work": weighted_work,
            "full": after.full - stats_before.full,
            "supers": after.supers - stats_before.supers,
            "seconds": seconds,
            "rate": run.rate,
            "solver_rate": solver_rate,
            "latency_frames": latency,
            "failed": after.failed - stats_before.failed,
            "skipped": after.skipped - stats_before.skipped,
            "resets": after.resets - stats_before.resets,
            "clipped": after.clipped - stats_before.clipped,
            "halves": after.halves - stats_before.halves,
            "quarters": after.quarters - stats_before.quarters,
            "counts": lanes_json(&lanes_before, &lanes_after),
            "rails": rails,
            "rails_bits": rails_bits,
            "callbacks": callbacks,
            "timeouts": timeouts,
            "inline": inline,
            "settings": settings_json(run),
        });
        if let Some(ticks) = recovery_ticks {
            stats["recovery_ticks"] = json!(ticks);
        }
        fs::write(sidecar(output, "json"), stats.to_string())
            .map_err(|e| format!("{output}.json: {e}"))?;
    }
    Ok(())
}

/// p50, p99 and maximum of sorted values (nearest rank).
fn quantiles(sorted: &[u64]) -> [u64; 3] {
    let pick = |q: f64| {
        sorted
            .get(((sorted.len() as f64 * q).ceil() as usize).saturating_sub(1))
            .copied()
            .unwrap_or(0)
    };
    [pick(0.5), pick(0.99), sorted.last().copied().unwrap_or(0)]
}

fn timing_json(mut times: Vec<u64>, period_ns: f64) -> Value {
    times.sort_unstable();
    let [p50, p99, max] = quantiles(&times);
    json!({
        "p50_ns": p50, "p99_ns": p99, "max_ns": max,
        "p50": p50 as f64 / period_ns, "p99": p99 as f64 / period_ns, "max": max as f64 / period_ns,
    })
}

fn time(run: &Run) -> Result<(), String> {
    let (base, _) = build(run)?;
    let latency = base
        .last_circuit()
        .expect("built with a circuit")
        .latency_frames();
    research::activate();
    let pool = worker_pool(run)?;
    let period = Duration::from_secs_f64(run.frames as f64 / run.rate);
    let period_ns = period.as_nanos() as f64;
    let warmup = (run.rate * run.warmup_s) as usize;
    check_outputs(&run.pairs, &["json", "callbacks.csv"])?;
    for (input, output) in &run.pairs {
        let mut chans = read_input(input, run.channels)?;
        let n = chans[0].len();
        let mut stage = prepare(run, &base, pool.as_ref())?;
        let lanes_before = research::lane_counts(&stage);
        let callbacks = n.div_ceil(run.frames);
        let mut rows = Vec::with_capacity(callbacks);
        let (mut callback_t, mut circuit_t, mut class_ab_t) = (Vec::new(), Vec::new(), Vec::new());
        let (mut timeouts, mut inline, mut overruns, mut misses) = (0u64, 0u64, 0u64, 0u64);
        let start = Instant::now();
        for i in 0..callbacks {
            let at = i * run.frames;
            let end = (at + run.frames).min(n);
            let scheduled = start + period * i as u32;
            if run.paced
                && let Some(wait) = scheduled.checked_duration_since(Instant::now())
            {
                thread::sleep(wait);
            }
            if run.threading == Threading::Stall && i % STALL_EVERY == 3 {
                research::stall_worker(pool.as_ref().unwrap(), STALL);
            }
            let mut blocks: Vec<&mut [f64]> = chans.iter_mut().map(|c| &mut c[at..end]).collect();
            let begin = Instant::now();
            let (circuit, class_ab) = research::process_timed(&mut stage, &mut blocks);
            let done = Instant::now();
            let outcome = research::take_worker_outcome(&mut stage);
            match outcome {
                WorkerOutcome::TimedOut => timeouts += 1,
                WorkerOutcome::Inline => inline += 1,
                WorkerOutcome::Normal => {}
            }
            let service = done.duration_since(begin);
            let lateness = done.saturating_duration_since(scheduled + period);
            let steady = end - at == run.frames && at >= warmup;
            if steady {
                callback_t.push(service.as_nanos() as u64);
                circuit_t.push(circuit.as_nanos() as u64);
                class_ab_t.push(class_ab.as_nanos() as u64);
                overruns += u64::from(service > period);
                misses += u64::from(run.paced && !lateness.is_zero());
            }
            if run.per_callback {
                rows.push(format!(
                    "{i},{},{},{},{},{},{:?}",
                    u8::from(steady),
                    service.as_nanos(),
                    circuit.as_nanos(),
                    class_ab.as_nanos(),
                    lateness.as_nanos(),
                    outcome
                ));
            }
        }
        let lanes_after = research::lane_counts(&stage);
        let (rails, rails_bits) = rails_json(&stage);
        let steady = callback_t.len();
        let info = json!({
            "input": input,
            "latency_frames": latency,
            "pacing": if run.paced { "paced" } else { "unpaced" },
            "period_ns": period.as_nanos() as u64,
            "callbacks": callbacks,
            "steady": steady,
            "callback": timing_json(callback_t, period_ns),
            "circuit": timing_json(circuit_t, period_ns),
            "class_ab": timing_json(class_ab_t, period_ns),
            "overruns": overruns,
            "misses": if run.paced { json!(misses) } else { Value::Null },
            "timeouts": timeouts,
            "inline": inline,
            "counts": lanes_json(&lanes_before, &lanes_after),
            "rails": rails,
            "rails_bits": rails_bits,
            "settings": settings_json(run),
        });
        fs::write(sidecar(output, "json"), info.to_string())
            .map_err(|e| format!("{output}.json: {e}"))?;
        if run.per_callback {
            let mut csv =
                String::from("callback,steady,service_ns,circuit_ns,class_ab_ns,late_ns,worker\n");
            for row in rows {
                csv.push_str(&row);
                csv.push('\n');
            }
            fs::write(sidecar(output, "callbacks.csv"), csv)
                .map_err(|e| format!("{output}.callbacks.csv: {e}"))?;
        }
    }
    Ok(())
}

// The same fit selection and passivity correction as the playback load
// (`LoadFit::new`), exported for the SPICE decks.
fn load_export(load: &LoadRef, rate: f64) -> Result<Value, String> {
    let load = Load::from_ref(load)?;
    let top = 0.45 * rate;
    let s_at = |f| Complex64::new(0.0, std::f64::consts::TAU * f / OMEGA_REF);
    let band = (s_at(2.0).im, s_at(top).im);
    let freqs: Vec<_> = (0..240)
        .map(|i| 2.0 * (top / 2.0).powf(i as f64 / 239.0))
        .collect();
    let s: Vec<_> = freqs.iter().copied().map(s_at).collect();
    let y: Vec<_> = freqs.iter().map(|&f| 1.0 / load.z(f)).collect();
    let weights: Vec<_> = y.iter().map(|y| 1.0 / y.norm()).collect();
    let mut best = None;
    let mut best_error = f64::INFINITY;
    for poles in [0, 2, 4, 6, 8, 10, 12, 14, 16, 20] {
        let Some(model) = vector_fit(&s, &y, &weights, poles, band, 20) else {
            continue;
        };
        let error = (0..200)
            .map(|i| {
                let f = 20.0 * 1000_f64.powf(i as f64 / 199.0);
                (20.0 * (model.eval(s_at(f)).norm() * load.z(f).norm()).log10()).abs()
            })
            .fold(0.0, f64::max);
        if error < best_error {
            best = Some(model);
            best_error = error;
        }
        if best_error < 0.02 {
            break;
        }
    }
    let model = best.ok_or("no load fit")?;
    let min_real = (0..2000)
        .map(|i| {
            let f = 0.1 * (rate * 5.0).powf(i as f64 / 1999.0);
            model.eval(s_at(f)).re
        })
        .fold(0.0, f64::min);
    let mut coefficients = model.coef.iter().map(|x| x * OMEGA_REF);
    let real: Vec<_> = model
        .poles
        .real
        .iter()
        .map(|a| [a * OMEGA_REF, coefficients.next().unwrap()])
        .collect();
    let pairs: Vec<_> = model
        .poles
        .pairs
        .iter()
        .map(|a| {
            [
                a.re * OMEGA_REF,
                a.im * OMEGA_REF,
                coefficients.next().unwrap(),
                coefficients.next().unwrap(),
            ]
        })
        .collect();
    Ok(json!({
        "d": model.d - 1.05 * min_real,
        "real": real,
        "pairs": pairs,
        "fit_error_db_before_passivity_correction": best_error,
        "passivity_conductance_added_s": -1.05 * min_real,
    }))
}

fn load(run: &Run) -> Result<(), String> {
    let (stage, _) = build(run)?;
    let rate = stage
        .last_circuit()
        .expect("built with a circuit")
        .circuit_rate();
    let (config, _) = fixture(run)?;
    let terminal = &config.devices.last().ok_or("no devices")?.inputs[0];
    let fit = match &terminal.impedance {
        LoadRef::Resistor { ohm } => json!({"d": ohm.recip(), "real": [], "pairs": []}),
        other => load_export(other, rate)?,
    };
    println!("{fit}");
    Ok(())
}

fn music(run: &Run) -> Result<(), String> {
    let (output, frames) = &run.pairs[0];
    let frames: usize = parse("FRAMES", frames)?;
    write_f64(
        Path::new(output),
        callback_signal::music(run.rate, frames).into_iter(),
    )
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let (command, help) = match args.first().map(String::as_str) {
        Some("render") => (Command::Render, RENDER_HELP),
        Some("time") => (Command::Time, TIME_HELP),
        Some("load") => (Command::Load, LOAD_HELP),
        Some("music") => (Command::Music, MUSIC_HELP),
        Some("help" | "--help" | "-h") | None => {
            print!("{HELP}");
            return;
        }
        Some(other) => {
            eprintln!("error: unknown command {other:?}\n\n{HELP}");
            process::exit(2);
        }
    };
    let rest = &args[1..];
    if rest.iter().any(|a| a == "--help" || a == "-h") {
        print!("{help}");
        if matches!(command, Command::Render | Command::Time | Command::Load) {
            print!("\n{COMMON}");
        }
        return;
    }
    let result = parse_flags(command, rest)
        .and_then(|flags| resolve(command, flags))
        .and_then(|run| match run.command {
            Command::Render => render(&run),
            Command::Time => time(&run),
            Command::Load => load(&run),
            Command::Music => music(&run),
        });
    if let Err(error) = result {
        eprintln!("error: {error}");
        process::exit(2);
    }
}

//! Research harness: paced measurements of the production Class AB cap
//! governor against scheduled deadlines or a spare hardware playback PCM, at
//! normal or real-time priority (`classab-research` feature, the
//! `classab-measure` example, docs/classab-research.md).

#[path = "../../../../../test-support/callback_signal.rs"]
mod callback_signal;
mod device;
mod priority;
mod system_load;

use super::{ActiveChain, DaemonProcessor, MeterBank};
use crate::control::overload::class_ab::CapLanding;
use crate::control::overload::{Landing, Sample, Step, Supervisor, TICK};
use anyhow::{Context, Result, bail};
use audivane_dsp_core::chain::workers::LanePool;
use audivane_dsp_core::chain::{Chain, ChainSpec};
use audivane_dsp_core::harmonics::circuit::channel::CircuitTotals;
use audivane_io_core::driver::EngineAudioProcessor;
use audivane_protocol::ipc::{ClassAbWorkCap, EngineConfig, SinkChoice};
use audivane_protocol::{
    ChainConfig, CircuitSolverRate, EqProfile, HarmonicsDeviceKind, RateRatio, harmonics_system,
};
use clap::{Parser, ValueEnum};
use device::{Device, Transfer, hardware_name};
use priority::{CallbackPriority, Priority, PriorityRecord};
use std::f64::consts::TAU;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicU8, Ordering};
use std::time::{Duration, Instant};
use system_load::SystemLoad;

const CLIP_V: f64 = 2.022934;
const SOURCE_V: f64 = 8.0;
const BURSTS: [(usize, &str); 4] = [
    (3, "insert_1"),
    (10, "insert_2"),
    (17, "insert_3"),
    (24, "insert_4"),
];
const BURST_MS: usize = 100;
const FADE_MS: f64 = 2.0;
const SWITCH_PERIODS: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Format {
    rate: u32,
    frames: usize,
}

impl Format {
    fn blocks(self, seconds: f64) -> usize {
        (seconds * f64::from(self.rate) / self.frames as f64).ceil() as usize
    }

    fn seconds(self, blocks: usize) -> f64 {
        (blocks * self.frames) as f64 / f64::from(self.rate)
    }

    fn time(self, blocks: usize) -> Duration {
        Duration::from_secs_f64(self.seconds(blocks))
    }
}

#[derive(Clone, Copy)]
enum Arm {
    Adaptive,
    FixedExtended,
    FixedReduced,
}

impl Arm {
    fn label(self) -> &'static str {
        match self {
            Self::Adaptive => "adaptive",
            Self::FixedExtended => "fixed_extended",
            Self::FixedReduced => "fixed_reduced",
        }
    }

    fn pinned(self) -> Option<ClassAbWorkCap> {
        match self {
            Self::Adaptive => None,
            Self::FixedExtended => Some(ClassAbWorkCap::Extended),
            Self::FixedReduced => Some(ClassAbWorkCap::Reduced),
        }
    }
}

fn mode_label(mode: ClassAbWorkCap) -> &'static str {
    match mode {
        ClassAbWorkCap::Extended => "extended",
        ClassAbWorkCap::Reduced => "reduced",
    }
}

#[derive(Clone, Copy)]
enum Stimulus {
    Trip,
    Clip0,
    Relapse,
    ProgramBursts,
    Program,
}

impl Stimulus {
    fn label(self) -> &'static str {
        match self {
            Self::Trip => "trip",
            Self::Clip0 => "clip0",
            Self::Relapse => "relapse",
            Self::ProgramBursts => "program-bursts",
            Self::Program => "program",
        }
    }
}

#[derive(Clone, Copy)]
enum Signal {
    Clip,
    Hot,
    Quiet,
    Program,
    Bursts,
}

struct Signals {
    clip: Vec<f32>,
    hot: Vec<f32>,
    quiet: Vec<f32>,
    program: Vec<f32>,
    bursts: Vec<f32>,
}

impl Signals {
    fn new(format: Format) -> Self {
        let rate = f64::from(format.rate);
        let frames = format.blocks(30.0) * format.frames;
        let scale = CLIP_V / SOURCE_V;
        let music = callback_signal::music(rate, frames);
        let right = callback_signal::quadrature(&music);
        let program: Vec<_> = music
            .iter()
            .zip(&right)
            .flat_map(|(&l, &r)| [(scale * l) as f32, (scale * r) as f32])
            .collect();
        let mut bursts = program.clone();
        let burst_peak = scale * 10_f64.powf(3.0 / 20.0);
        let burst_frames = frames_at_ms(format, BURST_MS);
        for (second, _) in BURSTS {
            let start = second * format.rate as usize;
            for offset in 0..burst_frames {
                let ms = 1000.0 * offset as f64 / rate;
                let fade = (ms.min(BURST_MS as f64 - ms) / FADE_MS).clamp(0.0, 1.0);
                let blend = 0.5 - 0.5 * (TAU / 2.0 * fade).cos();
                let (sin, cos) = (TAU * 1000.0 * offset as f64 / rate).sin_cos();
                let frame = 2 * (start + offset);
                for (sample, tone) in bursts[frame..frame + 2].iter_mut().zip([sin, cos]) {
                    *sample =
                        ((1.0 - blend) * f64::from(*sample) + blend * burst_peak * tone) as f32;
                }
            }
        }
        let tone = |peak: f64| {
            // One render block can wrap the period table, so append enough
            // frames to take a contiguous slice from any starting phase.
            (0..tone_cycle(format) + format.frames)
                .flat_map(|frame| {
                    let angle = TAU * 1000.0 * (frame % tone_cycle(format)) as f64 / rate;
                    let (sin, cos) = angle.sin_cos();
                    [(peak * sin) as f32, (peak * cos) as f32]
                })
                .collect()
        };
        Self {
            clip: tone(scale),
            hot: tone(scale * 10_f64.powf(1.0 / 20.0)),
            quiet: tone(scale * 10_f64.powf(1.0 / 20.0) * 0.02),
            program,
            bursts,
        }
    }

    fn at(&self, signal: Signal, format: Format, block: usize) -> &[f32] {
        let frame = block * format.frames;
        let cycle_start = frame % tone_cycle(format);
        let (data, start) = match signal {
            Signal::Clip => (&self.clip, cycle_start),
            Signal::Hot => (&self.hot, cycle_start),
            Signal::Quiet => (&self.quiet, cycle_start),
            Signal::Program => (&self.program, frame),
            Signal::Bursts => (&self.bursts, frame),
        };
        &data[2 * start..2 * (start + format.frames)]
    }
}

fn tone_cycle(format: Format) -> usize {
    // A whole number of 1 kHz cycles at both 48 and 44.1 kHz.
    format.rate as usize / 100
}

fn frames_at_ms(format: Format, ms: usize) -> usize {
    format.rate as usize * ms / 1000
}

fn burst_phase(format: Format, block: usize) -> &'static str {
    let frame = block * format.frames;
    for (second, name) in BURSTS {
        let start = second * format.rate as usize;
        if frame < start + frames_at_ms(format, BURST_MS) && frame + format.frames > start {
            return name;
        }
    }
    "background"
}

#[derive(Clone, Copy)]
struct Phase {
    name: &'static str,
    signal: Signal,
    blocks: usize,
    until: Option<ClassAbWorkCap>,
}

fn plan(stimulus: Stimulus, format: Format, smoke: bool) -> Vec<Phase> {
    use ClassAbWorkCap::{Extended, Reduced};
    use Signal::{Bursts, Clip, Hot, Program, Quiet};
    let phase = |name, signal, seconds, until| Phase {
        name,
        signal,
        blocks: format.blocks(if smoke {
            f64::min(seconds, 0.8)
        } else {
            seconds
        }),
        until,
    };
    match stimulus {
        Stimulus::Trip => vec![
            phase("hot", Hot, 6.0, None),
            phase("quiet", Quiet, 8.0, None),
        ],
        Stimulus::Clip0 => vec![phase("clip", Clip, 10.0, None)],
        Stimulus::Relapse => vec![
            phase("hot_1", Hot, 6.0, Some(Reduced)),
            phase("quiet_1", Quiet, 14.0, Some(Extended)),
            phase("hot_2", Hot, 6.0, Some(Reduced)),
            phase("quiet_2", Quiet, 14.0, Some(Extended)),
            phase("tail", Quiet, 0.5, None),
        ],
        Stimulus::ProgramBursts => vec![Phase {
            blocks: format.blocks(if smoke { 3.15 } else { 30.0 }),
            ..phase("background", Bursts, 30.0, None)
        }],
        Stimulus::Program => vec![phase("program", Program, 20.0, None)],
    }
}

fn playback(format: Format, pool: &Arc<LanePool>) -> (EngineConfig, DaemonProcessor) {
    let mut config = harmonics_system("class_ab_ss_amp").unwrap().to_config();
    for device in &mut config.devices {
        match &mut device.kind {
            HarmonicsDeviceKind::Source => {
                device.outputs[0].nominal_peak_v = SOURCE_V;
                device.outputs[0].impedance_ohm = 0.0;
            }
            HarmonicsDeviceKind::Amplifier(amp) => amp.input_gain_db = 0.0,
            _ => (),
        }
    }
    config.active_circuits_mut().next().unwrap().solver_rate = CircuitSolverRate::Auto;
    let chain = ChainConfig {
        harmonics: Some(config),
        eq: Some(EqProfile::default()),
        ..ChainConfig::neutral()
    };
    let mut built = Chain::new(ChainSpec {
        config: chain.clone(),
        sample_rate: format.rate,
        channels: 2,
        max_block: format.frames,
        irs: None,
    });
    assert!(built.attach_workers(pool));
    let (_cmd, cmd_rx) = rtrb::RingBuffer::new(2);
    let (_swap, swap_rx) = rtrb::RingBuffer::new(2);
    let (recycle_tx, _recycle) = rtrb::RingBuffer::new(2);
    let processor = DaemonProcessor::new(
        ActiveChain::Single(Box::new(built)),
        true,
        2,
        format.frames,
        1,
        format.rate,
        Arc::new(AtomicU8::new(0)),
        MeterBank::new(2),
        cmd_rx,
        swap_rx,
        recycle_tx,
    );
    (
        EngineConfig {
            chain,
            ..EngineConfig::default()
        },
        processor,
    )
}

struct Poll {
    step: &'static str,
    calm: usize,
}

struct Callback {
    phase: &'static str,
    mode: ClassAbWorkCap,
    applied: Option<ClassAbWorkCap>,
    acknowledged: bool,
    wall: Duration,
    start_delay: Duration,
    service: Duration,
    lateness: Duration,
    worker_late: u64,
    circuit: CircuitTotals,
    polls: usize,
    poll: Option<Poll>,
    transfer: Option<Transfer>,
}

struct PhaseResult {
    phase: Phase,
    start: usize,
    blocks: usize,
    status: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pacing {
    /// Each callback's deadline is the end of its nominal period, and a late
    /// render counts as an underrun for the governor.
    Scheduled,
    /// The spare playback PCM paces each callback; device xruns are the
    /// governor's underruns.
    Device,
}

impl Pacing {
    fn label(self) -> &'static str {
        match self {
            Self::Scheduled => "scheduled",
            Self::Device => "device",
        }
    }
}

#[derive(Clone, Copy)]
struct Run {
    pacing: Pacing,
    priority: Priority,
    format: Format,
    stimulus: Stimulus,
    arm: Arm,
    repeat: usize,
}

/// What the callback thread hands back.
struct Rendered {
    callbacks: Vec<Callback>,
    phases: Vec<PhaseResult>,
    pcm: Vec<[i32; 2]>,
    priority: PriorityRecord,
}

impl Run {
    /// `<pacing>-<priority>/<rate>_<frames>_<stimulus>_<arm>_<repeat>`.
    fn directory(&self) -> String {
        format!(
            "{}-{}/{}_{}_{}_{}_{}",
            self.pacing.label(),
            self.priority.label(),
            self.format.rate,
            self.format.frames,
            self.stimulus.label(),
            self.arm.label(),
            self.repeat
        )
    }

    fn measure(
        self,
        root: &Path,
        device_name: Option<&str>,
        signals: &Signals,
        plan: &[Phase],
    ) -> Result<(Vec<Phase>, &'static str)> {
        let format = self.format;
        let dir = root.join(self.directory());
        fs::create_dir_all(dir.parent().expect("run directory parent"))?;
        fs::create_dir(&dir)?;
        println!("{}", dir.display());
        let worker_tid = Arc::new(AtomicI32::new(0));
        let pool = priority::worker_pool(self.priority, &worker_tid)?;
        let (config, mut proc) = playback(format, &pool);
        drop(pool);
        let mut device = match self.pacing {
            Pacing::Scheduled => None,
            Pacing::Device => {
                let name = device_name.context("device runs need --device")?;
                let device = Device::open(name, format)?;
                device.record_settings(&dir, name)?;
                Some(device)
            }
        };
        let max_blocks: usize = plan.iter().map(|phase| phase.blocks).sum();
        let mut pcm = vec![[0i32; 2]; max_blocks * format.frames];
        // Fault in the capture pages before the callback thread writes them.
        std::hint::black_box(&mut pcm).fill([0; 2]);
        let origin = Instant::now();
        let system = SystemLoad::start(&dir, origin)?;
        let worker_tid = worker_tid.load(Ordering::Acquire);
        let rendered = std::thread::scope(|scope| {
            std::thread::Builder::new()
                .name("classab-callback".into())
                .spawn_scoped(scope, || {
                    self.callbacks(
                        &mut proc,
                        &config,
                        device.as_mut(),
                        signals,
                        plan,
                        pcm,
                        worker_tid,
                        origin,
                    )
                })
                .map(|thread| thread.join())
        });
        drop(device);
        system.finish()?;
        drop(proc);
        let Rendered {
            callbacks,
            phases,
            pcm,
            priority,
        } = rendered?.map_err(|_| anyhow::anyhow!("the callback thread panicked"))??;
        priority.write(&dir)?;
        if priority.status != "ok" {
            eprintln!("{}: {}", self.directory(), priority.summary());
        }
        let pcm = &pcm[..callbacks.len() * format.frames];
        self.write_callbacks(&dir, &callbacks)?;
        self.write_switches(&dir, &callbacks, pcm)?;
        self.write_h4(&dir, &callbacks, pcm)?;
        let mut out = csv(&dir, "phases.csv", "phase,start_block,blocks,target,status")?;
        for result in &phases {
            writeln!(
                out,
                "{},{},{},{},{}",
                result.phase.name,
                result.start,
                result.blocks,
                result.phase.until.map_or("", mode_label),
                result.status
            )?;
        }
        out.flush()?;
        let replay = phases
            .into_iter()
            .map(|result| Phase {
                blocks: result.blocks,
                until: None,
                ..result.phase
            })
            .collect();
        Ok((replay, priority.status))
    }

    /// The callback loop, on its own thread: priority set up as the engine
    /// sets up its audio thread, then one callback per period.
    #[allow(clippy::too_many_arguments)]
    fn callbacks(
        &self,
        proc: &mut DaemonProcessor,
        config: &EngineConfig,
        mut device: Option<&mut Device>,
        signals: &Signals,
        plan: &[Phase],
        mut pcm: Vec<[i32; 2]>,
        worker_tid: i32,
        origin: Instant,
    ) -> Result<Rendered> {
        let format = self.format;
        let landing = CapLanding::main(0, format.rate, format.rate);
        let adaptive = self.arm.pinned().is_none();
        if let Some(mode) = self.arm.pinned() {
            proc.meters.class_ab_cap.request(landing, mode);
        }
        let mut supervisor = Supervisor::default();
        let mut sample = Sample {
            running: true,
            wanted: true,
            source_rate: format.rate,
            output_rate: format.rate,
            ..Sample::default()
        };
        let mut before_circuit = proc.active_chain.circuit_totals().expect("stock circuit");
        let mut before_late = proc.active_chain.worker_late_blocks();
        let mut polls = 0;
        let tick_frames = format.rate as usize * TICK.as_millis() as usize / 1000;
        let period = format.time(1);
        let max_blocks = plan.iter().map(|phase| phase.blocks).sum();
        let mut callbacks = Vec::with_capacity(max_blocks);
        let mut phases = Vec::with_capacity(plan.len());
        let mut rt = CallbackPriority::start(self.priority, worker_tid);
        if let Some(device) = device.as_deref_mut() {
            device
                .start()
                .context("starting playback after silence prefill")?;
        }
        let schedule = Instant::now();
        for &phase in plan {
            let start = callbacks.len();
            let mut target_block = None;
            for block in start..start + phase.blocks {
                let frame = block * format.frames;
                let signal = signals.at(phase.signal, format, block);
                let dst = pcm[frame..frame + format.frames].as_flattened_mut();
                let mode = proc.meters.class_ab_cap.desired(landing);
                let release = schedule + format.time(block);
                let mut transfer = Transfer::default();
                let mut released_late = Duration::ZERO;
                let mut xruns_before = 0;
                if let Some(device) = device.as_deref_mut() {
                    xruns_before = device.xruns();
                    let avail = device.wait(&mut transfer)?;
                    // The excess room estimates how long this callback's slot
                    // was writable before we began rendering it.
                    released_late = Duration::from_secs_f64(
                        f64::from(avail - format.frames as u32) / f64::from(format.rate),
                    );
                } else {
                    let wait = release.saturating_duration_since(Instant::now());
                    if !wait.is_zero() {
                        std::thread::sleep(wait);
                    }
                }
                rt.on_iteration(block);
                let begin = Instant::now();
                proc.process_block(
                    SinkChoice::Dsp,
                    signal,
                    signal,
                    dst,
                    2,
                    RateRatio::ONE,
                    format.rate,
                    frame as u64,
                );
                let end = Instant::now();
                let service = end - begin;
                let (lateness, xruns, start_delay, transfer) =
                    if let Some(device) = device.as_deref_mut() {
                        device.write(&mut transfer)?;
                        let lateness = (begin.elapsed() + released_late).saturating_sub(period);
                        device.finish_transfer(&mut transfer, xruns_before)?;
                        (lateness, transfer.xruns, released_late, Some(transfer))
                    } else {
                        let lateness = end.saturating_duration_since(release + period);
                        let late = u64::from(!lateness.is_zero());
                        (
                            lateness,
                            late,
                            begin.saturating_duration_since(release),
                            None,
                        )
                    };
                sample.periods += 1;
                sample.xrun_events += xruns;
                sample.load =
                    0.9 * sample.load + 0.1 * (service.as_secs_f64() / period.as_secs_f64());
                let circuit = proc.active_chain.circuit_totals().expect("stock circuit");
                let worker_late = proc.active_chain.worker_late_blocks();
                let applied = proc.meters.class_ab_cap.applied(landing);
                let acknowledged = applied == Some(mode);
                let mut row = Callback {
                    phase: if matches!(phase.signal, Signal::Bursts) {
                        burst_phase(format, block)
                    } else {
                        phase.name
                    },
                    mode,
                    applied,
                    acknowledged,
                    wall: begin - origin,
                    start_delay,
                    service,
                    lateness,
                    worker_late: worker_late - before_late,
                    circuit: circuit.since(before_circuit),
                    polls,
                    poll: None,
                    transfer,
                };
                before_circuit = circuit;
                before_late = worker_late;
                if adaptive && frame + format.frames >= (polls + 1) * tick_frames {
                    polls += 1;
                    sample.stage_load = proc.meters.take_stage_load(0);
                    sample.class_ab_cap = proc.meters.class_ab_cap.feedback(landing);
                    let before_calm = supervisor.class_ab_calm_polls();
                    let action = supervisor.observe(sample, config, &|_| Landing::Plays);
                    let mut calm = supervisor.class_ab_calm_polls();
                    let step = match action {
                        Step::ClassAbWorkCap { landing, mode } => {
                            proc.meters.class_ab_cap.request(landing, mode);
                            if mode == ClassAbWorkCap::Extended {
                                // Returning consumes the final fresh poll and clears the streak.
                                calm = before_calm + 1;
                            }
                            mode_label(mode)
                        }
                        Step::Nothing => "nothing",
                        Step::CircuitFloor { .. } => "circuit_floor",
                        _ => "other_unapplied",
                    };
                    row.poll = Some(Poll { step, calm });
                }
                callbacks.push(row);
                if phase.until == Some(mode) && acknowledged {
                    target_block.get_or_insert(block);
                }
                // Keep the input level stable across the cap switch window.
                if target_block.is_some_and(|target| block + 1 >= target + SWITCH_PERIODS) {
                    break;
                }
            }
            let status = match (phase.until, target_block) {
                (None, _) => {
                    if adaptive || !matches!(self.stimulus, Stimulus::Relapse) {
                        "complete"
                    } else {
                        "replay"
                    }
                }
                (Some(_), Some(_)) => "reached",
                (Some(_), None) => "timeout",
            };
            phases.push(PhaseResult {
                phase,
                start,
                blocks: callbacks.len() - start,
                status,
            });
            if status == "timeout" {
                break;
            }
        }
        Ok(Rendered {
            callbacks,
            phases,
            pcm,
            priority: rt.finish(),
        })
    }

    fn write_callbacks(&self, dir: &Path, callbacks: &[Callback]) -> io::Result<()> {
        let mut out = csv(
            dir,
            "callbacks.csv",
            concat!(
                "rate,frames,stimulus,arm,repeat,block,time_s,phase,mode,acknowledged,service_ns,lateness_ns,",
                "worker_late,cap_denials,failed_or_skipped,polls_before,poll_step,calm_polls,",
                "pacing,priority,wall_s,start_delay_ns,applied_mode,device_xruns,prewrite_avail_frames,",
                "prewrite_delay_frames,restarts_before_render,restart_after_render,written_frames",
            ),
        )?;
        let optional = |n: Option<i64>| n.map_or_else(String::new, |n| n.to_string());
        for (block, row) in callbacks.iter().enumerate() {
            let (step, calm) = row.poll.as_ref().map_or(("", String::new()), |poll| {
                (poll.step, poll.calm.to_string())
            });
            write!(
                out,
                "{},{},{},{},{},{},{:.9},{},{},{},{},{},{},{},{},{},{},{},{},{},{:.9},{},{}",
                self.format.rate,
                self.format.frames,
                self.stimulus.label(),
                self.arm.label(),
                self.repeat,
                block,
                self.format.seconds(block),
                row.phase,
                mode_label(row.mode),
                u8::from(row.acknowledged),
                row.service.as_nanos(),
                row.lateness.as_nanos(),
                row.worker_late,
                row.circuit.cap_denials,
                row.circuit.fallback,
                row.polls,
                step,
                calm,
                self.pacing.label(),
                self.priority.label(),
                row.wall.as_secs_f64(),
                row.start_delay.as_nanos(),
                row.applied.map_or("", mode_label),
            )?;
            match &row.transfer {
                Some(transfer) => writeln!(
                    out,
                    ",{},{},{},{},{},{}",
                    transfer.xruns,
                    optional(transfer.prewrite_avail.map(i64::from)),
                    optional(transfer.prewrite_delay),
                    transfer.restarts_before_render,
                    u8::from(transfer.restart_after_render),
                    optional(transfer.written.map(|n| n as i64)),
                )?,
                None => writeln!(out, ",,,,,,")?,
            }
        }
        out.flush()
    }

    fn write_switches(
        &self,
        dir: &Path,
        callbacks: &[Callback],
        pcm: &[[i32; 2]],
    ) -> io::Result<()> {
        let mut out = csv(
            dir,
            "switches.csv",
            "block,time_s,phase,from_mode,to_mode,polls_since_switch,return_calm_polls,acknowledged,channel,step_fs,local_max_step_fs,step_ratio,full_window,same_phase,worker_late_blocks",
        )?;
        let frames = self.format.frames;
        let window = SWITCH_PERIODS * frames;
        let mut prior_poll = 0;
        for (index, pair) in callbacks.windows(2).enumerate() {
            let [before, after] = pair else {
                unreachable!()
            };
            if before.mode == after.mode {
                continue;
            }
            let block = index + 1;
            let frame = block * frames;
            let start = frame.saturating_sub(window);
            let end = (frame + window).min(pcm.len());
            let neighbors = &callbacks[start / frames..end / frames];
            let worker_late: u64 = neighbors.iter().map(|row| row.worker_late).sum();
            let same_phase = neighbors.iter().all(|row| row.phase == after.phase);
            let full_window = frame - start == window && end - frame == window;
            let calm = before
                .poll
                .as_ref()
                .filter(|poll| poll.step == "extended")
                .map_or(String::new(), |poll| poll.calm.to_string());
            for channel in 0..2 {
                let delta = |a: [i32; 2], b: [i32; 2]| {
                    (f64::from(a[channel]) - f64::from(b[channel])).abs() / 2_147_483_648.0
                };
                let step = delta(pcm[frame - 1], pcm[frame]);
                let peak = |samples: &[[i32; 2]]| {
                    samples
                        .windows(2)
                        .map(|pair| delta(pair[0], pair[1]))
                        .fold(0.0, f64::max)
                };
                let local = peak(&pcm[start..frame]).max(peak(&pcm[frame..end]));
                let ratio = if local > 0.0 {
                    format!("{:.9}", step / local)
                } else {
                    String::new()
                };
                writeln!(
                    out,
                    "{block},{:.9},{},{},{},{},{calm},{},{channel},{step:.9},{local:.9},{ratio},{},{},{worker_late}",
                    self.format.seconds(block),
                    after.phase,
                    mode_label(before.mode),
                    mode_label(after.mode),
                    after.polls - prior_poll,
                    u8::from(after.acknowledged),
                    u8::from(full_window),
                    u8::from(same_phase)
                )?;
            }
            prior_poll = after.polls;
        }
        out.flush()
    }

    fn write_h4(&self, dir: &Path, callbacks: &[Callback], pcm: &[[i32; 2]]) -> io::Result<()> {
        let mut out = csv(
            dir,
            "h4.csv",
            "phase,mode,start_frame,window_frames,channel,h1_fs,h4_fs,h4_dbc,worker_late_blocks",
        )?;
        if matches!(self.stimulus, Stimulus::Clip0 | Stimulus::Trip) {
            let rate = self.format.rate as usize;
            let period = self.format.frames;
            let frames = rate / 2;
            let mut start_block = 0;
            for run in callbacks.chunk_by(|a, b| a.mode == b.mode && a.phase == b.phase) {
                let end = (start_block + run.len()) * period;
                if run.len() * period >= rate / 4 + frames {
                    let start = end - frames;
                    let worker_late: u64 = callbacks[start / period..end / period]
                        .iter()
                        .map(|row| row.worker_late)
                        .sum();
                    for channel in 0..2 {
                        let h1 = amplitude(&pcm[start..end], channel, 1, rate);
                        let h4 = amplitude(&pcm[start..end], channel, 4, rate);
                        let dbc = if h1 > 0.0 && h4 > 0.0 {
                            format!("{:.9}", 20.0 * (h4 / h1).log10())
                        } else {
                            String::new()
                        };
                        writeln!(
                            out,
                            "{},{},{start},{frames},{channel},{h1:.9},{h4:.9},{dbc},{worker_late}",
                            run[0].phase,
                            mode_label(run[0].mode)
                        )?;
                    }
                }
                start_block += run.len();
            }
        }
        out.flush()
    }
}

fn amplitude(pcm: &[[i32; 2]], channel: usize, harmonic: usize, rate: usize) -> f64 {
    let mut i = 0.0;
    let mut q = 0.0;
    let omega = TAU * (harmonic * 1000) as f64 / rate as f64;
    for (frame, sample) in pcm.iter().enumerate() {
        let (sin, cos) = (omega * frame as f64).sin_cos();
        i += f64::from(sample[channel]) * cos;
        q += f64::from(sample[channel]) * sin;
    }
    2.0 * i.hypot(q) / (pcm.len() as f64 * 2_147_483_648.0)
}

fn csv(dir: &Path, file: &str, header: &str) -> io::Result<BufWriter<File>> {
    let mut out = BufWriter::new(File::create(dir.join(file))?);
    writeln!(out, "{header}")?;
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Matrix {
    /// The Section 8 in-process matrix (Table 6): 48 kHz / 128 and 44.1 kHz
    /// / 1,024 frames, every stimulus, five adaptive and three of each
    /// fixed arm, scheduled deadlines.
    Table6,
    /// The released player's live session: the Table 7 device cells at both
    /// priorities (128 frames first), then the scheduled 48 kHz / 128 Table 6
    /// cells at real-time and at normal priority.
    LiveRelease,
}

#[derive(Parser)]
#[command(
    name = "classab-measure",
    about = "Measure the Class AB work cap against scheduled deadlines or a spare playback PCM"
)]
struct Args {
    /// Fresh output directory (an existing one is refused).
    #[arg(long, required_unless_present_any = ["dry_run", "probe_rt"])]
    out_dir: Option<PathBuf>,
    /// The run list.
    #[arg(long, value_enum, default_value = "table6")]
    matrix: Matrix,
    /// The spare hardware playback PCM the device cells open, hw:CARD=<id>,DEV=0.
    /// Nothing else is opened. It plays silence.
    #[arg(long, value_parser = hardware_name)]
    device: Option<String>,
    /// Leave out the device cells of `live-release` (no device needed).
    #[arg(long, conflicts_with = "device")]
    skip_device: bool,
    /// Scheduling priority of the callback thread and the channel worker,
    /// set up as the engine's: `rt` through rtkit, or `normal`. Comma
    /// separated for both (default: `normal` for table6, both for
    /// live-release).
    #[arg(long, value_enum, value_delimiter = ',')]
    priority: Vec<Priority>,
    /// Only make a callback thread and a channel worker real-time as an `rt`
    /// run does, print what they got and exit: 0 when both are real-time,
    /// 3 when not.
    #[arg(long, conflicts_with_all = ["out_dir", "dry_run", "device", "smoke"])]
    probe_rt: bool,
    /// One repeat of each arm with phases cut to 0.8 s, to check the wiring.
    #[arg(long)]
    smoke: bool,
    /// Print the run list and its scheduled audio without running anything.
    #[arg(long)]
    dry_run: bool,
}

const F48_128: Format = Format {
    rate: 48_000,
    frames: 128,
};

#[allow(clippy::too_many_arguments)]
fn cell(
    runs: &mut Vec<Run>,
    pacing: Pacing,
    format: Format,
    stimuli: &[Stimulus],
    adaptive: usize,
    fixed: usize,
    priorities: &[Priority],
    smoke: bool,
) {
    for repeat in 1..=if smoke { 1 } else { adaptive } {
        // Alternate the priority and fixed-arm order over repeats.
        let mut order = priorities.to_vec();
        if repeat % 2 == 0 {
            order.reverse();
        }
        let fixed_order = if repeat % 2 == 1 {
            [Arm::FixedExtended, Arm::FixedReduced]
        } else {
            [Arm::FixedReduced, Arm::FixedExtended]
        };
        for &priority in &order {
            for &stimulus in stimuli {
                for arm in [Arm::Adaptive, fixed_order[0], fixed_order[1]] {
                    if arm.pinned().is_some() && repeat > fixed {
                        continue;
                    }
                    runs.push(Run {
                        pacing,
                        priority,
                        format,
                        stimulus,
                        arm,
                        repeat,
                    });
                }
            }
        }
    }
}

fn matrix(args: &Args) -> Vec<Run> {
    use Stimulus::{Clip0, Program, ProgramBursts, Relapse, Trip};
    let mut priorities = args.priority.clone();
    priorities.dedup();
    let mut runs = Vec::new();
    match args.matrix {
        Matrix::Table6 => {
            if priorities.is_empty() {
                priorities.push(Priority::Normal);
            }
            for format in [
                F48_128,
                Format {
                    rate: 44_100,
                    frames: 1024,
                },
            ] {
                let stimuli = [Trip, Clip0, Relapse, ProgramBursts, Program];
                let pacing = Pacing::Scheduled;
                cell(
                    &mut runs,
                    pacing,
                    format,
                    &stimuli,
                    5,
                    3,
                    &priorities,
                    args.smoke,
                );
            }
        }
        Matrix::LiveRelease => {
            if priorities.is_empty() {
                priorities = vec![Priority::Rt, Priority::Normal];
            }
            if !args.skip_device {
                // The stress size first, then the rest of Table 7's live cells.
                let device = [
                    (F48_128, &[Clip0, Trip, Program][..], 3, 2),
                    (
                        Format {
                            rate: 48_000,
                            frames: 1024,
                        },
                        &[Clip0, Program][..],
                        5,
                        2,
                    ),
                    (
                        Format {
                            rate: 44_100,
                            frames: 1024,
                        },
                        &[Clip0][..],
                        3,
                        0,
                    ),
                    (
                        Format {
                            rate: 48_000,
                            frames: 256,
                        },
                        &[Trip][..],
                        3,
                        0,
                    ),
                    (
                        Format {
                            rate: 48_000,
                            frames: 512,
                        },
                        &[Trip][..],
                        3,
                        0,
                    ),
                ];
                for (format, stimuli, adaptive, fixed) in device {
                    let pacing = Pacing::Device;
                    cell(
                        &mut runs,
                        pacing,
                        format,
                        stimuli,
                        adaptive,
                        fixed,
                        &priorities,
                        args.smoke,
                    );
                }
            }
            // Scheduled Table 6 cells at real-time priority, then the same at
            // normal priority as a same-session baseline.
            for priority in [Priority::Rt, Priority::Normal] {
                if priorities.contains(&priority) {
                    let stimuli = [Trip, Clip0, Program, ProgramBursts];
                    let pacing = Pacing::Scheduled;
                    cell(
                        &mut runs,
                        pacing,
                        F48_128,
                        &stimuli,
                        5,
                        3,
                        &[priority],
                        args.smoke,
                    );
                }
            }
        }
    }
    runs
}

fn planned_seconds(run: &Run, smoke: bool) -> f64 {
    let blocks = plan(run.stimulus, run.format, smoke)
        .iter()
        .map(|phase| phase.blocks)
        .sum();
    run.format.seconds(blocks)
}

/// Entry point of the `classab-measure` example.
pub fn main() -> Result<()> {
    env_logger::Builder::new()
        .filter_level(log::LevelFilter::Info)
        .init();
    let args = Args::parse();
    if args.probe_rt {
        if !priority::probe_rt()? {
            eprintln!("real-time priority was not granted to both threads");
            std::process::exit(3);
        }
        return Ok(());
    }
    match (args.matrix, &args.device, args.skip_device) {
        (Matrix::Table6, Some(_), _) => bail!("table6 is scheduled only; drop --device"),
        (Matrix::LiveRelease, None, false) if !args.dry_run => {
            bail!("live-release needs --device hw:CARD=<id>,DEV=0, or --skip-device")
        }
        _ => {}
    }
    let runs = matrix(&args);
    let total: f64 = runs
        .iter()
        .map(|run| planned_seconds(run, args.smoke))
        .sum();
    if args.dry_run {
        for run in &runs {
            println!(
                "{} {:.3} s",
                run.directory(),
                planned_seconds(run, args.smoke)
            );
        }
        for group in runs.chunk_by(|a, b| (a.pacing, a.format) == (b.pacing, b.format)) {
            let seconds: f64 = group
                .iter()
                .map(|run| planned_seconds(run, args.smoke))
                .sum();
            println!(
                "block {} {} Hz / {}: {} runs, {seconds:.3} s",
                group[0].pacing.label(),
                group[0].format.rate,
                group[0].format.frames,
                group.len()
            );
        }
        println!(
            "{} runs, {total:.3} s of scheduled audio at most",
            runs.len()
        );
        return Ok(());
    }
    let root = args
        .out_dir
        .as_deref()
        .expect("--out-dir required by the CLI");
    fs::create_dir(root).with_context(|| format!("creating fresh {}", root.display()))?;
    let mut manifest = csv(
        root,
        "runs.csv",
        "order,pacing,priority,rate,frames,stimulus,arm,repeat,directory,planned_s",
    )?;
    for (order, run) in runs.iter().enumerate() {
        writeln!(
            manifest,
            "{order},{},{},{},{},{},{},{},{},{:.6}",
            run.pacing.label(),
            run.priority.label(),
            run.format.rate,
            run.format.frames,
            run.stimulus.label(),
            run.arm.label(),
            run.repeat,
            run.directory(),
            planned_seconds(run, args.smoke)
        )?;
    }
    manifest.flush()?;
    println!(
        "{} runs, {total:.3} s of scheduled audio at most",
        runs.len()
    );
    let mut outcomes = csv(
        root,
        "outcomes.csv",
        "order,directory,outcome,priority_status,error",
    )?;
    let mut signals: Vec<(Format, Signals)> = Vec::new();
    let mut replay: Option<(Run, Vec<Phase>)> = None;
    let mut failed = 0;
    let mut not_ok = 0;
    let mut device_failures = 0;
    for (order, run) in runs.iter().enumerate() {
        if run.pacing == Pacing::Device && device_failures >= 3 {
            writeln!(
                outcomes,
                "{order},{},skipped,,three device runs failed in a row",
                run.directory()
            )?;
            outcomes.flush()?;
            continue;
        }
        if !signals.iter().any(|(format, _)| *format == run.format) {
            signals.push((run.format, Signals::new(run.format)));
        }
        let signals = &signals
            .iter()
            .find(|(format, _)| *format == run.format)
            .unwrap()
            .1;
        // A fixed arm replays the matching adaptive run's phase lengths.
        let plan = match &replay {
            Some((adaptive, phases))
                if run.arm.pinned().is_some()
                    && (
                        adaptive.pacing,
                        adaptive.priority,
                        adaptive.format,
                        adaptive.repeat,
                    ) == (run.pacing, run.priority, run.format, run.repeat)
                    && adaptive.stimulus.label() == run.stimulus.label() =>
            {
                phases.clone()
            }
            _ => plan(run.stimulus, run.format, args.smoke),
        };
        match run.measure(root, args.device.as_deref(), signals, &plan) {
            Ok((phases, status)) => {
                if run.arm.pinned().is_none() {
                    replay = Some((*run, phases));
                }
                if run.pacing == Pacing::Device {
                    device_failures = 0;
                }
                not_ok += usize::from(status != "ok");
                writeln!(outcomes, "{order},{},ok,{status},", run.directory())?;
            }
            Err(error) => {
                failed += 1;
                if run.pacing == Pacing::Device {
                    device_failures += 1;
                }
                let message = format!("{error:#}").replace(['\n', ','], " ");
                eprintln!("{}: failed: {message}", run.directory());
                writeln!(outcomes, "{order},{},failed,,{message}", run.directory())?;
                if run.pacing == Pacing::Scheduled && failed >= 3 {
                    outcomes.flush()?;
                    bail!("three runs failed; stopping");
                }
            }
        }
        outcomes.flush()?;
    }
    println!(
        "done: {} runs, {failed} failed, {not_ok} without the requested priority throughout",
        runs.len()
    );
    if failed > 0 || not_ok > 0 {
        std::process::exit(4);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runs(args: &[&str]) -> Vec<Run> {
        matrix(&Args::try_parse_from([&["classab-measure"], args].concat()).unwrap())
    }

    fn seconds(runs: &[Run]) -> f64 {
        runs.iter().map(|run| planned_seconds(run, false)).sum()
    }

    #[test]
    fn table6_matches_the_merged_matrix() {
        let runs = runs(&["--dry-run"]);
        assert_eq!(runs.len(), 2 * 5 * 11);
        assert!(
            runs.iter()
                .all(|run| run.pacing == Pacing::Scheduled && run.priority == Priority::Normal)
        );
        assert!((seconds(&runs) - 2520.0).abs() < 1.0);
    }

    #[test]
    fn live_release_puts_the_stress_size_first_and_fits_one_session() {
        let runs = runs(&["--matrix", "live-release", "--dry-run"]);
        let device: Vec<_> = runs.iter().filter(|r| r.pacing == Pacing::Device).collect();
        let scheduled: Vec<_> = runs
            .iter()
            .filter(|r| r.pacing == Pacing::Scheduled)
            .collect();
        assert_eq!(device.len(), 96);
        assert_eq!(scheduled.len(), 88);
        assert!(
            runs[..42]
                .iter()
                .all(|r| r.pacing == Pacing::Device && r.format == F48_128)
        );
        assert!(runs[..2].iter().any(|r| r.priority == Priority::Rt));
        assert!(runs[..21].iter().any(|r| r.priority == Priority::Normal));
        // Device cells split evenly between the priorities.
        for priority in [Priority::Rt, Priority::Normal] {
            let mine: Vec<Run> = device
                .iter()
                .filter(|r| r.priority == priority)
                .map(|r| **r)
                .collect();
            assert_eq!(mine.len(), 48);
            assert!((seconds(&mine) - 692.0).abs() < 1.0);
        }
        let first_scheduled = runs
            .iter()
            .position(|r| r.pacing == Pacing::Scheduled)
            .unwrap();
        assert!(
            runs[first_scheduled..first_scheduled + 44]
                .iter()
                .all(|r| r.priority == Priority::Rt)
        );
        let mut names: Vec<_> = runs.iter().map(Run::directory).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), runs.len());
        assert!(seconds(&runs) < 3100.0);
    }

    #[test]
    fn device_names_are_explicit_hardware_playback() {
        assert!(hardware_name("hw:CARD=USB,DEV=0").is_ok());
        for name in [
            "default",
            "hw:0,0",
            "plughw:CARD=USB,DEV=0",
            "hw:CARD=USB,DEV=1",
            "hw:CARD=,DEV=0",
        ] {
            assert!(hardware_name(name).is_err(), "{name}");
        }
    }
}

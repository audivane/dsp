//! Off-thread construction, settling and peak-bound probes for circuit stages.

use super::policy::CircuitPolicy;
use super::{
    Amp, BOUND_MARGIN, HUM_TABLE, HarmonicsCircuit, Hum, Snapshot, channel::Channel,
    connected_pair, custom, line_stage, mosfet, par_map, pp_pentode, pp_triode, resample,
    se_triode, source::LIMIT_KNEE, ss_feedback,
};
use crate::harmonics::output_stage::Load;
use audivane_protocol::circuit::SeTriodeCircuit;
use audivane_protocol::{CircuitModel, CircuitSolverRate, LoadRef};
use resample::{Kernel, Resampler};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// A circuit settled at its run rate, its rest state, and the resampling
/// kernel for an output rate: shared by every stage built from it.
#[derive(Debug)]
pub(crate) struct Built {
    pub(super) amp: Amp,
    pub(super) source_scale: f64,
    /// The circuit at rest, its resampling filled with the rest's output
    /// (so a channel starts and resets in the periodic rest, hum and all)
    /// and the hum table position there.
    pub(super) rest: Arc<Snapshot>,
    pub(super) rest_rs: Resampler,
    pub(super) rest_hum_pos: f64,
    pub(super) circuit_rate: f64,
    pub(super) output_rate: f64,
    /// The probed bound (module docs), already times the margin.
    pub(super) bound: f64,
    /// Readout tone settle, s.
    pub(super) settle_s: f64,
    /// The circuit's own hum at the output (none: it makes none).
    pub(super) hum: Option<Hum>,
}

fn cache() -> &'static Mutex<HashMap<String, Arc<Built>>> {
    static C: std::sync::OnceLock<Mutex<HashMap<String, Arc<Built>>>> = std::sync::OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Most built circuits the cache keeps (each a few kilobytes).
const CACHE_ENTRIES: usize = 48;

/// The settled circuit of `circuit` into `load` for output rate `rate`,
/// with its bound for drive gains `g_lo` to `g_top`: from the cache or
/// built (off the audio thread; a few tenths of a second on a miss).
fn built(
    circuit: &HarmonicsCircuit,
    policy: &Resolved,
    load: &LoadRef,
    rate: f64,
    gains: (f64, f64),
    jack_tap: bool,
) -> Result<Arc<Built>, String> {
    circuit.validate()?;
    if let Some(line) = &circuit.line_input {
        let key = format!(
            "connected|{line:?}|{:?}|{:?}|jack_tap={jack_tap}",
            circuit.model, circuit.input_network
        );
        return built_with(
            &key,
            load,
            rate,
            rate_of(policy)?,
            gains,
            false,
            None,
            |load, rate| {
                let amp = match &circuit.model {
                    CircuitModel::MosfetFollower(power) => {
                        connected_pair::Amp::new(line, power, load, rate)?
                    }
                    CircuitModel::SeTriode(power) => {
                        let input = circuit
                            .input_network
                            .as_deref()
                            .copied()
                            .unwrap_or_default();
                        connected_pair::Amp::new_set(line, power, input, load, rate)?
                    }
                    _ => unreachable!("validated line_input"),
                };
                Ok(Amp::ConnectedPair(Box::new(tapped(amp, jack_tap))))
            },
        );
    }
    if jack_tap {
        return Err("only a connected line stage has a jack to tap".into());
    }
    let key = format!("{:?}", circuit.model);
    let selected = rate_of(policy)?;
    // A formerly scalar line stage can feed a feedback amp whose solver
    // decisions depend on the line stage's exact output.
    let ordered_fir = matches!(circuit.model, CircuitModel::LineStage(_))
        && matches!(selected.1, resample::Ratio::Up(2..))
        && !matches!(
            circuit.solver_rate,
            CircuitSolverRate::High | CircuitSolverRate::Highest
        );
    built_with(
        &key,
        load,
        rate,
        selected,
        gains,
        ordered_fir,
        None,
        |load, rate| Amp::build(&circuit.model, load, rate),
    )
}

/// The circuit's resolved policy, or why its tier cannot run it. A build
/// reports a validation error first.
pub(super) type Resolved = Result<CircuitPolicy, String>;

fn rate_of(policy: &Resolved) -> Result<(f64, resample::Ratio), String> {
    policy
        .as_ref()
        .map(CircuitPolicy::rate)
        .map_err(Clone::clone)
}

/// `amp`, its output at the jack between the stages with `jack_tap`
/// ([`connected_pair::Amp::tap_jack`]).
fn tapped(mut amp: connected_pair::Amp, jack_tap: bool) -> connected_pair::Amp {
    if jack_tap {
        amp.tap_jack();
    }
    amp
}

/// Build a wired amp, including a shared chassis or a connected line stage
/// with a downstream load on its input, at its `policy`'s rate. With
/// `jack_tap` a connected pair outputs its line stage's jack.
#[allow(clippy::too_many_arguments)]
pub(super) fn built_wired(
    circuit: &HarmonicsCircuit,
    policy: &Resolved,
    load: &LoadRef,
    downstream_input: Option<&LoadRef>,
    rate: f64,
    gains: (f64, f64),
    shared_chassis_channels: Option<usize>,
    jack_tap: bool,
) -> Result<Arc<Built>, String> {
    if jack_tap && shared_chassis_channels.is_some() {
        return Err("only a connected line stage has a jack to tap".into());
    }
    if let Some(chassis_channels) = shared_chassis_channels {
        circuit.validate()?;
        let key = format!("chassis:{chassis_channels}|{:?}", circuit.model);
        built_with(
            &key,
            load,
            rate,
            rate_of(policy)?,
            gains,
            false,
            None,
            |load, rate| match &circuit.model {
                CircuitModel::SeTriode(model) => {
                    se_triode::Amp::new_for_chassis(model, load, rate, chassis_channels)
                        .map(|amp| Amp::SeTriode(Box::new(amp)))
                }
                CircuitModel::PpTriode(model) => {
                    pp_triode::Amp::new_for_chassis(model, load, rate, chassis_channels)
                        .map(|amp| Amp::PpTriode(Box::new(amp)))
                }
                CircuitModel::PpPentode(model) => {
                    pp_pentode::Amp::new_for_chassis(model, load, rate, chassis_channels)
                        .map(|amp| Amp::PpPentode(Box::new(amp)))
                }
                CircuitModel::LineStage(model) => {
                    line_stage::Amp::new_for_chassis(model, load, rate, chassis_channels)
                        .map(|amp| Amp::LineStage(Box::new(amp)))
                }
                CircuitModel::SsFeedback(model) => {
                    ss_feedback::FeedbackAmp::new_for_chassis(*model, load, rate, chassis_channels)
                        .map(Amp::SsFeedback)
                }
                CircuitModel::MosfetFollower(model) => {
                    mosfet::Amp::new_for_chassis(model, load, rate, chassis_channels)
                        .map(|amp| Amp::Mosfet(Box::new(amp)))
                }
                // Custom supplies are independent: never a chassis.
                CircuitModel::Custom(_) => Err("a custom circuit has no shared chassis".into()),
            },
        )
    } else if let (
        Some(line),
        CircuitModel::MosfetFollower(power),
        Some(LoadRef::Resistor { ohm }),
    ) = (&circuit.line_input, &circuit.model, downstream_input)
    {
        let key = format!("connected|{line:?}|{power:?}|input_ohm={ohm}|jack_tap={jack_tap}");
        built_with(
            &key,
            load,
            rate,
            rate_of(policy)?,
            gains,
            false,
            None,
            |load, rate| {
                Ok(Amp::ConnectedPair(Box::new(tapped(
                    connected_pair::Amp::new_with_input(line, power, load, rate, Some(*ohm))?,
                    jack_tap,
                ))))
            },
        )
    } else {
        built(circuit, policy, load, rate, gains, jack_tap)
    }
}

/// How long a custom circuit's readout tone settles, s.
const CUSTOM_SETTLE_S: f64 = 0.5;

/// The settled custom deck `deck`, admitted and ready (`ready`) at the
/// policy's solver rate into `load`, for output rate `rate`. The bound is
/// the deck's fixed ceiling ([`custom::play`]), not a probe.
pub(super) fn built_custom(
    deck: &custom::Deck,
    ready: &custom::play::Ready,
    load: &LoadRef,
    rate: f64,
    selected: (f64, resample::Ratio),
) -> Result<Arc<Built>, String> {
    let player = custom::play::Player::new(ready);
    let bound = player.bound();
    built_with(
        &format!("custom|{deck:?}|ceiling={bound}"),
        load,
        rate,
        selected,
        (1.0, 1.0),
        false,
        Some(bound),
        |_, _| Ok(Amp::Custom(Box::new(player))),
    )
}

pub(super) fn built_rectified_set(
    model: &SeTriodeCircuit,
    load: &LoadRef,
    rate: f64,
    gains: (f64, f64),
) -> Result<Arc<Built>, String> {
    built_with(
        &format!("rectified_layers:{model:?}"),
        load,
        rate,
        resample::circuit_rate(rate),
        gains,
        false,
        None,
        |load, rate| {
            Ok(Amp::SeTriode(Box::new(se_triode::Amp::new_shared_rail(
                model, load, rate,
            )?)))
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn built_with(
    model: &str,
    load: &LoadRef,
    rate: f64,
    (rate_c, ratio): (f64, resample::Ratio),
    (g_lo, g_top): (f64, f64),
    ordered_fir: bool,
    fixed_bound: Option<f64>,
    build: impl FnOnce(&Load, f64) -> Result<Amp, String>,
) -> Result<Arc<Built>, String> {
    let key = format!("{model}|{load:?}|{rate}|{rate_c}|{g_lo}|{g_top}|{ordered_fir}");
    if let Some(b) = cache().lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Ok(b.clone());
    }
    let l = Load::from_ref(load)?;
    let base_key = format!("{model}|{load:?}|{rate_c}");
    let amp = {
        let hit = cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&base_key)
            .map(|b| b.amp.clone());
        match hit {
            Some(a) => a,
            None => build(&l, rate_c).map_err(|err| format!("{err} ({rate_c} Hz solver)"))?,
        }
    };
    let rest = Arc::new(amp.snapshot());
    let kernel = Arc::new(if ordered_fir {
        Kernel::with_ordered_fir(ratio)
    } else if matches!(&amp, Amp::SsFeedback(_)) {
        // Keep the sinc roundoff in phase zero for the feedback amp. The
        // clip probe and the overload solver are sensitive to those samples.
        Kernel::with_phase_zero_fir(ratio)
    } else {
        Kernel::new(ratio)
    });
    let settle_s = amp.settle_s();
    let mains = amp.mains_hz(rate_c);
    let source_scale = match &amp {
        Amp::ConnectedPair(a) => a.source_scale,
        Amp::LineStage(a) => a.source_scale(),
        _ => 1.0,
    };
    let mut b = Built {
        amp,
        source_scale,
        rest,
        rest_rs: Resampler::new(kernel, ratio),
        rest_hum_pos: 0.0,
        circuit_rate: rate_c,
        output_rate: rate,
        bound: f64::INFINITY,
        settle_s,
        hum: None,
    };
    // Prime: the whole path at rest until the resampling holds the rest's
    // own output.
    let warm = (0.05 * rate) as usize + 4 * b.rest_rs.latency_frames();
    {
        let mut ch = Channel::new(&b);
        ch.unlimited();
        for _ in 0..warm {
            ch.tick(0.0);
        }
        b.rest = Arc::new(ch.solver.amp.snapshot());
        b.rest_rs = ch.rs;
    }
    if let Some(f) = mains {
        let hum = Hum::measure(&b, rate, f, warm);
        b.rest_hum_pos = (warm as f64 * hum.step).rem_euclid(HUM_TABLE as f64);
        b.hum = Some(hum);
    }
    b.bound = match fixed_bound {
        Some(bound) => bound,
        None => probe_bound(&b, rate, g_lo, g_top),
    };
    let b = Arc::new(b);
    let mut c = cache().lock().unwrap_or_else(|e| e.into_inner());
    if c.len() >= CACHE_ENTRIES {
        c.clear();
    }
    c.insert(key, b.clone());
    c.entry(base_key).or_insert_with(|| b.clone());
    Ok(b)
}

/// Drop every built circuit (tests).
pub fn clear_cache() {
    cache().lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// The probe signals (module docs, "Peak bound"), each `n` samples at
/// `rate`, within full scale.
fn probes(rate: f64) -> Vec<Vec<f64>> {
    let n = (0.25 * rate) as usize;
    let mut out = Vec::new();
    for f in [20.0, 60.0, 200.0, 1000.0, 5000.0] {
        out.push(
            (0..n)
                .map(|i| {
                    if ((i as f64 * f / rate) % 1.0) < 0.5 {
                        1.0
                    } else {
                        -1.0
                    }
                })
                .collect(),
        );
    }
    for f in [
        20.0,
        40.0,
        100.0,
        1000.0,
        10_000.0,
        20_000.0f64.min(0.45 * rate),
    ] {
        let w = std::f64::consts::TAU * f / rate;
        out.push((0..n).map(|i| (w * i as f64).sin()).collect());
    }
    // Steps: up, then the full swing down and back.
    out.push(
        (0..n)
            .map(|i| match i * 4 / n {
                0 => 1.0,
                1 => -1.0,
                2 => 1.0,
                _ => 0.0,
            })
            .collect(),
    );
    // Full-scale white noise (a fixed LCG).
    let mut s = 0x2545_f491_4f6c_dd1du64;
    out.push(
        (0..n)
            .map(|_| {
                s = s
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                ((s >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
            })
            .collect(),
    );
    out
}

fn probe_bound(b: &Built, rate: f64, g_lo: f64, g_top: f64) -> f64 {
    let sigs = probes(rate);
    let mut gains = vec![1.0];
    if g_top > 1.0 {
        gains.push(g_top);
    }
    if g_lo < 1.0 {
        gains.push(g_lo);
    }
    // A full-scale sample is the loudest input only for a stage that clips
    // near 0 dBFS. A circuit that works linearly there (a line stage) must
    // be probed at the loudest input the source limit passes, else the
    // clamp bites inside normal use (`probe_top`).
    let top = b.amp.probe_top();
    let scales: &[f64] = if b.source_scale > 1.0 {
        &[
            1.0,
            b.source_scale,
            LIMIT_KNEE * b.source_scale,
            top * b.source_scale,
        ]
    } else if top > 1.0 {
        &[1.0, top]
    } else {
        &[1.0]
    };
    let jobs = sigs.len() * gains.len() * scales.len();
    let peaks = par_map(jobs, |j| {
        let scale = scales[j % scales.len()];
        let k = j / scales.len();
        let g = gains[k / sigs.len()];
        let x = &sigs[k % sigs.len()];
        let mut ch = Channel::new(b);
        let mut peak = 0.0f64;
        for &s in x {
            let y = ch.out(b, s * scale, g, g);
            peak = peak.max(y.abs());
        }
        peak
    });
    let peak = peaks.into_iter().fold(1.0f64, f64::max);
    peak * BOUND_MARGIN
}

impl Amp {
    pub(super) fn build(model: &CircuitModel, load: &Load, rate: f64) -> Result<Self, String> {
        match model {
            // Keep the rectified chassis solver, with no silent peer draw.
            CircuitModel::SeTriode(c) if c.dual_mono => {
                se_triode::Amp::new_for_chassis(c, load, rate, 1)
                    .map(|amp| Amp::SeTriode(Box::new(amp)))
            }
            CircuitModel::SeTriode(c) => {
                Ok(Amp::SeTriode(Box::new(se_triode::Amp::new(c, load, rate)?)))
            }
            CircuitModel::PpTriode(c) => {
                Ok(Amp::PpTriode(Box::new(pp_triode::Amp::new(c, load, rate)?)))
            }
            CircuitModel::PpPentode(c) => Ok(Amp::PpPentode(Box::new(pp_pentode::Amp::new(
                c, load, rate,
            )?))),
            CircuitModel::SsFeedback(c) => {
                ss_feedback::FeedbackAmp::new_for_chassis(*c, load, rate, 1).map(Amp::SsFeedback)
            }
            CircuitModel::MosfetFollower(c) => {
                Ok(Amp::Mosfet(Box::new(mosfet::Amp::new(c, load, rate)?)))
            }
            CircuitModel::LineStage(c) => Ok(Amp::LineStage(Box::new(line_stage::Amp::new(
                c, load, rate,
            )?))),
            // Built from its deck and admission ([`built_custom`]).
            CircuitModel::Custom(_) => Err("a custom circuit builds from its deck".into()),
        }
    }

    /// The supply's mains frequency, Hz, when its ripple reaches the
    /// output (`rate`: the circuit's).
    fn mains_hz(&self, rate: f64) -> Option<f64> {
        match self {
            Amp::ConnectedPair(_) => None,
            Amp::SeTriode(a) => a.mains_hz(rate),
            Amp::PpTriode(a) => a.mains_hz(),
            Amp::PpPentode(a) => a.mains_hz(),
            Amp::SsFeedback(a) => Some(a.mains_hz()),
            Amp::Mosfet(a) => a.mains_hz(rate),
            Amp::LineStage(a) => a.mains_hz(rate),
            // Custom supplies are DC rails: no mains.
            Amp::Custom(_) => None,
        }
    }

    /// How long a readout tone settles, s.
    fn settle_s(&self) -> f64 {
        match self {
            Amp::ConnectedPair(_) => 1.5,
            Amp::SeTriode(a) => a.settle_s,
            Amp::PpTriode(_) => 0.3,
            Amp::PpPentode(_) => 0.4,
            Amp::SsFeedback(_) => 0.6,
            Amp::Mosfet(a) => a.settle_s,
            Amp::LineStage(a) => a.settle_s,
            Amp::Custom(_) => CUSTOM_SETTLE_S,
        }
    }

    /// The input multiple above full scale the bound is probed at
    /// (module docs, "Peak bound"): the loudest input the source limit
    /// passes where the circuit's own clip holds its output (the follower
    /// at its rails, the line stage), so a drive set below the reference
    /// is bounded where the circuit really clips, not clamped while still
    /// linear. Power triodes probe at least through their reference drive.
    fn probe_top(&self) -> f64 {
        match self {
            Amp::ConnectedPair(_) => line_stage::PROBE_TOP,
            Amp::SeTriode(a) => a.probe_top,
            Amp::PpTriode(a) => a.probe_top,
            Amp::PpPentode(_)
            | Amp::SsFeedback(_)
            | Amp::Mosfet(_)
            | Amp::LineStage(_)
            | Amp::Custom(_) => line_stage::PROBE_TOP,
        }
    }
}

/// Most mains harmonics a [`Hum`] table keeps.
const HUM_ORDERS: usize = 200;

impl Hum {
    /// Record the stage's output at rest (through the whole path, no
    /// follow; `b`'s rest primed `warm` samples after the settle) and fit
    /// one period's Fourier series to it, its phase counted from the
    /// settle.
    fn measure(b: &Built, rate: f64, mains_hz: f64, warm: usize) -> Hum {
        let mut ch = Channel::new(b);
        ch.unlimited();
        let period = rate / mains_hz;
        let n = (8.0 * period).round() as usize;
        let y: Vec<f64> = (0..n).map(|_| ch.tick(0.0)).collect();
        let w = std::f64::consts::TAU / period;
        let orders = HUM_ORDERS.min((0.5 * rate / mains_hz) as usize);
        let coef: Vec<(f64, f64)> = (0..=orders)
            .map(|k| {
                let (mut c, mut si) = (0.0, 0.0);
                for (j, v) in y.iter().enumerate() {
                    let ph = w * k as f64 * (warm + j) as f64;
                    c += v * ph.cos();
                    si += v * ph.sin();
                }
                let norm = if k == 0 { 1.0 } else { 2.0 } / n as f64;
                (c * norm, si * norm)
            })
            .collect();
        let table = (0..=HUM_TABLE)
            .map(|j| {
                let ph = std::f64::consts::TAU * j as f64 / HUM_TABLE as f64;
                coef.iter()
                    .enumerate()
                    .map(|(k, &(c, si))| {
                        let (s, co) = (k as f64 * ph).sin_cos();
                        c * co + si * s
                    })
                    .sum()
            })
            .collect();
        Hum {
            table,
            step: HUM_TABLE as f64 / period,
        }
    }
}

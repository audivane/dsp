//! The harmonics stage as a runtime circuit.
//!
//! With the circuit active it runs instead of the layers and the output
//! stage's filter: the circuit models the whole amp, its output
//! transformer and its load (the stage's selected load,
//! [`crate::output_stage::Load`], fitted into the circuit as a one-port:
//! [`load`]). The machinery here is shared by every circuit: the nodal DK
//! solver ([`dk`]), the device models ([`devices`]), the load port, the
//! resampling around the circuit's own rate ([`resample`]), the drive
//! follow, the bound and clamp, the cache of settled circuits and the
//! readouts ([`readout`]). Circuit families include [`se_triode`],
//! [`pp_triode`], [`pp_pentode`], [`mosfet`], and [`line_stage`].
//! A tube line stage can also share an input jack with a Class A MOSFET
//! in one nodal solve.
//!
//! # Rate and latency
//!
//! The standard solver runs near 176.4 or 192 kHz
//! ([`resample::circuit_rate`]). Higher solver tiers retain the output
//! rate and require an integer ratio for conversion. Both sides of a
//! non-unity conversion add `N - 1` high-rate samples of delay in total,
//! reported by [`CircuitStage::latency_frames`].
//!
//! # Bounded work and the floor
//!
//! Every circuit has a bounded device-evaluation budget per sample. A
//! failed full step can retry with shorter substeps using the remaining
//! budget. The lane also limits sustained work with a credit that refills
//! every circuit sample, independent of the playback block size, and any
//! span of solver samples with a hard cap that holds at any drive
//! ([`work_cap`]), so a playback callback's work stays bounded.
//!
//! On failure or depleted credit, the lane clears signal and load
//! histories, preserves the supply, and fades the last output down.
//! The drive ramps back in and the output fades up after stable solves.
//! The rail and mains phase continue over missed samples.
//!
//! The input guard is exact up to +12 dBFS and soft to +18 dBFS in the
//! power amp calibrations. Line stages scale it to the first grid's
//! operating point. Non-finite input samples are replaced by 0.
//!
//! **Peak bound.** There is no closed form. The stage's bound is probed at
//! build: the circuit at rest takes full-scale squares from 20 Hz to 5 kHz,
//! steps, sines from 20 Hz to 20 kHz and full-scale noise through the whole
//! path (resampling, makeup and hum included), at the reference drive and
//! at the follow's top and bottom; the largest output times
//! [`BOUND_MARGIN`] is the bound, and every output sample is clamped to it.
//! So the floor holds for any input and setting: the output never exceeds
//! the bound, whatever the solver does. A circuit that works linearly at
//! full scale is probed at the loudest input the source limit passes too
//! ([`Amp::probe_top`]: a line stage's 0 dBFS is far below its clipping, so
//! a full-scale probe alone would clamp it inside normal use).
//!
//! # Drive follow
//!
//! With the drive following the volume the circuit sees the level a real
//! amp would at that volume: its input is the music times the volume's
//! offset from the reference (`g`), and the part of its output the music
//! makes is divided by `g` again (the engine's master volume stays after
//! the stage and applies it), so a louder setting drives the circuit harder
//! into its own clipping. The circuit's own hum (a rectified supply's
//! ripple at the output) is not the music's: it stays at its own level
//! ([`Hum`]: the output at rest over one mains period, taken out before the
//! division and put back after), so a quiet drive does not raise it into
//! the clamp. The offset reaches the volume's range above the reference
//! (no cap: the amp clips by itself) and down to [`FOLLOW_FLOOR_DB`] below
//! it (quieter is linear). The divisor is `g` delayed by the stage's
//! latency, so a ramp never changes the gain. A volume position after the
//! stage holds `g = 1`.

mod class_ab;
mod connected_pair;
pub(crate) mod devices;
pub(crate) mod dk;
mod fast_math;
pub(crate) use class_ab::FeedbackWork;
pub(crate) mod line_stage;
mod line_worker;
pub(crate) mod load;
pub(crate) mod mosfet;
mod mosfet_supply;
mod newton;
pub(crate) mod pp_pentode;
pub(crate) mod pp_triode;
pub mod readout;
mod recovery;
pub(crate) mod resample;
#[cfg(feature = "classab-research")]
#[doc(hidden)]
pub mod research;
#[cfg(test)]
mod reset_tests;
mod se_rectified_supply;
pub(crate) mod se_triode;
mod shared_supply;
mod ss_feedback;
pub mod work_cap;

use self::recovery::Recovery;
use self::work_cap::WorkCap;
use crate::harmonics::HarmonicsAnalysisConfig;
use crate::harmonics_circuit::resample::{Kernel, Resampler, selected_rate};
use crate::output_stage::Load;
use crate::{db_to_lin, lin_to_db};
use audivane_protocol::circuit::{
    LineLoad, LineStageCircuit, OutputCoupling, SeInputNetwork, SeTriodeCircuit, SupplyKind,
};
use audivane_protocol::output_stage::DEFAULT_LOAD;
use audivane_protocol::{CircuitModel, CircuitSolverRate, LoadRef};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Solver adapter for a wired circuit amplifier (standalone or line-coupled).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HarmonicsCircuit {
    /// Internal solver tier. The rate follows the output rate family.
    pub solver_rate: CircuitSolverRate,
    /// Optional regulated tube line stage physically connected to a
    /// regulated SET amp or a regulated MOSFET follower with a DC servo.
    pub line_input: Option<LineStageCircuit>,
    /// Physical input parts for a line stage attached to a regulated SET.
    /// Absent uses the input network's defaults.
    pub input_network: Option<Box<SeInputNetwork>>,
    /// The circuit.
    pub model: CircuitModel,
}

/// Whether a circuit with a floor above Low already solves at its floor's
/// rate at `output` Hz, whatever its tier is called (a fixed tier, Auto, or
/// Match output landing there): nothing lower may run it.
pub fn at_solver_floor(model: &CircuitModel, tier: CircuitSolverRate, output: f64) -> bool {
    let floor = model.min_solver_rate();
    if floor.fixed_rank().is_none_or(|rank| rank == 0) {
        return false;
    }
    let circuit = HarmonicsCircuit {
        solver_rate: tier,
        line_input: None,
        input_network: None,
        model: model.clone(),
    };
    match (
        circuit.selected_rate(output),
        circuit.tier_rate(output, floor),
    ) {
        (Ok((rate, _)), Ok((minimum, _))) => rate <= minimum,
        _ => false,
    }
}

fn khz(hz: f64) -> String {
    format!("{} kHz", hz / 1000.0)
}

impl HarmonicsCircuit {
    fn selected_rate(&self, output: f64) -> Result<(f64, resample::Ratio), String> {
        let floor = self.model.min_solver_rate();
        let tier = match (self.solver_rate.is_adaptive(), floor.fixed_rank()) {
            // Auto starts at Standard, or at a higher floor, and the
            // governor's reduced tier never goes below the floor.
            (true, Some(rank)) if rank > 1 => floor,
            (true, Some(1)) => CircuitSolverRate::Auto,
            _ => self.solver_rate,
        };
        let selected = self.tier_rate(output, tier)?;
        if floor.fixed_rank() > Some(0) {
            let (minimum, _) = self.tier_rate(output, floor)?;
            #[cfg(feature = "classab-research")]
            let below = selected.0 < minimum && !research::build().any_solver_rate;
            #[cfg(not(feature = "classab-research"))]
            let below = selected.0 < minimum;
            if below {
                return Err(format!(
                    "the {} needs the {} solver tier or higher: {} runs it at {}, below its {} \
                     floor here. Choose {} or a higher tier, or Auto, or play its fitted \
                     Approximation",
                    self.model.label(),
                    floor.label(),
                    tier.label(),
                    khz(selected.0),
                    khz(minimum),
                    floor.label(),
                ));
            }
        }
        Ok(selected)
    }

    fn tier_rate(
        &self,
        output: f64,
        tier: CircuitSolverRate,
    ) -> Result<(f64, resample::Ratio), String> {
        if tier == CircuitSolverRate::Low && matches!(self.model, CircuitModel::SsFeedback(_)) {
            Ok(resample::feedback_low_rate(output))
        } else {
            selected_rate(output, tier)
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if let Some(input) = &self.input_network {
            if self.line_input.is_none() || !matches!(self.model, CircuitModel::SeTriode(_)) {
                return Err(
                    "input_network requires a line stage attached to an SE triode amp".into(),
                );
            }
            input.validate()?;
        }
        if let Some(line) = &self.line_input {
            line.validate().map_err(|e| format!("line_input.{e}"))?;
            if line.supply.kind != SupplyKind::Regulated
                || line.follower.is_some()
                || !matches!(line.load, LineLoad::Resistor { .. })
            {
                return Err(
                    "line_input requires a regulated tube voltage stage with a resistor reference"
                        .into(),
                );
            }
            match &self.model {
                CircuitModel::MosfetFollower(m)
                    if m.supply.regulated && m.output_coupling == OutputCoupling::Servo => {}
                CircuitModel::SeTriode(m) if m.supply.kind == SupplyKind::Regulated => {}
                _ => {
                    return Err(
                        "line_input requires a regulated SE triode amp or a regulated Class A follower with a DC servo"
                            .into(),
                    );
                }
            }
        }
        self.model.validate().map_err(|e| format!("model.{e}"))
    }
}

/// Convert a calibrated bus to the solver's native units, then back to
/// the physical output reference, retaining the circuit's polarity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Calibration {
    pub input: f64,
    pub output: f64,
}

impl Default for Calibration {
    fn default() -> Self {
        Self {
            input: 1.0,
            output: 1.0,
        }
    }
}

impl Calibration {
    fn new(amp: &Amp, input_ref: Option<f64>, output_ref: Option<f64>) -> Self {
        let (input_v, output_v) = match amp {
            Amp::ConnectedPair(a) => a.jack_calibration(),
            Amp::SeTriode(a) => a.jack_calibration(),
            Amp::PpTriode(a) => a.jack_calibration(),
            Amp::PpPentode(a) => a.jack_calibration(),
            Amp::SsFeedback(_) => (ss_feedback::DRIVE_V, ss_feedback::SPEAKER_V),
            Amp::Mosfet(a) => a.jack_calibration(),
            Amp::LineStage(a) => a.jack_calibration(),
        };
        Self {
            input: input_ref.map_or(1.0, |v| v / input_v),
            output: output_v / output_ref.unwrap_or(output_v.abs()),
        }
    }
}

/// Sustained device-evaluation credit per circuit sample. This includes
/// one evaluation for the accepted residual and four for corrections.
pub const BUDGET: f64 = 5.0;
/// The reserve a channel may draw on above [`BUDGET`]: this much circuit
/// time at the budget, s.
pub const RESERVE_S: f64 = 0.002;
/// Estimated cost of a class AB evaluation near the rails, measured on the
/// reference server. Allow 40% of a core per lane for evaluations, leaving
/// room for resampling, the upstream stage and worker overhead. Stereo gets
/// the same allowance whether it runs inline or split.
const FEEDBACK_EVAL_S: f64 = 1.8e-6;
const FEEDBACK_OVERLOAD_SHARE: f64 = 0.4;
/// Times are in seconds of accumulated hot drive, observed at the DAC rate.
const FEEDBACK_OVERLOAD_ATTACK_S: f64 = 0.001;
const FEEDBACK_OVERLOAD_ENVELOPE_MAX_S: f64 = 0.0028;
/// At silence a fully charged envelope takes 3.6 ms to cross the threshold.
/// It drains more slowly through the trough of a driven waveform.
const FEEDBACK_OVERLOAD_RELEASE: f64 = 0.5;
/// A feedback amp's own drive at its clip (0.5 dB of compression, both
/// channels driven), in the units the thresholds below read: the class AB
/// amp the budget was tuned on clips there. The Source's drive is read
/// against the amp's measured clip in these units
/// ([`SourceScale`]).
pub(crate) const FEEDBACK_CLIP_DRIVE: f64 = 1.33;
/// Sustained drive the budget acts on: 1.25 dB over the amp's clip. A
/// sine charges the envelope from about 2 dB over this, so the amp solves
/// every sample up to 3 dB over its clip on bass and midrange tones and
/// music (the owner's bar is 2 dB at Standard), a 1 kHz tone falls to the
/// floor from 3.5 dB over it, and the clip probe's drive never qualifies.
/// A modest clipping tail can qualify release with ordinary credit. Read
/// both the source and the solver input so an upstream stage's attenuation
/// cannot hide heavy drive into the rails.
const FEEDBACK_OVERDRIVE: f64 = FEEDBACK_CLIP_DRIVE * 1.154_781_984_689_458_3;
/// Drive that is budgeted at once, without the sustained envelope: 6.6 dB
/// over the amp's clip.
const FEEDBACK_HARD_DRIVE: f64 = 2.84;
const FEEDBACK_RAIL_DRIVE: f64 = 1.2;
pub(crate) const FEEDBACK_SOURCE_FRAMES: usize = audivane_protocol::ipc::MAX_QUANTUM as usize;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(usize)]
enum OverloadDrive {
    #[default]
    None = 0,
    Stage = 1,
    Source = 2,
    Hard = 3,
}

impl OverloadDrive {
    fn starts_limit(
        self,
        amp: &ss_feedback::FeedbackAmp,
        input: f64,
        rail: Option<[f64; 2]>,
    ) -> bool {
        let threshold = match self {
            Self::None => return false,
            Self::Stage => FEEDBACK_OVERDRIVE,
            Self::Source => FEEDBACK_RAIL_DRIVE,
            Self::Hard => return true,
        };
        amp.heavy_rail_drive(input, rail, threshold)
    }
}

/// How a wired path's input reaches its amps, for the source drive below:
/// through the Source point's gain (its headroom and a knob there) and its
/// clip at full scale, then the knob where `volume_position` puts it and
/// the amp's gain switch, read against the amp's
/// clip measured at build (at [`FEEDBACK_CLIP_DRIVE`]), so the same drive
/// at the amp reads the same whatever the Source's voltage, the input
/// gains, the knob or the gain switch. The ramps (the Source's headroom
/// and the knob) play frame by frame as the stages will play them, and with amp protection on the drive stops at the protected
/// level. A bare stage passes its input as given.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SourceScale {
    pub(crate) pre: f64,
    /// The Source point's gain ramp (its headroom, and a knob there).
    pub(crate) source: Option<crate::harmonics_volume::Knob>,
    pub(crate) clip: bool,
    pub(crate) post: f64,
    /// The knob's ramp on its stage.
    pub(crate) knob: Option<crate::harmonics_volume::Knob>,
    /// The most drive amp protection lets through (unbounded without it).
    pub(crate) cap: f64,
}

impl SourceScale {
    pub(crate) const UNITY: Self = Self {
        pre: 1.0,
        source: None,
        clip: false,
        post: 1.0,
        knob: None,
        cap: f64::INFINITY,
    };

    /// `x` as the amp's drive on the next frame (the ramps stay put).
    #[inline]
    pub(crate) fn apply(self, x: f64) -> f64 {
        let mut scale = self;
        scale.step(x)
    }

    /// `x` as the amp's drive on the next frame, then the ramps one frame on.
    #[inline]
    pub(crate) fn step(&mut self, x: f64) -> f64 {
        let mut y = x * self.pre;
        if let Some(source) = &mut self.source {
            y *= source.step();
        }
        if self.clip {
            y = y.clamp(-1.0, 1.0);
        }
        y *= self.post;
        if let Some(knob) = &mut self.knob {
            y *= knob.step();
        }
        y.clamp(-self.cap, self.cap)
    }
}

/// The original drive can precede in-place upstream stages. Store only its
/// qualification bit for each frame, computed from the source prefix.
#[derive(Clone, Debug)]
struct SourceDrive {
    envelope: f64,
    frames: usize,
    qualified: [u64; FEEDBACK_SOURCE_FRAMES / 64],
}

impl SourceDrive {
    fn prepare(&mut self, input: &[f64], frames: usize, frame_time: f64, scale: SourceScale) {
        debug_assert!(frames <= FEEDBACK_SOURCE_FRAMES);
        let mut scale = scale;
        self.frames = frames;
        for (word, start) in self.qualified.iter_mut().zip((0..frames).step_by(64)) {
            *word = 0;
            for frame in start..(start + 64).min(frames) {
                let qualified = observe_overload(
                    scale.step(input.get(frame).copied().unwrap_or(0.0)),
                    frame_time,
                    &mut self.envelope,
                );
                *word |= u64::from(qualified) << (frame - start);
            }
        }
    }

    fn qualified_at(&self, frame: usize) -> bool {
        frame < self.frames && self.qualified[frame / 64] & (1 << (frame % 64)) != 0
    }
}

/// Iteration caps one sample may use in all: the full step, two and four
/// substeps.
pub const ATTEMPTS: usize = 3;

/// Probed bound times this is the clamp.
pub const BOUND_MARGIN: f64 = 1.25;
/// Lowest drive offset the follow takes the circuit to, dB.
pub const FOLLOW_FLOOR_DB: f64 = -40.0;
/// One-pole time constant of the follow's gain ramp, s.
const FOLLOW_RAMP_S: f64 = 0.01;
/// Source limit: exact to this (+12 dBFS), soft to [`LIMIT_TOP`].
const LIMIT_KNEE: f64 = 4.0;
const LIMIT_TOP: f64 = 8.0;

/// The source's own limit (module docs, "Bounded work and the floor").
#[inline]
pub fn source_limit(x: f64) -> f64 {
    limit_source(x, 1.0)
}

#[inline]
fn limit_source(x: f64, scale: f64) -> f64 {
    let knee = LIMIT_KNEE * scale;
    if x.abs() <= knee {
        x
    } else {
        let width = (LIMIT_TOP - LIMIT_KNEE) * scale;
        x.signum() * (knee + width * ((x.abs() - knee) / width).tanh())
    }
}

/// A circuit of any kind, settled.
#[derive(Clone, Debug)]
pub(crate) enum Amp {
    ConnectedPair(Box<connected_pair::Amp>),
    SeTriode(Box<se_triode::Amp>),
    PpTriode(Box<pp_triode::Amp>),
    PpPentode(Box<pp_pentode::Amp>),
    SsFeedback(Box<ss_feedback::FeedbackAmp>),
    Mosfet(Box<mosfet::Amp>),
    LineStage(Box<line_stage::Amp>),
}

#[derive(Clone, Debug)]
pub(crate) enum Snapshot {
    ConnectedPair(Box<connected_pair::Snapshot>),
    SeTriode(Box<se_triode::Snapshot>),
    PpTriode(Box<pp_triode::Snapshot>),
    PpPentode(Box<pp_pentode::Snapshot>),
    SsFeedback(Box<ss_feedback::Snapshot>),
    Mosfet(Box<mosfet::Snapshot>),
    LineStage(Box<line_stage::Snapshot>),
}

impl Amp {
    fn build(model: &CircuitModel, load: &Load, rate: f64) -> Result<Self, String> {
        match model {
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
                ss_feedback::FeedbackAmp::new_for_chassis(*c, load, rate, 1)
                    .map(|amp| Amp::SsFeedback(Box::new(amp)))
            }
            CircuitModel::MosfetFollower(c) => {
                Ok(Amp::Mosfet(Box::new(mosfet::Amp::new(c, load, rate)?)))
            }
            CircuitModel::LineStage(c) => Ok(Amp::LineStage(Box::new(line_stage::Amp::new(
                c, load, rate,
            )?))),
        }
    }

    #[inline]
    pub(crate) fn tick(
        &mut self,
        x: f64,
        lag: usize,
        cap: usize,
        limit: usize,
    ) -> (Option<f64>, usize) {
        match self {
            Amp::ConnectedPair(a) => a.tick(x, lag, cap, limit),
            Amp::SeTriode(a) => a.tick(x, lag, cap, limit),
            Amp::PpTriode(a) => a.tick(x, lag, cap, limit),
            Amp::PpPentode(a) => a.tick(x, lag, cap, limit),
            Amp::SsFeedback(a) => {
                let (out, used, _) = a.tick_normalized(x, None, cap.min(limit), usize::MAX);
                (out, used)
            }
            Amp::Mosfet(a) => a.tick(x, lag, cap, limit),
            Amp::LineStage(a) => a.tick(x, lag, cap, limit),
        }
    }

    /// Newton iterations per attempt (measured per circuit).
    #[inline]
    pub(crate) fn iter_cap(&self) -> usize {
        match self {
            Amp::ConnectedPair(a) => a.iter_cap(),
            Amp::SeTriode(_) => se_triode::ITER,
            Amp::PpTriode(_) => pp_triode::ITER,
            Amp::PpPentode(_) => pp_pentode::ITER,
            Amp::SsFeedback(_) => ss_feedback::ITER,
            Amp::Mosfet(_) => mosfet::ITER,
            Amp::LineStage(_) => line_stage::ITER,
        }
    }

    /// How the solves went since [`Self::clear_stats`].
    pub(crate) fn stats(&self) -> se_triode::Stats {
        match self {
            Amp::ConnectedPair(a) => a.stats,
            Amp::SeTriode(a) => a.stats,
            Amp::PpTriode(a) => a.stats,
            Amp::PpPentode(a) => a.stats,
            Amp::SsFeedback(a) => a.stats,
            Amp::Mosfet(a) => a.stats,
            Amp::LineStage(a) => a.stats,
        }
    }

    pub(crate) fn clear_stats(&mut self) {
        match self {
            Amp::ConnectedPair(a) => a.stats = Default::default(),
            Amp::SeTriode(a) => a.stats = Default::default(),
            Amp::PpTriode(a) => a.stats = Default::default(),
            Amp::PpPentode(a) => a.stats = Default::default(),
            Amp::SsFeedback(a) => a.stats = Default::default(),
            Amp::Mosfet(a) => a.stats = Default::default(),
            Amp::LineStage(a) => a.stats = Default::default(),
        }
    }

    #[inline]
    pub(crate) fn held(&self) -> f64 {
        match self {
            Amp::ConnectedPair(a) => a.y,
            Amp::SeTriode(a) => a.y,
            Amp::PpTriode(a) => a.y,
            Amp::PpPentode(a) => a.y,
            Amp::SsFeedback(a) => a.held(),
            Amp::Mosfet(a) => a.y,
            Amp::LineStage(a) => a.y,
        }
    }

    pub(crate) fn snapshot(&self) -> Snapshot {
        match self {
            Amp::ConnectedPair(a) => Snapshot::ConnectedPair(Box::new(a.snapshot())),
            Amp::SeTriode(a) => Snapshot::SeTriode(Box::new(a.snapshot())),
            Amp::PpTriode(a) => Snapshot::PpTriode(Box::new(a.snapshot())),
            Amp::PpPentode(a) => Snapshot::PpPentode(Box::new(a.snapshot())),
            Amp::SsFeedback(a) => Snapshot::SsFeedback(Box::new(a.snapshot())),
            Amp::Mosfet(a) => Snapshot::Mosfet(Box::new(a.snapshot())),
            Amp::LineStage(a) => Snapshot::LineStage(Box::new(a.snapshot())),
        }
    }

    pub(crate) fn restore(&mut self, s: &Snapshot) {
        match (self, s) {
            (Amp::ConnectedPair(a), Snapshot::ConnectedPair(s)) => a.restore(s),
            (Amp::SeTriode(a), Snapshot::SeTriode(s)) => a.restore(s),
            (Amp::PpTriode(a), Snapshot::PpTriode(s)) => a.restore(s),
            (Amp::PpPentode(a), Snapshot::PpPentode(s)) => a.restore(s),
            (Amp::SsFeedback(a), Snapshot::SsFeedback(s)) => a.restore(s),
            (Amp::Mosfet(a), Snapshot::Mosfet(s)) => a.restore(s),
            (Amp::LineStage(a), Snapshot::LineStage(s)) => a.restore(s),
            _ => {}
        }
    }

    // Only the primary DK solver carries currents during ordinary playback.
    // The substep and elapsed-step solvers retain full residual checks.
    fn require_full_residual(&mut self, required: bool) {
        match self {
            Self::ConnectedPair(amp) => amp.require_full_residual(required),
            Self::SeTriode(amp) => amp.require_full_residual(required),
            Self::PpTriode(amp) => amp.require_full_residual(required),
            Self::PpPentode(amp) => amp.require_full_residual(required),
            Self::Mosfet(amp) => amp.require_full_residual(required),
            Self::LineStage(amp) => amp.require_full_residual(required),
            Self::SsFeedback(_) => {}
        }
    }

    fn recover_signal(&mut self, rest: &Snapshot) {
        match (self, rest) {
            (Self::ConnectedPair(amp), Snapshot::ConnectedPair(rest)) => amp.restore(rest),
            (Self::SeTriode(amp), Snapshot::SeTriode(rest)) => amp.recover_signal(rest),
            (Self::PpTriode(amp), Snapshot::PpTriode(rest)) => amp.recover_signal(rest),
            (Self::PpPentode(amp), Snapshot::PpPentode(rest)) => amp.recover_signal(rest),
            (Self::Mosfet(amp), Snapshot::Mosfet(rest)) => amp.recover_signal(rest),
            (Self::LineStage(amp), Snapshot::LineStage(rest)) => amp.recover_signal(rest),
            _ => {}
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
            Amp::PpPentode(_) | Amp::SsFeedback(_) | Amp::Mosfet(_) | Amp::LineStage(_) => {
                line_stage::PROBE_TOP
            }
        }
    }
}

/// A circuit settled at its run rate, its rest state, and the resampling
/// kernel for an output rate: shared by every stage built from it.
#[derive(Debug)]
pub(crate) struct Built {
    pub amp: Amp,
    source_scale: f64,
    /// The circuit at rest, its resampling filled with the rest's output
    /// (so a channel starts and resets in the periodic rest, hum and all)
    /// and the hum table position there.
    pub rest: Arc<Snapshot>,
    pub rest_rs: Resampler,
    pub rest_hum_pos: f64,
    pub circuit_rate: f64,
    output_rate: f64,
    /// The probed bound (module docs), already times the margin.
    pub bound: f64,
    /// Readout tone settle, s.
    pub settle_s: f64,
    /// The circuit's own hum at the output (none: it makes none).
    pub hum: Option<Hum>,
}

/// Entries of a [`Hum`] table over one mains period.
const HUM_TABLE: usize = 4096;
/// Most mains harmonics a [`Hum`] table keeps.
const HUM_ORDERS: usize = 200;

/// The circuit's own hum at the output rate (module docs, "Drive
/// follow"): the stage's output at rest over one mains period, as a
/// function of the output samples since rest (the circuit's mains runs in
/// the music's time, skipped samples included, so the two stay locked).
#[derive(Debug)]
pub(crate) struct Hum {
    /// [`HUM_TABLE`] + 1 entries (the last repeats the first).
    table: Vec<f64>,
    /// Table entries per output sample.
    step: f64,
}

impl Hum {
    /// The hum at table position `pos` (in `0..HUM_TABLE`).
    #[inline]
    fn at(&self, pos: f64) -> f64 {
        let i = (pos as usize).min(HUM_TABLE - 1);
        let f = pos - i as f64;
        self.table[i] + f * (self.table[i + 1] - self.table[i])
    }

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

/// The selected load for a layer-analysis config (or default when absent).
pub fn load_ref(config: &HarmonicsAnalysisConfig) -> LoadRef {
    match &config.output_stage {
        Some(os) => os.load_ref(),
        None => LoadRef::Archetype {
            id: DEFAULT_LOAD.into(),
        },
    }
}

/// Whether the circuit's drive follows the volume, and its gain range
/// `(lo, hi)` (linear), the gain the config is built at.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FollowPlan {
    pub lo: f64,
    pub hi: f64,
    pub start: f64,
    pub reference_db: f64,
}

/// The drive gains a stage on `plan` runs at, `(lowest, highest)`.
pub(crate) fn gain_range(plan: Option<FollowPlan>) -> (f64, f64) {
    plan.map_or((1.0, 1.0), |p| (p.lo, p.hi))
}

pub(crate) fn follow_plan(config: &HarmonicsAnalysisConfig) -> Option<FollowPlan> {
    let f = config.drive_follows_volume?;
    let follows = if let Some((driver, _)) = config.active_rectified_set() {
        config.volume_position.is_none_or(|p| p.follows(driver))
    } else {
        config.volume_position.is_none_or(|p| p.follows(0))
    };
    if !follows {
        return None;
    }
    let lo_db =
        (audivane_protocol::ipc::VOLUME_MIN_DB - f.reference_db).clamp(FOLLOW_FLOOR_DB, 0.0);
    let hi_db = (audivane_protocol::ipc::VOLUME_MAX_DB - f.reference_db).max(0.0);
    let start = f
        .volume_db
        .filter(|v| v.is_finite())
        .map_or(0.0, |v| f.offset_db(v))
        .clamp(lo_db, hi_db);
    Some(FollowPlan {
        lo: db_to_lin(lo_db),
        hi: db_to_lin(hi_db),
        start: db_to_lin(start),
        reference_db: f.reference_db,
    })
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
pub(crate) fn built(
    circuit: &HarmonicsCircuit,
    load: &LoadRef,
    rate: f64,
    gains: (f64, f64),
) -> Result<Arc<Built>, String> {
    circuit.validate()?;
    if let Some(line) = &circuit.line_input {
        let key = format!(
            "connected|{line:?}|{:?}|{:?}",
            circuit.model, circuit.input_network
        );
        return built_with(
            &key,
            load,
            rate,
            circuit.selected_rate(rate)?,
            gains,
            true,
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
                Ok(Amp::ConnectedPair(Box::new(amp)))
            },
        );
    }
    let key = format!("{:?}", circuit.model);
    let pack_phases = matches!(
        circuit.model,
        CircuitModel::PpTriode(_) | CircuitModel::PpPentode(_)
    ) || matches!(
        circuit.solver_rate,
        CircuitSolverRate::High | CircuitSolverRate::Highest
    );
    built_with(
        &key,
        load,
        rate,
        circuit.selected_rate(rate)?,
        gains,
        pack_phases,
        |load, rate| Amp::build(&circuit.model, load, rate),
    )
}

pub(crate) fn built_rectified_set(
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
        true,
        |load, rate| {
            Ok(Amp::SeTriode(Box::new(se_triode::Amp::new_shared_rail(
                model, load, rate,
            )?)))
        },
    )
}

fn built_with(
    model: &str,
    load: &LoadRef,
    rate: f64,
    (rate_c, ratio): (f64, resample::Ratio),
    (g_lo, g_top): (f64, f64),
    pack_phases: bool,
    build: impl FnOnce(&Load, f64) -> Result<Amp, String>,
) -> Result<Arc<Built>, String> {
    let key = format!("{model}|{load:?}|{rate}|{rate_c}|{g_lo}|{g_top}");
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
    let pack_phases = pack_phases || matches!(ratio, resample::Ratio::Down(_));
    let kernel = Arc::new(Kernel::new(ratio, pack_phases));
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
    b.bound = probe_bound(&b, rate, g_lo, g_top);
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

/// Threads for build-time and readout simulations: half the machine (the
/// rest stays with playback), at least 1, at most 16.
pub(crate) fn sim_threads() -> usize {
    #[cfg(feature = "classab-research")]
    if let Some(n) = research::build().build_threads {
        return n.max(1);
    }
    std::thread::available_parallelism()
        .map_or(2, |n| n.get() / 2)
        .clamp(1, 16)
}

/// Run `jobs` on [`sim_threads`] threads, results in order.
pub(crate) fn par_map<T: Send, F: Fn(usize) -> T + Sync>(n: usize, f: F) -> Vec<T> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let slots: Vec<Mutex<Option<T>>> = (0..n).map(|_| Mutex::new(None)).collect();
    std::thread::scope(|s| {
        for _ in 0..sim_threads().min(n.max(1)) {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if i >= n {
                        break;
                    }
                    let r = f(i);
                    *slots[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
                }
            });
        }
    });
    slots
        .into_iter()
        .map(|s| {
            s.into_inner()
                .unwrap_or_else(|e| e.into_inner())
                .expect("every job ran")
        })
        .collect()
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

/// One channel's running circuit.
#[derive(Clone, Debug)]
pub(crate) struct Channel {
    solver: SolverLane,
    rs: Resampler,
    source_drive: Option<Box<SourceDrive>>,
    stage_drive_envelope: f64,
    /// The follow's gain, delayed by the latency (ring).
    ring: Vec<f64>,
    ring_pos: usize,
    /// Upstream device latency when the volume precedes a digital input layer.
    input_gain: Vec<f64>,
    input_gain_pos: usize,
    /// Position in the hum table ([`Hum`]).
    hum_pos: f64,
}

#[derive(Clone, Debug)]
struct SolverLane {
    amp: Amp,
    rest: Arc<Snapshot>,
    recovery: Option<Recovery>,
    rendered: f64,
    rest_output: f64,
    fade_len: usize,
    credit: f64,
    refill: f64,
    reserve: f64,
    /// The hard cap over recent solver samples ([`work_cap`]).
    work_cap: WorkCap,
    overload_credit: f64,
    overload_drive: OverloadDrive,
    overload_refill: f64,
    overload_limited: bool,
    failed: u64,
    skipped: u64,
    resets: u64,
}

/// Running totals a circuit stage publishes for the app, shared by every
/// circuit of one chain ([`CircuitStage::share_counts`]). Written with
/// relaxed atomics on the audio thread after each block.
#[derive(Debug, Default)]
pub struct CircuitCounts {
    clipped: std::sync::atomic::AtomicU64,
    fallback: std::sync::atomic::AtomicU64,
    cap_denials: std::sync::atomic::AtomicU64,
}

impl CircuitCounts {
    pub fn totals(&self) -> CircuitTotals {
        use std::sync::atomic::Ordering::Relaxed;
        CircuitTotals {
            clipped: self.clipped.load(Relaxed),
            fallback: self.fallback.load(Relaxed),
            cap_denials: self.cap_denials.load(Relaxed),
        }
    }

    fn add(&self, delta: CircuitTotals) {
        use std::sync::atomic::Ordering::Relaxed;
        if delta.clipped > 0 {
            self.clipped.fetch_add(delta.clipped, Relaxed);
        }
        if delta.cap_denials > 0 {
            self.cap_denials.fetch_add(delta.cap_denials, Relaxed);
        }
        if delta.fallback > 0 {
            self.fallback.fetch_add(delta.fallback, Relaxed);
        }
    }
}

/// Solver samples a chain's circuits rendered at the clip
/// ([`SolveStats::clipped`]) and without a converged solve
/// ([`SolveStats::failed`] plus [`SolveStats::skipped`]): the bounded
/// overload estimate near a rail, else the held sample or a short fade.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CircuitTotals {
    pub clipped: u64,
    pub fallback: u64,
    pub cap_denials: u64,
}

impl CircuitTotals {
    fn of(stats: SolveStats) -> Self {
        Self {
            clipped: stats.clipped,
            fallback: stats.failed + stats.skipped,
            cap_denials: stats.cap_denials,
        }
    }

    /// The counts since `before`; a reset that cleared the solver's own
    /// counts starts them again from zero.
    pub fn since(self, before: Self) -> Self {
        let step = |now: u64, then: u64| now.checked_sub(then).unwrap_or(now);
        Self {
            clipped: step(self.clipped, before.clipped),
            fallback: step(self.fallback, before.fallback),
            cap_denials: step(self.cap_denials, before.cap_denials),
        }
    }
}

/// How a stage's solves went since its build, every channel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SolveStats {
    /// Samples solved at the full step, by two and by four substeps, and
    /// steps over two to four samples (after skipped ones).
    pub full: u64,
    pub halves: u64,
    pub quarters: u64,
    pub supers: u64,
    /// Samples whose output was held: no attempt converged, or skipped
    /// with the budget spent.
    pub failed: u64,
    pub skipped: u64,
    pub cap_denials: u64,
    /// Entries into signal recovery, excluding explicit stage resets.
    pub resets: u64,
    /// Newton iterations in all, and the most one sample took.
    pub iters: u64,
    pub max_iter: usize,
    /// Solver samples at the clip ([`se_triode::Stats::clipped`]).
    pub clipped: u64,
}

impl Channel {
    fn render_channel(
        &mut self,
        built: &Built,
        calibration: Calibration,
        gain: &mut Option<(f64, f64, f64)>,
        data: &mut [f64],
    ) {
        let frame_time = built.output_rate.recip();
        for (frame, sample) in data.iter_mut().enumerate() {
            let (gin, gout) = self.next_gain(gain);
            let input = *sample * calibration.input;
            if self.source_drive.is_some() {
                let drive = self.feedback_drive(frame, input * gin, frame_time);
                self.solver.set_overload_drive(drive);
            }
            *sample = self.out(built, input, gin, gout) * calibration.output;
        }
    }

    fn copy_line_history(&mut self, other: &Self) -> bool {
        if self.ring.len() != other.ring.len()
            || self.input_gain.len() != other.input_gain.len()
            || !self.solver.inherit_line(&other.solver)
        {
            return false;
        }
        self.rs.copy_from(&other.rs);
        self.ring.copy_from_slice(&other.ring);
        self.ring_pos = other.ring_pos;
        self.input_gain.copy_from_slice(&other.input_gain);
        self.input_gain_pos = other.input_gain_pos;
        self.hum_pos = other.hum_pos;
        true
    }

    pub(crate) fn new(b: &Built) -> Self {
        let mut amp = b.amp.clone();
        amp.restore(&b.rest);
        if let Amp::SsFeedback(feedback) = &mut amp {
            feedback.set_playback_rate(b.output_rate, b.circuit_rate);
        }
        amp.require_full_residual(false);
        amp.clear_stats();
        let rs = b.rest_rs.clone();
        let lat = rs.latency_frames();
        let reserve = BUDGET * RESERVE_S * b.circuit_rate;
        let rest_output = amp.held();
        Self {
            solver: SolverLane {
                amp,
                rest: Arc::clone(&b.rest),
                recovery: None,
                rendered: rest_output,
                rest_output,
                fade_len: Recovery::fade_len(b.circuit_rate),
                credit: reserve,
                refill: BUDGET,
                reserve,
                work_cap: if matches!(&b.amp, Amp::SsFeedback(_)) {
                    WorkCap::feedback()
                } else {
                    WorkCap::new()
                },
                overload_credit: 0.0,
                overload_drive: OverloadDrive::None,
                overload_refill: FEEDBACK_OVERLOAD_SHARE / (FEEDBACK_EVAL_S * b.circuit_rate),
                overload_limited: false,
                failed: 0,
                skipped: 0,
                resets: 0,
            },
            rs,
            source_drive: matches!(&b.amp, Amp::SsFeedback(_)).then(|| {
                Box::new(SourceDrive {
                    envelope: 0.0,
                    frames: 0,
                    qualified: [0; FEEDBACK_SOURCE_FRAMES / 64],
                })
            }),
            stage_drive_envelope: 0.0,
            ring: vec![1.0; lat + 1],
            ring_pos: 0,
            input_gain: Vec::new(),
            input_gain_pos: 0,
            hum_pos: b.rest_hum_pos,
        }
    }

    /// One output-rate sample through the resampling and the circuit.
    #[inline]
    pub(crate) fn tick(&mut self, x: f64) -> f64 {
        let Self { solver, rs, .. } = self;
        rs.tick(x, |u| solver.sample(u))
    }

    #[inline]
    fn next_gain(&mut self, control: &mut Option<(f64, f64, f64)>) -> (f64, f64) {
        let Some((gain, target, coef)) = control else {
            return (1.0, 1.0);
        };
        *gain += (*target - *gain) * *coef;
        let input = if let Some(delayed) = self.input_gain.get_mut(self.input_gain_pos) {
            let old = std::mem::replace(delayed, *gain);
            self.input_gain_pos = (self.input_gain_pos + 1) % self.input_gain.len();
            old
        } else {
            *gain
        };
        self.ring_pos = (self.ring_pos + 1) % self.ring.len();
        let output = std::mem::replace(&mut self.ring[self.ring_pos], input);
        (input, output)
    }

    /// No work cap ([`work_cap`]): build-time renders that measure the
    /// path, not playback.
    pub(crate) fn lift_work_cap(&mut self) {
        self.solver.work_cap.unlimited();
    }

    /// No budget (build-time simulations that are not playback's).
    pub(crate) fn unlimited(&mut self) {
        self.solver.refill = 1e9;
        self.solver.reserve = 1e18;
        self.solver.credit = self.solver.reserve;
        self.solver.work_cap.unlimited();
        self.solver.overload_refill = 0.0;
    }

    /// One output sample of the stage: `x` driven by `gin`, the output's
    /// signal (the output less the circuit's own hum) divided by `gout`,
    /// the hum kept at its level, then clamped to the bound (module docs).
    /// Every non-finite input or output is 0. Real-time safe.
    #[inline]
    pub(crate) fn out(&mut self, b: &Built, x: f64, gin: f64, gout: f64) -> f64 {
        let x = if x.is_finite() { x } else { 0.0 };
        let y = self.tick(limit_source(x * gin, b.source_scale));
        self.finish_sample(b, y, gout)
    }

    #[inline]
    fn finish_sample(&mut self, b: &Built, y: f64, gout: f64) -> f64 {
        let y = match &b.hum {
            Some(h) => {
                let hum = h.at(self.hum_pos);
                self.hum_pos += h.step;
                if self.hum_pos >= HUM_TABLE as f64 {
                    self.hum_pos -= HUM_TABLE as f64;
                }
                (y - hum) / gout + hum
            }
            None => y / gout,
        };
        if y.is_finite() {
            y.clamp(-b.bound, b.bound)
        } else {
            0.0
        }
    }

    /// Back to the built rest, the follow's delay line at the drive gain
    /// `g` it runs at now.
    fn reset_to(&mut self, b: &Built, g: f64) {
        self.solver.reset();
        if let Some(source) = &mut self.source_drive {
            source.envelope = 0.0;
            source.frames = 0;
        }
        self.stage_drive_envelope = 0.0;
        self.rs.copy_from(&b.rest_rs);
        self.ring.fill(g);
        self.hum_pos = b.rest_hum_pos;
    }

    #[inline]
    fn feedback_drive(&mut self, frame: usize, input: f64, frame_time: f64) -> OverloadDrive {
        let stage = observe_overload(input, frame_time, &mut self.stage_drive_envelope);
        if input.is_finite() && input.abs() >= FEEDBACK_HARD_DRIVE {
            // Actual hard drive at the circuit jack is sufficient evidence
            // to budget its work before reconstruction reaches the rails.
            // Seed the same envelope so adjacent troughs retain the limit.
            self.stage_drive_envelope = self
                .stage_drive_envelope
                .max(2.0 * FEEDBACK_OVERLOAD_ATTACK_S);
            return OverloadDrive::Hard;
        }
        // A series preamp can blunt sustained source peaks before the power stage.
        if self
            .source_drive
            .as_ref()
            .is_some_and(|s| s.qualified_at(frame))
        {
            OverloadDrive::Source
        } else if stage {
            OverloadDrive::Stage
        } else {
            OverloadDrive::None
        }
    }
}

/// Accumulate drive above threshold before reconstructing solver samples.
/// The rate of change scales with the distance from threshold, so a brief
/// crest stores little time and sustained drive can bridge a bass trough.
#[inline]
fn observe_overload(input: f64, frame_time: f64, envelope: &mut f64) -> bool {
    let release = frame_time * FEEDBACK_OVERLOAD_RELEASE;
    let level = if input.is_finite() { input.abs() } else { 0.0 };
    if level > FEEDBACK_OVERDRIVE {
        let attack = (2.0 * (level / FEEDBACK_OVERDRIVE - 1.0)).min(1.0);
        *envelope = (*envelope + frame_time * attack).min(FEEDBACK_OVERLOAD_ENVELOPE_MAX_S);
    } else {
        *envelope = (*envelope - release * (1.0 - level / FEEDBACK_OVERDRIVE)).max(0.0);
    }
    *envelope >= FEEDBACK_OVERLOAD_ATTACK_S
}

/// A class AB solve's units for the cap ([`work_cap`]): its evaluations,
/// and [`work_cap::FEEDBACK_CLIP_UNITS`] more when it took the near-rail
/// steps.
#[inline]
fn work_units(used: usize, damped: bool) -> usize {
    used + if damped {
        work_cap::FEEDBACK_CLIP_UNITS
    } else {
        0
    }
}

impl SolverLane {
    #[inline]
    fn set_overload_drive(&mut self, drive: OverloadDrive) {
        self.overload_drive = drive;
        if drive == OverloadDrive::None {
            self.overload_limited = false;
            self.overload_credit = 0.0;
        }
    }

    #[inline]
    fn sample(&mut self, input: f64) -> f64 {
        self.sample_at_rail(input, None)
    }

    /// A feedback lane borrows only evaluations its own callback saved.
    #[inline]
    fn begin_callback(&mut self) {
        if let Amp::SsFeedback(amp) = &mut self.amp {
            amp.begin_callback();
        }
    }

    #[inline]
    fn sample_at_rail(&mut self, input: f64, rail: Option<[f64; 2]>) -> f64 {
        self.credit = (self.credit + self.refill).min(self.reserve);
        if let Amp::SsFeedback(amp) = &mut self.amp {
            let limited = self.overload_refill != 0.0
                && self.overload_drive != OverloadDrive::None
                && (self.overload_limited || self.overload_drive.starts_limit(amp, input, rail));
            self.overload_limited = limited;
            let cap = amp.lane_cap();
            let mut work_limit = usize::MAX;
            if limited {
                // Refill in solver samples, including through zero crossings.
                // One ordinary attempt is the most that can carry into a
                // callback. Admit whole attempts and enforce the ceiling
                // even if a rail transition or normal retry asks for more.
                self.overload_credit =
                    (self.overload_credit + self.overload_refill).min(ss_feedback::ITER as f64);
                work_limit = cap;
            } else {
                self.overload_credit = 0.0;
            }
            if (limited && self.overload_credit < work_limit as f64)
                || (self.credit <= 0.0 && !amp.normal_retry_due())
                || !self.work_cap.admit_feedback()
            {
                self.skipped += 1;
                self.work_cap.record(0);
                return amp.skipped(input, rail);
            }
            let (y, used, damped) = amp.tick_normalized(input, rail, cap, work_limit);
            if limited {
                self.overload_credit -= used as f64;
            }
            self.credit = amp.spend_credit(self.credit, used);
            #[cfg(feature = "classab-research-solver")]
            let damped = damped && !self.work_cap.research_unweighted();
            self.work_cap.record(work_units(used, damped));
            return y.unwrap_or_else(|| amp.held());
        }

        let y = if self.credit <= 0.0 || !self.work_cap.admits() {
            self.skipped += 1;
            self.work_cap.record(0);
            self.begin_recovery();
            if rail.is_none() {
                self.amp.skipped_local_supply();
            }
            None
        } else {
            let drive = self
                .recovery
                .as_mut()
                .map_or(input, |r| r.drive(input, self.fade_len));
            let cap = self.amp.iter_cap();
            let (y, used) = self.amp.step_with_rail(drive, 1, cap, ATTEMPTS * cap, rail);
            self.credit -= used as f64;
            self.work_cap.record(used);
            if y.is_none() {
                self.failed += 1;
                self.begin_recovery();
            }
            y
        };
        if self.recovery.is_none() {
            self.rendered = y.unwrap_or(self.rendered);
        } else {
            let clean = y.map(|v| v - self.rest_output);
            let output = Recovery::render(&mut self.recovery, clean, self.fade_len);
            self.rendered = output + self.rest_output;
            if self.recovery.is_none() {
                self.amp.require_full_residual(false);
            }
        }
        self.rendered
    }

    fn begin_recovery(&mut self) {
        self.amp.recover_signal(&self.rest);
        self.resets += u64::from(self.recovery.is_none());
        self.set_recovery(Some(Recovery::begin(
            self.recovery,
            self.rendered - self.rest_output,
            self.fade_len,
        )));
    }

    fn set_recovery(&mut self, recovery: Option<Recovery>) {
        if self.recovery.is_some() != recovery.is_some() {
            self.amp.require_full_residual(recovery.is_some());
        }
        self.recovery = recovery;
    }

    /// Back to the state a fresh build starts from ([`Channel::new`]).
    fn reset(&mut self) {
        self.amp.restore(&self.rest);
        self.set_recovery(None);
        self.amp.require_full_residual(false);
        self.rendered = self.rest_output;
        self.credit = self.reserve;
        self.work_cap.clear();
        self.overload_credit = 0.0;
        self.overload_limited = false;
        self.overload_drive = OverloadDrive::None;
    }
}

/// The follow's running state (module docs, "Drive follow").
#[derive(Clone, Debug)]
struct Follow {
    plan: FollowPlan,
    target: f64,
    g: f64,
    coef: f64,
}

#[derive(Clone, Debug)]
struct RectifiedIdentity {
    model: SeTriodeCircuit,
    load: LoadRef,
    rate: f64,
}

impl RectifiedIdentity {
    fn can_inherit(&self, old: &Self) -> bool {
        // Supply and drive edits keep the same physical audio-path state
        // variables. Keep the new supply's component coefficients.
        self.rate == old.rate
            && self.load == old.load
            && SeTriodeCircuit {
                supply: old.model.supply,
                drive_v: old.model.drive_v,
                ..self.model
            } == old.model
    }
}

/// The harmonics stage's circuit at the output rate, every channel.
#[derive(Clone, Debug)]
pub struct CircuitStage {
    built: Arc<Built>,
    chans: Vec<Channel>,
    follow: Option<Follow>,
    bound: f64,
    latency: usize,
    calibration: Calibration,
    rectified_layers: Option<RectifiedIdentity>,
    shared_rail_channels: usize,
    feedback_worker: class_ab::Worker,
    /// The stereo Class AB lanes' coupling ([`class_ab`]).
    class_ab: Option<Box<class_ab::ClassAb>>,
    class_ab_at_floor: bool,
    line_worker: line_worker::Worker,
    /// The chain's shared totals, and this stage's own counts already in
    /// them.
    counts: Arc<CircuitCounts>,
    reported: CircuitTotals,
}

impl CircuitStage {
    pub(crate) fn new_wired(
        circuit: &HarmonicsCircuit,
        load: &LoadRef,
        downstream_input: Option<&LoadRef>,
        follow: Option<audivane_protocol::DriveFollow>,
        rate: f64,
        channels: usize,
        chassis_channels: usize,
    ) -> Result<Self, String> {
        let analyzer = HarmonicsAnalysisConfig {
            enabled: true,
            dc_block: true,
            system: None,
            layers: Vec::new(),
            output_stage: None,
            volume_position: None,
            drive_follows_volume: follow,
        };
        let plan = follow_plan(&analyzer);
        let gains = gain_range(plan);
        let shared = chassis_channels > 1
            && match &circuit.model {
                CircuitModel::PpTriode(_)
                | CircuitModel::PpPentode(_)
                | CircuitModel::SsFeedback(_) => true,
                CircuitModel::SeTriode(amp) => {
                    amp.supply.kind != audivane_protocol::circuit::SupplyKind::Regulated
                }
                CircuitModel::LineStage(amp) => {
                    amp.supply.kind != audivane_protocol::circuit::SupplyKind::Regulated
                }
                CircuitModel::MosfetFollower(amp) => !amp.supply.regulated,
            };
        if shared && channels > 2 {
            return Err("a shared circuit supply supports at most two playback channels".into());
        }
        let built = if shared {
            circuit.validate()?;
            let key = format!("chassis:{chassis_channels}|{:?}", circuit.model);
            built_with(
                &key,
                load,
                rate,
                circuit.selected_rate(rate)?,
                gains,
                true,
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
                    CircuitModel::SsFeedback(model) => ss_feedback::FeedbackAmp::new_for_chassis(
                        *model,
                        load,
                        rate,
                        chassis_channels,
                    )
                    .map(|amp| Amp::SsFeedback(Box::new(amp))),
                    CircuitModel::MosfetFollower(model) => {
                        mosfet::Amp::new_for_chassis(model, load, rate, chassis_channels)
                            .map(|amp| Amp::Mosfet(Box::new(amp)))
                    }
                },
            )?
        } else if let (
            Some(line),
            CircuitModel::MosfetFollower(power),
            Some(LoadRef::Resistor { ohm }),
        ) = (&circuit.line_input, &circuit.model, downstream_input)
        {
            let key = format!("connected|{line:?}|{power:?}|input_ohm={ohm}");
            built_with(
                &key,
                load,
                rate,
                circuit.selected_rate(rate)?,
                gains,
                true,
                |load, rate| {
                    Ok(Amp::ConnectedPair(Box::new(
                        connected_pair::Amp::new_with_input(line, power, load, rate, Some(*ohm))?,
                    )))
                },
            )?
        } else {
            built(circuit, load, rate, gains)?
        };
        let mut stage = Self::from_built(built, plan, rate, channels, None);
        stage.class_ab_at_floor = stage.has_feedback()
            && circuit
                .tier_rate(rate, circuit.model.min_solver_rate())
                .is_ok_and(|(floor, _)| stage.circuit_rate() <= floor);
        stage.shared_rail_channels = if shared { chassis_channels } else { 1 };
        stage.new_class_ab();
        stage.calibrate_jacks(Some(1.0), Some(1.0));
        Ok(stage)
    }

    pub(crate) fn new_rectified_layers(
        config: &HarmonicsAnalysisConfig,
        model: &SeTriodeCircuit,
        rate: f64,
        channels: usize,
    ) -> Result<Self, String> {
        let plan = follow_plan(config);
        let load = load_ref(config);
        let b = built_rectified_set(model, &load, rate, gain_range(plan))?;
        let identity = RectifiedIdentity {
            model: *model,
            load,
            rate,
        };
        Ok(Self::from_built(b, plan, rate, channels, Some(identity)))
    }

    fn from_built(
        b: Arc<Built>,
        plan: Option<FollowPlan>,
        rate: f64,
        channels: usize,
        rectified_layers: Option<RectifiedIdentity>,
    ) -> Self {
        let chans: Vec<Channel> = (0..channels).map(|_| Channel::new(&b)).collect();
        let latency = chans.first().map_or(0, |c| c.rs.latency_frames());
        let follow = plan.map(|p| Follow {
            plan: p,
            target: p.start,
            g: p.start,
            coef: 1.0 - (-1.0 / (FOLLOW_RAMP_S * rate)).exp(),
        });
        let mut s = Self {
            bound: b.bound,
            built: b,
            chans,
            follow,
            latency,
            calibration: Calibration::default(),
            rectified_layers,
            shared_rail_channels: 1,
            feedback_worker: Default::default(),
            class_ab: None,
            class_ab_at_floor: false,
            line_worker: Default::default(),
            counts: Default::default(),
            reported: CircuitTotals::default(),
        };
        if let Some(f) = &s.follow {
            let g = f.g;
            for c in &mut s.chans {
                c.ring.fill(g);
            }
        }
        s
    }

    pub(crate) fn is_rectified_set(&self) -> bool {
        self.rectified_layers.is_some()
            || (self.shared_rail_channels > 1 && matches!(self.built.amp, Amp::SeTriode(_)))
    }

    pub(crate) fn inherit_rectified_state(&mut self, old: &Self) {
        let identities = self
            .rectified_layers
            .as_ref()
            .zip(old.rectified_layers.as_ref());
        let same_calibration = Arc::ptr_eq(&self.built, &old.built);
        let compatible_chassis = self.rectified_layers.is_none()
            && old.rectified_layers.is_none()
            && same_calibration
            && self.calibration == old.calibration
            && self.follow.as_ref().map(|f| f.plan) == old.follow.as_ref().map(|f| f.plan)
            && self.chans.len() == old.chans.len();
        if !compatible_chassis && !identities.is_some_and(|(new, old)| new.can_inherit(old)) {
            return;
        }
        if let (Some(next), Some(previous)) = (&mut self.follow, &old.follow) {
            next.g = previous.g.clamp(next.plan.lo, next.plan.hi);
        }
        for (next, previous) in self.chans.iter_mut().zip(&old.chans) {
            if let (Amp::SeTriode(new), Amp::SeTriode(old)) =
                (&mut next.solver.amp, &previous.solver.amp)
            {
                let shift = (old.mains_phase() - new.mains_phase()) / std::f64::consts::TAU;
                new.inherit_shared_rail(old);
                next.hum_pos = if same_calibration {
                    previous.hum_pos
                } else {
                    (next.hum_pos + shift * HUM_TABLE as f64).rem_euclid(HUM_TABLE as f64)
                };
            }
            next.rs.copy_from(&previous.rs);
            next.solver.set_recovery(previous.solver.recovery);
            next.solver.rendered = previous.solver.rendered;
            next.solver.credit = previous.solver.credit;
            next.solver
                .work_cap
                .inherit_history(&previous.solver.work_cap);
            if compatible_chassis
                || self
                    .follow
                    .as_ref()
                    .zip(old.follow.as_ref())
                    .is_some_and(|(next, old)| next.g == old.g)
            {
                next.ring.copy_from_slice(&previous.ring);
                next.ring_pos = previous.ring_pos;
                if next.input_gain.len() == previous.input_gain.len() {
                    next.input_gain.copy_from_slice(&previous.input_gain);
                    next.input_gain_pos = previous.input_gain_pos;
                }
            }
        }
    }

    pub fn latency_frames(&self) -> usize {
        self.latency
    }

    /// The certified (probed, module docs) peak gain, linear.
    pub fn bound(&self) -> f64 {
        self.bound
    }

    /// The circuit's run rate, Hz.
    pub fn circuit_rate(&self) -> f64 {
        self.built.circuit_rate
    }

    /// Native (input, signed output) peak voltages for 0 dBFS in the solver's units.
    /// The output sign is the physical polarity relative to the input.
    pub fn native_voltage_reference(&self) -> (f64, f64) {
        match &self.built.amp {
            Amp::ConnectedPair(a) => a.jack_calibration(),
            Amp::SeTriode(a) => a.jack_calibration(),
            Amp::PpTriode(a) => a.jack_calibration(),
            Amp::PpPentode(a) => a.jack_calibration(),
            Amp::SsFeedback(_) => (ss_feedback::DRIVE_V, ss_feedback::SPEAKER_V),
            Amp::Mosfet(a) => a.jack_calibration(),
            Amp::LineStage(a) => a.jack_calibration(),
        }
    }

    pub(crate) fn has_mains_hum(&self) -> bool {
        self.built.hum.is_some()
    }

    /// Idle waveform measured at build time, in output volts at a sample
    /// offset from reset. The fitter subtracts this coherent baseline.
    pub(crate) fn fit_idle_sample(&self, sample: usize) -> f64 {
        self.built.hum.as_ref().map_or(0.0, |hum| {
            let phase =
                (self.built.rest_hum_pos + sample as f64 * hum.step).rem_euclid(HUM_TABLE as f64);
            hum.at(phase) * self.calibration.output
        })
    }

    /// The solver's counts over every channel since the build.
    pub fn solve_stats(&self) -> SolveStats {
        self.chans.iter().fold(SolveStats::default(), |a, c| {
            let s = c.solver.amp.stats();
            SolveStats {
                full: a.full + s.full,
                halves: a.halves + s.halves,
                quarters: a.quarters + s.quarters,
                supers: a.supers + s.supers,
                failed: a.failed
                    + c.solver.failed
                    + match &c.solver.amp {
                        Amp::SsFeedback(_) => s.held,
                        _ => 0,
                    },
                skipped: a.skipped + c.solver.skipped,
                cap_denials: a.cap_denials + c.solver.work_cap.denials,
                resets: a.resets + c.solver.resets,
                iters: a.iters + s.iters,
                max_iter: a.max_iter.max(s.max_iter),
                clipped: a.clipped + s.clipped,
            }
        })
    }

    #[cfg(test)]
    pub(crate) fn solve_iters_by_lane(&self) -> impl Iterator<Item = u64> + '_ {
        self.chans.iter().map(|ch| ch.solver.amp.stats().iters)
    }

    #[cfg(test)]
    pub(crate) fn work_units_by_lane(&self) -> impl Iterator<Item = u64> + '_ {
        self.chans.iter().map(|c| c.solver.work_cap.total)
    }

    /// Rail voltage for offline supply identification, read after a block.
    pub(crate) fn fit_rail_voltage(&self) -> Option<f64> {
        match &self.chans.first()?.solver.amp {
            Amp::SeTriode(amp) => amp.supply_voltage(),
            Amp::PpTriode(amp) => Some(amp.supply_voltage()),
            Amp::PpPentode(amp) => Some(amp.supply_voltage()),
            Amp::LineStage(amp) => amp.supply_voltage(),
            Amp::Mosfet(amp) => amp
                .supply_voltage()
                .map(|[pos, neg]| (pos.abs() + neg.abs()) / 2.0),
            Amp::SsFeedback(amp) => {
                let [pos, neg] = amp.rail();
                Some((pos + neg) / 2.0)
            }
            Amp::ConnectedPair(_) => None,
        }
    }

    /// The drive offset now, dB (`None`: the follow is off).
    pub fn drive_offset_db(&self) -> Option<f64> {
        self.follow.as_ref().map(|f| lin_to_db(f.g))
    }

    /// Set the effective master volume, dB (module docs, "Drive follow").
    /// Real-time safe: a store.
    pub fn set_master_volume_db(&mut self, volume_db: f64) {
        if let Some(f) = &mut self.follow
            && volume_db.is_finite()
        {
            let o = volume_db - f.plan.reference_db;
            f.target = db_to_lin(o).clamp(f.plan.lo, f.plan.hi);
        }
    }

    /// Delay input drive updates by the input path's latency. Called at build.
    pub(crate) fn delay_input_gain(&mut self, frames: usize) {
        if let Some(f) = &self.follow {
            for c in &mut self.chans {
                c.input_gain = vec![f.g; frames];
            }
        }
    }

    pub(crate) fn prepare_feedback_source(&mut self, source: &[&mut [f64]], scale: SourceScale) {
        if self.has_feedback() {
            let frame_time = self.built.output_rate.recip();
            let frames = source
                .iter()
                .take(self.chans.len())
                .map(|data| data.len())
                .max()
                .unwrap_or(0);
            for (i, ch) in self.chans.iter_mut().enumerate() {
                if let Some(drive) = &mut ch.source_drive {
                    let input = source.get(i).map_or(&[][..], |data| &data[..]);
                    drive.prepare(input, frames, frame_time, scale);
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn feedback_borrow_ledgers(&self) -> Vec<usize> {
        self.chans
            .iter()
            .filter_map(|channel| match &channel.solver.amp {
                Amp::SsFeedback(amp) => Some(amp.borrow_ledger()),
                _ => None,
            })
            .collect()
    }

    pub(crate) fn class_ab_at_floor(&self) -> bool {
        self.class_ab_at_floor
    }

    pub(crate) fn set_class_ab_work_cap(&mut self, level: audivane_protocol::ipc::ClassAbWorkCap) {
        if self.class_ab_at_floor {
            for channel in &mut self.chans {
                channel.solver.work_cap.set_feedback_level(level);
            }
        }
    }

    pub(crate) fn has_feedback(&self) -> bool {
        matches!(&self.built.amp, Amp::SsFeedback(_))
    }

    pub(crate) fn has_adaptive_feedback(&self) -> bool {
        self.chans
            .first()
            .is_some_and(|channel| channel.solver.adaptive_feedback())
    }

    pub(crate) fn feedback_overload_rendering(&self) -> bool {
        matches!(&self.built.amp, Amp::SsFeedback(_))
            && self
                .chans
                .iter()
                .any(|channel| channel.solver.feedback_rail_work_limited())
    }

    /// Every channel in place. Real-time safe.
    pub fn process(&mut self, chans: &mut [&mut [f64]]) {
        self.process_with_circuit_workers(chans, true);
    }

    pub(crate) fn process_with_circuit_workers(
        &mut self,
        chans: &mut [&mut [f64]],
        allow_circuit_workers: bool,
    ) {
        for channel in &mut self.chans {
            channel.solver.begin_callback();
        }
        self.render(chans, allow_circuit_workers);
        for channel in &mut self.chans {
            if let Some(source) = &mut channel.source_drive {
                source.frames = 0;
            }
        }
        self.publish_counts();
    }

    /// Share `counts` with this stage (off the audio thread): its clip and
    /// fallback counts from now on add to them.
    pub(crate) fn share_counts(&mut self, counts: &Arc<CircuitCounts>) {
        self.counts = counts.clone();
        self.reported = CircuitTotals::of(self.solve_stats());
    }

    /// Add the counts since the last call to the shared totals. Real-time
    /// safe.
    fn publish_counts(&mut self) {
        let now = CircuitTotals::of(self.solve_stats());
        self.counts.add(now.since(self.reported));
        self.reported = now;
    }

    fn render(&mut self, chans: &mut [&mut [f64]], allow_circuit_workers: bool) {
        if self.shares_channel_state() {
            match chans {
                [left, right, ..] => self.process_shared_rail(left, right),
                [left] => self.process_shared_rail(left, &mut []),
                [] => {}
            }
            return;
        }
        let b = &self.built;
        let mut g0 = self.follow.as_ref().map(|f| (f.g, f.target, f.coef));
        if allow_circuit_workers
            && self
                .line_worker
                .render(b, &mut self.chans, chans, self.calibration, &mut g0)
        {
            if let (Some(f), Some((gain, ..))) = (&mut self.follow, g0) {
                f.g = gain;
            }
            return;
        }
        let mut g_end = g0.map(|g| g.0);
        for (ch, data) in self.chans.iter_mut().zip(chans.iter_mut()) {
            let mut g = g0;
            ch.render_channel(b, self.calibration, &mut g, data);
            if let Some((g, ..)) = g {
                g_end = Some(g);
            }
        }
        if let (Some(f), Some(g)) = (&mut self.follow, g_end) {
            f.g = g;
        }
    }

    /// No work cap on any channel ([`Channel::lift_work_cap`]).
    pub(crate) fn lift_work_cap(&mut self) {
        for channel in &mut self.chans {
            channel.lift_work_cap();
        }
    }

    /// Back to the state a fresh build at the current settings starts
    /// from: the follow's gain at its target, every channel at rest.
    pub fn reset(&mut self) {
        let b = self.built.clone();
        let g = self.follow.as_mut().map_or(1.0, |f| {
            f.g = f.target;
            f.g
        });
        for c in &mut self.chans {
            c.reset_to(&b, g);
            c.input_gain.fill(g);
            c.input_gain_pos = 0;
        }
        if let Some(class_ab) = &mut self.class_ab {
            class_ab.reset(&mut self.chans[0].solver);
        }
        self.reported = CircuitTotals::of(self.solve_stats());
    }

    /// One single-channel stage per channel (bit for bit as this one).
    pub fn split_channels(&mut self) -> Vec<CircuitStage> {
        if self.shares_channel_state() {
            return Vec::new();
        }
        std::mem::take(&mut self.chans)
            .into_iter()
            .map(|c| CircuitStage {
                built: self.built.clone(),
                chans: vec![c],
                follow: self.follow.clone(),
                bound: self.bound,
                latency: self.latency,
                calibration: self.calibration,
                rectified_layers: self.rectified_layers.clone(),
                shared_rail_channels: 1,
                feedback_worker: Default::default(),
                class_ab: None,
                class_ab_at_floor: self.class_ab_at_floor,
                line_worker: Default::default(),
                counts: self.counts.clone(),
                reported: CircuitTotals::default(),
            })
            .map(|mut stage| {
                stage.reported = CircuitTotals::of(stage.solve_stats());
                stage
            })
            .collect()
    }

    pub(crate) fn calibrate_jacks(&mut self, input_ref: Option<f64>, output_ref: Option<f64>) {
        if input_ref.is_some() || output_ref.is_some() {
            self.calibration = Calibration::new(&self.built.amp, input_ref, output_ref);
            self.bound *= self.calibration.output.abs();
        }
    }

    pub(crate) fn calibrated_gain(&self) -> f64 {
        (self.calibration.input * self.calibration.output).abs()
    }

    /// Keep the completed line-jack history across edits with the same
    /// netlists, voltage references, and conversion boundary.
    pub(crate) fn inherit_line_state(&mut self, old: &Self) {
        if !Arc::ptr_eq(&self.built, &old.built)
            || self.calibration != old.calibration
            || self.calibration == Calibration::default()
            || self.follow.as_ref().map(|f| f.plan) != old.follow.as_ref().map(|f| f.plan)
        {
            return;
        }
        for (next, previous) in self.chans.iter_mut().zip(&old.chans) {
            if next.copy_line_history(previous)
                && let (Some(a), Some(b)) = (&mut self.follow, &old.follow)
            {
                a.g = b.g.clamp(a.plan.lo, a.plan.hi);
            }
        }
    }
}

impl SolverLane {
    fn inherit_line(&mut self, old: &Self) -> bool {
        let (Amp::LineStage(a), Amp::LineStage(b)) = (&mut self.amp, &old.amp) else {
            return false;
        };
        a.inherit_state(b);
        self.set_recovery(old.recovery);
        self.rendered = old.rendered;
        self.credit = old.credit;
        self.work_cap.clone_from(&old.work_cap);
        true
    }
}

#[cfg(test)]
pub(super) mod calibration_tests {
    use super::*;
    use crate::harmonics_circuit::line_stage;
    use audivane_protocol::circuit::{LINE_STAGE_REFERENCE, LineLoad};

    #[test]
    fn voltage_references_recover_signed_loaded_gain() {
        let load = Load::from_ref(&LoadRef::Archetype {
            id: "ported_2way_8".into(),
        })
        .unwrap();
        let volts = |ohm| {
            let config = audivane_protocol::circuit::LineStageCircuit {
                load: LineLoad::Resistor { ohm },
                ..LINE_STAGE_REFERENCE
            };
            let amp = Amp::LineStage(Box::new(
                line_stage::Amp::new(&config, &load, 192_000.0).unwrap(),
            ));
            let scale = Calibration::new(&amp, Some(2.0), Some(4.0));
            scale.input * scale.output
        };
        let high_load = volts(100_000.0);
        let low_load = volts(1_000.0);
        assert!(
            high_load < low_load && low_load < 0.0,
            "{high_load} {low_load}"
        );
        assert!(
            high_load.abs() > 2.0 * low_load.abs(),
            "{high_load} {low_load}"
        );
    }

    /// Compare playback calibrated in actual secondary volts to the
    /// corresponding native solver's primary-referred load waveform.
    pub(in crate::harmonics_circuit) fn check_set_speaker_tap(
        mut config: audivane_protocol::HarmonicsConfig,
        input_v_peak: f64,
        turns: f64,
        mut primary_at: impl FnMut(f64) -> f64,
    ) {
        use crate::{Stage, harmonics::Harmonics};
        let rate = 192_000.0;
        let output_v_peak = 8.0;
        for device in &mut config.devices {
            match &mut device.kind {
                audivane_protocol::HarmonicsDeviceKind::Source => {
                    device.outputs[0].nominal_peak_v = input_v_peak;
                }
                audivane_protocol::HarmonicsDeviceKind::Load { .. } => {
                    device.inputs[0].nominal_peak_v = output_v_peak;
                }
                _ => {}
            }
        }
        let mut stage = Harmonics::try_new(&config, rate, 1).unwrap();
        let mut samples: Vec<_> = (0..(rate * 0.25) as usize)
            .map(|i| 0.01 * (std::f64::consts::TAU * 1000.0 * i as f64 / rate).sin())
            .collect();
        let reference: Vec<_> = samples
            .iter()
            .map(|&x| primary_at(x) / (turns * output_v_peak))
            .collect();
        stage.process(&mut [&mut samples]);
        let mut error = 0.0;
        let mut energy = 0.0;
        for (&actual, &expected) in samples.iter().zip(&reference).skip(samples.len() * 4 / 5) {
            error += (actual - expected).powi(2);
            energy += expected.powi(2);
        }
        assert!(energy > 1e-5, "silent reference");
        assert!(
            (error / energy).sqrt() < 0.002,
            "relative error {}",
            (error / energy).sqrt()
        );
    }
}

#[cfg(test)]
#[path = "ss_feedback/timing.rs"]
mod ss_feedback_timing;

#[cfg(test)]
mod floor_tests {
    use crate::harmonics::{Harmonics, HarmonicsError};
    use audivane_protocol::{CircuitSolverRate, harmonics_system};

    fn class_ab(rate: CircuitSolverRate, output: f64) -> Result<Harmonics, HarmonicsError> {
        let mut config = harmonics_system("class_ab_ss_amp").unwrap().to_config();
        for circuit in config.active_circuits_mut() {
            circuit.solver_rate = rate;
        }
        Harmonics::try_new(&config, output, 2)
    }

    #[test]
    fn the_class_ab_amp_refuses_tiers_below_its_floor() {
        let error = class_ab(CircuitSolverRate::Low, 48_000.0)
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("needs the Standard solver tier"), "{error}");
        assert!(error.contains("Approximation"), "{error}");
        // Match output below the Standard rate is refused too; at it, it runs.
        assert!(class_ab(CircuitSolverRate::Output, 48_000.0).is_err());
        assert!(class_ab(CircuitSolverRate::Output, 192_000.0).is_ok());
    }

    #[test]
    fn the_floor_is_found_by_the_solver_rate_not_the_tier_name() {
        use super::at_solver_floor;
        let model = |id| {
            let config = harmonics_system(id).unwrap().to_config();
            let mut circuits = config.devices.iter().filter_map(|d| match &d.kind {
                audivane_protocol::HarmonicsDeviceKind::Amplifier(amp) => {
                    amp.circuit.as_ref().map(|c| c.model.clone())
                }
                _ => None,
            });
            circuits.next().unwrap()
        };
        let triode = model("set_amp");
        let model = model("class_ab_ss_amp");
        assert!(at_solver_floor(&model, CircuitSolverRate::Auto, 48_000.0));
        assert!(at_solver_floor(
            &model,
            CircuitSolverRate::Standard,
            44_100.0
        ));
        assert!(at_solver_floor(
            &model,
            CircuitSolverRate::Output,
            192_000.0
        ));
        assert!(at_solver_floor(
            &model,
            CircuitSolverRate::Output,
            176_400.0
        ));
        assert!(!at_solver_floor(
            &model,
            CircuitSolverRate::Output,
            384_000.0
        ));
        assert!(!at_solver_floor(&model, CircuitSolverRate::High, 48_000.0));
        assert!(!at_solver_floor(&triode, CircuitSolverRate::Low, 48_000.0));
    }

    #[test]
    fn auto_and_reduced_run_the_class_ab_amp_at_its_floor() {
        for rate in [CircuitSolverRate::Auto, CircuitSolverRate::Reduced] {
            let stage = class_ab(rate, 48_000.0).unwrap();
            assert_eq!(stage.last_circuit().unwrap().circuit_rate(), 192_000.0);
        }
        let high = class_ab(CircuitSolverRate::High, 44_100.0).unwrap();
        assert_eq!(high.last_circuit().unwrap().circuit_rate(), 352_800.0);
    }
}

//! One effective policy per circuit, resolved at build from its model, its
//! topology and the requested solver tier: the solver rate and floor, the
//! work-cap modes, how a stereo chassis couples its lanes, and which
//! internal workers it may use. The chassis scheduler, worker admission,
//! the daemon's overload control and the research tools read it instead of
//! deciding separately. Machine prices and the overload ladder stay in the
//! daemon, and the model stays the user's choice: no price switches it.

use super::chassis::{SUB_BLOCK, TUBE_SUB_BLOCK};
use super::resample::{self, Ratio};
use super::{HarmonicsCircuit, khz};
use audivane_protocol::circuit::{CircuitBias, LineLoad, SupplyKind};
use audivane_protocol::{CircuitModel, CircuitSolverRate, HarmonicsConfig, LoadRef};

/// The solver family a circuit runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SolverFamily {
    /// The DK method: tube and MOSFET circuits.
    Dk,
    /// Sparse nodal Newton: the Class AB feedback amp.
    Nodal,
}

/// The work-cap modes a circuit's lanes support ([`super::solver::work_cap`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapModes {
    /// The span alone.
    Span,
    /// The Class AB span and sustained bucket at its Extended level.
    Feedback,
    /// As [`Self::Feedback`], at the circuit's floor, where the daemon may
    /// select Extended or Reduced.
    FeedbackSelectable,
}

impl CapModes {
    /// The daemon may select the Class AB work-cap level.
    pub fn selectable(self) -> bool {
        self == Self::FeedbackSelectable
    }

    /// The lanes have the Class AB sustained bucket.
    pub fn feedback(self) -> bool {
        self != Self::Span
    }
}

/// How the lanes of a stereo chassis share its supply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coupling {
    /// Each channel has its own supply.
    Independent,
    /// Both lanes read and advance the shared supply every solver sample.
    EverySample,
    /// The lanes exchange their draws every `samples` solver samples
    /// (`super::chassis`, "Sub-blocks"). `joins`: one solve serves both
    /// lanes while their states and inputs match (Class AB).
    Exchange { samples: usize, joins: bool },
}

/// One circuit's effective policy.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CircuitPolicy {
    /// The tier asked for.
    pub tier: CircuitSolverRate,
    /// The lowest tier that may run the circuit.
    pub floor: CircuitSolverRate,
    /// The solver rate, Hz, and its ratio to the output rate.
    pub solver_hz: f64,
    pub(crate) ratio: Ratio,
    /// The floor is above Low and the circuit already solves at its rate:
    /// nothing lower may run it, whatever the tier is called.
    pub at_floor: bool,
    pub family: SolverFamily,
    pub caps: CapModes,
    /// The device's channels share one supply (a chassis).
    pub shared_supply: bool,
    pub coupling: Coupling,
    /// A stereo chassis may solve its right lane on worker 0.
    pub chassis_worker: bool,
    /// A stereo independent line stage may render its right channel on
    /// worker 0 (in a graph that admits it).
    pub line_worker: bool,
}

/// Whether `model` shares one supply between the `chassis_channels` of its
/// device.
pub(crate) fn shares_supply(model: &CircuitModel, chassis_channels: usize) -> bool {
    chassis_channels > 1
        && match model {
            CircuitModel::PpTriode(_) | CircuitModel::SsFeedback(_) => true,
            CircuitModel::PpPentode(amp) => !amp.dual_mono,
            CircuitModel::SeTriode(amp) => {
                !amp.dual_mono && amp.supply.kind != SupplyKind::Regulated
            }
            CircuitModel::LineStage(amp) => amp.supply.kind != SupplyKind::Regulated,
            CircuitModel::MosfetFollower(amp) => !amp.supply.regulated,
            // Custom supplies are independent per channel.
            CircuitModel::Custom(_) => false,
        }
}

fn tube_exchange(solver_hz: f64, filter_uf: f64, samples: usize) -> Coupling {
    if solver_hz >= 88_200.0 && filter_uf >= 100.0 {
        Coupling::Exchange {
            samples,
            joins: false,
        }
    } else {
        Coupling::EverySample
    }
}

impl CircuitPolicy {
    /// The policy of `circuit` in a device of `chassis_channels` at
    /// `output` Hz. Errs when the tier cannot run it there.
    pub(crate) fn resolve(
        circuit: &HarmonicsCircuit,
        chassis_channels: usize,
        output: f64,
    ) -> Result<Self, String> {
        let model = &circuit.model;
        if matches!(model, CircuitModel::Custom(_)) {
            return Self::custom(circuit.solver_rate, output);
        }
        let floor = model.min_solver_rate();
        let (solver_hz, ratio) = selected_rate(circuit, output)?;
        let at_floor = floor.fixed_rank().is_some_and(|rank| rank > 0)
            && tier_rate(model, output, floor).is_ok_and(|(minimum, _)| solver_hz <= minimum);
        let family = match model {
            CircuitModel::SsFeedback(_) => SolverFamily::Nodal,
            _ => SolverFamily::Dk,
        };
        let caps = match (family, at_floor) {
            (SolverFamily::Dk, _) => CapModes::Span,
            (SolverFamily::Nodal, false) => CapModes::Feedback,
            (SolverFamily::Nodal, true) => CapModes::FeedbackSelectable,
        };
        let shared_supply = shares_supply(model, chassis_channels);
        let coupling = match model {
            _ if !shared_supply => Coupling::Independent,
            CircuitModel::SsFeedback(_) => Coupling::Exchange {
                samples: SUB_BLOCK,
                joins: true,
            },
            // Predicted B+ error grows with the solver step divided by
            // the rail capacitance. Keep the synchronous path below the
            // range exercised in chassis::tests::coverage.
            CircuitModel::SeTriode(amp) if amp.bias == CircuitBias::Fixed => {
                tube_exchange(solver_hz, amp.supply.filter_uf, 2)
            }
            CircuitModel::PpPentode(amp) => {
                tube_exchange(solver_hz, amp.supply.filter_uf, TUBE_SUB_BLOCK)
            }
            CircuitModel::PpTriode(_) | CircuitModel::SeTriode(_) => Coupling::Exchange {
                samples: TUBE_SUB_BLOCK,
                joins: false,
            },
            _ => Coupling::EverySample,
        };
        Ok(Self {
            tier: circuit.solver_rate,
            floor,
            solver_hz,
            ratio,
            at_floor,
            family,
            caps,
            shared_supply,
            coupling,
            chassis_worker: matches!(coupling, Coupling::Exchange { .. }),
            line_worker: !shared_supply && matches!(model, CircuitModel::LineStage(_)),
        })
    }

    /// A custom circuit's policy: Standard or higher, Auto (and the
    /// governor's reduced tier, which never goes below the floor) at
    /// Standard, a pinned tier at its own rate; independent lanes, no
    /// chassis worker, the line worker as stock line stages have it, the
    /// deck's own caps ([`super::custom::play`]).
    pub(crate) fn custom(tier: CircuitSolverRate, output: f64) -> Result<Self, String> {
        let solver_hz = super::custom::solver_rate(output, tier)?;
        let effective = if tier.is_adaptive() {
            CircuitSolverRate::Standard
        } else {
            tier
        };
        let (rate, ratio) = resample::selected_rate(output, effective)?;
        debug_assert_eq!(rate, solver_hz);
        let (standard, _) = resample::selected_rate(output, CircuitSolverRate::Standard)?;
        Ok(Self {
            tier,
            floor: CircuitSolverRate::Standard,
            solver_hz,
            ratio,
            at_floor: solver_hz <= standard,
            family: SolverFamily::Dk,
            caps: CapModes::Span,
            shared_supply: false,
            coupling: Coupling::Independent,
            chassis_worker: false,
            // Independent lanes: the right channel can render on the line
            // worker as a stock line stage's does (identical inline math).
            line_worker: true,
        })
    }

    /// The policy of a standalone `model` at `tier` and `output` Hz: rate,
    /// floor and cap modes for the daemon's overload control. Errs when
    /// the tier cannot run it there.
    pub fn of(model: &CircuitModel, tier: CircuitSolverRate, output: f64) -> Result<Self, String> {
        let circuit = HarmonicsCircuit {
            solver_rate: tier,
            line_input: None,
            input_network: None,
            model: model.clone(),
        };
        Self::resolve(&circuit, 1, output)
    }

    /// The fitted single-ended layers' circuit ([`super::CircuitStage::new_rectified_layers`]):
    /// the Standard rate, its own supply, no workers.
    pub(crate) fn rectified_layers(output: f64) -> Self {
        let (solver_hz, ratio) = resample::circuit_rate(output);
        Self {
            tier: CircuitSolverRate::Standard,
            floor: CircuitSolverRate::Low,
            solver_hz,
            ratio,
            at_floor: false,
            family: SolverFamily::Dk,
            caps: CapModes::Span,
            shared_supply: false,
            coupling: Coupling::Independent,
            chassis_worker: false,
            line_worker: false,
        }
    }

    pub(crate) fn rate(&self) -> (f64, Ratio) {
        (self.solver_hz, self.ratio)
    }
}

/// The rate the requested tier runs `circuit` at, `output` Hz, never below
/// its floor.
fn selected_rate(circuit: &HarmonicsCircuit, output: f64) -> Result<(f64, Ratio), String> {
    let model = &circuit.model;
    let floor = model.min_solver_rate();
    let tier = match (circuit.solver_rate.is_adaptive(), floor.fixed_rank()) {
        // Auto starts at Standard, or at a higher floor, and the
        // governor's reduced tier never goes below the floor.
        (true, Some(rank)) if rank > 1 => floor,
        (true, Some(1)) => CircuitSolverRate::Auto,
        _ => circuit.solver_rate,
    };
    let selected = tier_rate(model, output, tier)?;
    if floor.fixed_rank() > Some(0) {
        let (minimum, _) = tier_rate(model, output, floor)?;
        #[cfg(feature = "classab-research")]
        let below = selected.0 < minimum && !super::research::build().any_solver_rate;
        #[cfg(not(feature = "classab-research"))]
        let below = selected.0 < minimum;
        if below {
            return Err(format!(
                "the {} needs the {} solver tier or higher: {} runs it at {}, below its {} \
                 floor here. Choose {} or a higher tier, or Auto, or play its fitted \
                 Approximation",
                model.label(),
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
    model: &CircuitModel,
    output: f64,
    tier: CircuitSolverRate,
) -> Result<(f64, Ratio), String> {
    if tier == CircuitSolverRate::Low && matches!(model, CircuitModel::SsFeedback(_)) {
        Ok(resample::feedback_low_rate(output))
    } else {
        resample::selected_rate(output, tier)
    }
}

/// The DAC landings measured with a solver at twice the graph rate: the
/// Reduced tier's rate at `output_rate` from `graph_rate`.
pub fn reduced_solver_rate(graph_rate: u32, output_rate: u32) -> Option<u32> {
    match (graph_rate, output_rate) {
        (44_100, 44_100 | 88_200 | 176_400 | 352_800 | 705_600) => Some(88_200),
        (48_000, 48_000 | 96_000 | 192_000 | 384_000 | 768_000) => Some(96_000),
        _ => None,
    }
}

/// The solver rate the daemon may reduce `harmonics` to at the same DAC
/// rate, `source` to `output` Hz: only the standalone regulated and
/// tube-rectified line stages passed the playback probes. Compare the
/// measured parameters, including the resistor load, since editing a
/// preset keeps its id.
pub fn same_dac_reduced_rate(harmonics: &HarmonicsConfig, source: u32, output: u32) -> Option<u32> {
    let circuit = harmonics.active_circuit()?;
    if harmonics.devices.len() != 3
        || harmonics
            .edges
            .iter()
            .any(|edge| edge.series_ohm.is_some_and(|ohm| ohm > 0.0))
    {
        return None;
    }
    let load = harmonics
        .devices
        .iter()
        .find(|d| matches!(d.kind, audivane_protocol::HarmonicsDeviceKind::Load { .. }))?;
    let CircuitModel::LineStage(line) = &circuit.model else {
        return None;
    };
    if !matches!((line.load, load.inputs.first().map(|jack| &jack.impedance)),
        (LineLoad::Resistor { ohm }, Some(LoadRef::Resistor { ohm: live })) if ohm == *live)
    {
        return None;
    }
    let rate = reduced_solver_rate(source, output)?;
    let qualified_model = ["line_stage", "line_stage_tube_clc"].into_iter().any(|id| {
        audivane_protocol::circuit_preset(id).is_some_and(|p| p.circuit.model == circuit.model)
    });
    qualified_model.then_some(rate)
}

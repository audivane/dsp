//! Same-DAC overload actions for an opted-in Circuit chain.

use audivane_protocol::ipc::EngineConfig;
use audivane_protocol::{CircuitSolverRate, RateRatio, circuit_preset};

use super::ladder::Level;
use super::landing::cheapest_upsampler;
use super::sample::Sample;
use super::step::Trip;

/// A stage must use a material share of the period before reducing its cost.
pub(crate) const MIN_STAGE_LOAD: f64 = 0.10;

pub(crate) fn auto_requested(cfg: &EngineConfig) -> bool {
    cfg.dsp_enabled
        && cfg.chain.harmonics.as_ref().is_some_and(|h| {
            h.active_circuits()
                .any(|(_, c)| c.solver_rate == CircuitSolverRate::Auto)
        })
}

/// The active circuit already solving at its floor's rate at `output_rate`
/// (whatever its tier is called: a fixed tier, Auto, or Match output
/// landing there), when its floor is above Low. Nothing lower may run it.
pub(crate) fn circuit_at_floor(
    cfg: &EngineConfig,
    output_rate: u32,
) -> Option<audivane_protocol::CircuitModel> {
    let h = cfg.chain.harmonics.as_ref().filter(|_| cfg.dsp_enabled)?;
    h.active_circuits()
        .map(|(_, c)| c)
        .find(|c| {
            audivane_dsp_core::harmonics_circuit::at_solver_floor(
                &c.model,
                c.solver_rate,
                f64::from(output_rate),
            )
        })
        .map(|c| c.model.clone())
}

/// An Auto output needs a fallback that leaves the other chains alone.
pub(super) fn independent_auto_outputs(cfg: &EngineConfig) -> bool {
    cfg.dsp_enabled
        && !cfg.outputs.followers.is_empty()
        && (auto_requested(cfg)
            || cfg.outputs.followers.iter().enumerate().any(|(i, f)| {
                crate::control::follower_chain::chain(cfg, f, i)
                    .ok()
                    .and_then(|c| c.harmonics)
                    .is_some_and(|h| {
                        h.active_circuits()
                            .any(|(_, c)| c.solver_rate == CircuitSolverRate::Auto)
                    })
            }))
}

/// The standalone regulated and tube-rectified line stages passed the
/// playback probes. Compare the measured parameters, including the
/// resistor load, since editing a preset keeps its id.
pub(crate) fn reduced_rate(cfg: &EngineConfig, source: u32, output: u32) -> Option<u32> {
    let h = cfg.chain.harmonics.as_ref()?;
    let circuit = h.active_circuit()?;
    if h.devices.len() != 3
        || h.edges
            .iter()
            .any(|edge| edge.series_ohm.is_some_and(|ohm| ohm > 0.0))
    {
        return None;
    }
    let load = h
        .devices
        .iter()
        .find(|d| matches!(d.kind, audivane_protocol::HarmonicsDeviceKind::Load { .. }))?;
    let audivane_protocol::CircuitModel::LineStage(line) = &circuit.model else {
        return None;
    };
    if !matches!((line.load, load.inputs.first().map(|jack| &jack.impedance)),
        (audivane_protocol::LineLoad::Resistor { ohm }, Some(audivane_protocol::LoadRef::Resistor { ohm: live })) if ohm == *live)
    {
        return None;
    }
    let rate = crate::engine::reduced_solver_rate(source, output)?;
    let qualified_model = ["line_stage", "line_stage_tube_clc"]
        .into_iter()
        .any(|id| circuit_preset(id).is_some_and(|p| p.circuit.model == circuit.model));
    qualified_model.then_some(rate)
}

pub(super) fn same_rate_steps(
    requested: &EngineConfig,
    sample: &Sample,
    trip: Trip,
    from: Option<&Level>,
    from_failed: bool,
) -> [Option<Level>; 2] {
    let Some(stage) = trip.stage_load.filter(|_| auto_requested(requested)) else {
        return [None, None];
    };
    let landing = (sample.source_rate, sample.output_rate);
    let (solver_hz, lighter_up) = match from {
        Some(Level::SameRate {
            solver_hz,
            lighter_up,
            landing: previous,
        }) if !from_failed && *previous == landing => (*solver_hz, *lighter_up),
        _ => (None, false),
    };
    let lower_solver = (solver_hz.is_none() && stage.circuit >= MIN_STAGE_LOAD)
        .then(|| reduced_rate(requested, sample.source_rate, sample.output_rate))
        .flatten();
    let lower_up = !lighter_up
        && !sample.substituted
        && sample.ratio != RateRatio::ONE
        && stage.upsampler >= MIN_STAGE_LOAD
        && cheapest_upsampler(&requested.chain.upsampler) != requested.chain.upsampler;
    let solver = lower_solver.map(|hz| Level::SameRate {
        solver_hz: Some(hz),
        lighter_up,
        landing,
    });
    let up = lower_up.then_some(Level::SameRate {
        solver_hz,
        lighter_up: true,
        landing,
    });
    if stage.upsampler > stage.circuit {
        [up, solver]
    } else {
        [solver, up]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audivane_protocol::{HarmonicsDevice, harmonics_preset, harmonics_system};

    #[test]
    fn reduced_solver_requires_a_standalone_qualified_line_stage() {
        let mut h = harmonics_system("tube_output_stage").unwrap().to_config();
        h.active_circuits_mut().next().unwrap().solver_rate = CircuitSolverRate::Auto;
        let mut cfg = EngineConfig::default();
        cfg.chain.harmonics = Some(h);
        assert_eq!(reduced_rate(&cfg, 48_000, 192_000), Some(96_000));
        let h = cfg.chain.harmonics.as_mut().unwrap();
        let target = h
            .devices
            .iter()
            .find(|d| d.active_circuit().is_some())
            .unwrap()
            .id
            .clone();
        crate::harmonics_test_wiring::insert_before(
            h,
            &target,
            HarmonicsDevice::fitted_line(
                "fit",
                vec![harmonics_preset("triode").unwrap().to_layer()],
            ),
            None,
        );
        assert_eq!(reduced_rate(&cfg, 48_000, 192_000), None);
    }
}

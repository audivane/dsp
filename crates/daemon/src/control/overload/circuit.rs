//! Same-DAC overload actions for an opted-in Circuit chain.

use audivane_dsp_core::harmonics::circuit::policy::{self, CircuitPolicy};
use audivane_protocol::ipc::EngineConfig;
use audivane_protocol::{CircuitSolverRate, RateRatio};

use super::ladder::Level;
use super::landing::reactive_upsampler;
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
            CircuitPolicy::of(&c.model, c.solver_rate, f64::from(output_rate))
                .is_ok_and(|policy| policy.at_floor)
        })
        .map(|c| c.model.clone())
}

/// An Auto output needs a fallback that leaves the other chains alone.
pub(super) fn independent_auto_outputs(cfg: &EngineConfig) -> bool {
    cfg.dsp_enabled
        && !cfg.outputs.playing().is_empty()
        && (auto_requested(cfg)
            || cfg.outputs.playing().iter().enumerate().any(|(i, f)| {
                crate::control::follower_chain::chain(cfg, f, i)
                    .ok()
                    .and_then(|c| c.harmonics)
                    .is_some_and(|h| {
                        h.active_circuits()
                            .any(|(_, c)| c.solver_rate == CircuitSolverRate::Auto)
                    })
            }))
}

/// The solver rate the circuit's policy lets Auto reduce to at the same DAC
/// rate ([`policy::same_dac_reduced_rate`]).
pub(crate) fn reduced_rate(cfg: &EngineConfig, source: u32, output: u32) -> Option<u32> {
    let h = cfg.chain.harmonics.as_ref()?;
    policy::same_dac_reduced_rate(h, source, output)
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
        }) if !from_failed && *previous == landing => (*solver_hz, lighter_up.clone()),
        _ => (None, None),
    };
    let lower_solver = (solver_hz.is_none() && stage.circuit >= MIN_STAGE_LOAD)
        .then(|| reduced_rate(requested, sample.source_rate, sample.output_rate))
        .flatten();
    let lower_up = lighter_up.is_none()
        && !sample.substituted
        && sample.ratio != RateRatio::ONE
        && stage.upsampler >= MIN_STAGE_LOAD;
    let solver = lower_solver.map(|hz| Level::SameRate {
        solver_hz: Some(hz),
        lighter_up,
        landing,
    });
    let up = lower_up
        .then(|| {
            reactive_upsampler(
                requested,
                landing.0,
                landing.1,
                crate::control::cpu_budget::measured(),
            )
        })
        .flatten()
        .map(|up| Level::SameRate {
            solver_hz,
            lighter_up: Some(Box::new(up)),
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

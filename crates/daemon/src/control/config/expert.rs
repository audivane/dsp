//! Admission for the machine-local Expert playback route. Presets can
//! store a deck, but applying one must pass the current machine's checks.

use audivane_protocol::ipc::EngineConfig;
use audivane_protocol::{ChainConfig, CircuitModel, HarmonicsChannelSpan, HarmonicsConfig};

pub(crate) fn active(graph: &HarmonicsConfig) -> bool {
    graph.active_circuits().any(|(_, circuit)| {
        matches!(&circuit.model, CircuitModel::Custom(deck) if deck.expert.is_some())
    })
}

pub(crate) fn on_main(cfg: &EngineConfig) -> bool {
    cfg.chain.harmonics.as_ref().is_some_and(active)
}

pub(crate) fn follower(chain: &ChainConfig) -> Result<(), String> {
    if chain.harmonics.as_ref().is_some_and(active) {
        return Err("Expert custom circuits cannot play on a follower.".into());
    }
    Ok(())
}

pub(crate) fn validate(cfg: &EngineConfig) -> Result<(), String> {
    validate_with(cfg, crate::engine::workers::expert_ready)
}

fn validate_with(cfg: &EngineConfig, ready: impl FnOnce() -> bool) -> Result<(), String> {
    if let Some(ab) = &cfg.ab
        && (on_main(cfg) || ab.chain_b.harmonics.as_ref().is_some_and(active))
    {
        return Err("Expert custom circuits cannot play in a blind A/B comparison.".into());
    }
    let Some(graph) = cfg.chain.harmonics.as_ref().filter(|h| active(h)) else {
        return Ok(());
    };
    if !cfg.custom_circuit_expert {
        return Err("Enable custom_circuit_expert on this machine before using Expert.".into());
    }
    // The supervisor can attribute load only with a single active circuit.
    let mut circuits = graph.active_circuits();
    if circuits
        .next()
        .is_none_or(|(i, _)| graph.devices[i].channels != HarmonicsChannelSpan::STEREO)
        || circuits.next().is_some()
    {
        return Err("Expert requires a single active circuit on the main stereo pair.".into());
    }
    if !has_stereo_route(graph) {
        return Err("Expert requires a stereo worker route through the Harmonics graph.".into());
    }
    if cfg!(target_arch = "wasm32") || !cfg.channel_workers || !ready() {
        return Err("Expert requires an available native stereo channel worker.".into());
    }
    Ok(())
}

/// Joint stages cannot guarantee the custom right channel a worker. Their
/// optional independent line job can fall back inline, even with a pool.
fn has_stereo_route(graph: &HarmonicsConfig) -> bool {
    use audivane_dsp_core::harmonics::fitted_supply_is_shared;
    use audivane_protocol::circuit::SupplyKind;
    let mut joint = false;
    for device in graph.devices.iter().filter(|d| d.channels.count > 1) {
        if let Some(circuit) = device.active_circuit() {
            joint |= match &circuit.model {
                CircuitModel::SsFeedback(_) | CircuitModel::PpTriode(_) => true,
                CircuitModel::PpPentode(amp) => !amp.dual_mono,
                CircuitModel::SeTriode(amp) => {
                    !amp.dual_mono && amp.supply.kind != SupplyKind::Regulated
                }
                CircuitModel::LineStage(amp) => amp.supply.kind != SupplyKind::Regulated,
                CircuitModel::MosfetFollower(amp) => !amp.supply.regulated,
                CircuitModel::Custom(_) => false,
            };
        }
        // A failed supply fit cannot certify a worker route.
        joint |= fitted_supply_is_shared(device).unwrap_or(true);
    }
    !joint
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harmonics_test_wiring::{amplifier, expert_circuit_config, insert_before};
    use audivane_protocol::{HarmonicsLayer, HarmonicsModelKind, HarmonicsSag, harmonics_system};

    #[test]
    fn expert_dual_mono_route_follows_derived_pp_sag() {
        for stored in [None, Some(HarmonicsSag::new(0.0, 10.0, 10.0))] {
            for (dual_mono, peak, admitted) in
                [(false, 20.0, false), (true, 20.0, true), (false, 1.0, true)]
            {
                let mut graph = harmonics_system("pp_amp").unwrap().to_config();
                graph
                    .devices
                    .iter_mut()
                    .find(|d| d.id == "power")
                    .unwrap()
                    .outputs[0]
                    .nominal_peak_v = peak;
                let amp = amplifier(&mut graph);
                amp.active_model = HarmonicsModelKind::Approximation;
                let CircuitModel::PpPentode(pp) = &mut amp.circuit.as_mut().unwrap().model else {
                    unreachable!()
                };
                pp.dual_mono = dual_mono;
                let fit = amp.approximation.as_mut().unwrap();
                fit.pp_supply = Some(pp.supply);
                let HarmonicsLayer::Chebyshev(curve) = &mut fit.layers[0] else {
                    unreachable!()
                };
                curve.sag = stored;

                let mut expert = expert_circuit_config();
                let index = expert.active_circuits().next().unwrap().0;
                let mut preamp = expert.devices.remove(index);
                preamp.id = "expert".into();
                insert_before(&mut graph, "power", preamp, None);
                let mut cfg = EngineConfig {
                    custom_circuit_expert: true,
                    channel_workers: true,
                    ..Default::default()
                };
                cfg.chain.harmonics = Some(graph);
                let result = validate_with(&cfg, || true);
                if admitted {
                    result.unwrap();
                } else {
                    assert!(result.unwrap_err().contains("stereo worker route"));
                }
            }
        }
    }
}

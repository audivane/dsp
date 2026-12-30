use super::{Chain, ChainConfig, quiet_output, spec};
use crate::chain::workers::LanePool;
use audivane_protocol::{
    CircuitModel, HarmonicsDeviceKind, HarmonicsModelKind, RateTarget, harmonics_system,
};
use std::time::Duration;

#[test]
fn dual_mono_uses_channel_workers_and_preserves_output_after_reset() {
    let pool = LanePool::spawn(1, |_| ()).unwrap();
    assert!(pool.wait_started(Duration::from_secs(10)));
    pool.set_min_wait(Duration::from_secs(30));
    for id in ["pp_amp", "set_amp_rectified"] {
        for active in [
            HarmonicsModelKind::Circuit,
            HarmonicsModelKind::Approximation,
        ] {
            let mut graph = harmonics_system(id).unwrap().to_config();
            graph.enabled = true;
            for device in &mut graph.devices {
                if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind {
                    amp.active_model = active;
                    match &mut amp.circuit.as_mut().unwrap().model {
                        CircuitModel::PpPentode(c) => c.dual_mono = true,
                        CircuitModel::SeTriode(c) => c.dual_mono = true,
                        _ => unreachable!(),
                    }
                    assert_eq!(device.channels.count, 2);
                    assert_eq!(device.fitted_supply_channels(), 1);
                }
            }
            let mut config = ChainConfig {
                harmonics: Some(graph),
                output: quiet_output(),
                ..ChainConfig::neutral()
            };
            config.upsampler.target = RateTarget::Ratio(1);
            let spec = spec(config, 2, 256);
            let mut serial = Chain::new(spec.clone());
            let mut parallel = Chain::new(spec);
            assert!(
                !parallel
                    .pipeline
                    .harmonics
                    .as_ref()
                    .unwrap()
                    .shares_channel_state()
            );
            assert!(parallel.attach_workers(&pool));
            assert!(!parallel.pipeline.has_chassis_worker());
            let input: Vec<_> = (0..256)
                .flat_map(|i| [(i as f32 * 0.13).sin() * 0.5, 0.0])
                .collect();
            for _ in 0..2 {
                let mut a = [0; 512];
                let mut b = [0; 512];
                for _ in 0..4 {
                    serial.process_f32(&input, &mut a);
                    parallel.process_f32(&input, &mut b);
                    assert_eq!(a, b, "{id} {active:?}");
                }
                assert!(a.iter().step_by(2).any(|&x| x != 0));
                serial.reset();
                parallel.reset();
            }
        }
    }
}

#[test]
fn dual_mono_controls_the_derived_fitted_pp_supply() {
    use crate::harmonics::Harmonics;
    use audivane_protocol::{HarmonicsLayer, HarmonicsSag};
    for stored in [None, Some(HarmonicsSag::new(0.0, 10.0, 10.0))] {
        for (dual_mono, peak, shared) in [
            (false, 20.0, true),
            (true, 20.0, false),
            (false, 1.0, false),
        ] {
            let mut graph = harmonics_system("pp_amp").unwrap().to_config();
            let power = graph.devices.iter_mut().find(|d| d.id == "power").unwrap();
            power.outputs[0].nominal_peak_v = peak;
            let HarmonicsDeviceKind::Amplifier(amp) = &mut power.kind else {
                unreachable!()
            };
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
            let stage = Harmonics::try_new(&graph, 48_000.0, 2).unwrap();
            assert_eq!(stage.shares_channel_state(), shared);
        }
    }
}

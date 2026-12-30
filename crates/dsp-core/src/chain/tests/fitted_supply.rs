//! Which chains hand a fitted chassis's right channel to worker 0.

use super::{Chain, ChainConfig, ChainSpec, quiet_output};
use crate::chain::workers::LanePool;
use audivane_protocol::{AmpProtection, HarmonicsDeviceKind, HarmonicsModelKind, RateTarget};
use std::sync::Arc;
use std::time::Duration;

/// A native rate the clip runs at without its own oversampling.
const RATE: u32 = 384_000;
/// Push-pull on its fitted power amp, at [`RATE`] without EQ or an
/// upsampler, for callbacks of up to `max_block`.
fn fitted_spec(max_block: usize) -> ChainSpec {
    let mut h = audivane_protocol::harmonics_system("pp_amp")
        .unwrap()
        .to_config();
    h.enabled = true;
    h.system = Some("pp_amp".into());
    h.volume_db = Some(0.0);
    h.amp_protection = AmpProtection::Off;
    for device in &mut h.devices {
        if let HarmonicsDeviceKind::Amplifier(amp) = &mut device.kind
            && amp.approximation.is_some()
        {
            amp.active_model = HarmonicsModelKind::Approximation;
        }
    }
    let mut config = ChainConfig {
        harmonics: Some(h),
        output: quiet_output(),
        ..ChainConfig::neutral()
    };
    config.upsampler.target = RateTarget::Ratio(1);
    ChainSpec {
        config,
        sample_rate: RATE,
        channels: 2,
        max_block,
        irs: None,
    }
}

fn pool() -> Arc<LanePool> {
    let pool = LanePool::spawn(1, |_| ()).unwrap();
    assert!(pool.wait_started(Duration::from_secs(10)));
    pool
}

fn upsampled_spec() -> ChainSpec {
    let mut spec = fitted_spec(1024);
    spec.sample_rate = 48_000;
    spec.config.upsampler = crate::upsampling::resample::ManualConfig {
        target: RateTarget::Ratio(16),
        taps: 2048,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    spec
}

#[test]
fn overlap_detaches_the_internal_fitted_worker() {
    let mut chain = Chain::new(upsampled_spec());
    let channels = pool();
    let overlap = LanePool::spawn(2, |_| ()).unwrap();
    assert!(overlap.wait_started(Duration::from_secs(10)));
    chain.set_harmonics_tap(true);
    assert!(chain.attach_workers(&channels));
    assert!(
        chain
            .pipeline
            .harmonics
            .as_ref()
            .unwrap()
            .has_fitted_supply_worker()
    );
    assert!(chain.enable_stage_overlap(&overlap, 1024));
    assert!(
        !chain
            .pipeline
            .harmonics
            .as_ref()
            .unwrap()
            .has_fitted_supply_worker()
    );
}

//! Route checks shared by config edits and the actual negotiated build.
use audivane_protocol::{ChainConfig, ipc::EngineConfig};

pub(crate) fn active(chain: &ChainConfig) -> bool {
    chain.codec.is_some_and(|c| c.enabled)
}

pub(crate) fn any_active(cfg: &EngineConfig) -> bool {
    active(&cfg.chain) || cfg.ab.as_ref().is_some_and(|ab| active(&ab.chain_b))
}

pub(crate) fn validate_route(cfg: &EngineConfig) -> Result<(), String> {
    if !any_active(cfg) {
        return Ok(());
    }
    let worker = |c: &ChainConfig| {
        c.codec
            .is_some_and(|s| s.enabled && s.kind.worker_id().is_some())
    };
    if worker(&cfg.chain) || cfg.ab.as_ref().is_some_and(|ab| worker(&ab.chain_b)) {
        if !audivane_dsp_core::chain::codec_workers_available() {
            return Err("This live codec requires the desktop codec bundle.".into());
        }
        if cfg.quantum > 2048 {
            return Err(
                "Choose a processing block of 2048 frames or less for this live codec.".into(),
            );
        }
    }
    // The browser Player opens its source rate directly. Validate the
    // negotiated rate on every open, including track changes.
    if cfg!(target_os = "wasi") {
        if !cfg.rate.allowed_rates.contains(&48_000) {
            return Err("Live codec needs 48 kHz in the allowed rates".into());
        }
    } else if cfg.rate.default_rate != 48_000
        || (cfg.rate.follow_source && cfg.rate.allowed_rates.iter().any(|&r| r != 48_000))
    {
        return Err(
            "Live codec needs fixed 48 kHz. Turn off Follow source and choose 48 kHz.".into(),
        );
    }
    if !cfg.outputs.playing().is_empty() {
        return Err("Live codec requires a single output without followers".into());
    }
    Ok(())
}

/// Worker deadlines depend on the entire PCM period in source frames.
/// The DSP may split it into several chunks without yielding to the worker.
#[cfg(not(target_family = "wasm"))]
pub(super) fn input_period(ratio: audivane_protocol::RateRatio, period_out: u32) -> usize {
    let period_out = period_out.max(1);
    if ratio.is_integer() {
        period_out.div_ceil(ratio.up) as usize
    } else {
        ratio.max_frames_in_for(period_out as usize)
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;
    use audivane_protocol::RateRatio;

    #[test]
    fn size_for_the_device_and_every_rational_phase() {
        assert_eq!(input_period(RateRatio::ONE, 128), 128);
        assert_eq!(input_period(RateRatio::new(4, 1), 1024), 256);
        assert_eq!(input_period(RateRatio::new(4, 1), 1025), 257);
        for ratio in [RateRatio::new(147, 160), RateRatio::new(160, 147)] {
            for period in [127, 256, 1024, 1882, 2048] {
                let budget = input_period(ratio, period);
                for phase in 0..ratio.down {
                    assert!(budget >= ratio.frames_in_for(phase.into(), period as usize));
                }
            }
        }
        assert!(input_period(RateRatio::new(147, 160), 1882) > 2048);
    }
}

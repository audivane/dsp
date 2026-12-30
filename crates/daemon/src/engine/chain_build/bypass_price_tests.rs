//! The engine bypass resampler's chain priced at the period it plays on
//! ([`super::price_resample_chain`], what Windows admission runs).
use super::*;

use crate::control::cpu_budget as cpu;
use audivane_dsp_core::upsampling::cpu_bench::KernelRates;

const RATE: u32 = 48_000;

/// x2 from 48 kHz; the requested period is 512 graph frames (1024 at
/// the DAC), exactly one 512-frame engine block.
fn bypass_x2() -> (EngineConfig, ActiveChain) {
    let cfg = EngineConfig {
        device: "hw:CARD=USB,DEV=0".into(),
        quantum: 512,
        chain: ChainConfig::neutral(),
        ..EngineConfig::default()
    };
    let chain = build_resample_chain_for(
        audivane_protocol::OutputConfig::default(),
        cfg.quantum,
        RATE,
        RateRatio::integer(2),
    )
    .expect("the x2 bypass chain builds");
    (cfg, chain)
}

fn swap_load(chain: &ActiveChain) -> f64 {
    match chain {
        ActiveChain::Resample(chain) => chain.swap_load(),
        _ => panic!("not a resample-only chain"),
    }
}

/// Kernel rates under which the bypass chain fits at the 1024-frame
/// device period but not at 1152 (576 graph frames, a second engine block
/// in a callback barely longer).
fn borderline_rates(cfg: &EngineConfig, chain: &ActiveChain) -> KernelRates {
    let ActiveChain::Resample(resample) = chain else {
        unreachable!()
    };
    // As admission prices it: the chain alone, on one lane.
    let mut alone = cfg.clone();
    alone.chain = resample.config().clone();
    alone.ab = None;
    alone.channel_workers = false;
    alone.dsp_enabled = true;
    let ratio = RateRatio::integer(2);
    let load = |rates: &KernelRates, period| {
        cpu::realized_landing_cost(
            rates,
            &alone,
            RATE,
            ratio,
            &chain.upsampler_callbacks(),
            Some(period),
        )
        .unwrap()
        .load
    };
    let mut rates = KernelRates::floor();
    let (fits, over) = (load(&rates, 1024), load(&rates, 1152));
    assert!(
        over > fits,
        "1152 frames priced no dearer: {over} vs {fits}"
    );
    let factor = cpu::RT_BUDGET / (fits * over).sqrt();
    for (_, rate) in rates.dot.iter_mut().chain(&mut rates.spectral) {
        *rate /= factor;
    }
    for (_, time) in &mut rates.fft {
        *time *= factor;
    }
    let (fits, over) = (load(&rates, 1024), load(&rates, 1152));
    assert!(
        fits < cpu::RT_BUDGET && over > cpu::RT_BUDGET,
        "calibration missed the budget: {fits} / {over}"
    );
    rates
}

#[test]
fn the_bypass_chain_is_refused_at_the_negotiated_period_not_the_requested_one() {
    let (cfg, mut chain) = bypass_x2();
    let ratio = RateRatio::integer(2);
    let rates = borderline_rates(&cfg, &chain);
    let unpriced = swap_load(&chain);

    TEST_KERNEL_RATES.set(Some(rates));
    let over = price_resample_chain(&mut chain, &cfg, RATE, ratio, Some(1152));
    let after_refusal = swap_load(&chain);
    let requested = price_resample_chain(&mut chain, &cfg, RATE, ratio, None);
    let at_requested = swap_load(&chain);
    let fits = price_resample_chain(&mut chain, &cfg, RATE, ratio, Some(1024));
    TEST_KERNEL_RATES.set(None);

    let e = over.unwrap_err();
    assert!(
        e.contains("at the 1152-frame device period") && e.contains("real-time budget"),
        "{e}"
    );
    // A refusal leaves the chain's callback estimate alone.
    assert_eq!(after_refusal, unpriced);
    // The requested period is the 1024-frame one: same price.
    requested.unwrap();
    fits.unwrap();
    assert!(at_requested > 0.0);
    assert_eq!(swap_load(&chain), at_requested);
}

#[test]
fn the_bypass_price_ignores_the_dsp_chain_a_b_and_channel_workers() {
    use audivane_protocol::ipc::AbConfig;

    let (neutral, chain) = bypass_x2();
    let ratio = RateRatio::integer(2);
    let rates = borderline_rates(&neutral, &chain);
    // DSP off, with an expensive DSP chain, an A/B pair and channel workers
    // configured: none of them plays with the bypass chain.
    let heavy = audivane_dsp_core::upsampling::resample::ManualConfig {
        target: RateTarget::MaxRate(96_000),
        taps: 16_384,
        ..Default::default()
    }
    .into_upsampler_config()
    .unwrap();
    let mut unrelated = neutral.clone();
    unrelated.dsp_enabled = false;
    unrelated.channel_workers = true;
    unrelated.chain.upsampler = heavy.clone();
    unrelated.chain.eq = Some(audivane_protocol::EqProfile {
        preamp_db: -6.0,
        ..Default::default()
    });
    let mut b = unrelated.chain.clone();
    b.upsampler = heavy;
    unrelated.ab = Some(AbConfig::chain(b));

    let mut base_chain = chain;
    let mut other_chain = bypass_x2().1;
    for period in [Some(1024), Some(1152)] {
        let price = |chain: &mut ActiveChain, cfg: &EngineConfig| {
            price_resample_chain_with_rates(chain, cfg, RATE, ratio, period, &rates)
        };
        let base = price(&mut base_chain, &neutral);
        let other = price(&mut other_chain, &unrelated);
        assert_eq!(base, other, "at {period:?}");
        assert_eq!(base.is_ok(), period == Some(1024), "{base:?}");
        assert_eq!(
            swap_load(&base_chain),
            swap_load(&other_chain),
            "at {period:?}"
        );
    }
}

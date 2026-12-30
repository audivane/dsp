//! Building the chains the engine plays: the DSP chain, the resample-only
//! chain and the reduced fallbacks.
use super::*;

mod fallback;
pub(crate) use fallback::build_fallback_chain;

/// What the engine bypass resampler's designer builds for a pair: the
/// resample-only chain (its exact design check first).
pub(crate) fn bypass_chain_builder() -> bypass_design::DesignBuild<ActiveChain> {
    Arc::new(|k: &bypass_design::DesignKey| {
        build_resample_chain_for(k.output, k.quantum, k.input, k.ratio).map_err(|e| e.message)
    })
}

/// Build a resampling chain for an output section and quantum.
pub(crate) fn build_resample_chain_for(
    output: audivane_protocol::OutputConfig,
    quantum: u32,
    graph_rate: u32,
    ratio: RateRatio,
) -> Result<ActiveChain, EngineError> {
    crate::control::config::check_bypass_design(&output, graph_rate, ratio)
        .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, e))?;
    let config = crate::control::config::bypass_chain_config(output, graph_rate, ratio);
    let max_block = audivane_protocol::chain_max_block(quantum, graph_rate);
    let chain = Chain::try_new_resample_only(ChainSpec {
        config,
        sample_rate: graph_rate,
        channels: DEFAULT_CHANNELS,
        max_block,
        irs: None,
    })
    .map_err(|e| {
        EngineError::new(
            RpcError::INVALID_PARAMS,
            format!("invalid resample-only chain: {e}"),
        )
    })?;
    Ok(ActiveChain::Resample(Box::new(chain)))
}

#[cfg(test)]
pub(crate) fn build_active_chain(
    cfg: &EngineConfig,
    ir_cache: &mut IrCache,
    graph_rate: u32,
    actual_ratio: RateRatio,
    current_ab_side: AbSide,
) -> Result<(ActiveChain, Option<AbGains>, bool), EngineError> {
    build_active_chain_for_period(
        cfg,
        ir_cache,
        graph_rate,
        actual_ratio,
        current_ab_side,
        None,
    )
}

pub(super) fn build_active_chain_for_period(
    cfg: &EngineConfig,
    ir_cache: &mut IrCache,
    graph_rate: u32,
    actual_ratio: RateRatio,
    current_ab_side: AbSide,
    period_out: Option<u32>,
) -> Result<(ActiveChain, Option<AbGains>, bool), EngineError> {
    build_chain(
        cfg,
        ir_cache,
        graph_rate,
        actual_ratio,
        current_ab_side,
        true,
        period_out,
    )
    .map_err(ActiveChainError::into_engine)
}

pub(crate) enum ActiveChainError {
    Landing(EngineError),
    Other(EngineError),
}

impl ActiveChainError {
    fn into_engine(self) -> EngineError {
        match self {
            Self::Landing(err) | Self::Other(err) => err,
        }
    }
}

impl From<EngineError> for ActiveChainError {
    fn from(err: EngineError) -> Self {
        Self::Other(err)
    }
}

fn upsampler_refused(error: impl Into<String>) -> ActiveChainError {
    ActiveChainError::Landing(EngineError::new(RpcError::INVALID_PARAMS, error))
}

fn chain_error(error: audivane_dsp_core::chain::ChainError, context: &str) -> ActiveChainError {
    use audivane_dsp_core::chain::ChainError;
    let message = format!("invalid {context}: {error}");
    if matches!(error, ChainError::Upsampler(_)) {
        return upsampler_refused(message);
    }
    EngineError::new(RpcError::INVALID_PARAMS, message).into()
}

#[cfg(test)]
thread_local! {
    pub(super) static TEST_KERNEL_RATES: std::cell::RefCell<Option<audivane_dsp_core::upsampling::cpu_bench::KernelRates>> =
        const { std::cell::RefCell::new(None) };
}

/// Price the realized route after construction, with the same accounting
/// as admission. Store its callback share for the audio-thread swap decision.
pub(super) fn price_built_chain(
    chain: &mut ActiveChain,
    cfg: &EngineConfig,
    rate: u32,
    ratio: RateRatio,
    period_out: Option<u32>,
) -> Result<(), ActiveChainError> {
    use crate::control::cpu_budget as cpu;
    #[cfg(test)]
    if let Some(result) = TEST_KERNEL_RATES.with_borrow(|rates| {
        rates
            .as_ref()
            .map(|rates| price_built_chain_with_rates(chain, cfg, rate, ratio, period_out, rates))
    }) {
        return result;
    }
    let floor;
    let rates = match cpu::measured() {
        Some(rates) => rates,
        None => {
            floor = audivane_dsp_core::upsampling::cpu_bench::KernelRates::floor();
            &floor
        }
    };
    price_built_chain_with_rates(chain, cfg, rate, ratio, period_out, rates)
}

fn price_built_chain_with_rates(
    chain: &mut ActiveChain,
    cfg: &EngineConfig,
    rate: u32,
    ratio: RateRatio,
    period_out: Option<u32>,
    rates: &audivane_dsp_core::upsampling::cpu_bench::KernelRates,
) -> Result<(), ActiveChainError> {
    use crate::control::cpu_budget as cpu;
    let worst = cpu::realized_landing_cost(
        rates,
        cfg,
        rate,
        ratio,
        &chain.upsampler_callbacks(),
        period_out,
    )
    .map_err(upsampler_refused)?;
    if worst.binding_load() > cpu::RT_BUDGET {
        return Err(upsampler_refused(cpu::refusal(rates, &worst)));
    }
    set_callback_estimate(chain, cfg, rate, ratio, period_out, &worst, false);
    Ok(())
}

/// Report the price of the effective graph, including any Circuit fallback
/// actually built for this landing. The estimate never participates in refusal.
pub(super) fn set_callback_estimate(
    chain: &mut ActiveChain,
    cfg: &EngineConfig,
    rate: u32,
    ratio: RateRatio,
    period_out: Option<u32>,
    worst: &crate::control::cpu_budget::Worst,
    follower: bool,
) {
    use crate::control::cpu_budget as cpu;
    use audivane_dsp_core::chain::SwapLoad;

    let (graphs, capacity) = match chain {
        ActiveChain::Single(chain) | ActiveChain::Resample(chain) => {
            ([chain.config().harmonics.as_ref(), None], chain.max_block())
        }
        ActiveChain::Ab(chain) => (
            [0, 1].map(|side| chain.harmonics_tap_config(side).harmonics.as_ref()),
            chain.max_block(),
        ),
        ActiveChain::Bypass => return,
    };
    let mut load = SwapLoad {
        base: worst.load,
        dominant_base: worst.dominant_stage,
        ..Default::default()
    };
    cpu::add_harmonics_prices(
        &mut load,
        graphs,
        rate,
        ratio,
        cpu::callback_period(cfg, rate, ratio, period_out),
        capacity,
        follower,
    );
    match chain {
        ActiveChain::Single(chain) | ActiveChain::Resample(chain) => chain.set_callback_load(load),
        ActiveChain::Ab(chain) => chain.set_callback_load(load),
        ActiveChain::Bypass => {}
    }
}

/// Price the engine bypass resampler's chain as it will play: its upsampler
/// at the negotiated period, on one thread (channel workers never attach to
/// a resample-only chain), with nothing else of the DSP chain. A spare built
/// ahead of time carries no period, so this runs at every publication.
/// Stores its callback share as for the DSP chain. `Err`: over the
/// real-time budget at this period, or not priceable there, with why.
pub(super) fn price_resample_chain(
    chain: &mut ActiveChain,
    cfg: &EngineConfig,
    rate: u32,
    ratio: RateRatio,
    period_out: Option<u32>,
) -> Result<(), String> {
    use crate::control::cpu_budget as cpu;
    #[cfg(test)]
    if let Some(result) = TEST_KERNEL_RATES.with_borrow(|rates| {
        rates.as_ref().map(|rates| {
            price_resample_chain_with_rates(chain, cfg, rate, ratio, period_out, rates)
        })
    }) {
        return result;
    }
    let floor;
    let rates = match cpu::measured() {
        Some(rates) => rates,
        None => {
            floor = audivane_dsp_core::upsampling::cpu_bench::KernelRates::floor();
            &floor
        }
    };
    price_resample_chain_with_rates(chain, cfg, rate, ratio, period_out, rates)
}

fn price_resample_chain_with_rates(
    chain: &mut ActiveChain,
    cfg: &EngineConfig,
    rate: u32,
    ratio: RateRatio,
    period_out: Option<u32>,
    rates: &audivane_dsp_core::upsampling::cpu_bench::KernelRates,
) -> Result<(), String> {
    use crate::control::cpu_budget as cpu;
    let ActiveChain::Resample(resample) = &*chain else {
        return Ok(());
    };
    // The chain as built, alone and on one lane: the DSP config's other
    // stages, A/B and channel workers do not run with it.
    let mut priced = cfg.clone();
    priced.chain = resample.config().clone();
    priced.ab = None;
    priced.channel_workers = false;
    priced.dsp_enabled = true;
    let at = period_out.map_or_else(
        || "at the requested period".to_string(),
        |p| format!("at the {p}-frame device period"),
    );
    let worst = cpu::realized_landing_cost(
        rates,
        &priced,
        rate,
        ratio,
        &chain.upsampler_callbacks(),
        period_out,
    )
    .map_err(|e| format!("cannot be priced {at} ({e})"))?;
    if worst.binding_load() > cpu::RT_BUDGET {
        return Err(format!(
            "needs about {:.0}% of one core {at}, over the {:.0}% real-time budget",
            worst.load * 100.0,
            cpu::RT_BUDGET * 100.0
        ));
    }
    set_callback_estimate(chain, &priced, rate, ratio, period_out, &worst, false);
    Ok(())
}

/// Build a follower before its channel layout is known. Its caller prices
/// the finished inline layout before attaching a worker.
pub(super) fn build_unpriced_follower_chain(
    cfg: &EngineConfig,
    ir_cache: &mut IrCache,
    graph_rate: u32,
    ratio: RateRatio,
) -> Result<ActiveChain, ActiveChainError> {
    if codec::any_active(cfg) {
        return Err(EngineError::new(
            RpcError::INVALID_PARAMS,
            "Live codec cannot run on a follower",
        )
        .into());
    }
    if speaker::any_active(cfg) {
        return Err(EngineError::new(
            RpcError::INVALID_PARAMS,
            "Speaker Lab cannot run on a follower",
        )
        .into());
    }
    build_chain(cfg, ir_cache, graph_rate, ratio, AbSide::A, false, None).map(|(chain, _, _)| chain)
}

/// Each side's combined IRs (chain A
/// and, with A/B, chain B), exactly as loaded for the build at this graph
/// rate, are held to the convolution guards first ([`fn@conv_guard`]): a rate
/// change, or a file replaced at the same path since the config was
/// checked, cannot play a filter over the cap (the master's rebuild then
/// falls back to a chain without convolution, reported in status).
fn build_chain(
    cfg: &EngineConfig,
    ir_cache: &mut IrCache,
    graph_rate: u32,
    actual_ratio: RateRatio,
    current_ab_side: AbSide,
    price: bool,
    period_out: Option<u32>,
) -> Result<(ActiveChain, Option<AbGains>, bool), ActiveChainError> {
    let has_effect = chain_has_effect(cfg);
    if !cfg.dsp_enabled {
        // DSP off only ever opens x1 (until that reopen lands, nothing
        // plays).
        // No pair runs: status estimates the gains from the config.
        estimate_ab_gains(cfg, graph_rate, None, ir_cache)?;
        return Ok((ActiveChain::Bypass, None, false));
    }

    codec::validate_route(cfg).map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, e))?;
    speaker::validate_route(cfg).map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, e))?;
    if codec::any_active(cfg) && graph_rate != 48_000 {
        return Err(EngineError::new(
            RpcError::INVALID_PARAMS,
            "Live codec requires a 48 kHz stereo input",
        )
        .into());
    }
    if speaker::any_active(cfg) && graph_rate != 48_000 {
        return Err(EngineError::new(
            RpcError::INVALID_PARAMS,
            "Speaker Lab requires a 48 kHz stereo main chain",
        )
        .into());
    }
    speaker::validate_chain(&cfg.chain)
        .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, e))?;
    if let Some(ab) = &cfg.ab {
        speaker::validate_chain(&ab.chain_b)
            .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, e))?;
    }
    rational_upsamplers_fit(cfg, graph_rate, actual_ratio)
        .map_err(|e| upsampler_refused(format!("invalid chain: {e}")))?;
    let max_block = audivane_protocol::chain_max_block(cfg.quantum, graph_rate);
    #[cfg(not(target_family = "wasm"))]
    let input_period = period_out.map(|period| codec::input_period(actual_ratio, period));
    let a_cfg = at_master_volume(
        with_actual_ratio(
            cfg.chain.clone(),
            graph_rate,
            actual_ratio,
            cfg.auto_solver_landing,
        ),
        cfg,
    );

    let irs_a = load_and_combine_irs(&a_cfg.convolution, ir_cache, graph_rate)?;
    let brir_a = ir_cache.brir_for(a_cfg.crossfeed.as_ref())?;
    {
        let safety = &cfg.convolution_safety;
        if let Some(irs) = &irs_a {
            let gains = ir_cache.row_gains(irs, graph_rate, DEFAULT_CHANNELS, safety.subsonic_hz);
            conv_guard(
                &cfg.chain,
                AbSide::A,
                safety,
                &gains,
                "convolution",
                ConvBoostCap::Room,
            )?;
        }
        if let (Some(set), Some(cf)) = (
            &brir_a,
            a_cfg.crossfeed.as_ref().filter(|c| c.wants_binaural()),
        ) {
            binaural_guard(&cfg.chain, AbSide::A, safety, cf, set, graph_rate, ir_cache)?;
        }
    }

    if let Some(ab) = &cfg.ab {
        let b_cfg = at_master_volume(
            with_actual_ratio(ab.chain_b.clone(), graph_rate, actual_ratio, None),
            cfg,
        );
        let irs_b = load_and_combine_irs(&b_cfg.convolution, ir_cache, graph_rate)?;
        let brir_b = ir_cache.brir_for(b_cfg.crossfeed.as_ref())?;
        {
            let safety = &cfg.convolution_safety;
            if let Some(irs) = &irs_b {
                let gains =
                    ir_cache.row_gains(irs, graph_rate, DEFAULT_CHANNELS, safety.subsonic_hz);
                conv_guard(
                    &ab.chain_b,
                    AbSide::B,
                    safety,
                    &gains,
                    "convolution",
                    ConvBoostCap::Room,
                )?;
            }
            if let (Some(set), Some(cf)) = (
                &brir_b,
                b_cfg.crossfeed.as_ref().filter(|c| c.wants_binaural()),
            ) {
                binaural_guard(
                    &ab.chain_b,
                    AbSide::B,
                    safety,
                    cf,
                    set,
                    graph_rate,
                    ir_cache,
                )?;
            }
        }
        let level = AbLevel::from_config(&ab.level, ab.headroom);
        let spec_a = ChainSpec {
            config: a_cfg,
            sample_rate: graph_rate,
            channels: DEFAULT_CHANNELS,
            max_block,
            irs: irs_a,
        };
        let spec_b = ChainSpec {
            config: b_cfg,
            sample_rate: graph_rate,
            channels: DEFAULT_CHANNELS,
            max_block,
            irs: irs_b,
        };
        #[cfg(not(target_family = "wasm"))]
        let pair = {
            let fit_a = ir_cache.take_speaker(AbSide::A, &spec_a.config)?;
            let fit_b = ir_cache.take_speaker(AbSide::B, &spec_b.config)?;
            AbChain::new_for_period(
                spec_a,
                spec_b,
                level,
                [brir_a.as_ref(), brir_b.as_ref()],
                [fit_a, fit_b],
                input_period,
            )
        };
        #[cfg(target_family = "wasm")]
        let pair =
            AbChain::new_with_binaural(spec_a, spec_b, level, brir_a.as_ref(), brir_b.as_ref());
        let mut ab_chain = pair.map_err(|e| chain_error(e, "A/B chain"))?;
        if current_ab_side == AbSide::B {
            ab_chain.select(Side::B, 0);
        }
        let gains = ab_chain.gains();
        let mut chain = ActiveChain::Ab(Box::new(ab_chain));
        if price {
            price_built_chain(&mut chain, cfg, graph_rate, actual_ratio, period_out)?;
        }
        return Ok((chain, Some(gains), has_effect));
    }

    let spec = ChainSpec {
        config: a_cfg,
        sample_rate: graph_rate,
        channels: DEFAULT_CHANNELS,
        max_block,
        irs: irs_a,
    };
    #[cfg(not(target_family = "wasm"))]
    let chain = {
        let fit = ir_cache.take_speaker(AbSide::A, &spec.config)?;
        Chain::try_new_for_period(spec, brir_a, fit, input_period)
    };
    #[cfg(target_family = "wasm")]
    let chain = Chain::try_new_with_binaural(spec, brir_a);
    let chain = chain.map_err(|e| chain_error(e, "chain"))?;
    let mut chain = ActiveChain::Single(Box::new(chain));
    if price {
        price_built_chain(&mut chain, cfg, graph_rate, actual_ratio, period_out)?;
    }
    Ok((chain, None, has_effect))
}

/// `chain` with its Harmonics stage built at `cfg`'s master volume: the
/// knob at its volume point starts there (the audio thread then keeps it
/// on the volume).
pub(crate) fn at_master_volume(mut chain: ChainConfig, cfg: &EngineConfig) -> ChainConfig {
    if let Some(h) = &mut chain.harmonics {
        *h = audivane_dsp_core::harmonics::at_wiring_volume(h, volume::target_db(&cfg.volume));
    }
    chain
}

/// Check every upsampler `cfg` runs (chain A and, with A/B, chain B) at
/// the non-integer `ratio` from `graph_rate`, counting the pipelines the
/// config runs at once ([`crate::control::config::rational_pipelines`]).
/// The chain build itself only knows its own copy; this is what keeps a
/// config from running a design the budget refuses for it. Integer ratios
/// always pass (their limits are validated with the config).
pub(crate) fn rational_upsamplers_fit(
    cfg: &EngineConfig,
    graph_rate: u32,
    ratio: RateRatio,
) -> Result<(), String> {
    if ratio.is_integer() || !cfg.dsp_enabled {
        return Ok(());
    }
    let pipelines = crate::control::config::rational_pipelines(cfg.ab.is_some());
    side_fits("chain.upsampler", &cfg.chain, graph_rate, ratio, pipelines)?;
    if let Some(ab) = &cfg.ab {
        side_fits(
            "ab.chain_b.upsampler",
            &crate::control::ab_side::design_view(&ab.chain_b, &cfg.chain),
            graph_rate,
            ratio,
            pipelines,
        )?;
    }
    Ok(())
}

/// [`rational_upsamplers_fit`] for one side.
pub(crate) fn side_fits(
    field: &str,
    chain: &ChainConfig,
    graph_rate: u32,
    ratio: RateRatio,
    pipelines: usize,
) -> Result<(), String> {
    // Resolved against the chain's own (format-capped) output, as the chain
    // build does: a `match_output` budget is unresolved before.
    let up = crate::control::config::resolve_upsampler_for_output(
        &with_actual_ratio(chain.clone(), graph_rate, ratio, None).upsampler,
        &chain.output,
    );
    crate::control::config::check_rational_at(field, &up, graph_rate, ratio, pipelines)
}

/// Build and price the reduced single path selected by a negotiated fallback.
fn build_reduced_chain(
    cfg: &EngineConfig,
    config: &ChainConfig,
    ir_cache: &mut IrCache,
    graph_rate: u32,
    actual_ratio: RateRatio,
    period_out: Option<u32>,
    max_block: usize,
) -> Result<ActiveChain, EngineError> {
    let brir = ir_cache.brir_for(config.crossfeed.as_ref())?;
    let chain = Chain::try_new_with_binaural(
        ChainSpec {
            config: config.clone(),
            sample_rate: graph_rate,
            channels: DEFAULT_CHANNELS,
            max_block,
            irs: None,
        },
        brir,
    )
    .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, format!("invalid chain: {e}")))?;
    let mut chain = ActiveChain::Single(Box::new(chain));
    let mut effective = cfg.clone();
    effective.ab = None;
    effective.chain = config.clone();
    price_built_chain(&mut chain, &effective, graph_rate, actual_ratio, period_out)
        .map_err(ActiveChainError::into_engine)?;
    Ok(chain)
}

#[cfg(test)]
mod callback_tests {
    use super::*;
    use crate::engine::builder::tests::harness::test_cfg;
    use audivane_dsp_core::convolution::conv::ROOM_CONVOLUTION_BLOCK;
    use audivane_dsp_core::upsampling::{cpu_bench::KernelRates, design::budget::CallbackPeriod};
    use audivane_protocol::ipc::{AbConfig, AbHeadroom, LevelMatch};

    fn borderline_convolution(tag: &str) -> (std::path::PathBuf, EngineConfig, KernelRates) {
        let path =
            std::env::temp_dir().join(format!("avdsp-period-{tag}-{}.wav", std::process::id()));
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut wav = hound::WavWriter::create(&path, spec).unwrap();
        wav.write_sample(0.5_f32).unwrap();
        wav.finalize().unwrap();
        let mut cfg = EngineConfig {
            device: "hw:CARD=USB,DEV=0".into(),
            quantum: 256,
            dsp_enabled: true,
            channel_workers: false,
            chain: ChainConfig::neutral(),
            ..EngineConfig::default()
        };
        cfg.chain
            .convolution
            .push(audivane_protocol::ConvolutionConfig {
                enabled: true,
                name: None,
                ir_path: path.clone(),
                gain_db: 0.0,
                matrix: None,
                calibration: false,
                ir_lead: None,
            });
        let ratio = RateRatio::ONE;
        let mut chain = build_unpriced_follower_chain(&cfg, &mut IrCache::new(), 48_000, ratio)
            .ok()
            .unwrap();
        let period = CallbackPeriod::for_device(288, ratio);
        assert_eq!(period.partitions(ROOM_CONVOLUTION_BLOCK), 3);
        let mut rates = KernelRates::floor();
        let worst = crate::control::cpu_budget::realized_landing_cost(
            &rates,
            &cfg,
            48_000,
            ratio,
            &chain.upsampler_callbacks(),
            Some(288),
        )
        .unwrap();
        let factor = 1.0 / worst.load;
        for (_, rate) in rates.dot.iter_mut().chain(&mut rates.spectral) {
            *rate /= factor;
        }
        for (_, time) in &mut rates.fft {
            *time *= factor;
        }

        assert!(
            price_built_chain_with_rates(&mut chain, &cfg, 48_000, ratio, None, &rates).is_ok()
        );
        assert!(matches!(
            price_built_chain_with_rates(&mut chain, &cfg, 48_000, ratio, Some(288), &rates),
            Err(ActiveChainError::Landing(_)),
        ));
        (path, cfg, rates)
    }

    fn band_filter(taps: usize) -> audivane_protocol::UpsamplerConfig {
        audivane_dsp_core::upsampling::resample::ManualConfig {
            target: RateTarget::MaxRate(96_000),
            taps,
            ..Default::default()
        }
        .into_upsampler_config()
        .unwrap()
    }

    fn heavy_b_pair(
        a_preamp_db: f64,
        level: LevelMatch,
        headroom: AbHeadroom,
        b_crossfeed: bool,
    ) -> EngineConfig {
        let mut cfg = test_cfg();
        cfg.channel_workers = false;
        cfg.chain.upsampler = band_filter(1024);
        let mut b = cfg.chain.clone();
        b.upsampler = band_filter(16_384);
        if b_crossfeed {
            b.crossfeed = Some(audivane_protocol::CrossfeedConfig {
                enabled: true,
                mode: audivane_protocol::CrossfeedMode::Binaural,
                binaural_path: std::env::temp_dir().join(format!(
                    "audivane-missing-binaural-{}.sofa",
                    std::process::id()
                )),
                ..Default::default()
            });
        }
        cfg.chain.eq = Some(audivane_protocol::EqProfile {
            preamp_db: a_preamp_db,
            ..Default::default()
        });
        cfg.ab = Some(AbConfig {
            level,
            headroom,
            ..AbConfig::chain(b)
        });
        cfg
    }

    fn slow_spectral_rates() -> KernelRates {
        let mut rates = KernelRates::floor();
        for (_, rate) in &mut rates.spectral {
            *rate = 1.0e6;
        }
        rates
    }

    #[test]
    fn over_budget_ab_pair_lightens_side_b_and_keeps_full_a() {
        use crate::engine::builder::tests::harness::BuilderProcHarness;

        let mut cfg = heavy_b_pair(-12.0, LevelMatch::Off, AbHeadroom::Fixed { db: 3.0 }, false);
        // At this synthetic CPU speed the lighter B fits a 1024-frame
        // deadline. A shorter deadline can require dropping B altogether.
        cfg.quantum = 1024;
        let mut h = BuilderProcHarness::new(cfg);
        TEST_KERNEL_RATES.set(Some(slow_spectral_rates()));
        let open = h.negotiate(
            48_000,
            RateRatio::integer(2),
            SinkChoice::Dsp,
            SampleFormat::S32,
        );
        TEST_KERNEL_RATES.set(None);
        let msg = open.error.clone().unwrap_or_default();
        assert!(msg.contains("side B upsampler replaced by"), "{open:?}");
        assert!(!open.fatal, "{open:?}");
        // The pair stays live with its fixed headroom and full chain A (the
        // -12 dB EQ): -6 dBFS input - 12 dB EQ - 3 dB fixed headroom.
        let status = h.mirror.ab_status().unwrap();
        assert!(status.enabled);
        assert_eq!(status.current, Some(AbSide::A));
        assert_eq!(status.offset_db, 0.0);
        assert_eq!(status.gain_a_db, 0.0);
        assert_eq!(status.headroom_db, 3.0);
        let peak = h.measure_1khz_peak_db(2);
        assert!((peak + 21.0).abs() < 0.3, "{peak}");
    }

    #[test]
    fn over_budget_ab_pair_at_256_frames_falls_back_to_reduced_a() {
        use crate::engine::builder::tests::harness::BuilderProcHarness;

        let mut cfg = heavy_b_pair(-12.0, LevelMatch::Off, AbHeadroom::Fixed { db: 3.0 }, false);
        cfg.quantum = 256;
        let mut h = BuilderProcHarness::new(cfg);
        h.state.ab_side = AbSide::B;
        TEST_KERNEL_RATES.set(Some(slow_spectral_rates()));
        let open = h.negotiate(
            48_000,
            RateRatio::integer(2),
            SinkChoice::Dsp,
            SampleFormat::S32,
        );
        TEST_KERNEL_RATES.set(None);
        let msg = open.error.clone().unwrap_or_default();
        assert!(msg.contains("A/B off (chain A only)"), "{open:?}");
        assert!(!open.fatal, "{open:?}");
        let status = h.mirror.ab_status().unwrap();
        assert!(!status.enabled);
        assert_eq!(status.current, Some(AbSide::A));
        assert!(h.state.ab_gains.is_none());
        // Even the lighter B misses this deadline. With fixed headroom,
        // reduced A drops both the pair cut and the EQ, leaving the input level.
        let peak = h.measure_1khz_peak_db(2);
        assert!((peak + 6.0).abs() < 0.2, "{peak}");
    }

    #[test]
    fn reduced_fallback_reports_a_only_until_the_selected_pair_returns() {
        use crate::engine::builder::tests::harness::BuilderProcHarness;

        // B's binaural crossfeed file is unavailable, so no pair candidate
        // builds: A's nonzero pair cut must fall back to the reduced chain A,
        // never a full A without the pair's cuts.
        let cfg = heavy_b_pair(
            12.0,
            LevelMatch::Manual { offset_db: 12.0 },
            AbHeadroom::Fixed { db: 3.0 },
            true,
        );
        let mut h = BuilderProcHarness::new(cfg);
        h.state.ab_side = AbSide::B;
        // At x2 B's upsampler alone exceeds the budget.
        TEST_KERNEL_RATES.set(Some(slow_spectral_rates()));
        let open = h.negotiate(
            48_000,
            RateRatio::integer(2),
            SinkChoice::Dsp,
            SampleFormat::S32,
        );
        assert!(open.error.is_some() && !open.fatal, "{open:?}");
        let status = h.mirror.ab_status().unwrap();
        assert!(!status.enabled);
        assert_eq!(status.current, Some(AbSide::A));
        assert!(h.state.ab_gains.is_none());
        // Reduced A must not retain the +12 dB EQ without the pair's cuts.
        let peak = h.measure_1khz_peak_db(2);
        assert!((peak + 6.0).abs() < 0.2, "{peak}");

        // At 96 kHz neither side upsamples; with B's crossfeed cleared, the
        // same machine fits both.
        h.state.cfg.ab.as_mut().unwrap().chain_b.crossfeed = None;
        TEST_KERNEL_RATES.set(Some(KernelRates::floor()));
        let next = h.negotiate(96_000, RateRatio::ONE, SinkChoice::Dsp, SampleFormat::S32);
        TEST_KERNEL_RATES.set(None);
        assert!(next.error.is_none(), "{next:?}");
        let status = h.mirror.ab_status().unwrap();
        assert!(status.enabled);
        assert_eq!(status.current, Some(AbSide::B));
        assert_eq!(status.offset_db, 12.0);
    }

    #[test]
    fn over_budget_ab_pair_keeps_full_a_when_its_pair_cut_is_zero() {
        use crate::engine::builder::tests::harness::BuilderProcHarness;

        // Same unfixable pair (B's binaural crossfeed file unavailable), but
        // A's pair cut is zero: dropping A/B keeps full A with its -12 dB EQ.
        let cfg = heavy_b_pair(-12.0, LevelMatch::Off, AbHeadroom::Auto, true);
        let mut h = BuilderProcHarness::new(cfg);
        TEST_KERNEL_RATES.set(Some(slow_spectral_rates()));
        let open = h.negotiate(
            48_000,
            RateRatio::integer(2),
            SinkChoice::Dsp,
            SampleFormat::S32,
        );
        TEST_KERNEL_RATES.set(None);
        let msg = open.error.clone().unwrap_or_default();
        assert!(msg.contains("A/B off (chain A only)"), "{open:?}");
        assert!(!open.fatal, "{open:?}");
        let status = h.mirror.ab_status().unwrap();
        assert!(!status.enabled);
        assert_eq!(status.current, Some(AbSide::A));
        let peak = h.measure_1khz_peak_db(2);
        // Full chain A: -6 dBFS input - 12 dB EQ.
        assert!((peak + 18.0).abs() < 0.3, "{peak}");
    }

    #[test]
    fn a_realized_288_frame_unity_callback_can_refuse_a_nominal_256_frame_chain() {
        let (path, mut cfg, rates) = borderline_convolution("retained");
        let ratio = RateRatio::ONE;
        use crate::engine::builder::tests::harness::BuilderProcHarness;
        use audivane_io_core::driver::EngineAudioProcessor;
        use audivane_io_core::lifecycle::decide_rt_reopen;

        cfg.outputs.keep_dac_awake = true;
        let mut before = cfg.clone();
        before.chain.convolution.clear();
        let key = NegotiatedKey {
            graph_rate: 48_000,
            period_out: Some(288),
            buffer_out: None,
            rates: None,
            refused: Rungs::EMPTY,
            transient: Rungs::EMPTY,
            generation: 0,
            session: 0,
        };
        TEST_KERNEL_RATES.set(Some(rates));
        let mut edits = Vec::new();
        for (open_sink, edit_state, edit_sink) in [
            (SinkChoice::Dsp, EngineState::Ready, None),
            (
                SinkChoice::Direct,
                EngineState::Playing,
                Some(SinkChoice::Direct),
            ),
        ] {
            let mut h = BuilderProcHarness::new(before.clone());
            h.state.landing.key = Some(key);
            let open = h.negotiate(48_000, ratio, open_sink, SampleFormat::S32);
            assert!(open.error.is_none(), "{open:?}");
            let generation = h.state.publication.config_generation();
            let edit = h.state.apply_config_at_landing(
                &cfg,
                &h.mirror,
                edit_state,
                48_000,
                edit_sink,
                None,
                None,
                ApplyKind::CalibrationReload,
            );

            // As on the retained PCM, the idle processor takes queued edits
            // and the handoff to DSP uses this chain without a negotiation.
            h.proc.poll_updates(open_sink, 48_000, ratio, false);
            assert_eq!(
                decide_rt_reopen(
                    to_driver_config(&cfg).desired_dsp(0),
                    Some(key),
                    open_sink,
                    SinkChoice::Dsp,
                    48_000,
                    48_000,
                    ratio,
                ),
                None
            );
            assert!(h.proc.has_chain_for(SinkChoice::Dsp, ratio));
            h.proc.stream_prepared();
            h.proc.poll_updates(SinkChoice::Dsp, 48_000, ratio, true);
            let input = [0.0_f32; 288 * 2];
            h.proc.process_block(
                SinkChoice::Dsp,
                &input,
                &input,
                &mut [0; 288 * 2],
                2,
                ratio,
                48_000,
                0,
            );
            edits.push((edit_sink, edit, h.proc.active_generation(), generation));
        }
        // A Direct open can build a DSP chain that the same PCM will play.
        let mut direct = BuilderProcHarness::new(cfg.clone());
        direct.state.landing.key = Some(key);
        let open = direct.negotiate(48_000, ratio, SinkChoice::Direct, SampleFormat::S32);
        let mut reopened = BuilderProcHarness::new(cfg);
        reopened.state.landing.key = Some(key.with_period(256));
        let nominal = reopened.negotiate(48_000, ratio, SinkChoice::Dsp, SampleFormat::S32);
        assert!(nominal.error.is_none(), "{nominal:?}");
        reopened.state.landing.key = Some(key);
        let reopened = reopened.negotiate(48_000, ratio, SinkChoice::Direct, SampleFormat::S32);
        TEST_KERNEL_RATES.set(None);
        std::fs::remove_file(path).unwrap();

        assert!(
            edits.iter().all(|(_, edit, _, _)| edit.is_err()),
            "calibration accepted on a retained PCM: {edits:?}; Direct opens: {open:?}, {reopened:?}"
        );
        for (_, edit, played, previous) in edits {
            let error = edit.unwrap_err();
            assert!(error.message.contains("convolution"), "{error:?}");
            assert_eq!(played, previous);
        }
        for direct in [open, reopened] {
            assert!(
                direct
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("convolution")),
                "{direct:?}"
            );
        }
    }

    #[test]
    fn a_calibration_edit_waits_for_the_pending_output_period() {
        use crate::engine::builder::tests::harness::BuilderProcHarness;
        use audivane_io_core::driver::EngineAudioProcessor;

        const RATE: u32 = 48_000;
        const SINK: SinkChoice = SinkChoice::Dsp;
        let (path, cfg, rates) = borderline_convolution("new-output");
        let ratio = RateRatio::ONE;
        let mut before = cfg.clone();
        before.chain.convolution.clear();
        let old_output = to_driver_config(&before);
        let negotiate = |h: &mut BuilderProcHarness, output: &EngineDriverConfig, period| {
            let key = NegotiatedKey {
                graph_rate: RATE,
                period_out: Some(period),
                buffer_out: None,
                rates: None,
                refused: Rungs::EMPTY,
                transient: Rungs::EMPTY,
                generation: 0,
                session: 0,
            };
            h.state.negotiated_on(
                output,
                key,
                RATE,
                ratio,
                SINK,
                SampleFormat::S32,
                &h.mirror,
                &h.ab_atomic,
                None,
            )
        };
        TEST_KERNEL_RATES.set(Some(rates));

        // The driver can still report Playing before it reads the forced
        // reopen request. A reopen of the same device also gets a new request.
        for (change_device, pending_state) in [
            (true, EngineState::Switching),
            (false, EngineState::Playing),
        ] {
            let mut new_output = before.clone();
            if change_device {
                new_output.device = "hw:CARD=USB_1,DEV=0".into();
            } else {
                new_output.formats = vec![SampleFormat::S32];
            }
            let target = EngineConfig {
                chain: cfg.chain.clone(),
                ..new_output.clone()
            };
            for (old_period, new_period) in [(288, 256), (256, 288)] {
                let mut h = BuilderProcHarness::new(before.clone());
                let open = negotiate(&mut h, &old_output, old_period);
                assert!(open.error.is_none(), "{open:?}");
                h.proc.poll_updates(SINK, RATE, ratio, false);
                let reopen = h
                    .state
                    .apply_config(
                        &new_output,
                        &h.mirror,
                        EngineState::Playing,
                        RATE,
                        Some(SINK),
                        None,
                    )
                    .unwrap();
                assert!(reopen);

                // An old open finishing now cannot clear the pending request.
                let stale = negotiate(&mut h, &old_output, old_period);
                assert!(stale.superseded, "{stale:?}");
                let edit = h
                    .state
                    .apply_config_at_landing(
                        &target,
                        &h.mirror,
                        pending_state,
                        RATE,
                        Some(SINK),
                        None,
                        None,
                        ApplyKind::CalibrationReload,
                    )
                    .unwrap();
                assert!(!edit.force_reopen);
                assert_eq!(h.mirror.requested_swap_seq.load(Ordering::Acquire), 0);
                h.proc.poll_updates(SINK, RATE, ratio, false);
                assert_eq!(h.proc.active_generation(), 0);
                let mut output = to_driver_config(&new_output);
                output.output_request = h.state.output_request;
                let open = negotiate(&mut h, &output, new_period);
                assert!(!open.superseded, "{open:?}");
                h.proc.poll_updates(SINK, RATE, ratio, false);
                assert!(h.proc.is_chain_ready(SINK, ratio, open.required_chain_seq));
                assert_eq!(Some(h.proc.active_generation()), edit.master_generation);

                let latency = h.proc.conv_latency_frames(SINK);
                if new_period == 288 {
                    assert!(
                        open.error
                            .as_deref()
                            .is_some_and(|error| error.contains("convolution")),
                        "{open:?}"
                    );
                    assert_eq!(latency, 0);
                } else {
                    assert!(open.error.is_none(), "{open:?}");
                    assert!(latency > 0);
                }
            }
        }

        TEST_KERNEL_RATES.set(None);
        std::fs::remove_file(path).unwrap();
    }
}

#[cfg(test)]
mod bypass_price_tests;

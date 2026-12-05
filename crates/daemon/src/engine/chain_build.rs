//! Building the chains the engine plays: the DSP chain, the resample-only
//! chain and the reduced fallbacks.
use super::*;

/// What the engine bypass resampler's designer builds for a pair: the
/// resample-only chain (its exact design check first).
pub(crate) fn bypass_chain_builder() -> bypass_design::DesignBuild<ActiveChain> {
    Arc::new(|k: &bypass_design::DesignKey| {
        build_resample_chain_for(k.output, k.quantum, k.input, k.ratio).map_err(|e| e.message)
    })
}

/// [`build_resample_chain`] for an output section and quantum.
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
    let chain = Chain::try_new(ChainSpec {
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

pub(crate) fn build_active_chain(
    cfg: &EngineConfig,
    ir_cache: &mut IrCache,
    graph_rate: u32,
    actual_ratio: RateRatio,
    current_ab_side: AbSide,
) -> Result<(ActiveChain, Option<AbGains>, bool), EngineError> {
    build_active_chain_guarded(
        cfg,
        ir_cache,
        graph_rate,
        actual_ratio,
        current_ab_side,
        true,
    )
}

/// [`build_active_chain`]; with `guard`, each side's combined IRs (chain A
/// and, with A/B, chain B), exactly as loaded for the build at this graph
/// rate, are held to the convolution guards first ([`conv_guard`]): a rate
/// change, or a file replaced at the same path since the config was
/// checked, cannot play a filter over the cap (the master's rebuild then
/// falls back to a chain without convolution, reported in status).
pub(crate) fn build_active_chain_guarded(
    cfg: &EngineConfig,
    ir_cache: &mut IrCache,
    graph_rate: u32,
    actual_ratio: RateRatio,
    current_ab_side: AbSide,
    guard: bool,
) -> Result<(ActiveChain, Option<AbGains>, bool), EngineError> {
    let has_effect = chain_has_effect(cfg);
    if !cfg.dsp_enabled {
        // DSP off only ever opens x1 (until that reopen lands, nothing
        // plays).
        // No pair runs: status estimates the gains from the config.
        estimate_ab_gains(cfg, graph_rate, None, ir_cache)?;
        return Ok((ActiveChain::Bypass, None, false));
    }

    rational_upsamplers_fit(cfg, graph_rate, actual_ratio)
        .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, format!("invalid chain: {e}")))?;
    let max_block = audivane_protocol::chain_max_block(cfg.quantum, graph_rate);
    let a_cfg = at_master_volume(
        with_actual_ratio(
            limiting(cfg.chain.clone()),
            graph_rate,
            actual_ratio,
            cfg.auto_solver_landing,
        ),
        cfg,
    );

    let irs_a = load_and_combine_irs(&a_cfg.convolution, ir_cache, graph_rate)?;
    let brir_a = ir_cache.brir_for(a_cfg.crossfeed.as_ref())?;
    if guard {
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
            with_actual_ratio(limiting(ab.chain_b.clone()), graph_rate, actual_ratio, None),
            cfg,
        );
        let irs_b = load_and_combine_irs(&b_cfg.convolution, ir_cache, graph_rate)?;
        let brir_b = ir_cache.brir_for(b_cfg.crossfeed.as_ref())?;
        if guard {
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
        let mut ab_chain =
            AbChain::new_with_binaural(spec_a, spec_b, level, brir_a.as_ref(), brir_b.as_ref())
                .map_err(|e| {
                    EngineError::new(RpcError::INVALID_PARAMS, format!("invalid A/B chain: {e}"))
                })?;
        if current_ab_side == AbSide::B {
            ab_chain.select(Side::B, 0);
        }
        let gains = ab_chain.gains();
        return Ok((ActiveChain::Ab(Box::new(ab_chain)), Some(gains), has_effect));
    }

    let spec = ChainSpec {
        config: a_cfg,
        sample_rate: graph_rate,
        channels: DEFAULT_CHANNELS,
        max_block,
        irs: irs_a,
    };
    let chain = Chain::try_new_with_binaural(spec, brir_a)
        .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, format!("invalid chain: {e}")))?;
    Ok((ActiveChain::Single(Box::new(chain)), None, has_effect))
}

/// `chain` with its output limiter on: processing never runs without it
/// (the config's normalization stores `off` as `limit`; this holds for any
/// config that reaches a build).
pub(crate) fn limiting(mut chain: ChainConfig) -> ChainConfig {
    if chain.limiter.mode == audivane_protocol::LimiterMode::Off {
        chain.limiter.mode = audivane_protocol::LimiterMode::Limit;
    }
    chain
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

/// Build a reduced chain that is still valid for `actual_ratio` after
/// [`build_active_chain`] failed for the freshly negotiated format.
///
/// Policy: keep as much of the requested processing as possible, because the
/// alternative is silent playback on a stale chain or being stuck in
/// `Switching`/`Error`.
///
/// 1. At a fractional or decimating ratio an upsampler itself may not run there
///    (a preset without a rule for it, or a design over the cost limit), on
///    either A/B side ([`rational_upsamplers_fit`]): replace it on both sides by
///    a short safe design ([`rational_fallback_upsampler`]) and keep EQ,
///    convolution, A/B and the rest.
/// 2. Disable convolution on both A/B sides and rebuild (with the safe upsampler
///    when step 1 replaced it). A missing or invalid IR at the new rate is the
///    common failure (the per-rate cache key changes when the file or its mtime
///    disappears), and EQ/upsampling stay intact.
/// 3. If that still fails, build chain A's upsampler (or the safe design) with
///    its limiter, and pitch, crossfeed and harmonics when they build: no EQ, no
///    convolution, no A/B, at the same ratio so the resume gate's ratio check
///    matches.
///
/// Returns the chain with what was given up, for status.
pub(crate) fn build_fallback_chain(
    cfg: &EngineConfig,
    ir_cache: &mut IrCache,
    graph_rate: u32,
    actual_ratio: RateRatio,
    current_ab_side: AbSide,
) -> Result<(ActiveChain, Option<AbGains>, bool, String), EngineError> {
    const REPLACED: &str = "the upsampler replaced by a short safe design";
    let mut base = cfg.clone();
    let mut replaced = false;
    if rational_upsamplers_fit(cfg, graph_rate, actual_ratio).is_err() {
        let pipelines = crate::control::config::rational_pipelines(cfg.ab.is_some());
        let safe = rational_fallback_upsampler(graph_rate, actual_ratio, pipelines);
        let replace = |u: &mut UpsamplerConfig| {
            *u = UpsamplerConfig {
                target: u.target,
                ..safe.clone()
            };
        };
        let kept = if cfg.ab.is_some() {
            "EQ, convolution and A/B kept"
        } else {
            "EQ and convolution kept"
        };
        replace(&mut base.chain.upsampler);
        if let Some(ab) = &mut base.ab {
            replace(&mut ab.chain_b.upsampler);
        }
        replaced = true;
        if let Ok((chain, offset, effect)) =
            build_active_chain(&base, ir_cache, graph_rate, actual_ratio, current_ab_side)
        {
            return Ok((chain, offset, effect, format!("{REPLACED} ({kept})")));
        }
    }

    // Every later step keeps chain A's upsampler (or the safe design).
    // When that design is what failed, a retry would only repeat it (an
    // automatic-taps search, say): report it at once. The automatic design
    // is cached, so this is cheap. (At a rational ratio the check above
    // already replaced a design that fails.)
    if !replaced && !actual_ratio.is_unity() && cfg.dsp_enabled {
        let resolved = crate::control::config::resolve_upsampler_for_output(
            &base.chain.upsampler,
            &base.chain.output,
        );
        let cx = audivane_dsp_core::design::BuildContext {
            source_rate: graph_rate,
            ratio: actual_ratio,
            channels: 2,
            max_block: 1024,
            pipelines: crate::control::config::rational_pipelines(base.ab.is_some()),
            output: base.chain.output,
            workspace: audivane_dsp_core::design::budget::design_workspace(),
        };
        if let Ok(named) = audivane_dsp_core::design::Named::of(&resolved)
            && named.preset.is_none()
            && let Err(e) = audivane_dsp_core::design::searched_feasibility(&named.design, &cx)
        {
            return Err(EngineError::new(
                RpcError::INVALID_PARAMS,
                format!("upsampler design failed: {e}"),
            ));
        }
    }

    let mut stripped = base.clone();
    stripped.chain.convolution.clear();
    if let Some(ab) = &mut stripped.ab {
        ab.chain_b.convolution.clear();
    }
    // Without convolution to drop, this would rebuild the chain that
    // already failed.
    if stripped != base
        && let Ok((chain, offset, effect)) = build_active_chain(
            &stripped,
            ir_cache,
            graph_rate,
            actual_ratio,
            current_ab_side,
        )
    {
        let msg = if replaced {
            format!("{REPLACED} and convolution disabled")
        } else {
            "convolution disabled".to_string()
        };
        return Ok((chain, offset, effect, msg));
    }

    // Last resort: chain A's upsampler and limiter (a safety stage, never
    // dropped), with pitch, crossfeed and harmonics when they build, at
    // exactly the negotiated ratio.
    let full = with_actual_ratio(
        ChainConfig {
            upsampler: base.chain.upsampler.clone(),
            limiter: limiting(cfg.chain.clone()).limiter,
            output: cfg.chain.output,
            pitch: cfg.chain.pitch.clone(),
            crossfeed: cfg.chain.crossfeed.clone(),
            harmonics: cfg.chain.harmonics.clone(),
            ..ChainConfig::neutral()
        },
        graph_rate,
        actual_ratio,
        cfg.auto_solver_landing,
    );
    let bare = ChainConfig {
        pitch: Default::default(),
        crossfeed: None,
        harmonics: None,
        ..full.clone()
    };
    let given_up = |replaced: bool, extras_dropped: bool| {
        let mut dropped = vec!["EQ", "convolution"];
        if extras_dropped {
            if cfg.chain.pitch.is_active() {
                dropped.push("pitch");
            }
            if cfg.chain.crossfeed.as_ref().is_some_and(|c| c.is_active()) {
                dropped.push("crossfeed");
            }
            if cfg.chain.harmonics.as_ref().is_some_and(|h| h.is_active()) {
                dropped.push("harmonics");
            }
        }
        let last = dropped.pop().unwrap_or_default();
        let mut msg = if dropped.is_empty() {
            format!("{last} disabled")
        } else {
            format!("{} and {last} disabled", dropped.join(", "))
        };
        if cfg.ab.is_some() {
            msg.push_str(", A/B off (chain A only)");
        }
        if replaced {
            msg.push_str(&format!(", {REPLACED}"));
        }
        msg
    };
    if full.is_passthrough() {
        return Ok((ActiveChain::Bypass, None, false, given_up(replaced, false)));
    }
    let max_block = audivane_protocol::chain_max_block(cfg.quantum, graph_rate);
    let build = |config: &ChainConfig, ir_cache: &mut IrCache| {
        let brir = ir_cache.brir_for(config.crossfeed.as_ref())?;
        Chain::try_new_with_binaural(
            ChainSpec {
                config: config.clone(),
                sample_rate: graph_rate,
                channels: DEFAULT_CHANNELS,
                max_block,
                irs: None,
            },
            brir,
        )
        .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, format!("invalid chain: {e}")))
    };
    let mut attempts = vec![(full.clone(), replaced, false)];
    if bare != full {
        attempts.push((bare.clone(), replaced, true));
    }
    // A rational ratio the configured filter cannot run at (too long, or a
    // preset without a rule for it): a short safe design instead, so the
    // ratio the device was opened at still plays.
    if !actual_ratio.is_integer() && !replaced {
        let safe = |mut c: ChainConfig| {
            c.upsampler = UpsamplerConfig {
                target: c.upsampler.target,
                ..rational_fallback_upsampler(
                    graph_rate,
                    actual_ratio,
                    crate::control::config::rational_pipelines(false),
                )
            };
            c
        };
        attempts.push((safe(full.clone()), true, false));
        if bare != full {
            attempts.push((safe(bare), true, true));
        }
    }
    let mut last_err = None;
    for (config, replaced, extras_dropped) in attempts {
        match build(&config, ir_cache) {
            Ok(chain) => {
                return Ok((
                    ActiveChain::Single(Box::new(chain)),
                    None,
                    true,
                    given_up(replaced, extras_dropped),
                ));
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(EngineError::new(
        RpcError::INVALID_PARAMS,
        format!(
            "invalid fallback chain: {}",
            last_err.map_or_else(String::new, |e| e.to_string())
        ),
    ))
}

/// Taps per sample at the lower of the two rates of the rational fallback
/// design ([`rational_fallback_upsampler`]).
pub(crate) const RATIONAL_FALLBACK_TAPS: u32 = 256;

/// The design a rational fallback chain runs from `graph_rate` at `ratio`
/// with `pipelines` copies at once: Kaiser beta 14 with the stopband edge at
/// the lower Nyquist (about 140 dB), [`RATIONAL_FALLBACK_TAPS`] taps per
/// sample at the lower of the two rates (so a decimating ratio gets a kernel
/// as sharp, relative to its output band, as an upsampling one), cut to what
/// the rational cost limit allows. Flat (within 0.1 dB) to about 0.9 of the
/// lower Nyquist.
pub(crate) fn rational_fallback_upsampler(
    graph_rate: u32,
    ratio: RateRatio,
    pipelines: usize,
) -> UpsamplerConfig {
    // Taps per input sample: scaled by in/out when decimating.
    let per_input = (RATIONAL_FALLBACK_TAPS as u64 * u64::from(ratio.down))
        .div_ceil(u64::from(ratio.up))
        .max(u64::from(RATIONAL_FALLBACK_TAPS)) as usize;
    let fits =
        crate::control::config::max_rational_taps_per_input(graph_rate, ratio, pipelines, false);
    audivane_dsp_core::resample::ManualConfig {
        taps: per_input.min(fits).max(16),
        taps_unit: audivane_protocol::TapsUnit::Input,
        kaiser_beta: 14.0,
        cutoff_mode: audivane_protocol::CutoffMode::NyquistStop,
        ..audivane_dsp_core::resample::ManualConfig::default()
    }
    .into_upsampler_config()
    .expect("valid fallback design")
}

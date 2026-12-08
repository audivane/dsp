//! Validating an engine config and the chain helpers the builders share
//! (A/B gains, dither cap, the negotiated ratio).
use super::*;
use audivane_protocol::CircuitSolverRate;

/// Preflight ordered circuit paths and explicit solver tiers at the
/// negotiated or predicted output rate. The circuit build cache serves
/// the later chain build.
pub(crate) fn validate_fixed_circuit_at(
    chain: &ChainConfig,
    graph_rate: u32,
    ratio: RateRatio,
) -> Result<(), String> {
    let Some(harmonics) = &chain.harmonics else {
        return Ok(());
    };
    let rate = ratio
        .output_rate(graph_rate)
        .ok_or_else(|| format!("{graph_rate} Hz x {ratio} is not a whole output rate"))?;
    audivane_dsp_core::harmonics::validate_wiring_at(harmonics, f64::from(rate))
        .map_err(|error| error.to_string())
}

/// Validate `cfg` for the engine at `rate`; the convolution guards'
/// warnings of every chain on success.
pub(crate) fn validate_engine_config(
    cfg: &EngineConfig,
    ir_cache: &mut IrCache,
    rate: u32,
) -> Result<Vec<audivane_protocol::ipc::ConvWarning>, EngineError> {
    // The waiting engine where there is no output driver: no device needed.
    if cfg.device.trim().is_empty() && super::HAS_OUTPUT_DRIVER {
        return Err(EngineError::new(
            RpcError::INVALID_PARAMS,
            "device must not be empty",
        ));
    }
    if !(MIN_QUANTUM..=MAX_QUANTUM).contains(&cfg.quantum) || !cfg.quantum.is_power_of_two() {
        return Err(EngineError::new(
            RpcError::INVALID_PARAMS,
            format!(
                "quantum must be a power of two between {MIN_QUANTUM} and {MAX_QUANTUM} (got {})",
                cfg.quantum
            ),
        ));
    }
    if cfg.rate.default_rate < 8_000 {
        return Err(EngineError::new(
            RpcError::INVALID_PARAMS,
            "rate.default_rate must be >= 8000",
        ));
    }
    if !cfg.volume.volume_db.is_finite()
        || !(VOLUME_MIN_DB..=VOLUME_MAX_DB).contains(&cfg.volume.volume_db)
    {
        return Err(EngineError::new(
            RpcError::INVALID_PARAMS,
            format!("volume_db must be in {VOLUME_MIN_DB}..={VOLUME_MAX_DB}"),
        ));
    }
    if !cfg.volume.balance_db.is_finite()
        || !(-BALANCE_MAX_DB..=BALANCE_MAX_DB).contains(&cfg.volume.balance_db)
    {
        return Err(EngineError::new(
            RpcError::INVALID_PARAMS,
            format!("balance_db must be in -{BALANCE_MAX_DB}..={BALANCE_MAX_DB}"),
        ));
    }
    validate_chain_params(&cfg.chain)?;
    validate_tilt_at_rate(&cfg.chain, rate)?;

    if let Some(ab) = &cfg.ab {
        validate_chain_params(&ab.chain_b)?;
        validate_tilt_at_rate(&ab.chain_b, rate)?;
        // B's bits and dither may differ (its own quantizer).
        let ratio_a = resolve_rate_ratio(cfg.chain.upsampler.target, rate);
        let ratio_b = resolve_rate_ratio(ab.chain_b.upsampler.target, rate);
        if ratio_a != ratio_b || cfg.chain.upsampler.target != ab.chain_b.upsampler.target {
            return Err(EngineError::new(
                RpcError::INVALID_PARAMS,
                format!("A/B upsampling ratios differ: {ratio_a} vs {ratio_b}"),
            ));
        }
    }
    cfg.convolution_safety
        .validate()
        .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, e))?;
    let safety = &cfg.convolution_safety;
    let mut warnings = check_chain_conv(&cfg.chain, AbSide::A, safety, ir_cache, rate)?;
    if let Some(ab) = &cfg.ab {
        warnings.extend(check_chain_conv(
            &ab.chain_b,
            AbSide::B,
            safety,
            ir_cache,
            rate,
        )?);
    }
    // Each follower's own chain, where its convolution differs from A's
    // (chain A's is checked above).
    for f in &cfg.outputs.followers {
        if f.chain_patch.is_none() {
            continue;
        }
        let own = crate::control::follower_chain::config(cfg, f);
        validate_chain_params(&own.chain)?;
        validate_tilt_at_rate(&own.chain, rate)?;
        if own.chain.convolution == cfg.chain.convolution && own.chain.limiter == cfg.chain.limiter
        {
            continue;
        }
        let tag = |m: String| format!("follower {}: {m}", f.device);
        let found = check_chain_conv(&own.chain, AbSide::A, safety, ir_cache, rate)
            .map_err(|e| EngineError::new(e.code, tag(e.message)))?;
        warnings.extend(found.into_iter().map(|mut w| {
            w.device = Some(f.device.clone());
            w.message = tag(std::mem::take(&mut w.message));
            w
        }));
    }
    Ok(warnings)
}

/// The overload hold's acknowledgement ([`crate::api::VarispeedRequest::hold_ack`]):
/// the sequence the audio thread applies (`rt_ack`), except that a
/// retirement (`Off`, given as `seq`) counts only once the stage is gone
/// (`retired`: none on the audio thread, nothing left queued).
pub(crate) fn varispeed_hold_ack(
    hold: crate::api::VarispeedHold,
    seq: u64,
    rt_ack: u64,
    retired: bool,
) -> u64 {
    if hold == crate::api::VarispeedHold::Off && rt_ack >= seq && !retired {
        seq.saturating_sub(1)
    } else {
        rt_ack
    }
}

/// Design the tilt at the stream rate, so a config whose filter cannot be
/// built (band, pivot, or a design that misses its accuracy check) is
/// rejected before it is applied, not only when the chain is rebuilt.
pub(crate) fn validate_tilt_at_rate(c: &ChainConfig, rate: u32) -> Result<(), EngineError> {
    if let Some(eq) = c.eq.as_ref()
        && (eq.tilt.is_some_and(|t| t.enabled) || eq.tilt_high.is_some_and(|t| t.enabled))
    {
        audivane_dsp_core::tilt::TiltFilter::design_stage(
            eq.tilt.as_ref(),
            eq.tilt_high.as_ref(),
            f64::from(rate),
        )
        .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, e))?;
    }
    Ok(())
}

pub(crate) fn validate_chain_params(c: &ChainConfig) -> Result<(), EngineError> {
    c.limiter
        .validate()
        .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, e))?;
    if !(1..=32).contains(&c.output.bits) {
        return Err(EngineError::new(
            RpcError::INVALID_PARAMS,
            format!("invalid output.bits: {}", c.output.bits),
        ));
    }
    if !matches!(c.upsampler.target, RateTarget::Off) {
        let named = audivane_dsp_core::design::Named::of(&c.upsampler)
            .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, format!("upsampler: {e}")))?;
        if named.preset.is_none()
            && let Err(e) = audivane_dsp_core::design::check::check(&named.design)
        {
            return Err(EngineError::new(
                RpcError::INVALID_PARAMS,
                format!("upsampler.{e}"),
            ));
        }
    }
    Ok(())
}

/// The A/B gains from the configs alone, for the paths that build no pair
/// (a built pair reports its own, with the IR and upsampler terms).
pub(crate) fn estimate_ab_gains(
    cfg: &EngineConfig,
    rate: u32,
    landing: Option<RateRatio>,
    ir_cache: &mut IrCache,
) -> Result<AbGains, EngineError> {
    let Some(ab) = &cfg.ab else {
        return Ok(AbGains::default());
    };
    // A binaural crossfeed's loudness is only known from its measured
    // responses, so the estimate loads them (memoised) as the pair does.
    let brir_a = ir_cache.brir_for(cfg.chain.crossfeed.as_ref())?;
    let brir_b = ir_cache.brir_for(ab.chain_b.crossfeed.as_ref())?;
    let landed = landing.map(|ratio| {
        (
            with_actual_ratio(cfg.chain.clone(), rate, ratio, cfg.auto_solver_landing),
            with_actual_ratio(ab.chain_b.clone(), rate, ratio, None),
        )
    });
    let (a, b) = landed
        .as_ref()
        .map_or((&cfg.chain, &ab.chain_b), |(a, b)| (a, b));
    AbChain::estimate_gains_with(
        a,
        b,
        rate,
        AbLevel::from_config(&ab.level, ab.headroom),
        brir_a.as_ref(),
        brir_b.as_ref(),
    )
    .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, e))
}

/// `cfg` with `output.bits` (chain A and B) capped at the container width of
/// the negotiated format: "Dither to 24" on an S16 device dithers to 16
/// instead of leaving the S16 packer to truncate the low 8 bits.
pub(crate) fn cap_dither_bits(cfg: &EngineConfig, format: Option<SampleFormat>) -> EngineConfig {
    let mut out = cfg.clone();
    out.chain.output.bits = effective_dither_bits(cfg.chain.output.bits, format);
    if let Some(ab) = &mut out.ab {
        ab.chain_b.output.bits = effective_dither_bits(ab.chain_b.output.bits, format);
    }
    out
}

/// `cfg` with the upsampler target replaced by the ratio the device was
/// actually opened at from `graph_rate`.
pub(crate) fn with_actual_ratio(
    mut cfg: ChainConfig,
    graph_rate: u32,
    actual_ratio: RateRatio,
    auto_landing: Option<(u32, u32)>,
) -> ChainConfig {
    cfg.upsampler.target = if actual_ratio.is_unity() {
        RateTarget::Off
    } else if let Some(r) = actual_ratio.as_integer() {
        RateTarget::Ratio(r)
    } else {
        RateTarget::Rate(actual_ratio.output_rate(graph_rate).unwrap_or(graph_rate))
    };
    if let Some(harmonics) = &mut cfg.harmonics
        && !actual_ratio
            .output_rate(graph_rate)
            .is_some_and(|output_rate| {
                auto_landing == Some((graph_rate, output_rate))
                    && reduced_solver_rate(graph_rate, output_rate).is_some()
            })
    {
        for circuit in harmonics.active_circuits_mut() {
            if circuit.solver_rate == CircuitSolverRate::Reduced {
                circuit.solver_rate = CircuitSolverRate::Auto;
            }
        }
    }
    cfg
}

/// DAC landings measured with a solver running at twice the graph rate.
pub(crate) fn reduced_solver_rate(graph_rate: u32, output_rate: u32) -> Option<u32> {
    match (graph_rate, output_rate) {
        (44_100, 44_100 | 88_200 | 176_400 | 352_800 | 705_600) => Some(88_200),
        (48_000, 48_000 | 96_000 | 192_000 | 384_000 | 768_000) => Some(96_000),
        _ => None,
    }
}

#[cfg(test)]
#[test]
fn circuit_fallback_rechecks_source_when_the_dac_rate_is_unchanged() {
    let mut harmonics = audivane_protocol::harmonics_system("tube_output_stage")
        .unwrap()
        .to_config();
    harmonics.active_circuits_mut().next().unwrap().solver_rate = CircuitSolverRate::Reduced;
    let config = ChainConfig {
        harmonics: Some(harmonics),
        ..ChainConfig::neutral()
    };
    let solver = |source, ratio| {
        with_actual_ratio(
            config.clone(),
            source,
            RateRatio::integer(ratio),
            Some((48_000, 192_000)),
        )
        .harmonics
        .unwrap()
        .active_circuit()
        .unwrap()
        .solver_rate
    };
    assert_eq!(solver(48_000, 4), CircuitSolverRate::Reduced);
    assert_eq!(solver(96_000, 2), CircuitSolverRate::Auto);
    assert_eq!(solver(44_100, 4), CircuitSolverRate::Auto);
    assert_eq!(solver(48_000, 16), CircuitSolverRate::Auto);
}

#[cfg(test)]
#[test]
fn preflight_checks_selected_and_saved_alternatives_at_the_live_rate() {
    let mut config = audivane_protocol::harmonics_system("tube_output_stage")
        .unwrap()
        .to_config();
    let mut chain = ChainConfig {
        harmonics: Some(config.clone()),
        ..ChainConfig::neutral()
    };
    let preflight =
        |chain: &ChainConfig| validate_fixed_circuit_at(chain, 48_000, RateRatio::integer(3));
    preflight(&chain).unwrap();
    config.active_circuits_mut().next().unwrap().solver_rate = CircuitSolverRate::High;
    crate::harmonics_test_wiring::set_circuit(&mut config, false);
    config.enabled = false;
    chain.harmonics = Some(config);
    assert!(preflight(&chain).is_err());
}

#[cfg(test)]
#[test]
fn standard_rate_preflight_checks_the_explicit_terminal_load() {
    use audivane_protocol::LoadRef;

    let mut config = audivane_protocol::harmonics_system("set_amp")
        .unwrap()
        .to_config();
    crate::harmonics_test_wiring::load(&mut config).impedance = LoadRef::Archetype {
        id: "missing_output_load".into(),
    };
    let chain = ChainConfig {
        harmonics: Some(config),
        ..ChainConfig::neutral()
    };
    assert!(
        validate_fixed_circuit_at(&chain, 48_000, RateRatio::ONE)
            .unwrap_err()
            .contains("missing_output_load")
    );
}

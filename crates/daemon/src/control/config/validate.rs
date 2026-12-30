//! Validation of a whole config and of each of its parts.

mod admission;
mod stages;

use super::upsampler::{
    rational_pipelines, validate_chain_a_upsampler, validate_upsampler_variants,
};
use super::{ALLOWED_RATES, upsampler_variants};
use audivane_protocol::ipc::{
    AB_HEADROOM_MAX_DB, AbConfig, AbHeadroom, BALANCE_MAX_DB, EngineConfig, LevelMatch,
    MAX_QUANTUM, MAX_STAGE_OVERLAP_FRAMES, MIN_QUANTUM, MIN_STAGE_OVERLAP_FRAMES, RatePolicy,
    RoutingMode, VOLUME_MAX_DB, VOLUME_MIN_DB, VolumeConfig,
};
use audivane_protocol::{
    ChainConfig, TONE_MAX_DB, UpsamplerConfig, check_tilt_sections, resolve_rate_ratio,
};

pub use admission::{
    caps_view, suggested_max_followers, validate_against_device, validate_followers_budget,
    validate_outputs, validate_varispeed_budget,
};
pub(super) use admission::{run_parallel, validate_automatic};
pub use stages::{
    GUARD_RISE_MAX_DB_PER_S, validate_crossfeed, validate_harmonics, validate_live_harmonics,
    validate_pitch, validate_stems, validate_varispeed,
};
use stages::{validate_eq_channel, validate_eq_tilt, validate_volume_extras};

/// Validate a complete engine config. Errors are user-facing strings that name
/// the offending field; the IPC layer turns them into `INVALID_PARAMS`.
pub fn validate(cfg: &EngineConfig) -> Result<(), String> {
    validate_base(cfg)?;
    validate_outputs(cfg)
}

/// Validate everything before follower admission. The config loader can
/// then recover individual slots without repeating the main chain checks.
pub(super) fn validate_base(cfg: &EngineConfig) -> Result<(), String> {
    super::expert::validate(cfg)?;
    crate::engine::codec::validate_route(cfg)?;
    crate::engine::speaker::validate_route(cfg)?;
    // Without an output driver on this OS nothing opens the device, so any
    // name (or none) is kept as it is. On Windows the device is an endpoint
    // id or name, and an empty one waits for an endpoint to appear.
    if crate::engine::HAS_OUTPUT_DRIVER && cfg!(target_os = "linux") {
        if cfg.device.trim().is_empty() {
            return Err("device must not be empty (e.g. \"hw:0,0\")".into());
        }
        if !cfg.device.starts_with("hw:") {
            return Err(format!(
                "device {:?} must be an ALSA `hw:` device such as \"hw:0,0\"",
                cfg.device
            ));
        }
    }
    if cfg.formats.is_empty() {
        return Err("formats must list at least one sample format".into());
    }
    if let Some(e) = cfg.output_channels.and_then(|p| p.error()) {
        return Err(e);
    }
    if !(MIN_QUANTUM..=MAX_QUANTUM).contains(&cfg.quantum) || !cfg.quantum.is_power_of_two() {
        return Err(format!(
            "quantum must be a power of two between {MIN_QUANTUM} and {MAX_QUANTUM} (got {})",
            cfg.quantum
        ));
    }
    if !matches!(cfg.alsa_periods, 2 | 3) {
        return Err(format!(
            "alsa_periods must be 2 or 3 (got {})",
            cfg.alsa_periods
        ));
    }
    let overlap = cfg.stage_overlap_frames;
    if overlap != 0 && !(MIN_STAGE_OVERLAP_FRAMES..=MAX_STAGE_OVERLAP_FRAMES).contains(&overlap) {
        return Err(format!(
            "stage_overlap_frames must be 0 or between {MIN_STAGE_OVERLAP_FRAMES} and {MAX_STAGE_OVERLAP_FRAMES} (got {overlap})"
        ));
    }
    validate_rate_policy(&cfg.rate)?;
    cfg.convolution_safety.validate()?;
    if let Some(name) = &cfg.active_preset {
        crate::control::presets::normalize_name(name)
            .map_err(|message| format!("active_preset: {message}"))?;
    }
    for (part, name) in &cfg.active_part_presets {
        crate::control::presets::normalize_name(name)
            .map_err(|message| format!("active_part_presets.{}: {message}", part.name()))?;
    }
    validate_chain_with(
        "chain",
        &cfg.chain,
        &cfg.rate.allowed_rates,
        rational_pipelines(cfg.ab.is_some()),
        Some(cfg),
    )?;
    if let Some(ab) = &cfg.ab {
        validate_ab(ab, &cfg.chain, &cfg.rate)?;
    }
    match &cfg.routing {
        RoutingMode::System => {}
        RoutingMode::Apps { rules } => {
            for (i, rule) in rules.iter().enumerate() {
                if rule.app.trim().is_empty() {
                    return Err(format!("routing.rules[{i}].app must not be empty"));
                }
            }
        }
    }
    validate_levels(&cfg.volume)?;
    validate_volume_extras(&cfg.volume)?;
    validate_varispeed(&cfg.varispeed)?;
    validate_stems(&cfg.stems)?;
    validate_varispeed_budget(cfg)
}

pub(crate) fn validate_levels(volume: &VolumeConfig) -> Result<(), String> {
    if !volume.volume_db.is_finite() || !(VOLUME_MIN_DB..=VOLUME_MAX_DB).contains(&volume.volume_db)
    {
        return Err(format!(
            "volume.volume_db must be between {VOLUME_MIN_DB} and {VOLUME_MAX_DB} dB (got {})",
            volume.volume_db
        ));
    }
    if !volume.balance_db.is_finite()
        || !(-BALANCE_MAX_DB..=BALANCE_MAX_DB).contains(&volume.balance_db)
    {
        return Err(format!(
            "volume.balance_db must be between -{BALANCE_MAX_DB} and {BALANCE_MAX_DB} dB (got {})",
            volume.balance_db
        ));
    }
    Ok(())
}

pub(super) fn validate_rate_policy(rate: &RatePolicy) -> Result<(), String> {
    if rate.allowed_rates.is_empty() {
        return Err("rate.allowed_rates must not be empty".into());
    }
    for &r in &rate.allowed_rates {
        if !ALLOWED_RATES.contains(&r) {
            return Err(format!(
                "rate.allowed_rates: {r} Hz is not supported (allowed: {})",
                allowed_rates_text()
            ));
        }
    }
    if !rate.allowed_rates.contains(&rate.default_rate) {
        return Err(format!(
            "rate.default_rate {} must be one of rate.allowed_rates",
            rate.default_rate
        ));
    }
    Ok(())
}

/// Human-readable list of supported rates, for error messages.
pub fn allowed_rates_text() -> String {
    ALLOWED_RATES
        .iter()
        .map(|r| r.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// A convolution item's filter matrix: its shape
/// ([`audivane_dsp_core::convolution::matrix::check_item_shape`], the rule `avdsp
/// process` applies too) and, when enabled, every file present.
pub(super) fn validate_conv_matrix(
    field: &str,
    conv: &audivane_protocol::ConvolutionConfig,
    matrix: &[audivane_protocol::MatrixEntry],
) -> Result<(), String> {
    audivane_dsp_core::convolution::matrix::check_item_shape(conv, crate::engine::DEFAULT_CHANNELS)
        .map_err(|e| format!("{field}{e}"))?;
    if conv.enabled {
        for (k, e) in matrix.iter().enumerate() {
            let at = format!("{field}.matrix[{k}]");
            if e.ir_path.as_os_str().is_empty() {
                return Err(format!("{at}.ir_path must not be empty"));
            }
            if !e.ir_path.is_file() {
                return Err(format!(
                    "{at}.ir_path does not exist or is not a file: {}",
                    e.ir_path.display()
                ));
            }
        }
    }
    Ok(())
}

/// Validate a single DSP chain. `field` prefixes messages for nested configs.
/// Rational upsampler ratios are checked at every engine rate (see
/// [`validate_chain_at`]).
pub fn validate_chain(field: &str, chain: &ChainConfig) -> Result<(), String> {
    validate_chain_at(field, chain, ALLOWED_RATES, rational_pipelines(false))
}

/// [`validate_chain`], checking rational upsampler ratios only at the source
/// rates in `rates` ([`super::validate_upsampler_at`]).
pub fn validate_chain_at(
    field: &str,
    chain: &ChainConfig,
    rates: &[u32],
    pipelines: usize,
) -> Result<(), String> {
    validate_chain_with(field, chain, rates, pipelines, None)
}

/// [`validate_chain_at`]; with `chain_a` (the config it is chain A of),
/// its custom design may fall back per rate ([`validate_chain_a_upsampler`]).
pub(super) fn validate_chain_with(
    field: &str,
    chain: &ChainConfig,
    rates: &[u32],
    pipelines: usize,
    chain_a: Option<&EngineConfig>,
) -> Result<(), String> {
    if let Some(codec) = chain.codec {
        codec
            .validate()
            .map_err(|e| format!("{field}.codec: {e}"))?;
    }
    crate::engine::speaker::validate_chain(chain).map_err(|e| format!("{field}.speaker: {e}"))?;
    if let Some(cf) = &chain.crossfeed {
        validate_crossfeed(&format!("{field}.crossfeed"), cf)?;
    }
    if let Some(harm) = &chain.harmonics {
        // A live chain (chain A, a follower's) plays it; a preset stores it.
        if chain_a.is_some() {
            validate_live_harmonics(&format!("{field}.harmonics"), harm)?;
        } else {
            validate_harmonics(&format!("{field}.harmonics"), harm)?;
        }
    }
    chain
        .limiter
        .validate()
        .map_err(|e| format!("{field}.{e}"))?;
    if let Some(eq) = &chain.eq {
        validate_eq_channel(&format!("{field}.eq"), eq.preamp_db, &eq.bands)?;
        if let Some(left) = &eq.left {
            validate_eq_channel(&format!("{field}.eq.left"), left.preamp_db, &left.bands)?;
        }
        if let Some(right) = &eq.right {
            validate_eq_channel(&format!("{field}.eq.right"), right.preamp_db, &right.bands)?;
        }
        if let Some(tilt) = &eq.tilt {
            validate_eq_tilt(&format!("{field}.eq.tilt"), tilt)?;
        }
        if let Some(high) = &eq.tilt_high {
            validate_eq_tilt(&format!("{field}.eq.tilt_high"), high)?;
        }
        check_tilt_sections(eq.tilt.as_ref(), eq.tilt_high.as_ref())
            .map_err(|e| format!("{field}.eq: {e}"))?;
        if let Some(tone) = &eq.tone {
            for (name, db) in [("bass_db", tone.bass_db), ("treble_db", tone.treble_db)] {
                if !db.is_finite() || db.abs() > TONE_MAX_DB {
                    return Err(format!(
                        "{field}.eq.tone.{name} ({db}) must be within ±{TONE_MAX_DB} dB"
                    ));
                }
            }
        }
    }
    for (i, conv) in chain.convolution.iter().enumerate() {
        if !conv.gain_db.is_finite() {
            return Err(format!("{field}.convolution[{i}].gain_db must be finite"));
        }
        if let Some(matrix) = &conv.matrix {
            validate_conv_matrix(&format!("{field}.convolution[{i}]"), conv, matrix)?;
        } else if conv.enabled {
            if conv.ir_path.as_os_str().is_empty() {
                return Err(format!(
                    "{field}.convolution[{i}].ir_path must not be empty"
                ));
            }
            if !conv.ir_path.is_file() {
                return Err(format!(
                    "{field}.convolution[{i}].ir_path does not exist or is not a file: {}",
                    conv.ir_path.display()
                ));
            }
        }
    }
    validate_pitch(&format!("{field}.pitch"), &chain.pitch)?;
    // Before the upsampler: a `match_output` budget resolves against it.
    if !(16..=32).contains(&chain.output.bits) {
        return Err(format!(
            "{field}.output.bits must be between 16 and 32 (got {})",
            chain.output.bits
        ));
    }
    let mut variants: Vec<UpsamplerConfig> = Vec::new();
    for up in upsampler_variants(chain) {
        if !variants.contains(&up) {
            variants.push(up);
        }
    }
    let field = format!("{field}.upsampler");
    if let Some(cfg) = chain_a {
        validate_chain_a_upsampler(&field, &variants, rates, pipelines, cfg)?;
    } else {
        validate_upsampler_variants(&field, &variants, rates, pipelines)?;
    }
    Ok(())
}

pub(super) fn validate_ab(ab: &AbConfig, a: &ChainConfig, rate: &RatePolicy) -> Result<(), String> {
    // B's own bits (its quantizer); its filter is checked as built, with
    // A's bits and dither.
    if !(16..=32).contains(&ab.chain_b.output.bits) {
        return Err(format!(
            "ab.chain_b.output.bits must be between 16 and 32 (got {})",
            ab.chain_b.output.bits
        ));
    }
    let b = crate::control::ab_side::design_view(&ab.chain_b, a);
    validate_chain_at(
        "ab.chain_b",
        &b,
        &rate.allowed_rates,
        rational_pipelines(true),
    )?;
    if let Some(harmonics) = &b.harmonics {
        validate_live_harmonics("ab.chain_b.harmonics", harmonics)?;
    }
    if a.limiter != ab.chain_b.limiter {
        return Err("ab.chain_b.limiter must match chain A".into());
    }
    for &r in rate
        .allowed_rates
        .iter()
        .chain(std::iter::once(&rate.default_rate))
    {
        let ra = resolve_rate_ratio(a.upsampler.target, r);
        let rb = resolve_rate_ratio(ab.chain_b.upsampler.target, r);
        if ra != rb {
            return Err(format!(
                "ab.chain_b upsampler resolves to {rb} at {r} Hz but chain A resolves to {ra}; \
                 A/B needs identical ratios (use the same target for both)"
            ));
        }
    }
    if a.upsampler.target != ab.chain_b.upsampler.target {
        return Err(
            "ab.chain_b.upsampler.target must match chain A (both sides open the device at \
             the same rate)"
                .into(),
        );
    }
    // Bits and dither may differ: B then has its own quantizer.
    if let LevelMatch::Manual { offset_db } | LevelMatch::Measured { offset_db, .. } = ab.level
        && (!offset_db.is_finite() || !(-60.0..=60.0).contains(&offset_db))
    {
        return Err(format!(
            "ab.level offset_db must be between -60 and 60 dB (got {offset_db})"
        ));
    }
    if let LevelMatch::Measured { seconds, .. } = ab.level
        && (!seconds.is_finite() || seconds < 0.0)
    {
        return Err(format!(
            "ab.level seconds must be finite and >= 0 (got {seconds})"
        ));
    }
    if let AbHeadroom::Fixed { db } = ab.headroom
        && (!db.is_finite() || !(0.0..=AB_HEADROOM_MAX_DB).contains(&db))
    {
        return Err(format!(
            "ab.headroom db must be between 0 and {AB_HEADROOM_MAX_DB} dB (got {db})"
        ));
    }
    Ok(())
}

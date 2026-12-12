//! Loading convolution IRs and holding every chain to the convolution guards
//! (boost cap, subsonic energy, clip risk).
use super::*;

/// The enabled convolution items of `convs`, loaded at `rate`.
pub(crate) fn load_conv_items(
    convs: &[audivane_protocol::ConvolutionConfig],
    ir_cache: &mut IrCache,
    rate: u32,
) -> Result<Vec<audivane_dsp_core::convolution::matrix::LoadedConv>, EngineError> {
    audivane_dsp_core::convolution::matrix::load_conv_with(convs, DEFAULT_CHANNELS, |item, path| {
        ir_cache
            .load_with_lead(
                path,
                rate,
                item.ir_lead.filter(|_| item.calibration),
                item.matrix
                    .iter()
                    .flatten()
                    .find(|entry| entry.ir_path == path)
                    .and_then(|entry| entry.ir_digest.as_deref()),
            )
            .map_err(|e| e.message)
    })
    .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, e))
}

/// Load, check and combine one chain's convolution at `rate` (`None`
/// without an enabled item).
pub(crate) fn validate_chain_irs(
    convs: &[audivane_protocol::ConvolutionConfig],
    ir_cache: &mut IrCache,
    rate: u32,
) -> Result<Option<audivane_dsp_core::convolution::matrix::ConvIrs>, EngineError> {
    let loaded = load_conv_items(convs, ir_cache, rate)?;
    if loaded.is_empty() {
        return Ok(None);
    }
    let items: Vec<_> = loaded.iter().map(|l| l.as_item()).collect();
    audivane_dsp_core::convolution::matrix::check_conv(&items, DEFAULT_CHANNELS)
        .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, e.to_string()))?;
    let combined = audivane_dsp_core::convolution::matrix::combine_conv(&items, DEFAULT_CHANNELS)
        .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, e.to_string()))?;
    Ok(Some(combined))
}

/// A row's gain above a limit by less than this is taken as at it (the
/// certified bound's own margin, float noise on a flat filter), dB.
pub(crate) const CONV_GUARD_SLACK_DB: f64 = 0.01;
/// The subsonic warning needs more than this much gain below the limit, dB:
/// a flat filter (0 dB) never warns.
pub(crate) const CONV_SUBSONIC_MIN_DB: f64 = 0.1;

pub(crate) fn conv_row_name(output: usize) -> String {
    match output {
        0 => "L".into(),
        1 => "R".into(),
        n => format!("output {n}"),
    }
}

/// The boost cap a [`fn@conv_guard`] run applies: a room filter's rows, or a
/// measured binaural crossfeed's (its own, higher, default).
#[derive(Clone, Copy, Debug)]
pub(crate) enum ConvBoostCap {
    Room,
    Binaural,
}

impl ConvBoostCap {
    fn db(self, safety: &audivane_protocol::ipc::ConvolutionSafety) -> f64 {
        match self {
            Self::Room => safety.max_boost_db,
            Self::Binaural => safety.binaural_max_boost_db,
        }
    }

    fn field(self) -> &'static str {
        match self {
            Self::Room => "max_boost_db",
            Self::Binaural => "binaural_max_boost_db",
        }
    }
}

/// Hold one chain's combined convolution to the guards
/// (`convolution_safety`): a row over `cap` is refused (the message names
/// the row, its gain, the cap and the field it comes from); energy below the
/// subsonic limit, and a boost the output headroom does not cover with the
/// limiter off, are warnings. Off the audio thread; reusable per chain (a
/// measured binaural crossfeed passes its own cap).
pub(crate) fn conv_guard(
    chain: &ChainConfig,
    side: AbSide,
    safety: &audivane_protocol::ipc::ConvolutionSafety,
    gains: &[audivane_dsp_core::convolution::safety::RowGain],
    what: &str,
    cap: ConvBoostCap,
) -> Result<Vec<audivane_protocol::ipc::ConvWarning>, EngineError> {
    use audivane_protocol::ipc::{ConvWarning, ConvWarningKind};
    let prefix = match side {
        AbSide::A => "",
        AbSide::B => "A/B side B: ",
    };
    // The loudest row over the cap (the first of equals).
    if let Some(over) = gains
        .iter()
        .filter(|g| g.peak_db > cap.db(safety) + CONV_GUARD_SLACK_DB)
        .fold(
            None,
            |best: Option<&audivane_dsp_core::convolution::safety::RowGain>, g| match best {
                Some(b) if b.peak_db >= g.peak_db => Some(b),
                _ => Some(g),
            },
        )
    {
        return Err(EngineError::new(
            RpcError::INVALID_PARAMS,
            format!(
                "{prefix}the {what} boosts up to {:+.1} dB on {}, over the {:+.1} dB cap \
                 (convolution_safety.{})",
                over.peak_db,
                conv_row_name(over.output),
                cap.db(safety),
                cap.field()
            ),
        ));
    }
    let side_tag = match side {
        AbSide::A => "",
        AbSide::B => "B: ",
    };
    let mut warnings = Vec::new();
    for g in gains {
        if g.low_db > CONV_SUBSONIC_MIN_DB {
            warnings.push(ConvWarning {
                side,
                device: None,
                output: g.output as u32,
                kind: ConvWarningKind::Subsonic,
                gain_db: g.low_db,
                freq_hz: Some(g.low_hz),
                limit_hz: Some(safety.subsonic_hz),
                message: format!(
                    "{side_tag}The {what}: below {} Hz, {:+.1} dB on {} (largest at {:.1} Hz)",
                    safety.subsonic_hz,
                    g.low_db,
                    conv_row_name(g.output),
                    g.low_hz
                ),
            });
        }
    }
    if chain.limiter.mode == audivane_protocol::LimiterMode::Off {
        for g in gains {
            if g.peak_db > CONV_GUARD_SLACK_DB {
                warnings.push(ConvWarning {
                    side,
                    device: None,
                    output: g.output as u32,
                    kind: ConvWarningKind::ClipRisk,
                    gain_db: g.peak_db,
                    freq_hz: None,
                    limit_hz: None,
                    message: format!(
                        "{side_tag}Limiter off: the {what} peaks at {:+.1} dB on {}, above \
                         unity; loud passages can clip",
                        g.peak_db,
                        conv_row_name(g.output)
                    ),
                });
            }
        }
    }
    Ok(warnings)
}

/// Hold a measured binaural crossfeed to the convolution guards: its four
/// responses are checked with the common level and ear trims, width off. Its
/// rows get their own cap ([`ConvBoostCap::Binaural`]: an uncompensated HRTF
/// carries the ear's own resonance), and the raw ears' A-weighted levels are
/// compared: more than 3 dB apart is a warning (the image is off centre),
/// more than 10 dB is refused (such a pair is not one measurement of two
/// ears).
pub(crate) fn binaural_guard(
    chain: &ChainConfig,
    side: AbSide,
    safety: &audivane_protocol::ipc::ConvolutionSafety,
    cfg: &audivane_protocol::CrossfeedConfig,
    set: &audivane_dsp_core::stereo::binaural::BinauralSet,
    rate: u32,
    ir_cache: &mut IrCache,
) -> Result<Vec<audivane_protocol::ipc::ConvWarning>, EngineError> {
    use audivane_protocol::ipc::{ConvWarning, ConvWarningKind};
    let prefix = match side {
        AbSide::A => "",
        AbSide::B => "A/B side B: ",
    };
    let balance =
        audivane_dsp_core::stereo::binaural::ear_balance_db(&set.irs, f64::from(set.sample_rate));
    let louder = if balance >= 0.0 { "left" } else { "right" };
    if balance.abs() > audivane_protocol::BINAURAL_BALANCE_MAX_DB {
        let what = if balance.is_finite() {
            format!(
                "the {louder} ear is {:.1} dB louder than the other",
                balance.abs()
            )
        } else {
            "one ear has no response at all".to_string()
        };
        return Err(EngineError::new(
            RpcError::INVALID_PARAMS,
            format!(
                "{prefix}the binaural crossfeed: {what}, over the {:.0} dB balance limit: check \
                 the set (two ears that far apart are not one measurement)",
                audivane_protocol::BINAURAL_BALANCE_MAX_DB
            ),
        ));
    }
    let mut warnings = Vec::new();
    if balance.abs() > audivane_protocol::BINAURAL_BALANCE_WARN_DB {
        warnings.push(ConvWarning {
            side,
            device: None,
            output: 0,
            kind: ConvWarningKind::Balance,
            gain_db: balance,
            freq_hz: None,
            limit_hz: None,
            message: format!(
                "The binaural crossfeed: the {louder} ear is {:.1} dB louder than the other \
                 (A-weighted, before ear trim)",
                balance.abs()
            ),
        });
    }
    let cf = audivane_dsp_core::stereo::crossfeed::Crossfeed::try_new_with(
        cfg,
        f64::from(rate),
        2,
        1024,
        Some(set),
    )
    .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, e.to_string()))?;
    match cf.binaural_conv_irs() {
        Some(irs) => {
            let gains = ir_cache.row_gains(&irs, rate, 2, safety.subsonic_hz);
            let found = conv_guard(
                chain,
                side,
                safety,
                &gains,
                "binaural crossfeed",
                ConvBoostCap::Binaural,
            )?;
            warnings.extend(found);
            Ok(warnings)
        }
        None => Ok(warnings),
    }
}

/// Validate one chain's convolution and hold it to the guards
/// ([`fn@conv_guard`]).
pub(crate) fn check_chain_conv(
    chain: &ChainConfig,
    side: AbSide,
    safety: &audivane_protocol::ipc::ConvolutionSafety,
    ir_cache: &mut IrCache,
    rate: u32,
) -> Result<Vec<audivane_protocol::ipc::ConvWarning>, EngineError> {
    let mut warnings = Vec::new();
    if let Some(irs) = validate_chain_irs(&chain.convolution, ir_cache, rate)? {
        let gains = ir_cache.row_gains(&irs, rate, DEFAULT_CHANNELS, safety.subsonic_hz);
        warnings = conv_guard(
            chain,
            side,
            safety,
            &gains,
            "convolution",
            ConvBoostCap::Room,
        )?;
    }
    // A measured binaural crossfeed is convolution too: its own boost cap
    // and the same warnings hold its four responses.
    if chain.crossfeed.as_ref().is_some_and(|c| c.wants_binaural()) {
        let set = ir_cache
            .brir_for(chain.crossfeed.as_ref())?
            .ok_or_else(|| {
                EngineError::new(
                    RpcError::INVALID_PARAMS,
                    "the binaural crossfeed mode needs a loaded file",
                )
            })?;
        warnings.extend(binaural_guard(
            chain,
            side,
            safety,
            chain.crossfeed.as_ref().expect("checked"),
            &set,
            rate,
            ir_cache,
        )?);
    }
    Ok(warnings)
}

pub(crate) fn load_and_combine_irs(
    convs: &[audivane_protocol::ConvolutionConfig],
    ir_cache: &mut IrCache,
    rate: u32,
) -> Result<Option<audivane_dsp_core::convolution::matrix::ConvIrs>, EngineError> {
    let loaded = load_conv_items(convs, ir_cache, rate)?;
    if loaded.is_empty() {
        return Ok(None);
    }
    let items: Vec<_> = loaded.iter().map(|l| l.as_item()).collect();
    let combined = audivane_dsp_core::convolution::matrix::combine_conv(&items, DEFAULT_CHANNELS)
        .map_err(|e| EngineError::new(RpcError::INVALID_PARAMS, e.to_string()))?;
    Ok(Some(combined))
}

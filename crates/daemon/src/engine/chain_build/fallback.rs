//! Fallback selection when the requested DSP chain cannot play a negotiated landing.

use super::*;

/// Build a reduced chain that is still valid for `actual_ratio` after
/// [`build_active_chain_for_period`] failed for the freshly negotiated format.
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
    period_out: Option<u32>,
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
        if let Ok((chain, offset, effect)) = build_active_chain_for_period(
            &base,
            ir_cache,
            graph_rate,
            actual_ratio,
            current_ab_side,
            period_out,
        ) {
            return Ok((chain, offset, effect, format!("{REPLACED} ({kept})")));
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
        && let Ok((chain, offset, effect)) = build_active_chain_for_period(
            &stripped,
            ir_cache,
            graph_rate,
            actual_ratio,
            current_ab_side,
            period_out,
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
    let mut attempts = vec![(full.clone(), replaced, false)];
    if bare != full {
        attempts.push((bare.clone(), replaced, true));
    }
    // Try a short design on the same ratio if the original filter cannot
    // fit the negotiated callback, including integer-ratio landings.
    if !actual_ratio.is_unity() && !replaced {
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
        match build_reduced_chain(
            cfg,
            &config,
            ir_cache,
            graph_rate,
            actual_ratio,
            period_out,
            max_block,
        ) {
            Ok(chain) => {
                return Ok((chain, None, true, given_up(replaced, extras_dropped)));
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
const RATIONAL_FALLBACK_TAPS: u32 = 256;

/// The design a rational fallback chain runs from `graph_rate` at `ratio`
/// with `pipelines` copies at once: Kaiser beta 14 with the stopband edge at
/// the lower Nyquist (about 140 dB), [`RATIONAL_FALLBACK_TAPS`] taps per
/// sample at the lower of the two rates (so a decimating ratio gets a kernel
/// as sharp, relative to its output band, as an upsampling one), cut to what
/// the rational cost limit allows. Flat (within 0.1 dB) to about 0.9 of the
/// lower Nyquist.
fn rational_fallback_upsampler(
    graph_rate: u32,
    ratio: RateRatio,
    pipelines: usize,
) -> UpsamplerConfig {
    // Taps per input sample: scaled by in/out when decimating.
    let per_input = (RATIONAL_FALLBACK_TAPS as u64 * u64::from(ratio.down))
        .div_ceil(u64::from(ratio.up))
        .max(u64::from(RATIONAL_FALLBACK_TAPS)) as usize;
    let fits = if audivane_protocol::ratio::direct_rational_geometry(ratio) {
        crate::control::config::max_rational_taps_per_input(graph_rate, ratio, pipelines, false)
    } else {
        per_input
    };
    audivane_dsp_core::upsampling::resample::ManualConfig {
        taps: per_input.min(fits).max(16),
        taps_unit: audivane_protocol::TapsUnit::Input,
        kaiser_beta: 14.0,
        cutoff_mode: audivane_protocol::CutoffMode::NyquistStop,
        ..audivane_dsp_core::upsampling::resample::ManualConfig::default()
    }
    .into_upsampler_config()
    .expect("valid fallback design")
}

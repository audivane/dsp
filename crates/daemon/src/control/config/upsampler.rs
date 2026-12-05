//! Upsampler validation and chain A design verdicts.

use super::design_check::*;
use super::validate::*;
use super::*;

/// Validate one upsampler config (taps, Kaiser beta, cutoff, band, phase,
/// headroom, target). `field` is the full prefix used in messages, e.g.
/// `"chain.upsampler"`. Shared by chain validation and the measured-response
/// call, so an explicit `UpsamplerResponse { config }` cannot bypass the
/// kernel limits. Lengths are checked at the largest ratio the target reaches
/// (the longest kernel); rational ratios at every rate in [`ALLOWED_RATES`]
/// (see [`validate_upsampler_at`]).
pub fn validate_upsampler(field: &str, up: &UpsamplerConfig) -> Result<(), String> {
    validate_upsampler_at(field, up, ALLOWED_RATES, rational_pipelines(false))
}

/// Rational pipelines that can run at once for a config: a swap or
/// crossfade runs the old and the new chain, A/B runs two chains.
pub fn rational_pipelines(ab: bool) -> usize {
    design::budget::RATIONAL_SWAP_PIPELINES * if ab { 2 } else { 1 }
}

/// [`validate_upsampler`], checking rational ratios only at the source rates
/// in `rates` (the rate policy's, or the one a measurement runs at). A
/// rational kernel's cost grows with the input rate over the output rate, so
/// a design fine from 96 kHz can be far too expensive from 768 kHz: only the
/// rates the graph can run at matter. Integer ratios keep the check over
/// every engine rate.
pub fn validate_upsampler_at(
    field: &str,
    up: &UpsamplerConfig,
    rates: &[u32],
    pipelines: usize,
) -> Result<(), String> {
    validate_upsampler_variants(field, std::slice::from_ref(up), rates, pipelines)
}

/// What is wrong with `target` (the rest of a message after `.target`), or
/// `None`: its bounds, and the ratio terms at the source rates in `rates`.
pub(super) fn target_error(target: RateTarget, rates: &[u32]) -> Option<String> {
    match target {
        RateTarget::Off => {}
        RateTarget::Ratio(ratio) => {
            if !(1..=64).contains(&ratio) {
                return Some(format!(" ratio must be between 1 and 64 (got {ratio})"));
            }
        }
        RateTarget::MaxRate(max) | RateTarget::MaxRateAny(max) => {
            let top = audivane_protocol::MAX_OUTPUT_RATE;
            if !(8_000..=top).contains(&max) {
                return Some(format!(
                    " max rate must be between 8000 and {top} Hz (got {max})"
                ));
            }
            if max < 44_100 {
                return Some(format!(
                    " max rate {max} Hz is below the lowest source rate"
                ));
            }
        }
        RateTarget::Rate(rate) => {
            if !audivane_protocol::is_output_rate(rate) {
                return Some(format!(
                    " rate must be one of {ALLOWED_RATES:?} or {:?} Hz (got {rate})",
                    audivane_protocol::HIGH_OUTPUT_RATES
                ));
            }
        }
    }
    for (rate, r) in rational_ratios(target) {
        let limit = audivane_io_pw::lifecycle::MAX_RATIONAL_TERM;
        if rates.contains(&rate) && (r.up > limit || r.down > limit) {
            return Some(format!(
                ": at {rate} Hz the ratio {r} has a term above {limit}"
            ));
        }
    }
    None
}

/// [`validate_upsampler_at`] for the resolved forms of one config (the
/// same config with `match_output` resolved against each output it can run
/// with, see [`runtime_outputs`]). Only automatic taps differ between them;
/// the other checks use the first.
pub(super) fn validate_upsampler_variants(
    field: &str,
    variants: &[UpsamplerConfig],
    rates: &[u32],
    pipelines: usize,
) -> Result<(), String> {
    let up = &variants[0];
    if let Some(e) = target_error(up.target, rates) {
        return Err(format!("{field}.target{e}"));
    }
    let ratio = worst_case_ratio(up.target);
    let rational: Vec<_> = rational_ratios(up.target)
        .into_iter()
        .filter(|(rate, _)| rates.contains(rate))
        .collect();
    let named = design::Named::of(up).map_err(|e| format!("{field}: {e}"))?;
    if let Some(preset) = named.preset {
        for &rate in ALLOWED_RATES {
            let r = resolve_rate_ratio(up.target, rate);
            if r.is_unity() || (!r.is_integer() && !rates.contains(&rate)) {
                continue;
            }
            if r.is_integer() {
                design::feasibility(&named.design, &design_context(rate, r, pipelines)).map_err(
                    |e| format!("{field}.preset: at {rate} Hz, {}", preset_error(preset, e)),
                )?;
            } else {
                check_rational_at(field, up, rate, r, pipelines)?;
            }
        }
        return Ok(());
    }

    // Per-parameter bounds for every custom design (and `recommended`).
    design::check::check(&named.design).map_err(|e| format!("{field}.{e}"))?;

    let is_auto = matches!(
        &named.design,
        FilterDesign::Kernel(k)
            if matches!(
                k.shape,
                Shape::WindowedSinc { length: Length::Auto(_), .. }
                    | Shape::Optimal { length: Length::Auto(_), .. }
            )
    );
    if is_auto {
        validate_automatic(field, variants, pipelines)?;
        // Each pair runs its own search (a novel design's): in parallel,
        // the first refusal in order reported.
        let jobs: Vec<_> = variants
            .iter()
            .flat_map(|v| rational.iter().map(move |&(rate, r)| (v, rate, r)))
            .collect();
        let results = run_parallel(&jobs, |&(v, rate, r)| {
            check_rational_at(field, v, rate, r, pipelines)
        });
        for result in results {
            result.unwrap_or_else(|| Err(format!("{field}: the check did not complete")))?;
        }
        return Ok(());
    }

    // Check NyquistStop calibrated range and preserve_samples decimation rules.
    if let FilterDesign::Kernel(k) = &named.design {
        if k.preserve_samples
            && let Some(&(rate, r)) = rational.iter().find(|(_, r)| r.is_decimating())
        {
            return Err(format!(
                "{field}.design.preserve_samples needs an output rate at or above the input rate \
                 (at {rate} Hz the target resamples by {r})"
            ));
        }
        if let Shape::WindowedSinc {
            cutoff: audivane_protocol::design::Cutoff::NyquistStop,
            ..
        } = &k.shape
            && let Ok(manual) = design::paths::standard::legacy_config(k, ALLOWED_RATES[0])
        {
            if ratio > 1 {
                let eff_taps = match manual.taps_unit {
                    audivane_protocol::TapsUnit::Output => manual.taps,
                    audivane_protocol::TapsUnit::Input => {
                        manual.taps.saturating_mul(ratio as usize)
                    }
                };
                audivane_dsp_core::resample::nyquist_stop_check_for(
                    manual.window,
                    eff_taps,
                    ratio as usize,
                    manual.kaiser_beta,
                )
                .map_err(|e| format!("{field}.design.cutoff: {e}"))?;
            }
            for &(rate, r) in &rational {
                let grid_ratio = design::paths::standard::design_ratio(r);
                let grid_taps = match manual.taps_unit {
                    audivane_protocol::TapsUnit::Output => {
                        manual.taps.saturating_mul(r.down as usize)
                    }
                    audivane_protocol::TapsUnit::Input => manual.taps.saturating_mul(r.up as usize),
                };
                audivane_dsp_core::resample::nyquist_stop_check_for(
                    manual.window,
                    grid_taps,
                    grid_ratio,
                    manual.kaiser_beta,
                )
                .map_err(|e| format!("{field}.design.cutoff: at {rate} Hz ({r}), {e}"))?;
            }
        }
    }

    // Integer ratios the target reaches: check every source rate so stepped
    // values and output-span rules are checked everywhere they run.
    let mut checked_integer = false;
    for &rate in ALLOWED_RATES {
        let r = resolve_rate_ratio(up.target, rate);
        if r.is_unity() || !r.is_integer() {
            continue;
        }
        checked_integer = true;
        design::feasibility(&named.design, &design_context(rate, r, pipelines))
            .map_err(|e| refused_at(field, &named.design, &format!("{rate} Hz ({r})"), &e))?;
    }
    if !checked_integer && ratio > 1 {
        design::feasibility(
            &named.design,
            &design_context(ALLOWED_RATES[0], RateRatio::integer(ratio), pipelines),
        )
        .map_err(|e| {
            let at = format!("{} Hz (x{ratio})", ALLOWED_RATES[0]);
            refused_at(field, &named.design, &at, &e)
        })?;
    }

    // Rational ratios: check on the intermediate grid with the cost budget.
    for &(rate, r) in &rational {
        check_rational_at(field, up, rate, r, pipelines)?;
    }
    Ok(())
}

/// Whether a custom design (not a preset) is checked per rate in chain A:
/// one that builds at some of its allowed rates is applied there, and the
/// others play Recommended ([`crate::control::cpu_budget::plan_rates`]).
pub fn falls_back_per_rate(up: &UpsamplerConfig) -> bool {
    up.preset.is_none() && up.design.is_some() && up.target != RateTarget::Off
}

/// [`validate_upsampler_variants`] for chain A of `cfg`: a custom design
/// ([`falls_back_per_rate`]) that fails the check passes when it builds at
/// one of the landings the driver's ladder picks at least
/// ([`chain_a_verdict`]: the same landings and checks as `check_design` and
/// the per-rate plan); refused with plain words when it builds at none
/// ([`plain_refusal`]).
pub(super) fn validate_chain_a_upsampler(
    field: &str,
    variants: &[UpsamplerConfig],
    rates: &[u32],
    pipelines: usize,
    cfg: &EngineConfig,
) -> Result<(), String> {
    let strict = validate_upsampler_variants(field, variants, rates, pipelines);
    let up = &variants[0];
    let Err(e) = strict else {
        return Ok(());
    };
    // A target the graph cannot run is the target's error, not the design's.
    if !falls_back_per_rate(up) || target_error(up.target, rates).is_some() {
        return Err(e);
    }
    // The per-field bounds hold at every rate.
    let named = design::Named::of(up).map_err(|e| format!("{field}: {e}"))?;
    if design::check::check(&named.design).is_err() {
        return Err(e);
    }
    match chain_a_verdict(cfg, &cfg.chain.upsampler, rates) {
        Ok(_) => Ok(()),
        Err(cases) => Err(plain_refusal(field, up, cfg, &cases).unwrap_or(e)),
    }
}

/// `cfg` with chain A's upsampler `up` and DSP on: where it would land.
pub(super) fn with_chain_a(cfg: &EngineConfig, up: &UpsamplerConfig) -> EngineConfig {
    let mut c = cfg.clone();
    c.dsp_enabled = true;
    c.chain.upsampler = up.clone();
    c
}

/// The landings of chain A's upsampler `up` in `cfg` at `rates`, as the
/// driver's ladder picks them without a device probe (the design's
/// buildable pairs, Recommended's from a rate it builds at no reachable
/// rung of: [`engine_buildable_rate_pairs`]); the target's own ratio at a
/// rate the ladder does not offer. x1 left out.
pub fn chain_a_landings(
    cfg: &EngineConfig,
    up: &UpsamplerConfig,
    rates: &[u32],
) -> Vec<(u32, RateRatio)> {
    let ladder =
        crate::engine::predicted_landings(&with_chain_a(cfg, up), None).unwrap_or_default();
    rates
        .iter()
        .map(|&rate| {
            let r = ladder
                .iter()
                .find(|l| l.0 == rate)
                .map_or_else(|| resolve_rate_ratio(up.target, rate), |l| l.1);
            (rate, r)
        })
        .filter(|(_, r)| !r.is_unity())
        .collect()
}

/// Whether chain A's custom design `up` is applied in `cfg`: it builds
/// ([`chain_a_builds_at`]) at one of its landings at `rates` at least
/// ([`chain_a_landings`]); `Ok` with the landings, or the landings with
/// their refusals (for [`design::explain`]) when it builds at none. What
/// the config validation and `check_design` both decide on.
pub fn chain_a_verdict(
    cfg: &EngineConfig,
    up: &UpsamplerConfig,
    rates: &[u32],
) -> Result<Vec<(u32, RateRatio)>, Vec<design::explain::Case>> {
    let c = with_chain_a(cfg, up);
    let ladder = chain_a_landings(cfg, up, rates);
    // Where the ladder upsamples nowhere though the target does (neither
    // the design nor Recommended builds there), the target's own ratios
    // decide: a design that plays nowhere is refused.
    let landings = if ladder.is_empty() {
        rates
            .iter()
            .map(|&rate| (rate, resolve_rate_ratio(up.target, rate)))
            .filter(|(_, r)| !r.is_unity())
            .collect()
    } else {
        ladder.clone()
    };
    if landings.is_empty() {
        return Ok(ladder);
    }
    let results = run_parallel(&landings, |&(rate, r)| chain_a_builds_at(&c, rate, r).err());
    if results.iter().any(|r| matches!(r, Some(None))) {
        return Ok(ladder);
    }
    let pipelines = rational_pipelines(cfg.ab.is_some());
    Err(landings
        .iter()
        .zip(results)
        .map(|(&(rate, r), e)| design::explain::Case {
            cx: BuildContext {
                output: cfg.chain.output,
                ..design_context(rate, r, pipelines)
            },
            error: Some(e.flatten().map_or_else(
                || design::DesignError::Failed("the check did not complete".into()),
                ChainAFailure::into_design_error,
            )),
        })
        .collect())
}

/// A one-click fix's check: `d` as chain A's custom design of `cfg` builds
/// at the case's rate and ratio, as the config validation checks it
/// ([`design_builds_at`]), so applying it is never refused there.
pub(super) fn fix_builds(cfg: &EngineConfig) -> impl Fn(&FilterDesign, &BuildContext) -> bool + '_ {
    move |d, cx| design_builds_at(cfg, d, cx.source_rate, cx.ratio)
}

/// The refusal of chain A's custom design `up` in `cfg` that builds at none
/// of its landings (`cases`, [`chain_a_verdict`]), in plain words
/// ([`design::explain`]), under the field its first landing's refusal is
/// about, with the engine's own words there last:
/// `chain.upsampler.design.length: 1,279 taps is too short at ... (At
/// 44.1k ×16: an equiripple design of 1279 taps ...)`.
pub(super) fn plain_refusal(
    field: &str,
    up: &UpsamplerConfig,
    cfg: &EngineConfig,
    cases: &[design::explain::Case],
) -> Option<String> {
    let d = up.design.as_ref()?;
    let c = with_chain_a(cfg, up);
    let x = design::explain::explain_with(d, cases, false, &fix_builds(&c));
    let first = x.rates.first()?;
    // The engine's own words at the first rate, after the plain ones (the
    // error has no details disclosure; `check_design` lists every rate's).
    Some(format!(
        "{field}.{}: {} (At {} {}: {}.)",
        first.path,
        x.message,
        design::explain::rate_label(first.source_rate),
        design::explain::ratio_label(first.ratio),
        first.detail
    ))
}

/// Whether `up` can be built at the non-integer ratio `r` from `rate`: the
/// design's ratio rules, length and cost limits with `pipelines` copies
/// running at once ([`rational_pipelines`]). `field` prefixes the messages.
pub fn check_rational_at(
    field: &str,
    up: &UpsamplerConfig,
    rate: u32,
    r: audivane_protocol::RateRatio,
    pipelines: usize,
) -> Result<(), String> {
    let hint = format!("(or remove {rate} Hz from rate.allowed_rates)");
    let named = design::Named::of(up).map_err(|e| format!("{field}: {e}"))?;
    if let Some(preset) = named.preset {
        return design::feasibility(&named.design, &design_context(rate, r, pipelines))
            .map(|_| ())
            .map_err(|e| match e {
                e @ (design::DesignError::Ratio { .. } | design::DesignError::TooLong { .. }) => {
                    format!("{field}.preset: at {rate} Hz, {}", preset_error(preset, e))
                }
                e => format!(
                    "{field}.preset: at {rate} Hz, {}: use a shorter preset or a lower output \
                     rate {hint}",
                    preset_error(preset, e)
                ),
            });
    }
    if let FilterDesign::Kernel(k) = &named.design
        && k.preserve_samples
        && r.is_decimating()
    {
        return Err(format!(
            "{field}.design.preserve_samples needs an output rate at or above the input rate \
             (at {rate} Hz the target resamples by {r})"
        ));
    }
    // An automatic standard design over the limits is refused from its cheap
    // lower bound before running the search.
    if let FilterDesign::Kernel(k) = &named.design
        && k.numerics.path == design::ArithmeticPath::Standard
        && matches!(
            k.shape,
            Shape::WindowedSinc {
                length: Length::Auto(_),
                ..
            }
        )
        && let Ok(manual) = design::paths::standard::legacy_config_for(k, rate, r)
    {
        let lower = audivane_dsp_core::filter_design::automatic_taps_lower_bound(&manual, r)
            .map_err(|e| format!("{field}.design.length: at {rate} Hz ({r}), {e}"))?;
        let mixed_phase = manual.phase == FilterPhase::Intermediate
            && manual.phase_mix > 0.0
            && manual.phase_mix < 1.0;
        let growth = if mixed_phase {
            INTERMEDIATE_MAX_GROWTH
        } else {
            1.0
        };
        design::budget::check_rational(
            (lower as f64 * growth) as usize,
            r,
            rate,
            design::budget::MAX_RATIONAL_GRID_TAPS,
            pipelines,
        )
        .map_err(|e| {
            format!(
                "{field}.design.length: at {rate} Hz, {e}: widen the transition or lower the target, \
                 or use a preset {hint}"
            )
        })?;
    }
    design::searched_feasibility(&named.design, &design_context(rate, r, pipelines))
        .map(|_| ())
        .map_err(|e| {
            let at = format!("{rate} Hz ({r})");
            format!("{} {hint}", refused_at(field, &named.design, &at, &e))
        })
}

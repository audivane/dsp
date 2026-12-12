//! Rate pairs, ladders and the outputs a chain can run with.

use super::design_check::*;
use super::validate::*;
use super::*;

/// The rate pairs every upsampler `cfg` runs can be built for: chain A and,
/// with A/B, chain B ([`buildable_rate_pairs`] with the pipelines the config
/// runs, intersected). This is what the ratio ladders follow.
pub fn engine_buildable_rate_pairs(
    cfg: &EngineConfig,
) -> audivane_io_core::lifecycle::RatePairMask {
    let pipelines = rational_pipelines(cfg.ab.is_some());
    let mut mask = audivane_io_core::lifecycle::RatePairMask::ALL;
    let mut seen: Vec<UpsamplerConfig> = Vec::new();
    for (i, chain) in crate::control::ab_side::designed_chains(cfg)
        .into_iter()
        .enumerate()
    {
        // Every budget `match_output` can resolve to on the device.
        for up in upsampler_variants(&chain) {
            if !seen.contains(&up) {
                let mut own = buildable_rate_pairs(&up, pipelines);
                // Chain A's custom design plays Recommended from a rate it
                // does not build at: the ladder follows Recommended there.
                // Recommended as it builds (its `match_output` budget
                // resolved for every output the device may open in), only
                // needed where the design reaches no pair.
                if i == 0 && falls_back_per_rate(&up) {
                    let reach = reachable_rate_pairs(up.target);
                    let reaches = |input: u32, mask: audivane_io_core::lifecycle::RatePairMask| {
                        audivane_io_core::lifecycle::MASK_OUTPUT_RATES
                            .iter()
                            .any(|&output| {
                                output != input
                                    && reach.allows(input, output)
                                    && mask.allows(input, output)
                            })
                    };
                    let stranded = ALLOWED_RATES.iter().any(|&input| {
                        reaches(input, audivane_io_core::lifecycle::RatePairMask::ALL)
                            && !reaches(input, own)
                    });
                    if stranded {
                        let rec = ChainConfig {
                            upsampler: recommended_upsampler(&up),
                            ..chain.clone()
                        };
                        let rec = upsampler_variants(&rec)
                            .iter()
                            .fold(audivane_io_core::lifecycle::RatePairMask::ALL, |m, v| {
                                m.intersect(buildable_rate_pairs(v, pipelines))
                            });
                        own = own.or_where_none(rec, reach);
                    }
                }
                mask = mask.intersect(own);
                seen.push(up);
            }
        }
    }
    mask
}

/// Recommended at `up`'s target: what a custom design plays at a rate it
/// does not build at ([`falls_back_per_rate`]).
pub fn recommended_upsampler(up: &UpsamplerConfig) -> UpsamplerConfig {
    UpsamplerConfig {
        target: up.target,
        preset: Some(catalogue::RECOMMENDED.to_string()),
        design: None,
    }
}

/// Whether chain A's upsampler in `cfg` builds from `rate` at `r`, for a
/// custom design ([`falls_back_per_rate`]); `Ok` at x1, with DSP or the
/// upsampler off, or for a preset (checked by the variant validation).
/// [`chain_builds_at`] does the check.
pub fn chain_a_builds_at(cfg: &EngineConfig, rate: u32, r: RateRatio) -> Result<(), ChainAFailure> {
    if r.is_unity() || !cfg.dsp_enabled || !falls_back_per_rate(&cfg.chain.upsampler) {
        return Ok(());
    }
    chain_builds_at(cfg, rate, r)
}

/// Whether chain A's upsampler in `cfg`, whatever it is, builds from `rate`
/// at `r` (every form `match_output` resolves to), with the checks the
/// config validation applies: the design's refusal there as
/// [`design::searched_feasibility`] gives it (an automatic length
/// searched), a kept-samples design at a decimating ratio, and at a
/// rational ratio the rational check ([`check_rational_at`]).
pub fn chain_builds_at(cfg: &EngineConfig, rate: u32, r: RateRatio) -> Result<(), ChainAFailure> {
    if r.is_unity() || cfg.chain.upsampler.target == RateTarget::Off {
        return Ok(());
    }
    let pipelines = rational_pipelines(cfg.ab.is_some());
    for v in upsampler_variants(&cfg.chain) {
        let named = design::Named::of(&v).map_err(|e| ChainAFailure::Message(e.to_string()))?;
        let d = &named.design;
        if matches!(d, FilterDesign::Kernel(k) if k.preserve_samples) && r.is_decimating() {
            return Err(ChainAFailure::Design(design::DesignError::Ratio {
                ratio: r,
                need: "an output rate at or above the input rate (it keeps the original samples)",
            }));
        }
        nyquist_stop_at(d, r).map_err(ChainAFailure::Message)?;
        let cx = BuildContext {
            max_block: audivane_protocol::chain_max_block(cfg.quantum, rate),
            ..design_context(rate, r, pipelines)
        };
        design::searched_feasibility(d, &cx).map_err(ChainAFailure::Design)?;
    }
    Ok(())
}

/// Stop at Nyquist's calibrated range at the ratio `r` (on its design
/// grid), as [`validate_upsampler_variants`](super::upsampler::validate_upsampler_variants) checks it at every rate.
pub(super) fn nyquist_stop_at(d: &FilterDesign, r: RateRatio) -> Result<(), String> {
    if !r.is_integer() {
        return Ok(());
    }
    let FilterDesign::Kernel(k) = d else {
        return Ok(());
    };
    if !matches!(
        k.shape,
        Shape::WindowedSinc {
            cutoff: audivane_protocol::design::Cutoff::NyquistStop,
            ..
        }
    ) {
        return Ok(());
    }
    let Ok(manual) = design::paths::standard::legacy_config(k, ALLOWED_RATES[0]) else {
        return Ok(());
    };
    let grid_ratio = design::paths::standard::design_ratio(r);
    let taps = match manual.taps_unit {
        audivane_protocol::TapsUnit::Output => manual.taps.saturating_mul(r.down as usize),
        audivane_protocol::TapsUnit::Input => manual.taps.saturating_mul(r.up as usize),
    };
    audivane_dsp_core::upsampling::resample::nyquist_stop_check_for(
        manual.window,
        taps,
        grid_ratio,
        manual.kaiser_beta,
    )
    .map(|_| ())
    .map_err(|e| format!("design.cutoff: {e}"))
}

/// Whether `d` builds from `rate` at `r` as chain A's custom design of
/// `cfg` (its target, output and pipelines): [`chain_builds_at`]. What a
/// one-click fix is held to before it is offered.
pub fn design_builds_at(cfg: &EngineConfig, d: &FilterDesign, rate: u32, r: RateRatio) -> bool {
    let mut c = cfg.clone();
    c.chain.upsampler = UpsamplerConfig {
        target: c.chain.upsampler.target,
        preset: None,
        design: Some(StoredDesign::new(d.clone())),
    };
    chain_builds_at(&c, rate, r).is_ok()
}

/// Why [`chain_a_builds_at`] says no.
#[derive(Debug)]
pub enum ChainAFailure {
    Design(design::DesignError),
    Message(String),
}

impl ChainAFailure {
    /// As a design error, for [`design::explain`].
    pub fn into_design_error(self) -> design::DesignError {
        match self {
            ChainAFailure::Design(e) => e,
            ChainAFailure::Message(m) => design::DesignError::Failed(m),
        }
    }
}

/// The upsampler of `chain` as the engine builds it: resolved against
/// each output the chain can run with ([`runtime_outputs`]) when its
/// automatic budget follows the output, else as configured.
pub fn upsampler_variants(chain: &ChainConfig) -> Vec<UpsamplerConfig> {
    if design::Named::of(&chain.upsampler).is_ok_and(|n| n.design.has_match_output()) {
        runtime_outputs(&chain.output)
            .iter()
            .map(|o| resolve_upsampler_for_output(&chain.upsampler, o))
            .collect()
    } else {
        vec![chain.upsampler.clone()]
    }
}

/// The `(input, output)` pairs `target`'s ladder can land at (x1 aside):
/// its integer rungs, and the fractional outputs it reaches.
pub fn reachable_rate_pairs(target: RateTarget) -> audivane_io_core::lifecycle::RatePairMask {
    audivane_io_core::lifecycle::RatePairMask::from_fn(|input, output| {
        let r = audivane_protocol::RateRatio::from_rates(input, output);
        match (target, r.as_integer()) {
            (RateTarget::Off, _) => false,
            (RateTarget::Rate(rate), _) => {
                output == rate && audivane_protocol::ratio::rational_geometry(input, r)
            }
            (RateTarget::Ratio(k), _) => u64::from(output) == u64::from(input) * u64::from(k),
            (RateTarget::MaxRate(cap), Some(_)) | (RateTarget::MaxRateAny(cap), Some(_)) => {
                output <= cap
            }
            (RateTarget::MaxRateAny(cap), None) => {
                output <= cap && audivane_protocol::ratio::rational_geometry(input, r)
            }
            (RateTarget::MaxRate(_), None) => false,
        }
    })
}

/// The `(input, output)` rate pairs `up` can be built for, for the ratio
/// ladders.
pub fn buildable_rate_pairs(
    up: &UpsamplerConfig,
    pipelines: usize,
) -> audivane_io_core::lifecycle::RatePairMask {
    let reachable = |output: u32| match up.target {
        RateTarget::Rate(rate) => output == rate,
        RateTarget::MaxRateAny(cap) => output <= cap,
        RateTarget::Off | RateTarget::Ratio(_) | RateTarget::MaxRate(_) => false,
    };
    // The integer rungs the target can pick.
    let rung = |input: u32, output: u32| match up.target {
        RateTarget::Rate(rate) => output == rate,
        RateTarget::Ratio(k) => u64::from(output) == u64::from(input) * u64::from(k),
        RateTarget::MaxRate(cap) | RateTarget::MaxRateAny(cap) => output <= cap,
        RateTarget::Off => false,
    };
    let Ok(named) = design::Named::of(up) else {
        return audivane_io_core::lifecycle::RatePairMask::NONE;
    };
    let pair_builds = |input: u32, output: u32| {
        let r = audivane_protocol::RateRatio::from_rates(input, output);
        match (r.as_integer(), named.preset) {
            (Some(k), Some(_)) => design::feasibility(
                &named.design,
                &design_context(input, RateRatio::integer(k), pipelines),
            )
            .is_ok(),
            (Some(k), None) => {
                let r = RateRatio::integer(k);
                let searched = rung(input, output);
                custom_feasibility_at("upsampler", up, input, r, pipelines, searched).is_ok()
            }
            (None, _) => {
                audivane_protocol::ratio::rational_geometry(input, r)
                    && reachable(output)
                    && if matches!(up.target, RateTarget::MaxRateAny(_)) {
                        design::feasibility(&named.design, &design_context(input, r, pipelines))
                            .is_ok()
                    } else {
                        check_rational_at("upsampler", up, input, r, pipelines).is_ok()
                    }
            }
        }
    };
    if named.preset.is_some() {
        return audivane_io_core::lifecycle::RatePairMask::from_fn(pair_builds);
    }
    // A custom design searches each pair's length: on the validation
    // workers, one pair per ratio first (the other source rates at that
    // ratio then find its prototypes designed).
    let mut first = Vec::new();
    let mut rest = Vec::new();
    for &input in ALLOWED_RATES {
        for output in audivane_io_core::lifecycle::MASK_OUTPUT_RATES {
            if input == output {
                continue;
            }
            let r = audivane_protocol::RateRatio::from_rates(input, output);
            if first.iter().any(|&(i, o)| RateRatio::from_rates(i, o) == r) {
                rest.push((input, output));
            } else {
                first.push((input, output));
            }
        }
    }
    let mut builds = std::collections::HashMap::new();
    for wave in [first, rest] {
        let results = run_parallel(&wave, |&(i, o)| pair_builds(i, o));
        for (&(i, o), ok) in wave.iter().zip(results) {
            builds.insert((i, o), ok.unwrap_or_else(|| pair_builds(i, o)));
        }
    }
    audivane_io_core::lifecycle::RatePairMask::from_fn(|input, output| {
        builds.get(&(input, output)) == Some(&true)
    })
}

/// Largest integer upsampling ratio `target` resolves to over
/// [`ALLOWED_RATES`] (1 when it resolves to none).
pub fn worst_case_ratio(target: RateTarget) -> u32 {
    ALLOWED_RATES
        .iter()
        .filter_map(|&rate| resolve_rate_ratio(target, rate).as_integer())
        .max()
        .unwrap_or(1)
}

/// The source rates in [`ALLOWED_RATES`] at which `target` resolves to a
/// non-integer (fractional or decimating) ratio, with that ratio.
pub fn rational_ratios(target: RateTarget) -> Vec<(u32, audivane_protocol::RateRatio)> {
    ALLOWED_RATES
        .iter()
        .map(|&rate| (rate, resolve_rate_ratio(target, rate)))
        .filter(|(_, r)| !r.is_integer())
        .collect()
}

/// Every ratio other than 1 the engine can build a chain with `target` at: the
/// ratio it asks for at each of [`ALLOWED_RATES`]
/// ([`crate::engine::engine_ratio`], clamped to the engine's limit) and, below
/// each, the ratios the output falls back to when the device lacks that rate
/// ([`audivane_io_core::output_plan::ratio_ladder`]) and that land on a rate the driver can
/// open ([`audivane_io_core::lifecycle::MASK_OUTPUT_RATES`]: 44.1 kHz x48 falls
/// back to x32 without stopping at x47 .. x33, which are no device rate); for
/// [`RateTarget::MaxRateAny`] also every fractional or decimating pair a device
/// can offer its ladder. Integer ratios first, ascending, then the rational
/// ones; unique.
pub fn design_ratios(target: RateTarget) -> Vec<RateRatio> {
    let opens = |rate: u32, r: RateRatio| {
        r.output_rate(rate)
            .is_some_and(|out| audivane_io_core::lifecycle::MASK_OUTPUT_RATES.contains(&out))
    };
    let mut ratios: Vec<RateRatio> = ALLOWED_RATES
        .iter()
        .flat_map(|&rate| {
            let desired = crate::engine::engine_ratio(target, rate);
            audivane_io_core::output_plan::ratio_ladder(desired)
                .into_iter()
                .filter(move |&r| r == desired || opens(rate, r))
        })
        .filter(|r| !r.is_unity())
        .collect();
    if let RateTarget::MaxRateAny(cap) = target {
        for &input in ALLOWED_RATES {
            for output in audivane_io_core::lifecycle::MASK_OUTPUT_RATES {
                let r = RateRatio::from_rates(input, output);
                if output <= cap.min(audivane_protocol::MAX_OUTPUT_RATE)
                    && !r.is_integer()
                    && audivane_protocol::ratio::rational_geometry(input, r)
                {
                    ratios.push(r);
                }
            }
        }
    }
    ratios.sort_unstable_by_key(|r| (!r.is_integer(), r.up, r.down));
    ratios.dedup();
    ratios
}

/// The outputs a chain can run with: the configured dither and its bits
/// capped to each sample container (S16, S24, S32), as the engine does
/// before building. Unique, in container order.
pub fn runtime_outputs(output: &OutputConfig) -> Vec<OutputConfig> {
    let mut outputs: Vec<OutputConfig> = Vec::new();
    for format in [SampleFormat::S16, SampleFormat::S24, SampleFormat::S32] {
        let o = OutputConfig {
            bits: audivane_protocol::effective_dither_bits(output.bits, Some(format)),
            ..*output
        };
        if !outputs.contains(&o) {
            outputs.push(o);
        }
    }
    outputs
}

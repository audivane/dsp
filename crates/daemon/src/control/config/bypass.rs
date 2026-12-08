//! The engine bypass resampler: design, chain and rate pairs.

use super::design_check::*;
use super::*;

/// The design the engine bypass resampler runs (Direct and DSP off at a
/// rate the DAC does not play natively, `rate.bypass_resampler: engine`):
/// the `recommended` catalogue design. No target: the chain is built for the
/// ratio the device opened at.
pub fn bypass_upsampler() -> UpsamplerConfig {
    UpsamplerConfig {
        preset: Some(catalogue::RECOMMENDED.to_string()),
        ..UpsamplerConfig::default()
    }
}

/// Resolve an output-dependent `match_output` budget in `up` (whether explicit
/// in `up.design` or implied by `recommended`) against `output`.
pub fn resolve_upsampler_for_output(
    up: &UpsamplerConfig,
    output: &OutputConfig,
) -> UpsamplerConfig {
    if let Ok(named) = design::Named::of(up)
        && named.design.has_match_output()
    {
        return UpsamplerConfig {
            target: up.target,
            preset: None,
            design: Some(StoredDesign {
                based_on: up
                    .design
                    .as_ref()
                    .and_then(|d| d.based_on.clone())
                    .or_else(|| up.preset.clone()),
                design: named.design.with_output(output),
            }),
        };
    }
    up.with_output(output)
}

/// The output section the engine bypass resampler uses: the chain's.
pub fn bypass_output(output: OutputConfig) -> OutputConfig {
    output
}

/// The chain the engine bypass resampler plays from `graph_rate` at
/// `ratio`: the [`bypass_upsampler`] alone, then the digital volume and
/// dither to `output` (the chain's output section, capped at the format,
/// without headroom: [`bypass_output`]). Nothing else of the DSP chain
/// runs.
pub fn bypass_chain_config(output: OutputConfig, graph_rate: u32, ratio: RateRatio) -> ChainConfig {
    let output = bypass_output(output);
    let mut upsampler = bypass_upsampler();
    upsampler.target = if let Some(k) = ratio.as_integer() {
        RateTarget::Ratio(k)
    } else {
        RateTarget::Rate(ratio.output_rate(graph_rate).unwrap_or(graph_rate))
    };
    ChainConfig {
        upsampler,
        output,
        ..ChainConfig::neutral()
    }
}

/// Whether the resample-only chain fits from `input` to `output` for a chain
/// output of `output_cfg` ([`bypass_chain_config`]): at a non-integer ratio,
/// the calibrated band length at the output's error budget within the
/// rational runtime's length and cost limits for one pipeline and its swap.
/// A formula, not the automatic design (designing every pair would take
/// seconds); the chain build runs the exact check ([`check_bypass_design`])
/// and a pair that fails there falls back to PipeWire at run time. Integer
/// ratios always fit.
pub(super) fn bypass_pair_builds(output_cfg: &OutputConfig, input: u32, output: u32) -> bool {
    let r = RateRatio::from_rates(input, output);
    if r.is_integer() {
        return true;
    }
    if !audivane_protocol::ratio::direct_rational_geometry(r) {
        return false;
    }
    // Recommended's band (a passband end in Hz converted at the lower
    // rate, as the build does), at the output's budget.
    let Some(rec) = design::band_of(&catalogue::recommended()).copied() else {
        return false;
    };
    let band = audivane_protocol::BandSpec {
        passband_end: design::band_passband_end(&rec, input.min(output)),
        passband_end_hz: None,
        attenuation_db: audivane_protocol::filter_error_budget_db(output_cfg),
        ..rec
    };
    band_design_for(
        audivane_protocol::WindowKind::Kaiser,
        &band,
        design::paths::standard::design_ratio(r),
    )
    .is_ok_and(|d| {
        design::budget::check_rational(
            d.taps,
            r,
            input,
            design::budget::MAX_RATIONAL_GRID_TAPS,
            rational_pipelines(false),
        )
        .is_ok()
    })
}

/// The exact check of the engine bypass resampler's design from `input` at
/// `r` for a chain output of `output_cfg` (the automatic design, cached,
/// and the rational limits for one pipeline and its swap; integer ratios:
/// the design). Run when its chain is built.
pub fn check_bypass_design(
    output_cfg: &OutputConfig,
    input: u32,
    r: RateRatio,
) -> Result<(), String> {
    let up = resolve_upsampler_for_output(&bypass_upsampler(), output_cfg);
    if r.is_integer() {
        return custom_feasibility_at(
            "bypass resampler",
            &up,
            input,
            r,
            rational_pipelines(false),
            true,
        );
    }
    if !audivane_protocol::ratio::direct_rational_geometry(r) {
        return Err(format!(
            "bypass resampler: {r} exceeds the direct ratio term limit"
        ));
    }
    let named = design::Named::of(&up).map_err(|e| e.to_string())?;
    design::searched_single(
        &named.design,
        &design_context(input, r, rational_pipelines(false)),
    )
    .map(|_| ())
    .map_err(|e| format!("bypass resampler: {e}"))
}

/// The rate pairs the engine bypass resampler's chain can be built for: graph
/// rates to engine rates (a native rate the graph could move to counts), for
/// every output the chain can run with ([`runtime_outputs`]). The bypass mask:
/// a pair outside it falls back to PipeWire. Empty with
/// `rate.bypass_resampler: pipewire`. The designs are cached, as the mask only
/// depends on the output section.
pub fn bypass_buildable_rate_pairs(
    cfg: &EngineConfig,
) -> audivane_io_core::lifecycle::RatePairMask {
    use std::sync::{Mutex, OnceLock};
    type Cache = Mutex<Vec<(OutputConfig, audivane_io_core::lifecycle::RatePairMask)>>;
    static CACHE: OnceLock<Cache> = OnceLock::new();
    if cfg.rate.bypass_resampler != audivane_protocol::ipc::BypassResampler::Engine {
        return audivane_io_core::lifecycle::RatePairMask::NONE;
    }
    let output = cfg.chain.output;
    let compute = || {
        let outputs = runtime_outputs(&output);
        audivane_io_core::lifecycle::RatePairMask::from_fn(|input, out| {
            ALLOWED_RATES.contains(&out)
                && outputs.iter().all(|o| bypass_pair_builds(o, input, out))
        })
    };
    // Held while computing, so concurrent callers design it once.
    let Ok(mut cache) = CACHE.get_or_init(|| Mutex::new(Vec::new())).lock() else {
        return compute();
    };
    if let Some((_, mask)) = cache.iter().find(|(o, _)| *o == output) {
        return *mask;
    }
    let mask = compute();
    cache.push((output, mask));
    mask
}

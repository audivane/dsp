//! Where a config plays and what it costs there: the landings, their
//! prices, the substitutes and the fallbacks admission and the plan use.

use audivane_dsp_core::upsampling::cpu_bench::KernelRates;
use audivane_dsp_core::upsampling::design::{self, BuildContext, FilterDesign};
use audivane_protocol::ipc::{CpuStage, DeviceCapabilities, EngineConfig, OverloadAction};
use audivane_protocol::{RateRatio, UpsamplerConfig};

use crate::control::{ab_side, config};

use super::load::{
    Worst, binaural_load, candidate_formats, lanes, room_convolution_load, second_quantizer_load,
    upsampler_load,
};
use super::machine::{CHANNELS, RT_BUDGET};

/// Reserve five percent on estimated callback work for timing variation.
pub(super) const CALLBACK_COST_MARGIN: f64 = 1.05;

/// Every source rate of `cfg` where the engine would land it (its
/// upsamplers, chain A and B together, priced at each): the graph rates the
/// driver would offer and the ratio a fresh open picks at each
/// ([`crate::engine::predicted_landings`], the driver's own rate policy and
/// ladder, widened rates included). Empty with DSP off.
pub fn landing_costs(
    rates: &KernelRates,
    cfg: &EngineConfig,
    caps: Option<&DeviceCapabilities>,
) -> Result<Vec<(RateRatio, Worst)>, String> {
    if !cfg.dsp_enabled {
        return Ok(Vec::new());
    }
    crate::engine::predicted_landings(cfg, caps)?
        .into_iter()
        .map(|(rate, r)| {
            let c = played_at(Some(rates), cfg, caps, rate, r);
            Ok((r, landing_cost(rates, &c, caps, rate, r)?))
        })
        .collect()
}

/// `cfg` as the engine builds it at the landing `(rate, r)` as far as the
/// design goes: chain A's custom design where it builds, else its
/// substitute there ([`design_substitute`], priced with `rates`). The one
/// selection admission, the per-rate plan, the varispeed budget, the design
/// check and the followers all use.
pub fn played_at<'a>(
    rates: Option<&KernelRates>,
    cfg: &'a EngineConfig,
    caps: Option<&DeviceCapabilities>,
    rate: u32,
    r: RateRatio,
) -> std::borrow::Cow<'a, EngineConfig> {
    played_at_with_lanes(rates, cfg, caps, rate, r, lanes(cfg))
}

fn played_at_with_lanes<'a>(
    rates: Option<&KernelRates>,
    cfg: &'a EngineConfig,
    caps: Option<&DeviceCapabilities>,
    rate: u32,
    r: RateRatio,
    lanes: usize,
) -> std::borrow::Cow<'a, EngineConfig> {
    if config::chain_a_builds_at(cfg, rate, r).is_ok() {
        return std::borrow::Cow::Borrowed(cfg);
    }
    match pick_at(
        rates,
        cfg,
        caps,
        rate,
        r,
        &fallback_upsamplers(&cfg.chain.upsampler),
        lanes,
    ) {
        Some(s) => {
            let mut c = cfg.clone();
            c.chain.upsampler = s.up;
            std::borrow::Cow::Owned(c)
        }
        None => std::borrow::Cow::Borrowed(cfg),
    }
}

/// What runs at a landing in place of the requested upsampler.
#[derive(Clone, Debug, PartialEq)]
pub struct Substitute {
    /// [`OverloadAction::Recommended`] for Recommended itself,
    /// [`OverloadAction::LightUpsampler`] for a lighter one.
    pub action: OverloadAction,
    pub up: UpsamplerConfig,
    /// Its estimated load there, when the machine is measured.
    pub load: Option<f64>,
    /// What of [`Self::load`] is held to the budget
    /// ([`Worst::binding_load`]).
    pub binding: Option<f64>,
}

/// The automatic budgets of the lighter forms of Recommended
/// ([`fallback_upsamplers`]), dB.
const LIGHT_BUDGETS_DB: [f64; 3] = [120.0, 96.0, 72.0];

/// The upsamplers a rate falls back to, heaviest first, all at `wanted`'s
/// target (so the device lands where it would): Recommended, then
/// Recommended with a shallower stopband and automatic budget
/// (`LIGHT_BUDGETS_DB`), each shorter and cheaper than the one before.
pub fn fallback_upsamplers(wanted: &UpsamplerConfig) -> Vec<(OverloadAction, UpsamplerConfig)> {
    let rec = config::recommended_upsampler(wanted);
    let mut out = vec![(OverloadAction::Recommended, rec)];
    for db in LIGHT_BUDGETS_DB {
        let mut d = design::catalogue::recommended();
        if let FilterDesign::Kernel(k) = &mut d
            && let design::Shape::WindowedSinc { length, cutoff, .. } = &mut k.shape
        {
            *length = design::Length::Auto(audivane_protocol::FilterErrorBudget::Db(db));
            if let design::Cutoff::Band(b) = cutoff {
                b.attenuation_db = db;
            }
        }
        out.push((
            OverloadAction::LightUpsampler,
            UpsamplerConfig {
                target: wanted.target,
                preset: None,
                design: Some(audivane_protocol::StoredDesign::based_on(
                    design::catalogue::RECOMMENDED,
                    d,
                )),
            },
        ));
    }
    out
}

/// The first of `candidates` that builds at the landing `(rate, r)` in
/// `cfg`'s place ([`config::chain_builds_at`]) and fits
/// [`RT_BUDGET`] there by the estimate; else the cheapest that builds;
/// without `rates`, the first that builds. `None` when none builds.
pub(super) fn pick_at(
    rates: Option<&KernelRates>,
    cfg: &EngineConfig,
    caps: Option<&DeviceCapabilities>,
    rate: u32,
    r: RateRatio,
    candidates: &[(OverloadAction, UpsamplerConfig)],
    lanes: usize,
) -> Option<Substitute> {
    let mut cheapest: Option<Substitute> = None;
    for (action, up) in candidates {
        let mut c = cfg.clone();
        c.chain.upsampler = up.clone();
        if config::chain_builds_at(&c, rate, r).is_err() {
            continue;
        }
        let Some(k) = rates else {
            return Some(Substitute {
                action: *action,
                up: up.clone(),
                load: None,
                binding: None,
            });
        };
        let Ok(w) = landing_cost_at(k, &c, caps, rate, r, None, lanes, None) else {
            continue;
        };
        let s = Substitute {
            action: *action,
            up: up.clone(),
            load: Some(w.load),
            binding: Some(w.binding_load()),
        };
        if w.binding_load() <= RT_BUDGET {
            return Some(s);
        }
        if cheapest.as_ref().is_none_or(|c| c.binding > s.binding) {
            cheapest = Some(s);
        }
    }
    cheapest
}

/// What runs at the landing `(rate, r)` where chain A's custom design does
/// not build there: the first of [`fallback_upsamplers`] that builds there
/// and fits the CPU budget (`pick_at`). Depends only on the config, the
/// landing and the machine, so every caller makes the same choice.
pub fn design_substitute(
    rates: Option<&KernelRates>,
    cfg: &EngineConfig,
    caps: Option<&DeviceCapabilities>,
    rate: u32,
    r: RateRatio,
) -> Option<Substitute> {
    pick_at(
        rates,
        cfg,
        caps,
        rate,
        r,
        &fallback_upsamplers(&cfg.chain.upsampler),
        lanes(cfg),
    )
}

/// Where chain A's custom design does not build among `landings`: each
/// such rate with a few plain words why ([`design::explain`], over every
/// landing where it upsamples). Empty for a preset.
pub fn design_fallbacks(cfg: &EngineConfig, landings: &[(u32, RateRatio)]) -> Vec<(u32, String)> {
    let up = &cfg.chain.upsampler;
    if !cfg.dsp_enabled || !config::falls_back_per_rate(up) {
        return Vec::new();
    }
    let Some(d) = up.design.as_ref() else {
        return Vec::new();
    };
    let pipelines = config::rational_pipelines(cfg.ab.is_some());
    let cases: Vec<design::explain::Case> = landings
        .iter()
        .filter(|(_, r)| !r.is_unity())
        .map(|&(rate, r)| design::explain::Case {
            cx: BuildContext {
                source_rate: rate,
                ratio: r,
                channels: CHANNELS,
                max_block: 1024,
                pipelines,
                output: cfg.chain.output,
                workspace: design::budget::design_workspace(),
            },
            error: config::chain_a_builds_at(cfg, rate, r)
                .err()
                .map(config::ChainAFailure::into_design_error),
        })
        .collect();
    if cases.iter().all(|c| c.error.is_none()) {
        return Vec::new();
    }
    design::explain::explain(d, &cases, true)
        .rates
        .into_iter()
        .map(|r| (r.source_rate, r.short))
        .collect()
}

/// A follower is priced for both channels on its own audio thread.
pub(crate) fn follower_landing_cost(
    rates: &KernelRates,
    cfg: &EngineConfig,
    rate: u32,
    r: RateRatio,
    callbacks: Option<&[design::budget::Callback]>,
    period_out: Option<u32>,
) -> Result<Worst, String> {
    landing_cost_at(rates, cfg, None, rate, r, callbacks, 1, period_out)
}

/// What `cfg` costs at the landing `(rate, r)`: its upsamplers (every budget
/// the engine can resolve to: the heaviest), chain B at chain A's landing,
/// and an output compare's second quantizer.
pub(super) fn landing_cost(
    rates: &KernelRates,
    cfg: &EngineConfig,
    caps: Option<&DeviceCapabilities>,
    rate: u32,
    r: RateRatio,
) -> Result<Worst, String> {
    landing_cost_at(rates, cfg, caps, rate, r, None, lanes(cfg), None)
}

/// Price the exact callbacks that survived preparation and construction.
pub(crate) fn realized_landing_cost(
    rates: &KernelRates,
    cfg: &EngineConfig,
    rate: u32,
    r: RateRatio,
    callbacks: &[design::budget::Callback],
    period_out: Option<u32>,
) -> Result<Worst, String> {
    landing_cost_at(
        rates,
        cfg,
        None,
        rate,
        r,
        Some(callbacks),
        lanes(cfg),
        period_out,
    )
}

#[allow(clippy::too_many_arguments)]
fn landing_cost_at(
    rates: &KernelRates,
    cfg: &EngineConfig,
    caps: Option<&DeviceCapabilities>,
    rate: u32,
    r: RateRatio,
    callbacks: Option<&[design::budget::Callback]>,
    lanes: usize,
    period_out: Option<u32>,
) -> Result<Worst, String> {
    // B's filter as built: with A's bits and dither.
    let chains = ab_side::designed_chains(cfg);
    let max_block = audivane_protocol::chain_max_block(cfg.quantum, rate);
    let callback = callback_period(cfg, rate, r, period_out);
    let mut load = 0.0;
    let mut load_b = None;
    let mut load_conv = 0.0;
    let mut load_speaker = 0.0;
    let mut load_advisory = 0.0;
    let mut load_b_advisory = 0.0;
    let mut stages = [0.0; 5];
    let output_rate = r.output_rate(rate).unwrap_or(rate);
    for (i, chain) in chains.iter().enumerate() {
        let advisory = match callbacks {
            Some(callbacks) => callbacks[i].is_advisory(),
            None => super::load::advisory_upsampler(&chain.upsampler),
        };
        let mut heaviest = if let Some(callbacks) = callbacks {
            callbacks[i]
                .seconds_for_period(rates, rate, max_block, callback)
                .map_err(|e| e.to_string())?
                * CHANNELS as f64
        } else {
            let mut load = 0.0_f64;
            for up in config::upsampler_variants(chain) {
                load = load.max(upsampler_load(
                    rates,
                    &up,
                    rate,
                    r,
                    max_block,
                    config::rational_pipelines(cfg.ab.is_some()),
                    callback,
                )?);
            }
            load
        };
        heaviest /= lanes as f64;
        if advisory {
            load_advisory += heaviest * CALLBACK_COST_MARGIN;
            if i == 1 {
                load_b_advisory = heaviest * CALLBACK_COST_MARGIN;
            }
        }
        stages[0] += heaviest;
        // Both sides run even at the ends of the A/B fader. Their stereo
        // front ends run before channel workers and cannot share lane credit.
        #[cfg(not(target_family = "wasm"))]
        let speaker = if crate::engine::speaker::active(chain) {
            super::load::speaker_load(rates, callback)
        } else {
            0.0
        };
        #[cfg(target_family = "wasm")]
        let speaker = 0.0;
        load_speaker += speaker * CALLBACK_COST_MARGIN;
        stages[1] += speaker;
        heaviest += speaker;
        if let Some(config) = chain.codec.filter(|c| c.enabled) {
            let codec = super::load::codec_load(callback, config.kind);
            stages[4] += codec;
            heaviest += codec;
        }
        let conv = room_convolution_load(rates, chain, rate, callback, lanes);
        heaviest += conv;
        load_conv += conv * CALLBACK_COST_MARGIN;
        // The binaural crossfeed's 2x2 matrix stays whole on the audio
        // thread, like a filter matrix.
        let binaural = binaural_load(rates, chain, rate, max_block, callback);
        stages[1] += conv;
        stages[2] += binaural;
        heaviest += binaural;
        if let (1, Some(ab)) = (i, &cfg.ab) {
            // An output compare's second quantizer runs with B, when
            // the format the device opens in leaves the two apart.
            let quantizer = candidate_formats(cfg, caps, output_rate)
                .into_iter()
                .map(|f| {
                    second_quantizer_load(
                        rates,
                        &cfg.chain.output,
                        &ab.chain_b.output,
                        output_rate,
                        Some(f),
                    )
                })
                .fold(0.0, f64::max)
                * callback.linear_factor();
            stages[3] += quantizer;
            heaviest += quantizer;
            load_b = Some(heaviest * CALLBACK_COST_MARGIN);
        }
        load += heaviest * CALLBACK_COST_MARGIN;
    }

    Ok(Worst {
        source_rate: rate,
        output_rate,
        load,
        load_codec: stages[4] * CALLBACK_COST_MARGIN,
        lanes,
        load_b,
        load_conv: load_conv + load_speaker,
        load_speaker,
        load_advisory,
        load_b_advisory,
        dominant_stage: [
            CpuStage::Upsampling,
            CpuStage::RoomCorrection,
            CpuStage::Binaural,
            CpuStage::Output,
            CpuStage::Codec,
        ]
        .into_iter()
        .zip(stages)
        .filter(|&(_, share)| share > 0.0)
        .max_by(|(_, a), (_, b)| a.total_cmp(b))
        .map(|(stage, share)| (stage, share * CALLBACK_COST_MARGIN)),
    })
}

/// Peak input work and the deadline on the graph clock. Before the PCM
/// is open, use the period the driver will request.
pub(crate) fn callback_period(
    cfg: &EngineConfig,
    rate: u32,
    ratio: RateRatio,
    period_out: Option<u32>,
) -> design::budget::CallbackPeriod {
    let follower = cfg
        .outputs
        .playing()
        .iter()
        .find(|f| f.device == cfg.device);
    let period = period_out
        .unwrap_or_else(|| {
            let requested = follower.map_or_else(
                || audivane_protocol::scaled_quantum(cfg.quantum, rate),
                |f| {
                    crate::engine::follower::period_graph_for(
                        f.period_ms.unwrap_or_default(),
                        rate,
                        ratio,
                    )
                },
            );
            ratio.scale_to_output(requested)
        })
        .max(1);
    design::budget::CallbackPeriod::for_device(period, ratio)
}

/// The heaviest landing of `cfg` ([`landing_costs`]) by what admission
/// holds to the budget ([`Worst::binding_load`]).
pub fn worst_case(
    rates: &KernelRates,
    cfg: &EngineConfig,
    caps: Option<&DeviceCapabilities>,
) -> Result<Option<Worst>, String> {
    Ok(landing_costs(rates, cfg, caps)?
        .into_iter()
        .map(|(_, w)| w)
        .reduce(|a, b| {
            if b.binding_load() > a.binding_load() {
                b
            } else {
                a
            }
        }))
}

/// The follower runs at the master's graph rate, using its own PCM open plan.
pub(super) fn follower_worst_case(
    rates: &KernelRates,
    cfg: &EngineConfig,
    caps: Option<&DeviceCapabilities>,
) -> Result<Option<Worst>, String> {
    if !cfg.dsp_enabled {
        return Ok(None);
    }
    let mut worst: Option<Worst> = None;
    for (rate, ratio, format) in crate::engine::follower_landings(cfg, caps) {
        let capped = crate::engine::cap_dither_bits(cfg, format);
        let played = played_at_with_lanes(Some(rates), &capped, caps, rate, ratio, 1);
        let candidate = landing_cost_at(rates, &played, caps, rate, ratio, None, 1, None)?;
        if worst
            .as_ref()
            .is_none_or(|w| w.binding_load() < candidate.binding_load())
        {
            worst = Some(candidate);
        }
    }
    Ok(worst)
}

/// The landing admission prices `cfg` at: where `playing` (the source rate
/// playing now, else the last one played) lands under `cfg`, or the worst
/// case when there is none or `cfg` would not offer it.
pub fn admission_case(
    rates: &KernelRates,
    cfg: &EngineConfig,
    caps: Option<&DeviceCapabilities>,
    playing: Option<u32>,
) -> Result<Option<Worst>, String> {
    let costs = landing_costs(rates, cfg, caps)?;
    if let Some(w) = playing.and_then(|p| costs.iter().find(|(_, w)| w.source_rate == p)) {
        return Ok(Some(w.1.clone()));
    }
    Ok(costs.into_iter().map(|(_, w)| w).reduce(|a, b| {
        if b.binding_load() > a.binding_load() {
            b
        } else {
            a
        }
    }))
}

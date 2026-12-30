//! The per-rate plan: which source rates run a lighter upsampler, and the
//! status rows that say so.

use audivane_dsp_core::upsampling::cpu_bench::KernelRates;
use audivane_protocol::ipc::{
    DeviceCapabilities, EngineConfig, OverloadAction, RateAdmission, RateFallback,
    RateFallbackCause,
};
use audivane_protocol::{RateTarget, UpsamplerConfig};

use super::cost::{
    design_fallbacks, design_substitute, fallback_upsamplers, landing_cost, pick_at,
};
use super::machine::RT_BUDGET;

/// The per-rate plan of `requested` ([`crate::api::RatePlan`]) and the
/// status rows it makes ([`RateAdmission`]), at every landing:
///
/// - where chain A's custom design does not build ([`design_fallbacks`]),
///   its substitute there ([`design_substitute`]: Recommended, or a lighter
///   form of it when Recommended is over [`RT_BUDGET`];
///   [`RateFallbackCause::Design`]), as admission prices it;
/// - else, where the requested chain A upsampler is over [`RT_BUDGET`] by
///   the estimate (a tunable cascade's share left out:
///   [`super::Worst::binding_load`]), or overloaded there in this run
///   (`tripped`), the first
///   that builds there and fits of `last_good` (the last upsampler setting
///   that ran without overload) and [`fallback_upsamplers`], all at the
///   requested target so the device lands as it would; the cheapest that
///   builds when none fits. An estimate alone only replaces the request
///   if the substitute fits the budget.
///
/// Without `rates` (the CPU not measured yet) only the design's fallbacks
/// are planned, the first that builds, their rows priced at 0. Empty with
/// DSP or the upsampler off.
pub fn plan_rates(
    rates: Option<&KernelRates>,
    requested: &EngineConfig,
    caps: Option<&DeviceCapabilities>,
    last_good: Option<&UpsamplerConfig>,
    tripped: &[u32],
) -> (crate::api::RatePlan, Vec<RateAdmission>) {
    let mut plan = crate::api::RatePlan::default();
    let mut rows = Vec::new();
    let wanted = &requested.chain.upsampler;
    if !requested.dsp_enabled || wanted.target == RateTarget::Off {
        return (plan, rows);
    }
    let landings = match crate::engine::predicted_landings(requested, caps) {
        Ok(l) => l,
        Err(e) => {
            log::debug!("per-rate plan: no landings for the request: {e}");
            return (plan, rows);
        }
    };
    let mut candidates = Vec::new();
    if let Some(good) = last_good {
        let good = UpsamplerConfig {
            target: wanted.target,
            ..good.clone()
        };
        if good != *wanted {
            candidates.push((OverloadAction::Reverted, good));
        }
    }
    candidates.extend(
        fallback_upsamplers(wanted)
            .into_iter()
            .filter(|(_, up)| up != wanted),
    );
    let unbuilt = design_fallbacks(requested, &landings);
    let advisory = super::load::advisory_upsampler(wanted);
    for (rate, r) in landings {
        if r.is_unity() {
            continue;
        }
        if let Some((_, reason)) = unbuilt.iter().find(|u| u.0 == rate) {
            let Some(sub) = design_substitute(rates, requested, caps, rate, r) else {
                log::warn!(
                    "per-rate plan: neither the design nor a fallback builds at {rate} Hz ({r})"
                );
                continue;
            };
            let load = sub.load.unwrap_or(0.0);
            plan.rates.push((rate, sub.up));
            rows.push(RateAdmission {
                source_rate: rate,
                output_rate: r.output_rate(rate).unwrap_or(rate),
                load,
                fallback: Some(RateFallback {
                    action: sub.action,
                    cause: RateFallbackCause::Design,
                    load,
                    reason: Some(reason.clone()),
                }),
            });
            continue;
        }
        let Some(k) = rates else {
            continue;
        };
        let w = match landing_cost(k, requested, caps, rate, r) {
            Ok(w) => w,
            Err(e) => {
                log::debug!("per-rate plan: the request could not be priced at {rate} Hz: {e}");
                continue;
            }
        };
        // An adjustable tunable cascade is never stepped down by its
        // estimate (owner rule): only real overload replaces it. Swapping
        // it out for the rest of the chain would not fix that either.
        let cause = if tripped.contains(&w.source_rate) {
            Some(RateFallbackCause::Overload)
        } else if w.binding_load() > RT_BUDGET && !advisory {
            Some(RateFallbackCause::Estimate)
        } else {
            None
        };
        let fallback = cause.and_then(|cause| {
            let sub = pick_at(
                rates,
                requested,
                caps,
                rate,
                r,
                &candidates,
                super::lanes(requested),
            )?;
            let load = sub.load?;
            // A heavy side B can put every candidate over budget. Replacing
            // A while the pair remains over budget would only change what
            // plays without fixing the overload.
            if cause == RateFallbackCause::Estimate && sub.binding.unwrap_or(load) > RT_BUDGET {
                return None;
            }
            plan.rates.push((w.source_rate, sub.up));
            Some(RateFallback {
                action: sub.action,
                cause,
                load,
                reason: None,
            })
        });
        rows.push(RateAdmission {
            source_rate: w.source_rate,
            output_rate: w.output_rate,
            load: w.load,
            fallback,
        });
    }
    if !plan.rates.is_empty() {
        plan.made_for = Some((wanted.clone(), requested.chain.output));
    }
    (plan, rows)
}

/// "768 kHz", "705.6 kHz", "3072 kHz".
pub fn khz(rate: u32) -> String {
    let k = f64::from(rate) / 1000.0;
    if (k - k.round()).abs() < 1e-9 {
        format!("{k:.0} kHz")
    } else {
        format!("{} kHz", format!("{k:.3}").trim_end_matches('0'))
    }
}

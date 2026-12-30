//! Admission: refuse a client change this machine cannot run in real time.

use audivane_dsp_core::upsampling::cpu_bench::KernelRates;
use audivane_protocol::ipc::{DeviceCapabilities, EngineConfig};

use crate::control::follower_chain;

use super::cost::{admission_case, follower_worst_case};
use super::load::{Worst, followers_enabled};
use super::machine::{CHANNELS, RT_BUDGET, sustained_macs};
use super::plan::khz;

/// The refusal for `worst` (over [`RT_BUDGET`]). When chain A alone fits
/// and A/B's side B is what tips it over, it names side B.
pub fn refusal(rates: &KernelRates, worst: &Worst) -> String {
    // What is held to the budget: a tunable cascade's estimate left out.
    let load = worst.binding_load();
    // In all, over the threads; the share is the busiest thread's.
    let lanes = worst.lanes.max(1) as f64;
    let needed = load * lanes * CHANNELS as f64 * rates.reference_rate();
    let sustained = sustained_macs(rates) * lanes;
    let core = if worst.lanes > 1 {
        "of a core on each channel's thread"
    } else {
        "of one core"
    };
    if worst.load_codec > 0.0 && load - worst.load_codec <= RT_BUDGET {
        return format!(
            "Live codec reserves {:.0}% of one core for packet processing. The complete chain needs {:.0}%, over the {:.0}% real-time budget. Increase the processing block size or turn off Live codec.",
            worst.load_codec * 100.0,
            load * 100.0,
            RT_BUDGET * 100.0
        );
    }
    if worst.load_speaker > 0.0 {
        return format!(
            "Speaker Lab reserves about {:.0}% of one core at 48 kHz. The complete chain needs {:.0}%, over the {:.0}% real-time budget. Increase the processing block size, reduce upsampling or disable Speaker Lab.",
            worst.load_speaker * 100.0,
            load * 100.0,
            RT_BUDGET * 100.0
        );
    }
    if worst.load_conv > 0.0 && load - worst.load_conv <= RT_BUDGET {
        return format!(
            "Too heavy for this CPU at {} from a {} source: the convolution filter matrix or per-channel convolution \
             needs about \
             {:.0}% of a core, {:.0}% in all with the rest of the chain. Use shorter filters or \
             fewer matrix entries.",
            khz(worst.output_rate),
            khz(worst.source_rate),
            worst.load_conv * 100.0,
            load * 100.0
        );
    }
    if let Some(b) = worst.binding_b()
        && b > 0.0
        && load - b <= RT_BUDGET
    {
        return format!(
            "Too heavy for this CPU at {} from a {} source with A/B: side B's upsampler (and its own \
             quantizer, when its bits or dither differ) needs about {:.1} G MAC/s ({:.0}% \
             {core}) on top of chain A's, {:.1} G MAC/s in all, and this machine sustains \
             about {:.1} G MAC/s in real time. Pick a lighter filter for side B, or turn A/B \
             off.",
            khz(worst.output_rate),
            khz(worst.source_rate),
            b * lanes * CHANNELS as f64 * rates.reference_rate() / 1e9,
            b * 100.0,
            needed / 1e9,
            sustained / 1e9
        );
    }
    format!(
        "Too heavy for this CPU at {} from a {} source: about {:.1} G MAC/s needed ({:.0}% \
         {core}), this machine sustains about {:.1} G MAC/s in real time. Use fewer taps or a \
         lower output rate.",
        khz(worst.output_rate),
        khz(worst.source_rate),
        needed / 1e9,
        load * 100.0,
        sustained / 1e9
    )
}

/// The parts of a config the admission check looks at.
fn upsampler_part(cfg: &EngineConfig) -> impl PartialEq + '_ {
    (
        cfg.dsp_enabled,
        &cfg.chain.upsampler,
        &cfg.chain.output,
        cfg.ab
            .as_ref()
            .map(|ab| (&ab.chain_b.upsampler, &ab.chain_b.output)),
        &cfg.rate.allowed_rates,
        cfg.quantum,
        &cfg.device,
        &cfg.formats,
        // Turning workers off or enabling a follower can raise the master
        // configuration's price to the full inline share.
        cfg.channel_workers,
        followers_enabled(cfg),
    )
}

/// Re-admit either pipeline when it starts or stops a live stage.
fn convolution_part(cfg: &EngineConfig) -> impl PartialEq + '_ {
    fn part(chain: &audivane_protocol::ChainConfig) -> impl PartialEq + '_ {
        (
            &chain.convolution,
            crate::engine::speaker::active(chain),
            chain.codec.filter(|c| c.enabled).map(|c| c.kind),
        )
    }
    (
        part(&cfg.chain),
        cfg.ab.as_ref().map(|ab| part(&ab.chain_b)),
    )
}

/// Refuse `next` when it brings a new upsampler (or a rate, device or A/B
/// change that makes the current one run elsewhere) this machine cannot
/// run in real time ([`RT_BUDGET`], on [`super::Worst::binding_load`]: a
/// tunable cascade's estimate never refuses) at the source rate playing now
/// (`playing`: the one playing, else the last one played; the worst case
/// without one, [`admission_case`]). Other source rates over budget fall
/// back per rate ([`super::plan::plan_rates`]). With convolution in `old`
/// or `next`, a change that costs no more than `old` there is never refused
/// (for example, shortening a filter or turning A/B off).
/// A change elsewhere in the chain is
/// never refused, so a client can still edit the EQ of a config that
/// overloads.
pub fn admit(
    rates: &KernelRates,
    old: &EngineConfig,
    next: &EngineConfig,
    caps: Option<&DeviceCapabilities>,
    playing: Option<u32>,
) -> Result<(), String> {
    if upsampler_part(old) == upsampler_part(next)
        && convolution_part(old) == convolution_part(next)
    {
        return Ok(());
    }
    match admission_case(rates, next, caps, playing)? {
        Some(w) if w.binding_load() > RT_BUDGET => {
            // Convolution edits may still apply over budget when they
            // lighten the path. An upsampler alone must fit the budget.
            let before = admission_case(rates, old, caps, playing).ok().flatten();
            if w.load_speaker == 0.0
                && w.load_codec == 0.0
                && before.is_some_and(|b| {
                    (w.load_conv > 0.0 || b.load_conv > 0.0) && w.binding_load() <= b.binding_load()
                })
            {
                return Ok(());
            }
            log::info!(
                "refused a change: {:.0}% of a core at {} from {} (budget {:.0}%)",
                w.load * 100.0,
                khz(w.output_rate),
                khz(w.source_rate),
                RT_BUDGET * 100.0
            );
            Err(refusal(rates, &w))
        }
        _ => Ok(()),
    }
}

/// Price a follower on its own PCM landing at every allowed graph rate.
pub fn admit_follower(
    rates: &KernelRates,
    old: &EngineConfig,
    next: &EngineConfig,
    f: &audivane_protocol::ipc::FollowerConfig,
    caps: Option<&DeviceCapabilities>,
) -> Result<(), String> {
    let previous = old
        .outputs
        .playing()
        .iter()
        .find(|g| g.enabled && g.device == f.device && g.identity == f.identity);
    let mut next_view = follower_chain::config(next, f);
    next_view.channel_workers = false;
    let before = previous.map(|g| {
        let mut view = follower_chain::config(old, g);
        view.channel_workers = false;
        view
    });
    if previous.is_some_and(|g| g.period_ms == f.period_ms)
        && before.as_ref().is_some_and(|view| {
            upsampler_part(view) == upsampler_part(&next_view)
                && convolution_part(view) == convolution_part(&next_view)
                && view.output_channels == next_view.output_channels
        })
    {
        return Ok(());
    }
    let worst = follower_worst_case(rates, &next_view, caps)
        .map_err(|e| format!("follower {}: {e}", f.device))?;
    if let Some(w) = worst
        && w.binding_load() > RT_BUDGET
    {
        let before = before
            .as_ref()
            .and_then(|view| follower_worst_case(rates, view, caps).ok().flatten());
        if !before.is_some_and(|b| w.binding_load() <= b.binding_load()) {
            return Err(format!("follower {}: {}", f.device, refusal(rates, &w)));
        }
    }
    Ok(())
}

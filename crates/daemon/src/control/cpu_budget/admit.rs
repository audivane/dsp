//! Admission: refuse a client change this machine cannot run in real time.

use audivane_dsp_core::cpu_bench::KernelRates;
use audivane_protocol::ipc::{DeviceCapabilities, EngineConfig};

use crate::control::follower_chain;

use super::cost::{admission_case, follower_worst_case};
use super::load::{Worst, followers_enabled};
use super::machine::{CHANNELS, RT_BUDGET, sustained_macs};
use super::plan::khz;

/// The refusal for `worst` (over [`RT_BUDGET`]). When chain A alone fits
/// and A/B's side B is what tips it over, it names side B.
pub fn refusal(rates: &KernelRates, worst: &Worst) -> String {
    // In all, over the threads; the share is the busiest thread's.
    let lanes = worst.lanes.max(1) as f64;
    let needed = worst.load * lanes * CHANNELS as f64 * rates.reference_rate();
    let sustained = sustained_macs(rates) * lanes;
    let core = if worst.lanes > 1 {
        "of a core on each channel's thread"
    } else {
        "of one core"
    };
    if worst.load_conv > 0.0 && worst.load - worst.load_conv <= RT_BUDGET {
        return format!(
            "Too heavy for this CPU at {} from a {} source: the convolution filter matrix \
             (one convolver per filter, with the EQ before it, on the audio thread) needs about \
             {:.0}% of a core, {:.0}% in all with the rest of the chain. Use shorter filters or \
             fewer matrix entries.",
            khz(worst.output_rate),
            khz(worst.source_rate),
            worst.load_conv * 100.0,
            worst.load * 100.0
        );
    }
    if let Some(b) = worst.load_b
        && b > 0.0
        && worst.load - b <= RT_BUDGET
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
        worst.load * 100.0,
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

/// The convolution lists (both sides): a change there is admitted too,
/// for what a filter matrix costs ([`matrix_load`]).
fn convolution_part(cfg: &EngineConfig) -> impl PartialEq + '_ {
    (
        &cfg.chain.convolution,
        cfg.ab.as_ref().map(|ab| &ab.chain_b.convolution),
    )
}

/// Refuse `next` when it brings a new upsampler (or a rate, device or A/B
/// change that makes the current one run elsewhere) this machine cannot
/// run in real time ([`RT_BUDGET`]) at the source rate playing now
/// (`playing`: the one playing, else the last one played; the worst case
/// without one, [`admission_case`]). Other source rates over budget fall
/// back per rate ([`super::plan::plan_rates`]). Where a filter matrix counts in `old` or
/// `next`, a change that costs no more than `old` there is never refused,
/// whatever it touches (removing or shortening a matrix, turning A/B off).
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
        Some(w) if w.load > RT_BUDGET => {
            // Where a filter matrix counts (in either config), never refuse
            // what costs no more than the config it replaces, whatever else
            // the change touches (a preset that shortens a matrix and moves
            // the headroom, A/B off). An upsampler alone over budget is
            // still refused, lighter or not.
            let before = admission_case(rates, old, caps, playing).ok().flatten();
            if before.is_some_and(|b| (w.load_conv > 0.0 || b.load_conv > 0.0) && w.load <= b.load)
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
        .followers
        .iter()
        .find(|g| g.enabled && g.device == f.device && g.identity == f.identity);
    let mut next_view = follower_chain::config(next, f);
    next_view.channel_workers = false;
    let before = previous.map(|g| {
        let mut view = follower_chain::config(old, g);
        view.channel_workers = false;
        view
    });
    if before.as_ref().is_some_and(|view| {
        upsampler_part(view) == upsampler_part(&next_view)
            && convolution_part(view) == convolution_part(&next_view)
            && view.output_channels == next_view.output_channels
    }) {
        return Ok(());
    }
    let worst = follower_worst_case(rates, &next_view, caps)
        .map_err(|e| format!("follower {}: {e}", f.device))?;
    if let Some(w) = worst
        && w.load > RT_BUDGET
    {
        let before = before
            .as_ref()
            .and_then(|view| follower_worst_case(rates, view, caps).ok().flatten());
        if !before.is_some_and(|b| w.load <= b.load) {
            return Err(format!("follower {}: {}", f.device, refusal(rates, &w)));
        }
    }
    Ok(())
}

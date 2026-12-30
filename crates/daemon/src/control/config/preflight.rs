//! The tunable cascade preflight (F5 design note, "Gates before
//! playback"): a list's gates are a whole design at each source rate
//! (tenths of a second each), so they run on workers before an edit takes
//! the service or engine locks, and the config check, the rate masks, the
//! admission and the build that follow read the kept verdicts
//! ([`design::tunable::designed`]). The contract is unchanged: no config
//! holds a list whose gates fail at a rate it lands on, since those checks
//! still decide, on the same verdicts.
//!
//! Custom Harmonics circuits follow the same pattern ([`custom_jobs`],
//! [`preflight_custom`]): each deck is admitted at every solver rate it
//! can land on, into the load it drives, before the locks, and the live
//! config check ([`validate_live_harmonics`]) and the build read the kept
//! verdicts.

use super::*;
use audivane_dsp_core::harmonics::circuit::custom::play::{self as custom_play, Job};
use audivane_protocol::HarmonicsConfig;
use audivane_protocol::design::TunableCascade;

/// The tunable cascade of `up`, when it designs one (not a cascade
/// preset's list).
fn list_of(up: &UpsamplerConfig) -> Option<TunableCascade> {
    match design::Named::of(up).ok()?.design {
        FilterDesign::TunableCascade(t) if t.legacy().is_none() => Some(t),
        _ => None,
    }
}

/// The tunable cascades `cfg` runs or can run: chain A, chain B and every
/// follower's chain.
pub fn tunable_lists(cfg: &EngineConfig) -> Vec<TunableCascade> {
    let mut ups: Vec<UpsamplerConfig> = crate::control::ab_side::designed_chains(cfg)
        .into_iter()
        .map(|c| c.upsampler)
        .collect();
    ups.extend(cfg.follower_upsampler.clone());
    for f in cfg.outputs.playing().iter().filter(|f| f.enabled) {
        ups.push(
            crate::control::follower_chain::config(cfg, f)
                .chain
                .upsampler,
        );
    }
    let mut out: Vec<TunableCascade> = Vec::new();
    for t in ups.iter().filter_map(list_of) {
        if !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

/// The tunable cascades written anywhere in `v` (a request's params, a
/// preset): every `{"kind": "tunable_cascade", "stages": [...]}` whose
/// rows parse.
pub fn tunable_lists_in(v: &serde_json::Value, out: &mut Vec<TunableCascade>) {
    match v {
        serde_json::Value::Object(m) => {
            if m.get("kind").and_then(serde_json::Value::as_str) == Some("tunable_cascade")
                && let Some(stages) = m.get("stages")
            {
                let parsed = serde_json::from_value::<TunableCascade>(serde_json::json!({
                    "stages": stages
                }));
                if let Ok(t) = parsed
                    && t.legacy().is_none()
                    && !out.contains(&t)
                {
                    out.push(t);
                }
                return;
            }
            for v in m.values() {
                tunable_lists_in(v, out);
            }
        }
        serde_json::Value::Array(a) => {
            for v in a {
                tunable_lists_in(v, out);
            }
        }
        _ => {}
    }
}

/// Design `lists` at every source rate each can land at, on workers,
/// before the caller takes a lock ([`design::tunable::preflight`]).
pub fn preflight(lists: &[TunableCascade]) {
    if !lists.is_empty() {
        design::tunable::preflight(lists);
    }
}

/// The custom circuit admissions `cfg` plays or can play: chain A, chain
/// B and every enabled follower's chain.
pub fn custom_jobs(cfg: &EngineConfig) -> Vec<Job> {
    let mut chains = crate::control::ab_side::designed_chains(cfg);
    for f in cfg.outputs.playing().iter().filter(|f| f.enabled) {
        chains.push(crate::control::follower_chain::config(cfg, f).chain);
    }
    let mut jobs = Vec::new();
    for h in chains.iter().filter_map(|c| c.harmonics.as_ref()) {
        jobs.extend(audivane_dsp_core::harmonics::custom_admissions(h));
    }
    jobs
}

/// The custom circuit admissions of every Harmonics graph written in `v`
/// (a request's params, a preset) that parses whole.
pub fn custom_jobs_in(v: &serde_json::Value, out: &mut Vec<Job>) {
    match v {
        serde_json::Value::Object(m) => {
            if m.contains_key("devices")
                && m.contains_key("edges")
                && let Ok(h) = serde_json::from_value::<HarmonicsConfig>(v.clone())
            {
                out.extend(audivane_dsp_core::harmonics::custom_admissions(&h));
                return;
            }
            for v in m.values() {
                custom_jobs_in(v, out);
            }
        }
        serde_json::Value::Array(a) => {
            for v in a {
                custom_jobs_in(v, out);
            }
        }
        _ => {}
    }
}

/// Admit `jobs` whose verdicts are not kept, before the caller takes a
/// lock ([`custom_play::preflight`]).
pub fn preflight_custom(jobs: &[Job]) {
    custom_play::preflight(jobs);
}

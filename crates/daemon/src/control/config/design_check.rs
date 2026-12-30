//! Design checks and CPU budgets for filter designs.

use super::rates::*;
use super::upsampler::*;
use super::*;

/// `check_design`: `design`'s field bounds and, at each source rate it would
/// run at, its ratio rules and budgets ([`design::feasibility`]; no kernel
/// designed, no search run). The rest of the context comes from `cfg`:
/// `output` (chain A's, dither bits capped at the negotiated format) resolves
/// `match_output`; the rate policy's rates (or only `source_rate`); the A/B
/// pipeline count; the engine block at each rate. `target` defaults to chain
/// A's. Plans are priced with `rates`. After acceptance, `preview` can supply
/// device landings ([`crate::engine::preview_landings`]), so each plan is for
/// the ratio the engine would open the device at, and a rate it does not
/// offer there gets none; the refusals stay at the target's own ratio.
/// `notes` holds one entry per played rate where a band's passband end in
/// Hz does not fit and the band's fraction stands in
/// ([`design::band_pin_note`]).
pub fn check_design(
    stored: &StoredDesign,
    target: Option<RateTarget>,
    source_rate: Option<u32>,
    cfg: &EngineConfig,
    output: &OutputConfig,
    rates: &audivane_dsp_core::upsampling::cpu_bench::KernelRates,
    preview: impl FnOnce(&UpsamplerConfig) -> Option<Vec<(u32, RateRatio)>>,
) -> audivane_protocol::ipc::DesignCheck {
    use audivane_protocol::design::FieldError;
    use audivane_protocol::ipc::{
        DesignAdvice, DesignCheck, DesignFix, RateDetail, RateNote, RatePlan,
    };
    let mut out = DesignCheck {
        errors: Vec::new(),
        plans: Vec::new(),
        notes: Vec::new(),
        advice: None,
    };
    let fail = |out: &mut DesignCheck, path: &str, message: String| {
        out.errors.push(FieldError {
            path: path.into(),
            message,
        })
    };
    let target = target.unwrap_or(cfg.chain.upsampler.target);
    let policy = &cfg.rate.allowed_rates;
    let planned: Vec<u32> = match source_rate {
        Some(rate) => {
            let top = audivane_protocol::MAX_OUTPUT_RATE;
            if !(8_000..=top).contains(&rate) {
                fail(
                    &mut out,
                    "source_rate",
                    format!("must be between 8000 and {top} Hz (got {rate})"),
                );
                return out;
            }
            vec![rate]
        }
        None => policy.clone(),
    };
    if let Some(e) = target_error(target, &planned) {
        let e = e.trim_start_matches([':', ' ']).to_string();
        fail(&mut out, "target", e);
    }
    let d = stored.design.with_output(output);
    out.errors.extend(design::check::check_all(&d));
    if !out.errors.is_empty() {
        return out;
    }
    let pipelines = rational_pipelines(cfg.ab.is_some());
    let context = |rate: u32, ratio: RateRatio| BuildContext {
        source_rate: rate,
        ratio,
        channels: 2,
        max_block: audivane_protocol::chain_max_block(cfg.quantum, rate),
        pipelines,
        output: *output,
        workspace: design::budget::design_workspace(),
    };
    let up = UpsamplerConfig {
        target,
        preset: None,
        design: Some(stored.clone()),
    };
    let c = with_chain_a(cfg, &up);
    let verify = fix_builds(&c);
    let explain_at = |cases: &[design::explain::Case], applied: bool| {
        let x = design::explain::explain_with(&stored.design, cases, applied, &verify);
        let advice = DesignAdvice {
            message: x.message.clone(),
            applied,
            details: x
                .rates
                .iter()
                .map(|r| RateDetail {
                    source_rate: r.source_rate,
                    ratio: r.ratio,
                    path: r.path.clone(),
                    message: r.detail.clone(),
                })
                .collect(),
            fixes: x
                .fixes
                .iter()
                .map(|f| DesignFix {
                    label: f.label.clone(),
                    design: StoredDesign {
                        based_on: stored.based_on.clone(),
                        design: f.design.clone(),
                    },
                })
                .collect(),
        };
        (x, advice)
    };
    // Whether the design is applied, as the config validation decides it
    // ([`chain_a_verdict`]: at the landings the ladder picks): refused, in
    // plain words, when it builds at none of them.
    let ladder = match chain_a_verdict(cfg, &up, &planned) {
        Ok(ladder) => ladder,
        Err(cases) => {
            let (x, advice) = explain_at(&cases, false);
            let path = x.rates.first().map_or("design", |r| r.path.as_str());
            fail(&mut out, path, x.message);
            out.advice = Some(advice);
            return out;
        }
    };
    let plan_at = |d: &FilterDesign, rate, ratio: RateRatio| {
        let cx = context(rate, ratio);
        if ratio.is_integer() {
            design::feasibility(d, &cx)
        } else {
            design::fractional::plan(d, &cx, true, Some(rates))
        }
    };
    // A tunable cascade's plan carries the engine's own report of the
    // designed list (its achieved depth, limiting stage, bounded-input
    // peak and image warning), from the verdict its gates keep.
    let push_plan = |out: &mut DesignCheck,
                     rate: u32,
                     ratio: RateRatio,
                     design: &FilterDesign,
                     plan: design::Plan| {
        let period = crate::control::cpu_budget::callback_period(cfg, rate, ratio, None);
        let load = plan
            .callback
            .seconds_for_period(rates, rate, context(rate, ratio).max_block, period)
            .ok()
            .map(|secs| crate::control::cpu_budget::thread_load(secs, cfg));
        let tunable = design::tunable::report(design, rate);
        let mut plan = plan.wire(load, tunable.as_ref().map(|t| t.bounded_peak_db));
        plan.tunable = tunable;
        out.plans.push(RatePlan {
            source_rate: rate,
            ratio,
            plan,
        });
    };
    // A device preview replaces the whole ladder. Missing rates are
    // converted by PipeWire, so only a missing preview uses the ladder.
    let landings = preview(&up).unwrap_or(ladder);
    let mut played: Vec<design::explain::Case> = Vec::new();
    let mut plays: Vec<(u32, &'static str)> = Vec::new();
    for &rate in &planned {
        let landing = landings.iter().find(|x| x.0 == rate).map(|x| x.1);
        let Some(q) = landing.filter(|q| !q.is_unity()) else {
            continue;
        };
        let error = chain_a_builds_at(&c, rate, q)
            .err()
            .map(ChainAFailure::into_design_error);
        match &error {
            None => {
                if let Ok(plan) = plan_at(&d, rate, q) {
                    push_plan(&mut out, rate, q, &d, plan);
                }
                // A pinned passband end that falls back here: at the
                // landing, whose lower rate the band is of.
                if let Some(message) = design::band_pin_note(&d, rate, q) {
                    out.notes.push(RateNote {
                        source_rate: rate,
                        path: "design.cutoff.passband_end_hz".into(),
                        message,
                        plays: None,
                    });
                }
            }
            Some(_) => {
                if let Some(sub) =
                    crate::control::cpu_budget::design_substitute(Some(rates), &c, None, rate, q)
                    && let Ok(named) = design::Named::of(&sub.up)
                    && let sub_design = named.design.with_output(output)
                    && let Ok(plan) = plan_at(&sub_design, rate, q)
                {
                    push_plan(&mut out, rate, q, &sub_design, plan);
                    plays.push((rate, plays_name(sub.action)));
                }
            }
        }
        played.push(design::explain::Case {
            cx: context(rate, q),
            error,
        });
    }
    if played.iter().any(|c| c.error.is_some()) {
        let (x, advice) = explain_at(&played, true);
        for r in &x.rates {
            let name = plays
                .iter()
                .find(|p| p.0 == r.source_rate)
                .map_or(design::RECOMMENDED_PRESET, |p| p.1);
            out.notes.push(RateNote {
                source_rate: r.source_rate,
                path: r.path.clone(),
                message: r.short.clone(),
                plays: Some(name.to_string()),
            });
        }
        out.notes.sort_by_key(|n| n.source_rate);
        out.advice = Some(advice);
    }
    out
}

/// [`audivane_protocol::ipc::RateNote::plays`] for a substitute:
/// `recommended`, or `recommended_light` for a lighter form of it.
pub(super) fn plays_name(action: audivane_protocol::ipc::OverloadAction) -> &'static str {
    match action {
        audivane_protocol::ipc::OverloadAction::LightUpsampler => "recommended_light",
        _ => design::RECOMMENDED_PRESET,
    }
}

/// The build context the daemon checks a design in: `rate` at `r` with
/// `pipelines` rational pipelines (the chain's channels and output do not
/// change a feasibility verdict; an automatic budget is resolved by the
/// caller).
pub(super) fn design_context(rate: u32, r: RateRatio, pipelines: usize) -> BuildContext {
    BuildContext {
        source_rate: rate,
        ratio: r,
        channels: 2,
        max_block: 1024,
        pipelines,
        output: OutputConfig::default(),
        workspace: design::budget::design_workspace(),
    }
}

/// The library's feasibility of a design at `r` from `rate`.
pub(super) fn custom_feasibility_at(
    field: &str,
    up: &UpsamplerConfig,
    rate: u32,
    r: RateRatio,
    pipelines: usize,
    searched: bool,
) -> Result<(), String> {
    let named = design::Named::of(up).map_err(|e| format!("{field}: {e}"))?;
    nyquist_stop_at(&named.design, r).map_err(|e| format!("{field}.{e}"))?;
    let cx = design_context(rate, r, pipelines);
    if searched {
        design::searched_feasibility(&named.design, &cx)
    } else {
        design::feasibility(&named.design, &cx)
    }
    .map(|_| ())
    .map_err(|e| refused_at(field, &named.design, &format!("{rate} Hz ({r})"), &e))
}

/// A refusal of `d` at `at` (a rate and ratio), naming the field it is
/// about (`chain.upsampler.design.length: at 44100 Hz (x8), ...`).
pub(super) fn refused_at(
    field: &str,
    d: &FilterDesign,
    at: &str,
    e: &design::DesignError,
) -> String {
    let f = design::check::refusal(e, d);
    format!("{field}.{}: at {at}, {}", f.path, f.message)
}

/// The static budget with varispeed:
/// the stage's worst case (speed 2) once, on top of the rational pipelines the
/// chains can run at once at `ratio` from `graph_rate`, within
/// [`design::budget::MAX_RATIONAL_MACS_PER_SECOND`] per channel. Integer
/// upsampling (FFT) is not counted, as in the rational check.
///
/// Without a negotiated `format` each side counts its most expensive design
/// over the formats it can run with (`MatchOutput` resolves per format); with
/// one, the design that format builds. With `outgoing`, a swap's pair is the
/// outgoing chain and the new one, whichever is dearer counting twice.
pub fn check_varispeed_budget(
    cfg: &EngineConfig,
    graph_rate: u32,
    ratio: audivane_protocol::RateRatio,
) -> Result<(), String> {
    check_varispeed_budget_for(cfg, None, None, graph_rate, ratio)
}

/// [`check_varispeed_budget`] for the chains a negotiated `format` builds,
/// and a swap from `outgoing`.
pub fn check_varispeed_budget_for(
    cfg: &EngineConfig,
    outgoing: Option<&EngineConfig>,
    format: Option<SampleFormat>,
    graph_rate: u32,
    ratio: audivane_protocol::RateRatio,
) -> Result<(), String> {
    check_stage_budget_for(cfg, outgoing, format, graph_rate, ratio, false)
}

/// [`check_varispeed_budget_for`] for the stage that runs: with
/// `keep_pitch`, the key-locked stretch's cost
/// ([`audivane_dsp_core::time::tempo::macs_per_second`]) in place of
/// varispeed's.
pub fn check_stage_budget_for(
    cfg: &EngineConfig,
    outgoing: Option<&EngineConfig>,
    format: Option<SampleFormat>,
    graph_rate: u32,
    ratio: audivane_protocol::RateRatio,
    keep_pitch: bool,
) -> Result<(), String> {
    use design::budget::MAX_RATIONAL_MACS_PER_SECOND;
    let stage = if keep_pitch {
        audivane_dsp_core::time::tempo::macs_per_second(graph_rate)
            .map_err(|e| format!("tempo: {e}"))?
    } else {
        audivane_dsp_core::time::varispeed::worst_case_macs_per_second(graph_rate)
            .map_err(|e| format!("varispeed: {e}"))?
    };
    let (what, at) = if keep_pitch {
        ("varispeed with Keep pitch", "at its slowest speed")
    } else {
        ("varispeed", "at speed 2")
    };
    if keep_pitch && stage > MAX_RATIONAL_MACS_PER_SECOND {
        return Err(format!(
            "Keep pitch is not available at {graph_rate} Hz: the time stretch alone needs \
             {:.0} M multiply-adds per second per channel {at}, more than the {:.0} M budget; \
             play at a lower rate or turn Keep pitch off",
            stage / 1e6,
            MAX_RATIONAL_MACS_PER_SECOND / 1e6
        ));
    }
    let sides = |c: &EngineConfig| if c.ab.is_some() { 2.0 } else { 1.0 };
    // The chains that run here: chain A's custom design where it builds,
    // its per-rate substitute where it does not (the outgoing one too).
    let rates = crate::control::cpu_budget::measured();
    let played = |c: &EngineConfig| {
        if ratio.is_integer() {
            // No rational cost: nothing to select.
            return c.clone();
        }
        crate::control::cpu_budget::played_at(rates, c, None, graph_rate, ratio).into_owned()
    };
    let cfg = &played(cfg);
    let new = rational_side_cost(cfg, format, graph_rate, ratio) * sides(cfg);
    let old = outgoing.map_or(new, |o| {
        let o = played(o);
        rational_side_cost(&o, format, graph_rate, ratio) * sides(&o)
    });
    let chains = new + new.max(old);
    if stage + chains > MAX_RATIONAL_MACS_PER_SECOND {
        return Err(format!(
            "{what} at {graph_rate} Hz needs {:.0} M multiply-adds per second per channel {at}, \
             and the chains' {ratio} resampling {:.0} M with the pipelines that can run at once: \
             {:.0} M, more than the {:.0} M budget; use a shorter filter or a lower output rate",
            stage / 1e6,
            chains / 1e6,
            (stage + chains) / 1e6,
            MAX_RATIONAL_MACS_PER_SECOND / 1e6
        ));
    }
    Ok(())
}

/// The most expensive side's rational cost (multiply-adds per second and
/// channel) of `cfg` at `ratio` from `graph_rate`: 0 with DSP off or at an
/// integer ratio. With `format`, the design that format builds.
pub(super) fn rational_side_cost(
    cfg: &EngineConfig,
    format: Option<SampleFormat>,
    graph_rate: u32,
    ratio: audivane_protocol::RateRatio,
) -> f64 {
    if !cfg.dsp_enabled || ratio.is_integer() {
        return 0.0;
    }
    let Some(out) = ratio.output_rate(graph_rate) else {
        return 0.0;
    };
    let mut worst = 0.0_f64;
    for mut side in crate::control::ab_side::designed_chains(cfg) {
        side.upsampler.target = RateTarget::Rate(out);
        let variants = match format {
            Some(f) => {
                let output = audivane_protocol::OutputConfig {
                    bits: audivane_protocol::effective_dither_bits(side.output.bits, Some(f)),
                    ..side.output
                };
                vec![resolve_upsampler_for_output(&side.upsampler, &output)]
            }
            None => upsampler_variants(&side),
        };
        for up in variants {
            if let Some(cost) = design_cost(
                &up,
                graph_rate,
                ratio,
                audivane_protocol::chain_max_block(cfg.quantum, graph_rate),
                rational_pipelines(cfg.ab.is_some()),
            ) {
                worst = worst.max(cost);
            }
        }
    }
    worst
}

/// One rational design's cost, multiply-adds per second and channel
/// (`None`: it does not build): its [`design::budget::plan`] for one
/// pipeline, the direct polyphase sum over its grid taps (a blended
/// intermediate Custom phase at four times its design length).
pub(super) fn design_cost(
    up: &audivane_protocol::UpsamplerConfig,
    graph_rate: u32,
    ratio: audivane_protocol::RateRatio,
    max_block: usize,
    pipelines: usize,
) -> Option<f64> {
    let named = design::Named::of(up).ok()?;
    let cx = BuildContext {
        max_block,
        ..design_context(graph_rate, ratio, pipelines)
    };
    let plan = design::budget::plan(&named.design, &cx).ok()?;
    Some(plan.macs_per_second / pipelines.max(1) as f64)
}

/// The most taps per input sample (`taps_unit: "input"`) a manual design
/// may have at the non-integer `r` from `rate` within the rational length
/// and cost limits for `pipelines` pipelines (0 when not even one fits).
pub fn max_rational_taps_per_input(
    rate: u32,
    r: audivane_protocol::RateRatio,
    pipelines: usize,
    intermediate: bool,
) -> usize {
    use design::budget::MAX_RATIONAL_MACS_PER_SECOND;
    let growth = if intermediate {
        INTERMEDIATE_MAX_GROWTH
    } else {
        1.0
    };
    let by_size = design::budget::MAX_RATIONAL_GRID_TAPS as f64 / f64::from(r.up);
    let out_rate = f64::from(rate) * r.as_f64();
    let by_cost = MAX_RATIONAL_MACS_PER_SECOND / (out_rate * pipelines.max(1) as f64);
    (by_size.min(by_cost) / growth).floor().min(MAX_TAPS as f64) as usize
}

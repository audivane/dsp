//! Device capabilities, follower budgets and upsampler landing checks.

use super::validate_chain_with;
use crate::control::config::design_check::{
    check_varispeed_budget, design_context, rational_side_cost, refused_at,
};
use crate::control::config::{
    ALLOWED_RATES, check_rational_at, design_ratios, engine_buildable_rate_pairs,
    rational_pipelines,
};
use crate::control::device_identity::same_output;
use audivane_dsp_core::upsampling::design::{self, FilterDesign};
use audivane_dsp_core::upsampling::resample::ManualConfig;
use audivane_protocol::ipc::{
    EngineConfig, FOLLOWED_MAX_SPEED, FOLLOWER_MAX_TRIM_MS, FOLLOWER_PERIOD_MS_RANGE, VOLUME_MIN_DB,
};
use audivane_protocol::{RateRatio, RateTarget, UpsamplerConfig, resolve_rate_ratio};

/// A follower's device as this OS names it, checked without listing or
/// opening anything: an ALSA `hw:` device, or on Windows an exact render
/// endpoint id (a name is resolved to its id when the output is chosen,
/// [`crate::control::device_identity::endpoints::select`]).
fn follower_device_error(at: &str, device: &str) -> Option<String> {
    if cfg!(windows) {
        (!crate::control::device_identity::endpoints::is_endpoint_id(device)).then(|| {
            format!(
                "{at}.device {device:?} must be a Windows output endpoint ID such as \
                 \"{{0.0.0.00000000}}.{{<guid>}}\" (choose the output by its name to store its ID)"
            )
        })
    } else if !device.starts_with("hw:") || device.trim() != device {
        Some(format!(
            "{at}.device {device:?} must be an ALSA `hw:` device such as \"hw:CARD=USB,DEV=0\""
        ))
    } else {
        None
    }
}

/// Check every saved slot, including parked devices. Only the playing
/// prefix needs clock correction and admission on this machine.
pub fn validate_outputs(cfg: &EngineConfig) -> Result<(), String> {
    let followers = &cfg.outputs.followers;
    let mut devices: Vec<&str> = Vec::with_capacity(followers.len());
    let mut patched_view = None;
    for (i, f) in followers.iter().enumerate() {
        let at = format!("outputs.followers[{i}]");
        if let Some(e) = follower_device_error(&at, &f.device) {
            return Err(e);
        }
        if same_output(&f.device, &cfg.device) {
            return Err(format!(
                "{at}.device {} is the main output device; a follower plays another one",
                f.device
            ));
        }
        if devices.iter().any(|d| same_output(d, &f.device)) {
            return Err(format!("{at}.device {} is listed twice", f.device));
        }
        devices.push(&f.device);
        if !f.trim_ms.is_finite() || f.trim_ms.abs() > FOLLOWER_MAX_TRIM_MS {
            return Err(format!(
                "{at}.trim_ms must be between -{FOLLOWER_MAX_TRIM_MS} and {FOLLOWER_MAX_TRIM_MS} \
                 ms (got {})",
                f.trim_ms
            ));
        }
        if !f.volume_db.is_finite() || !(VOLUME_MIN_DB..=0.0).contains(&f.volume_db) {
            return Err(format!(
                "{at}.volume_db must be between {VOLUME_MIN_DB} and 0 dB (got {})",
                f.volume_db
            ));
        }
        if let Some(e) = f.output_channels.and_then(|p| p.error()) {
            return Err(format!("{at}.{e}"));
        }
        if let Some(p) = f.period_ms
            && (!p.is_finite() || !FOLLOWER_PERIOD_MS_RANGE.contains(&p))
        {
            return Err(format!(
                "{at}.period_ms must be between {} and {} ms (got {p})",
                FOLLOWER_PERIOD_MS_RANGE.start(),
                FOLLOWER_PERIOD_MS_RANGE.end()
            ));
        }
        if f.chain_patch.is_some() {
            // Its own chain, checked as chain A is (its filter at every
            // allowed rate, with the fallbacks of a custom design).
            let own = crate::control::follower_chain::chain(cfg, f, i)?;
            crate::control::config::expert::follower(&own).map_err(|e| format!("{at}: {e}"))?;
            let view = patched_view.get_or_insert_with(|| {
                let mut view = cfg.clone();
                view.ab = None;
                view
            });
            view.chain = own;
            validate_chain_with(
                &format!("{at}.chain"),
                &view.chain,
                &cfg.rate.allowed_rates,
                rational_pipelines(false),
                Some(view),
            )?;
        }
    }
    crate::control::calibration::validate_follower_limit(cfg)?;
    if cfg.outputs.playing().is_empty() {
        return Ok(());
    }
    if cfg.varispeed.enabled && cfg.varispeed.speed > FOLLOWED_MAX_SPEED {
        return Err(format!(
            "varispeed.speed is at most {FOLLOWED_MAX_SPEED} while followers play (got {}): \
             each follower corrects its clock on top of it",
            cfg.varispeed.speed
        ));
    }
    validate_followers_budget(cfg, available_cores()).map(|_| ())
}

fn available_cores() -> usize {
    crate::platform::cpus()
}

/// Approximate maximum playing prefix for this daemon. Only offer a
/// reduction if the configured devices already exceed the estimate.
pub fn suggested_max_followers(cfg: &EngineConfig) -> Option<u32> {
    validate_followers_budget(cfg, available_cores())
        .ok()
        .flatten()
}

/// Each playing follower must fit its own thread, including clock
/// correction and both resampling pipelines during a swap. The total is
/// advisory. Keep checking individual paths even after the first excess.
pub fn validate_followers_budget(cfg: &EngineConfig, cores: usize) -> Result<Option<u32>, String> {
    use design::budget::MAX_RATIONAL_MACS_PER_SECOND;
    let playing = cfg.outputs.playing();
    if playing.is_empty() {
        return Ok(None);
    }
    let mut rates = Vec::new();
    let sides = if cfg.ab.is_some() { 2.0 } else { 1.0 };
    for &rate in &cfg.rate.allowed_rates {
        let ratio = resolve_rate_ratio(cfg.chain.upsampler.target, rate);
        let stage = audivane_dsp_core::time::varispeed::worst_case_macs_per_second(rate)
            .map_err(|e| format!("varispeed: {e}"))?;
        let master = rational_side_cost(cfg, None, rate, ratio) * sides
            + if cfg.varispeed.enabled { stage } else { 0.0 };
        rates.push((rate, stage, master));
    }

    // Reuse one view instead of retaining a copy of the full output list
    // for each follower. Muted devices still run their clocks.
    let mut view = cfg.clone();
    view.ab = None;
    let mut suggested = None;
    for (i, f) in playing.iter().enumerate() {
        view.chain = crate::control::follower_chain::chain(cfg, f, i)?;
        let threads = (i + 2).min(cores.max(1)) as f64;
        for &mut (rate, stage, ref mut total) in &mut rates {
            let ratio = resolve_rate_ratio(view.chain.upsampler.target, rate);
            let follower = stage + 2.0 * rational_side_cost(&view, None, rate, ratio);
            if follower > MAX_RATIONAL_MACS_PER_SECOND {
                return Err(format!(
                    "a follower at {rate} Hz needs {:.0} M multiply-adds per second per channel \
                     (its clock correction and the chain's {ratio} resampling), more than the \
                     {:.0} M budget; use a shorter filter or a lower output rate",
                    follower / 1e6,
                    MAX_RATIONAL_MACS_PER_SECOND / 1e6
                ));
            }
            *total += follower;
            if *total > MAX_RATIONAL_MACS_PER_SECOND * threads {
                suggested.get_or_insert(i as u32);
            }
        }
    }
    Ok(suggested)
}

/// Check the static varispeed budget ([`check_varispeed_budget`]) across
/// `rate.allowed_rates` while varispeed is enabled, including every fractional
/// and decimating landing candidate the driver can pick for
/// [`RateTarget::MaxRateAny`].
pub fn validate_varispeed_budget(cfg: &EngineConfig) -> Result<(), String> {
    if !cfg.varispeed.enabled {
        return Ok(());
    }
    let max_any = match cfg.chain.upsampler.target {
        RateTarget::MaxRateAny(cap) if cfg.dsp_enabled => {
            Some((cap, engine_buildable_rate_pairs(cfg)))
        }
        _ => None,
    };
    for &rate in &cfg.rate.allowed_rates {
        let ratio = resolve_rate_ratio(cfg.chain.upsampler.target, rate);
        check_varispeed_budget(cfg, rate, ratio)?;
        if let Some((cap, buildable)) = max_any {
            for candidate in audivane_io_core::lifecycle::max_rate_any_ladder(
                rate,
                cap,
                &audivane_io_core::lifecycle::MASK_OUTPUT_RATES,
                audivane_protocol::MAX_INTEGER_RATIO,
                buildable,
            ) {
                if !candidate.is_integer() {
                    check_varispeed_budget(cfg, rate, candidate)?;
                }
            }
        }
    }
    Ok(())
}

/// The probe's view for `cfg`'s output pair and formats
/// ([`audivane_protocol::ipc::DeviceCapabilities::for_output`]): the
/// channel count the engine would open the device at for that pair.
pub fn caps_view(
    cfg: &EngineConfig,
    caps: &audivane_protocol::ipc::DeviceCapabilities,
) -> audivane_protocol::ipc::DeviceCapabilities {
    let min = cfg
        .output_channels
        .map_or(2, |p| p.min_device_channels().max(2));
    caps.for_output(min, &cfg.formats)
}

/// Check an explicit output rate against what the open device reports: it must
/// play that rate in one of the configured formats (the check ALSA's open plan
/// makes, [`audivane_io_core::output_plan::plan_open`]; empty formats mean the driver's
/// preference). `caps` is the probe of the device the engine has open (`None`:
/// anything [`super::validate`] accepts passes).
pub fn validate_against_device(
    cfg: &EngineConfig,
    caps: Option<&audivane_protocol::ipc::DeviceCapabilities>,
) -> Result<(), String> {
    let Some(caps) = caps.filter(|c| c.device == cfg.device) else {
        return Ok(());
    };
    // What `cfg`'s own output pair plays, not the pair the probe was
    // viewed for: a return to a pair with more rates is never refused.
    let caps = &caps_view(cfg, caps);
    if cfg.dsp_enabled
        && (crate::engine::speaker::any_active(cfg) || crate::engine::codec::any_active(cfg))
        && crate::engine::predicted_landings(cfg, Some(caps))?.is_empty()
    {
        let stage = if crate::engine::codec::any_active(cfg) {
            "live codec"
        } else {
            "Speaker Lab"
        };
        return Err(format!(
            "This device cannot play the 48 kHz graph required by {stage} with the current output settings."
        ));
    }
    let formats: &[audivane_protocol::SampleFormat] = if cfg.formats.is_empty() {
        &audivane_io_core::output_plan::FORMAT_PREFERENCE
    } else {
        &cfg.formats
    };
    let plays = |rate: u32| formats.iter().any(|&f| caps.supports(rate, f));
    for (field, chain) in std::iter::once(("chain", &cfg.chain))
        .chain(cfg.ab.as_ref().map(|ab| ("ab.chain_b", &ab.chain_b)))
    {
        let RateTarget::Rate(rate) = chain.upsampler.target else {
            continue;
        };
        if plays(rate) {
            continue;
        }
        let names = |fs: &[audivane_protocol::SampleFormat]| {
            fs.iter()
                .map(|f| format!("{f:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        if let Some(at) = caps
            .rates
            .iter()
            .find(|c| c.rate == rate && !c.formats.is_empty())
        {
            let there: Vec<_> = at.formats.iter().map(|f| f.format).collect();
            return Err(format!(
                "{field}.upsampler.target: {} plays {rate} Hz only in {}, not in the \
                 configured formats ({}): add one of those to formats, or pick another rate",
                caps.device,
                names(&there),
                names(formats)
            ));
        }
        let list: Vec<String> = caps.rates.iter().map(|c| c.rate.to_string()).collect();
        return Err(format!(
            "{field}.upsampler.target: {} does not play {rate} Hz (it supports {} Hz)",
            caps.device,
            list.join(", ")
        ));
    }
    Ok(())
}

/// Automatic designs run at most this many at a time during validation.
const AUTO_VALIDATION_THREADS: usize = 4;

/// Reject an automatic-taps config here rather than with a chain error after
/// a later rate or format change: for every budget it can resolve to and every
/// ratio it can run at ([`design_ratios`]), first the cheap length estimate,
/// then the design itself (in parallel). Designs are cached per process, so
/// the chain builds that follow and the rate-pair mask
/// ([`buildable_rate_pairs`](crate::control::config::buildable_rate_pairs)) reuse them.
///
/// Integer ratios must design. Rational ones are designed here to warm the
/// cache; the ones the target resolves to at the allowed rates are cost-checked
/// by the caller ([`check_rational_at`]), and pairs only a `max_rate_any`
/// ladder can pick stay off it when they do not design (the mask runs the same
/// check).
pub(in crate::control::config) fn validate_automatic(
    field: &str,
    variants: &[UpsamplerConfig],
    pipelines: usize,
) -> Result<(), String> {
    use audivane_dsp_core::upsampling::design::auto::{
        automatic_design_for, automatic_estimate_for, automatic_target,
    };
    let mut standard_variants: Vec<(UpsamplerConfig, ManualConfig)> = Vec::new();
    let mut novel_variants: Vec<(&UpsamplerConfig, FilterDesign)> = Vec::new();
    for up in variants {
        let named = design::Named::of(up).map_err(|e| format!("{field}: {e}"))?;
        if let FilterDesign::Kernel(k) = &named.design
            && k.numerics.path == design::ArithmeticPath::Standard
            && let Ok(manual) = design::paths::standard::legacy_config(k, ALLOWED_RATES[0])
        {
            standard_variants.push((up.clone(), manual));
        } else {
            novel_variants.push((up, named.design));
        }
    }
    // Novel automatic designs: check via searched_feasibility, the
    // ratios in parallel (longest first), the smallest refused reported.
    let mut novel_jobs: Vec<(&FilterDesign, audivane_protocol::RateRatio)> = novel_variants
        .iter()
        .flat_map(|(up, d)| {
            design_ratios(up.target)
                .into_iter()
                .filter(|r| r.is_integer())
                .map(move |r| (d, r))
        })
        .collect();
    novel_jobs.sort_by_key(|&(_, r)| std::cmp::Reverse(r.up));
    let results = run_parallel(&novel_jobs, |&(d, r)| {
        design::searched_feasibility(d, &design_context(ALLOWED_RATES[0], r, pipelines)).map(|_| ())
    });
    for (&(d, r), result) in novel_jobs.iter().zip(results).rev() {
        match result {
            Some(Ok(())) => {}
            Some(Err(e)) => return Err(refused_at(field, d, &r.to_string(), &e)),
            None => return Err(format!("{field}: the design check did not complete")),
        }
    }
    if standard_variants.is_empty() {
        return Ok(());
    }
    let mut jobs = Vec::new();
    for (idx, (up, manual)) in standard_variants.iter().enumerate() {
        let a = automatic_target(manual).map_err(|e| format!("{field}.design.length: {e}"))?;
        for r in design_ratios(up.target) {
            if r.is_integer() {
                automatic_estimate_for(manual, r)
                    .map_err(|e| format!("{field}.design.length: {e}"))?;
            } else if automatic_estimate_for(manual, r).is_err() {
                continue;
            }
            jobs.push((idx, r, a));
        }
    }
    // Integer ratios first, longest designs first, so the total is close
    // to the slowest single design. They must all design; the smallest
    // failing ratio is reported before anything rational runs.
    let (mut integer, rational): (Vec<_>, Vec<_>) =
        jobs.into_iter().partition(|&(_, r, _)| r.is_integer());
    integer.sort_by_key(|&(_, r, _)| std::cmp::Reverse(r.up));
    let results = run_parallel(&integer, |&(idx, r, _)| {
        automatic_design_for(&standard_variants[idx].1, r).map(|_| ())
    });
    for (&(_, r, a), result) in integer.iter().zip(results).rev() {
        result
            .unwrap_or_else(|| Err("design did not complete".into()))
            .map_err(|e| format!("{field}.design.length: at {r} ({a:.2} dB): {e}"))?;
    }

    // A rational ratio is designed through check_rational_at from the
    // lowest engine rate it occurs at (its cheapest pair), which refuses a
    // design over the size or cost limits from its lower bound before the
    // real-grid check of a minimum or intermediate phase design runs.
    // Failures are not errors here (see above).
    let cheapest_input = |r: RateRatio| {
        ALLOWED_RATES.iter().copied().find(|&input| {
            r.output_rate(input)
                .is_some_and(|out| audivane_io_core::lifecycle::MASK_OUTPUT_RATES.contains(&out))
        })
    };
    let mut rational: Vec<_> = rational
        .into_iter()
        .filter_map(|(idx, r, _)| cheapest_input(r).map(|input| (idx, r, input)))
        .collect();
    // One ratio per grid scale goes first (ratios of one scale share the
    // real-grid check, which would otherwise run several times at once),
    // the cheapest per output frame first; the rest follow, mostly cache
    // hits.
    let cost =
        |&(_, r, input): &(usize, RateRatio, u32)| u64::from(input) * 4096 / u64::from(r.down);
    rational.sort_by_key(|job| (design::paths::standard::design_ratio(job.1), cost(job)));
    let mut firsts = Vec::new();
    let mut rest = Vec::new();
    for job in rational {
        let scale = design::paths::standard::design_ratio(job.1);
        let seen = firsts.iter().any(|f: &(usize, RateRatio, u32)| {
            f.0 == job.0 && design::paths::standard::design_ratio(f.1) == scale
        });
        if seen {
            rest.push(job)
        } else {
            firsts.push(job)
        }
    }
    // Largest scales (the longest real-grid checks) first.
    firsts.reverse();
    for wave in [firsts, rest] {
        run_parallel(&wave, |&(idx, r, input)| {
            check_rational_at(field, &standard_variants[idx].0, input, r, pipelines)
        });
    }
    Ok(())
}

/// Run `f` on every job on up to [`AUTO_VALIDATION_THREADS`] workers (the
/// calling thread is one of them; if the OS refuses more threads it does
/// more of the work), returning the results in job order (`None` for a
/// job that did not complete).
pub(in crate::control::config) fn run_parallel<T: Sync, R: Send>(
    jobs: &[T],
    f: impl Fn(&T) -> R + Sync,
) -> Vec<Option<R>> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: Vec<std::sync::Mutex<Option<R>>> =
        jobs.iter().map(|_| std::sync::Mutex::new(None)).collect();
    let work = || {
        loop {
            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let Some(job) = jobs.get(i) else {
                break;
            };
            let result = f(job);
            if let Ok(mut slot) = results[i].lock() {
                *slot = Some(result);
            }
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..AUTO_VALIDATION_THREADS.min(jobs.len()) {
            if std::thread::Builder::new()
                .name("auto-taps-validate".into())
                .spawn_scoped(scope, work)
                .is_err()
            {
                break;
            }
        }
        work();
    });
    results
        .into_iter()
        .map(|slot| slot.into_inner().ok().flatten())
        .collect()
}

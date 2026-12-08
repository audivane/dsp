//! Validation of a whole config and of each of its parts.

use super::design_check::*;
use super::upsampler::*;
use super::*;
use audivane_protocol::ipc::{MAX_STAGE_OVERLAP_FRAMES, MIN_STAGE_OVERLAP_FRAMES};

/// Validate a complete engine config. Errors are user-facing strings that name
/// the offending field; the IPC layer turns them into `INVALID_PARAMS`.
pub fn validate(cfg: &EngineConfig) -> Result<(), String> {
    // Without an output driver on this OS nothing opens the device, so any
    // name (or none) is kept as it is. On Windows the device is an endpoint
    // id or name, and an empty one waits for an endpoint to appear.
    if crate::engine::HAS_OUTPUT_DRIVER && cfg!(target_os = "linux") {
        if cfg.device.trim().is_empty() {
            return Err("device must not be empty (e.g. \"hw:0,0\")".into());
        }
        if !cfg.device.starts_with("hw:") {
            return Err(format!(
                "device {:?} must be an ALSA `hw:` device such as \"hw:0,0\"",
                cfg.device
            ));
        }
    }
    if cfg.formats.is_empty() {
        return Err("formats must list at least one sample format".into());
    }
    if let Some(e) = cfg.output_channels.and_then(|p| p.error()) {
        return Err(e);
    }
    if !(MIN_QUANTUM..=MAX_QUANTUM).contains(&cfg.quantum) || !cfg.quantum.is_power_of_two() {
        return Err(format!(
            "quantum must be a power of two between {MIN_QUANTUM} and {MAX_QUANTUM} (got {})",
            cfg.quantum
        ));
    }
    let overlap = cfg.stage_overlap_frames;
    if overlap != 0 && !(MIN_STAGE_OVERLAP_FRAMES..=MAX_STAGE_OVERLAP_FRAMES).contains(&overlap) {
        return Err(format!(
            "stage_overlap_frames must be 0 or between {MIN_STAGE_OVERLAP_FRAMES} and {MAX_STAGE_OVERLAP_FRAMES} (got {overlap})"
        ));
    }
    validate_rate_policy(&cfg.rate)?;
    cfg.convolution_safety.validate()?;
    if let Some(name) = &cfg.active_preset {
        crate::control::presets::normalize_name(name)
            .map_err(|message| format!("active_preset: {message}"))?;
    }
    for (part, name) in &cfg.active_part_presets {
        crate::control::presets::normalize_name(name)
            .map_err(|message| format!("active_part_presets.{}: {message}", part.name()))?;
    }
    validate_chain_with(
        "chain",
        &cfg.chain,
        &cfg.rate.allowed_rates,
        rational_pipelines(cfg.ab.is_some()),
        Some(cfg),
    )?;
    if let Some(ab) = &cfg.ab {
        validate_ab(ab, &cfg.chain, &cfg.rate)?;
    }
    match &cfg.routing {
        RoutingMode::System => {}
        RoutingMode::Apps { rules } => {
            for (i, rule) in rules.iter().enumerate() {
                if rule.app.trim().is_empty() {
                    return Err(format!("routing.rules[{i}].app must not be empty"));
                }
            }
        }
    }
    if !cfg.volume.volume_db.is_finite()
        || !(VOLUME_MIN_DB..=VOLUME_MAX_DB).contains(&cfg.volume.volume_db)
    {
        return Err(format!(
            "volume.volume_db must be between {VOLUME_MIN_DB} and {VOLUME_MAX_DB} dB (got {})",
            cfg.volume.volume_db
        ));
    }
    if !cfg.volume.balance_db.is_finite()
        || !(-BALANCE_MAX_DB..=BALANCE_MAX_DB).contains(&cfg.volume.balance_db)
    {
        return Err(format!(
            "volume.balance_db must be between -{BALANCE_MAX_DB} and {BALANCE_MAX_DB} dB (got {})",
            cfg.volume.balance_db
        ));
    }
    validate_volume_extras(&cfg.volume)?;
    validate_varispeed(&cfg.varispeed)?;
    validate_varispeed_budget(cfg)?;
    validate_outputs(cfg)
}

/// Validate the followers (`outputs.followers`, multi-device): at most
/// [`MAX_FOLLOWERS`], each on its own `hw:` device and not the master's,
/// the trim within ±[`FOLLOWER_MAX_TRIM_MS`], the volume within
/// `VOLUME_MIN_DB..=0`; while there are any, an enabled varispeed's speed
/// at most [`FOLLOWED_MAX_SPEED`], and the devices within the CPU budget
/// together ([`validate_followers_budget`]).
pub fn validate_outputs(cfg: &EngineConfig) -> Result<(), String> {
    let followers = &cfg.outputs.followers;
    if followers.len() > MAX_FOLLOWERS {
        return Err(format!(
            "outputs.followers: at most {MAX_FOLLOWERS} followers (got {})",
            followers.len()
        ));
    }
    for (i, f) in followers.iter().enumerate() {
        let at = format!("outputs.followers[{i}]");
        if !f.device.starts_with("hw:") || f.device.trim() != f.device {
            return Err(format!(
                "{at}.device {:?} must be an ALSA `hw:` device such as \"hw:CARD=USB,DEV=0\"",
                f.device
            ));
        }
        if f.device == cfg.device {
            return Err(format!(
                "{at}.device {} is the main output device; a follower plays another one",
                f.device
            ));
        }
        if followers[..i].iter().any(|g| g.device == f.device) {
            return Err(format!("{at}.device {} is listed twice", f.device));
        }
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
            let mut view = cfg.clone();
            view.ab = None;
            view.chain = own;
            validate_chain_with(
                &format!("{at}.chain"),
                &view.chain,
                &cfg.rate.allowed_rates,
                rational_pipelines(false),
                Some(&view),
            )?;
        }
    }
    if followers.is_empty() {
        return Ok(());
    }
    if cfg.varispeed.enabled && cfg.varispeed.speed > FOLLOWED_MAX_SPEED {
        return Err(format!(
            "varispeed.speed is at most {FOLLOWED_MAX_SPEED} while followers play (got {}): \
             each follower corrects its clock on top of it",
            cfg.varispeed.speed
        ));
    }
    validate_followers_budget(cfg, available_cores())
}

pub(super) fn available_cores() -> usize {
    std::thread::available_parallelism().map_or(1, usize::from)
}

/// The static budget across devices, at every allowed
/// rate: each follower runs its own thread with a varispeed stage (at speed 2
/// in the worst case) and chain A's resampling at the master's ratio (twice
/// during a swap), which must fit one thread's budget
/// ([`check_varispeed_budget`]'s); master and followers together must fit
/// `cores` times it.
pub fn validate_followers_budget(cfg: &EngineConfig, cores: usize) -> Result<(), String> {
    use design::budget::MAX_RATIONAL_MACS_PER_SECOND;
    let n = cfg.outputs.followers.len();
    if n == 0 {
        return Ok(());
    }
    // Each follower's own chain (chain A without a patch).
    let views: Vec<EngineConfig> = cfg
        .outputs
        .followers
        .iter()
        .map(|f| crate::control::follower_chain::config(cfg, f))
        .collect();
    let threads = (n + 1).min(cores.max(1)) as f64;
    for &rate in &cfg.rate.allowed_rates {
        let ratio = resolve_rate_ratio(cfg.chain.upsampler.target, rate);
        let stage = audivane_dsp_core::varispeed::worst_case_macs_per_second(rate)
            .map_err(|e| format!("varispeed: {e}"))?;
        let mut followers = 0.0;
        for view in &views {
            let ratio = resolve_rate_ratio(view.chain.upsampler.target, rate);
            let follower = stage + 2.0 * rational_side_cost(view, None, rate, ratio);
            if follower > MAX_RATIONAL_MACS_PER_SECOND {
                return Err(format!(
                    "a follower at {rate} Hz needs {:.0} M multiply-adds per second per channel \
                     (its clock correction and the chain's {ratio} resampling), more than the \
                     {:.0} M budget; use a shorter filter or a lower output rate",
                    follower / 1e6,
                    MAX_RATIONAL_MACS_PER_SECOND / 1e6
                ));
            }
            followers += follower;
        }
        let sides = if cfg.ab.is_some() { 2.0 } else { 1.0 };
        let master = rational_side_cost(cfg, None, rate, ratio) * sides
            + if cfg.varispeed.enabled { stage } else { 0.0 };
        let total = master + followers;
        if total > MAX_RATIONAL_MACS_PER_SECOND * threads {
            return Err(format!(
                "the main output and {n} follower(s) at {rate} Hz need {:.0} M multiply-adds per \
                 second per channel together, more than the {:.0} M of the {threads} core(s) they \
                 can run on; remove a follower, or use a shorter filter or a lower output rate",
                total / 1e6,
                MAX_RATIONAL_MACS_PER_SECOND * threads / 1e6
            ));
        }
    }
    Ok(())
}

/// Validate varispeed parameters (`speed` and `ramp_ms`). Small quanta stay
/// allowed: the scheduler caps the speed range to what the negotiated period and
/// quantum sustain.
pub fn validate_varispeed(v: &audivane_protocol::ipc::VarispeedConfig) -> Result<(), String> {
    use audivane_dsp_core::varispeed::{MAX_RAMP_MS, MAX_SPEED, MIN_SPEED};
    if !v.speed.is_finite() || !(MIN_SPEED..=MAX_SPEED).contains(&v.speed) {
        return Err(format!(
            "varispeed.speed must be between {MIN_SPEED} and {MAX_SPEED} (got {})",
            v.speed
        ));
    }
    if !v.ramp_ms.is_finite() || !(0.0..=MAX_RAMP_MS).contains(&v.ramp_ms) {
        return Err(format!(
            "varispeed.ramp_ms must be between 0 and {MAX_RAMP_MS} ms (got {})",
            v.ramp_ms
        ));
    }
    Ok(())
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

/// Fastest guard rise accepted, dB per second.
pub const GUARD_RISE_MAX_DB_PER_S: f64 = 1000.0;

pub(super) fn validate_volume_extras(
    v: &audivane_protocol::ipc::VolumeConfig,
) -> Result<(), String> {
    let in_range = |name: &str, value: Option<f64>, lo: f64, hi: f64| match value {
        Some(x) if !x.is_finite() || !(lo..=hi).contains(&x) => {
            Err(format!("{name} must be between {lo} and {hi} dB (got {x})"))
        }
        _ => Ok(()),
    };
    in_range(
        "volume.max_volume_db",
        v.max_volume_db,
        VOLUME_MIN_DB,
        VOLUME_MAX_DB,
    )?;
    in_range(
        "volume.guard.stream_max_db",
        v.guard.stream_max_db,
        VOLUME_MIN_DB,
        VOLUME_MAX_DB,
    )?;
    let rise = v.guard.max_rise_db_per_s;
    if !rise.is_finite() || !(0.0..=GUARD_RISE_MAX_DB_PER_S).contains(&rise) {
        return Err(format!(
            "volume.guard.max_rise_db_per_s must be between 0 and {GUARD_RISE_MAX_DB_PER_S} (got {rise})"
        ));
    }
    Ok(())
}

pub(super) fn validate_rate_policy(rate: &RatePolicy) -> Result<(), String> {
    if rate.allowed_rates.is_empty() {
        return Err("rate.allowed_rates must not be empty".into());
    }
    for &r in &rate.allowed_rates {
        if !ALLOWED_RATES.contains(&r) {
            return Err(format!(
                "rate.allowed_rates: {r} Hz is not supported (allowed: {})",
                allowed_rates_text()
            ));
        }
    }
    if !rate.allowed_rates.contains(&rate.default_rate) {
        return Err(format!(
            "rate.default_rate {} must be one of rate.allowed_rates",
            rate.default_rate
        ));
    }
    Ok(())
}

/// Human-readable list of supported rates, for error messages.
pub fn allowed_rates_text() -> String {
    ALLOWED_RATES
        .iter()
        .map(|r| r.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

pub(super) fn validate_eq_channel(
    prefix: &str,
    preamp_db: f64,
    bands: &[audivane_protocol::Band],
) -> Result<(), String> {
    if !preamp_db.is_finite() {
        return Err(format!("{prefix}.preamp_db must be finite"));
    }
    if !(-120.0..=60.0).contains(&preamp_db) {
        return Err(format!(
            "{prefix}.preamp_db must be between -120 and 60 dB (got {preamp_db})"
        ));
    }
    if bands.len() > MAX_BANDS {
        return Err(format!(
            "{prefix}.bands: {} bands is more than the {MAX_BANDS} supported",
            bands.len()
        ));
    }
    for (i, band) in bands.iter().enumerate() {
        if !band.freq_hz.is_finite() || band.freq_hz <= 0.0 || band.freq_hz >= 1_536_000.0 {
            return Err(format!(
                "{prefix}.bands[{i}].freq_hz must be between 0 and 1536000 Hz (got {})",
                band.freq_hz
            ));
        }
        if !band.q.is_finite() || band.q <= 0.0 {
            return Err(format!(
                "{prefix}.bands[{i}].q must be greater than 0 (got {})",
                band.q
            ));
        }
        if !band.gain_db.is_finite() || !(-120.0..=120.0).contains(&band.gain_db) {
            return Err(format!(
                "{prefix}.bands[{i}].gain_db must be between -120 and 120 dB (got {})",
                band.gain_db
            ));
        }
    }
    Ok(())
}

pub(super) fn validate_eq_tilt(prefix: &str, tilt: &TiltConfig) -> Result<(), String> {
    if !(TILT_MIN_HZ..=TILT_MAX_HZ).contains(&tilt.start_hz) {
        return Err(format!(
            "{prefix}.start_hz must be between {TILT_MIN_HZ} and {TILT_MAX_HZ} Hz (got {})",
            tilt.start_hz
        ));
    }
    if !tilt.end_hz.is_finite() || tilt.end_hz <= tilt.start_hz || tilt.end_hz > TILT_MAX_HZ {
        return Err(format!(
            "{prefix}.end_hz must be between {} and {TILT_MAX_HZ} Hz (got {})",
            tilt.start_hz, tilt.end_hz
        ));
    }
    if (tilt.end_hz / tilt.start_hz).log2() < 1.0 / 6.0 {
        return Err(format!("{prefix}: band must span at least 1/6 octave"));
    }
    // These are rate-independent limits. The engine and chain builder also
    // validate the effective band against the actual graph rate.
    match (tilt.slope_db_per_oct, tilt.total_db) {
        (Some(s), None) if s.is_finite() => {
            if s.abs() > 6.0 {
                return Err(format!(
                    "{prefix}.slope_db_per_oct must be between -6 and 6 dB/oct (got {s})"
                ));
            }
        }
        (None, Some(t)) if t.is_finite() => {
            if t.abs() > 24.0 {
                return Err(format!(
                    "{prefix}.total_db must be between -24 and 24 dB (got {t})"
                ));
            }
        }
        (Some(_), Some(_)) | (None, None) => {
            return Err(format!(
                "{prefix}: specify exactly one of slope_db_per_oct or total_db"
            ));
        }
        _ => {
            return Err(format!(
                "{prefix}: slope_db_per_oct / total_db must be finite"
            ));
        }
    }
    if let Some(slope) = tilt.effective_slope_db_per_oct()
        && slope.abs() > 6.0 + 1e-9
    {
        return Err(format!(
            "{prefix}: effective slope {slope:.3} dB/oct exceeds +/-6 dB/oct"
        ));
    }
    if let Some(total) = tilt.effective_total_db()
        && total.abs() > 24.0 + 1e-9
    {
        return Err(format!(
            "{prefix}: effective total {total:.3} dB exceeds +/-24 dB"
        ));
    }
    if let TiltPivot::Hz(hz) = tilt.pivot
        && (!hz.is_finite() || hz < tilt.start_hz || hz > tilt.end_hz)
    {
        return Err(format!(
            "{prefix}.pivot_hz must be between {} and {} Hz (got {hz})",
            tilt.start_hz, tilt.end_hz
        ));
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
/// anything [`validate`] accepts passes).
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
pub(super) const AUTO_VALIDATION_THREADS: usize = 4;

/// Reject an automatic-taps config here rather than with a chain error after
/// a later rate or format change: for every budget it can resolve to and every
/// ratio it can run at ([`design_ratios`]), first the cheap length estimate,
/// then the design itself (in parallel). Designs are cached per process, so
/// the chain builds that follow and the rate-pair mask
/// ([`buildable_rate_pairs`]) reuse them.
///
/// Integer ratios must design. Rational ones are designed here to warm the
/// cache; the ones the target resolves to at the allowed rates are cost-checked
/// by the caller ([`check_rational_at`]), and pairs only a `max_rate_any`
/// ladder can pick stay off it when they do not design (the mask runs the same
/// check).
pub(super) fn validate_automatic(
    field: &str,
    variants: &[UpsamplerConfig],
    pipelines: usize,
) -> Result<(), String> {
    use audivane_dsp_core::filter_design::{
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
    // Novel (step 4) automatic designs: check via searched_feasibility, the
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
pub(super) fn run_parallel<T: Sync, R: Send>(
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

/// A convolution item's filter matrix: its shape
/// ([`audivane_dsp_core::matrix::check_item_shape`], the rule `avdsp
/// process` applies too) and, when enabled, every file present.
pub(super) fn validate_conv_matrix(
    field: &str,
    conv: &audivane_protocol::ConvolutionConfig,
    matrix: &[audivane_protocol::MatrixEntry],
) -> Result<(), String> {
    audivane_dsp_core::matrix::check_item_shape(conv, crate::engine::DEFAULT_CHANNELS)
        .map_err(|e| format!("{field}{e}"))?;
    if conv.enabled {
        for (k, e) in matrix.iter().enumerate() {
            let at = format!("{field}.matrix[{k}]");
            if e.ir_path.as_os_str().is_empty() {
                return Err(format!("{at}.ir_path must not be empty"));
            }
            if !e.ir_path.is_file() {
                return Err(format!(
                    "{at}.ir_path does not exist or is not a file: {}",
                    e.ir_path.display()
                ));
            }
        }
    }
    Ok(())
}

/// Validate a pitch-shift configuration.
pub fn validate_pitch(field: &str, pitch: &PitchConfig) -> Result<(), String> {
    if !pitch.cents.is_finite() || !(-1200.0..=1200.0).contains(&pitch.cents) {
        return Err(format!(
            "{field}.cents must be finite and in -1200..=1200 (got {})",
            pitch.cents
        ));
    }
    if let Some(st) = pitch.semitones
        && (!st.is_finite() || !(-12.0..=12.0).contains(&st))
    {
        return Err(format!(
            "{field}.semitones must be finite and in -12..=12 (got {st})"
        ));
    }
    match (pitch.reference_hz, pitch.target_hz) {
        (Some(r), Some(t)) => {
            if !r.is_finite() || r <= 0.0 {
                return Err(format!("{field}.reference_hz must be finite and > 0"));
            }
            if !t.is_finite() || t <= 0.0 {
                return Err(format!("{field}.target_hz must be finite and > 0"));
            }
            let derived = 1200.0 * (t / r).log2();
            if !(-1200.0..=1200.0).contains(&derived) {
                return Err(format!(
                    "{field} derived shift ({derived:.2} cents) must be in -1200..=1200"
                ));
            }
        }
        (None, None) => {}
        _ => {
            return Err(format!(
                "{field}.reference_hz and {field}.target_hz must both be set"
            ));
        }
    }
    let count = usize::from(pitch.cents != 0.0)
        + usize::from(pitch.semitones.is_some())
        + usize::from(pitch.reference_hz.is_some());
    if count > 1 {
        return Err(format!(
            "{field}: specify at most one of cents, semitones, or reference_hz/target_hz"
        ));
    }
    Ok(())
}

/// Validate DC-blocking high-pass filter parameters.
pub fn validate_dc_block(field: &str, dc: &DcBlockConfig) -> Result<(), String> {
    if !dc.cutoff_hz.is_finite()
        || !(DC_BLOCK_CUTOFF_MIN_HZ..=DC_BLOCK_CUTOFF_MAX_HZ).contains(&dc.cutoff_hz)
    {
        return Err(format!(
            "{field}.cutoff_hz must be between {DC_BLOCK_CUTOFF_MIN_HZ} and {DC_BLOCK_CUTOFF_MAX_HZ} Hz (got {})",
            dc.cutoff_hz
        ));
    }
    Ok(())
}

/// Validate crossfeed parameters.
pub fn validate_crossfeed(field: &str, cf: &CrossfeedConfig) -> Result<(), String> {
    if !cf.cutoff_hz.is_finite()
        || !(CROSSFEED_CUTOFF_MIN_HZ..=CROSSFEED_CUTOFF_MAX_HZ).contains(&cf.cutoff_hz)
    {
        return Err(format!(
            "{field}.cutoff_hz must be between {CROSSFEED_CUTOFF_MIN_HZ} and {CROSSFEED_CUTOFF_MAX_HZ} Hz (got {})",
            cf.cutoff_hz
        ));
    }
    if !cf.feed_db.is_finite()
        || !(CROSSFEED_FEED_MIN_DB..=CROSSFEED_FEED_MAX_DB).contains(&cf.feed_db)
    {
        return Err(format!(
            "{field}.feed_db must be between {CROSSFEED_FEED_MIN_DB} and {CROSSFEED_FEED_MAX_DB} dB (got {})",
            cf.feed_db
        ));
    }
    if !cf.width.is_finite() || !(STEREO_WIDTH_MIN..=STEREO_WIDTH_MAX).contains(&cf.width) {
        return Err(format!(
            "{field}.width must be between {STEREO_WIDTH_MIN} and {STEREO_WIDTH_MAX} (got {})",
            cf.width
        ));
    }
    if !cf.width_corner_hz.is_finite()
        || !(STEREO_WIDTH_CORNER_MIN_HZ..=STEREO_WIDTH_CORNER_MAX_HZ).contains(&cf.width_corner_hz)
    {
        return Err(format!(
            "{field}.width_corner_hz must be between {STEREO_WIDTH_CORNER_MIN_HZ} and {STEREO_WIDTH_CORNER_MAX_HZ} Hz (got {})",
            cf.width_corner_hz
        ));
    }
    if !cf.speaker_azimuth_deg.is_finite()
        || !(BINAURAL_AZIMUTH_MIN_DEG..=BINAURAL_AZIMUTH_MAX_DEG).contains(&cf.speaker_azimuth_deg)
    {
        return Err(format!(
            "{field}.speaker_azimuth_deg must be between {BINAURAL_AZIMUTH_MIN_DEG} and {BINAURAL_AZIMUTH_MAX_DEG} degrees (got {})",
            cf.speaker_azimuth_deg
        ));
    }
    if !cf.speaker_elevation_deg.is_finite()
        || !(BINAURAL_ELEVATION_MIN_DEG..=BINAURAL_ELEVATION_MAX_DEG)
            .contains(&cf.speaker_elevation_deg)
    {
        return Err(format!(
            "{field}.speaker_elevation_deg must be between {BINAURAL_ELEVATION_MIN_DEG} and {BINAURAL_ELEVATION_MAX_DEG} degrees (got {})",
            cf.speaker_elevation_deg
        ));
    }
    use audivane_protocol::{BINAURAL_TRIM_MAX_DB, BINAURAL_TRIM_MIN_DB};
    for (name, db) in cf.binaural_trim_fields() {
        if !(BINAURAL_TRIM_MIN_DB..=BINAURAL_TRIM_MAX_DB).contains(&db) {
            return Err(format!(
                "{field}.{name} must be between {BINAURAL_TRIM_MIN_DB} and {BINAURAL_TRIM_MAX_DB} dB (got {db})"
            ));
        }
    }
    if cf.mode == audivane_protocol::CrossfeedMode::Binaural
        && cf.binaural_path.as_os_str().is_empty()
    {
        return Err(format!(
            "{field}.binaural_path must name a SOFA or HeSuVi/Impulcifer WAV file for the binaural mode"
        ));
    }
    Ok(())
}

/// Validate the Harmonics wiring and all of its fitted implementations.
pub fn validate_harmonics(field: &str, h: &HarmonicsConfig) -> Result<(), String> {
    audivane_dsp_core::harmonics::validate_wiring(h).map_err(|e| format!("{field}: {e}"))
}

/// Validate a single DSP chain. `field` prefixes messages for nested configs.
/// Rational upsampler ratios are checked at every engine rate (see
/// [`validate_chain_at`]).
pub fn validate_chain(field: &str, chain: &ChainConfig) -> Result<(), String> {
    validate_chain_at(field, chain, ALLOWED_RATES, rational_pipelines(false))
}

/// [`validate_chain`], checking rational upsampler ratios only at the source
/// rates in `rates` ([`validate_upsampler_at`]).
pub fn validate_chain_at(
    field: &str,
    chain: &ChainConfig,
    rates: &[u32],
    pipelines: usize,
) -> Result<(), String> {
    validate_chain_with(field, chain, rates, pipelines, None)
}

/// [`validate_chain_at`]; with `chain_a` (the config it is chain A of),
/// its custom design may fall back per rate ([`validate_chain_a_upsampler`]).
pub(super) fn validate_chain_with(
    field: &str,
    chain: &ChainConfig,
    rates: &[u32],
    pipelines: usize,
    chain_a: Option<&EngineConfig>,
) -> Result<(), String> {
    if let Some(dc) = &chain.dc_block {
        validate_dc_block(&format!("{field}.dc_block"), dc)?;
    }
    if let Some(cf) = &chain.crossfeed {
        validate_crossfeed(&format!("{field}.crossfeed"), cf)?;
    }
    if let Some(harm) = &chain.harmonics {
        validate_harmonics(&format!("{field}.harmonics"), harm)?;
    }
    chain
        .limiter
        .validate()
        .map_err(|e| format!("{field}.{e}"))?;
    if let Some(eq) = &chain.eq {
        validate_eq_channel(&format!("{field}.eq"), eq.preamp_db, &eq.bands)?;
        if let Some(left) = &eq.left {
            validate_eq_channel(&format!("{field}.eq.left"), left.preamp_db, &left.bands)?;
        }
        if let Some(right) = &eq.right {
            validate_eq_channel(&format!("{field}.eq.right"), right.preamp_db, &right.bands)?;
        }
        if let Some(tilt) = &eq.tilt {
            validate_eq_tilt(&format!("{field}.eq.tilt"), tilt)?;
        }
        if let Some(high) = &eq.tilt_high {
            validate_eq_tilt(&format!("{field}.eq.tilt_high"), high)?;
        }
        check_tilt_sections(eq.tilt.as_ref(), eq.tilt_high.as_ref())
            .map_err(|e| format!("{field}.eq: {e}"))?;
        if let Some(tone) = &eq.tone {
            for (name, db) in [("bass_db", tone.bass_db), ("treble_db", tone.treble_db)] {
                if !db.is_finite() || db.abs() > TONE_MAX_DB {
                    return Err(format!(
                        "{field}.eq.tone.{name} ({db}) must be within ±{TONE_MAX_DB} dB"
                    ));
                }
            }
        }
    }
    for (i, conv) in chain.convolution.iter().enumerate() {
        if !conv.gain_db.is_finite() {
            return Err(format!("{field}.convolution[{i}].gain_db must be finite"));
        }
        if let Some(matrix) = &conv.matrix {
            validate_conv_matrix(&format!("{field}.convolution[{i}]"), conv, matrix)?;
        } else if conv.enabled {
            if conv.ir_path.as_os_str().is_empty() {
                return Err(format!(
                    "{field}.convolution[{i}].ir_path must not be empty"
                ));
            }
            if !conv.ir_path.is_file() {
                return Err(format!(
                    "{field}.convolution[{i}].ir_path does not exist or is not a file: {}",
                    conv.ir_path.display()
                ));
            }
        }
    }
    validate_pitch(&format!("{field}.pitch"), &chain.pitch)?;
    // Before the upsampler: a `match_output` budget resolves against it.
    if !(16..=32).contains(&chain.output.bits) {
        return Err(format!(
            "{field}.output.bits must be between 16 and 32 (got {})",
            chain.output.bits
        ));
    }
    let mut variants: Vec<UpsamplerConfig> = Vec::new();
    for up in upsampler_variants(chain) {
        if !variants.contains(&up) {
            variants.push(up);
        }
    }
    let field = format!("{field}.upsampler");
    if let Some(cfg) = chain_a {
        validate_chain_a_upsampler(&field, &variants, rates, pipelines, cfg)?;
    } else {
        validate_upsampler_variants(&field, &variants, rates, pipelines)?;
    }
    Ok(())
}

pub(super) fn validate_ab(ab: &AbConfig, a: &ChainConfig, rate: &RatePolicy) -> Result<(), String> {
    // B's own bits (its quantizer); its filter is checked as built, with
    // A's bits and dither.
    if !(16..=32).contains(&ab.chain_b.output.bits) {
        return Err(format!(
            "ab.chain_b.output.bits must be between 16 and 32 (got {})",
            ab.chain_b.output.bits
        ));
    }
    validate_chain_at(
        "ab.chain_b",
        &crate::control::ab_side::design_view(&ab.chain_b, a),
        &rate.allowed_rates,
        rational_pipelines(true),
    )?;
    if a.limiter != ab.chain_b.limiter {
        return Err("ab.chain_b.limiter must match chain A".into());
    }
    for &r in rate
        .allowed_rates
        .iter()
        .chain(std::iter::once(&rate.default_rate))
    {
        let ra = resolve_rate_ratio(a.upsampler.target, r);
        let rb = resolve_rate_ratio(ab.chain_b.upsampler.target, r);
        if ra != rb {
            return Err(format!(
                "ab.chain_b upsampler resolves to {rb} at {r} Hz but chain A resolves to {ra}; \
                 A/B needs identical ratios (use the same target for both)"
            ));
        }
    }
    if a.upsampler.target != ab.chain_b.upsampler.target {
        return Err(
            "ab.chain_b.upsampler.target must match chain A (both sides open the device at \
             the same rate)"
                .into(),
        );
    }
    // Bits and dither may differ: B then has its own quantizer.
    if let LevelMatch::Manual { offset_db } | LevelMatch::Measured { offset_db, .. } = ab.level
        && (!offset_db.is_finite() || !(-60.0..=60.0).contains(&offset_db))
    {
        return Err(format!(
            "ab.level offset_db must be between -60 and 60 dB (got {offset_db})"
        ));
    }
    if let LevelMatch::Measured { seconds, .. } = ab.level
        && (!seconds.is_finite() || seconds < 0.0)
    {
        return Err(format!(
            "ab.level seconds must be finite and >= 0 (got {seconds})"
        ));
    }
    if let AbHeadroom::Fixed { db } = ab.headroom
        && (!db.is_finite() || !(0.0..=AB_HEADROOM_MAX_DB).contains(&db))
    {
        return Err(format!(
            "ab.headroom db must be between 0 and {AB_HEADROOM_MAX_DB} dB (got {db})"
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------- normalization

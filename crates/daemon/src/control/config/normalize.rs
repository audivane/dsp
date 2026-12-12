//! Config normalization, run before every validation.

use super::*;

/// Everything every config edit (and the config file) goes through before
/// validation: [`normalize_rates`], [`normalize_ab`] and
/// [`normalize_volume`]. Returns the notes of what had to change.
pub fn normalize_config(cfg: &mut EngineConfig) -> Option<String> {
    // The room calibration's items first: side B is materialised from A.
    crate::control::calibration::normalize(cfg);
    crate::control::id::ensure_outputs(&mut cfg.outputs.followers);
    // `[0, 1]` is the default pair: stored as no setting.
    cfg.output_channels = OutputChannels::normalized(cfg.output_channels);
    for f in &mut cfg.outputs.followers {
        f.output_channels = OutputChannels::normalized(f.output_channels);
    }
    let notes: Vec<String> = [
        normalize_limiter(cfg),
        normalize_rates(&mut cfg.rate),
        normalize_ab(cfg),
        normalize_volume(&mut cfg.volume),
    ]
    .into_iter()
    .flatten()
    .collect();
    normalize_followers(cfg);
    (!notes.is_empty()).then(|| notes.join("; "))
}

/// The output limiter always runs while processing does (nothing plays
/// above full scale): a chain, side B or a follower patch that turns it off
/// is stored with it limiting (`limit`).
pub fn normalize_limiter(cfg: &mut EngineConfig) -> Option<String> {
    use audivane_protocol::LimiterMode;
    let mut changed = false;
    let mut on = |l: &mut audivane_protocol::LimiterConfig| {
        if l.mode == LimiterMode::Off {
            l.mode = LimiterMode::Limit;
            changed = true;
        }
    };
    on(&mut cfg.chain.limiter);
    if let Some(ab) = &mut cfg.ab {
        on(&mut ab.chain_b.limiter);
    }
    for f in &mut cfg.outputs.followers {
        if let Some(mode) = f
            .chain_patch
            .as_mut()
            .and_then(|p| p.pointer_mut("/limiter/mode"))
            .filter(|m| m.as_str() == Some("off"))
        {
            *mode = serde_json::Value::String("limit".into());
            changed = true;
        }
    }
    changed.then(|| "the output limiter always runs: `off` is stored as `limit`".to_string())
}

/// The stored volume never sits above the ceiling: a config (or an edit)
/// that sets both is clamped, so status, the sinks and a later mode change
/// all see the level that actually plays. Values outside the protocol range
/// are left for [`fn@validate`] to reject.
pub fn normalize_volume(volume: &mut audivane_protocol::ipc::VolumeConfig) -> Option<String> {
    let ceiling = volume.max_volume_db?;
    let in_range = |db: f64| (VOLUME_MIN_DB..=VOLUME_MAX_DB).contains(&db);
    if !in_range(ceiling) || !in_range(volume.volume_db) || volume.volume_db <= ceiling {
        return None;
    }
    let note = format!(
        "volume {:.2} dB is above the ceiling, stored as {ceiling:.2} dB",
        volume.volume_db
    );
    volume.volume_db = ceiling;
    Some(note)
}

/// Parked slots are always stored muted. A follower that follows the
/// master's volume has the master level its own
/// `volume_db` is relative to (`follow_ref_db`): one without it (a hand
/// edit, an older file) takes the master's configured level now, so it
/// keeps the level it has; one that does not follow has none.
pub fn normalize_followers(cfg: &mut EngineConfig) {
    cfg.outputs.park_excess();
    let master = crate::engine::volume::target_db(&cfg.volume);
    for f in &mut cfg.outputs.followers {
        f.follow_ref_db = if !f.follow_volume {
            None
        } else {
            Some(
                f.follow_ref_db
                    .filter(|r| r.is_finite())
                    .map_or(master, |r| r.clamp(VOLUME_MIN_DB, VOLUME_MAX_DB)),
            )
        };
    }
}

/// Keep the rate policy consistent instead of rejecting it: `allowed_rates`
/// sorted without duplicates, and a `default_rate` that is not allowed moves
/// to the nearest allowed rate (same 44.1k/48k family first, then the
/// closest, 48 kHz on a tie: io-pw's `nearest_rate`, which the app mirrors).
/// An empty or unsupported list is left for [`fn@validate`] to reject.
pub fn normalize_rates(rate: &mut RatePolicy) -> Option<String> {
    let mut sorted = rate.allowed_rates.clone();
    sorted.sort_unstable();
    sorted.dedup();
    let mut changed = sorted != rate.allowed_rates;
    rate.allowed_rates = sorted;
    let mut note = None;
    if !rate.allowed_rates.contains(&rate.default_rate) {
        let usable: Vec<u32> = rate
            .allowed_rates
            .iter()
            .copied()
            .filter(|r| ALLOWED_RATES.contains(r))
            .collect();
        if let Some(next) = audivane_io_core::rate_caps::nearest_rate(rate.default_rate, &usable) {
            note = Some(format!(
                "rate.default_rate {} is not allowed; using {next}",
                rate.default_rate
            ));
            rate.default_rate = next;
            changed = true;
        }
    }
    if changed && note.is_none() {
        note = Some("rate.allowed_rates sorted".to_string());
    }
    note
}

/// Materialise chain B from `ab.b` and chain A.
///
/// A patch B is re-applied to the current chain A, so B follows every edit to A
/// outside the patched fields. A chain B (a stored preset) keeps its own stages
/// and filter design, and its upsampler target, limiter and output are
/// realigned with A (stored that way, with a note). Every config edit (and the
/// config file) is normalized *before* validation, so raising the upsampler or
/// changing the dither never fails on a stale chain B.
///
/// A B that no longer applies (a patch value of the wrong type in a hand-edited
/// file) turns A/B off with a note: a chain A edit never fails because of side
/// B. Clients that set B check it first ([`crate::control::ab_side::materialize`]).
pub fn normalize_ab(cfg: &mut EngineConfig) -> Option<String> {
    let ab = cfg.ab.as_mut()?;
    let a = &cfg.chain;
    let mut note = None;
    if let AbB::Chain(chain) = &mut ab.b {
        let changed = crate::control::ab_side::align_chain(chain, a);
        if !changed.is_empty() {
            note = Some(format!(
                "side B's {} now follow{} chain A ({}; {}-bit {} dither)",
                changed.join(" and "),
                if changed.len() == 1 { "s" } else { "" },
                describe_target(a.upsampler.target),
                a.output.bits,
                dither_name(a.output.dither),
            ));
        }
    }
    match crate::control::ab_side::materialize(a, &ab.b) {
        Ok(mut chain_b) => {
            crate::control::calibration::place_b(
                &mut chain_b,
                cfg.calibration.as_ref(),
                ab.calibration_b.as_ref(),
            );
            ab.chain_b = chain_b;
            note
        }
        Err(err) => {
            cfg.ab = None;
            let off = format!("A/B turned off: side B no longer applies to chain A ({err})");
            Some(match note {
                Some(n) => format!("{n}; {off}"),
                None => off,
            })
        }
    }
}

pub(super) fn dither_name(dither: DitherKind) -> &'static str {
    match dither {
        DitherKind::None => "no",
        DitherKind::Tpdf => "TPDF",
        DitherKind::Shaped => "shaped",
        DitherKind::HeadroomTpdf => "headroom_tpdf",
        DitherKind::Rectangular => "rectangular",
        DitherKind::Gaussian => "gaussian",
        DitherKind::HighpassTpdf => "highpass_tpdf",
        DitherKind::Feedback1 => "feedback1",
        DitherKind::Feedback5 => "feedback5",
        DitherKind::Resonant5 => "resonant5",
        DitherKind::Resonant9 => "resonant9",
        DitherKind::Integrator15 => "integrator15",
    }
}

pub(super) fn describe_target(target: RateTarget) -> String {
    match target {
        RateTarget::Off => "upsampling off".to_string(),
        RateTarget::Ratio(ratio) => format!("upsampling x{ratio}"),
        RateTarget::MaxRate(max) => format!("upsampling up to {max} Hz"),
        RateTarget::MaxRateAny(max) => format!("upsampling up to {max} Hz (any rate family)"),
        RateTarget::Rate(rate) => format!("resampling to {rate} Hz"),
    }
}

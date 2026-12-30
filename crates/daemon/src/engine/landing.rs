//! Where an open lands and whether anything processes samples: the ratio
//! ladders, the DSP-effect predicates and the landings status and the CPU
//! budget are priced from.
use super::*;

/// Whether something processes the samples ([`EngineSnapshot::dsp_active`]):
/// a digital volume part on any path, the engine bypass resampler while it
/// converts (`converting`; its chain resamples and dithers, at unity volume
/// too), or the DSP chain's effect on the DSP sink.
pub(crate) fn dsp_active(
    state: EngineState,
    digital: bool,
    converting: bool,
    sink: Option<SinkChoice>,
    dsp_has_effect: bool,
) -> bool {
    state != EngineState::Idle
        && (digital || converting || (sink != Some(SinkChoice::Direct) && dsp_has_effect))
}

/// Whether `sink` (the DSP sink when unknown) plays the engine bypass
/// resampler's chain at `ratio`: Direct or DSP off away from x1 (the
/// processor's [`processor::PlayMode::ResampleOnly`]).
pub(crate) fn plays_resample_only(
    cfg: &EngineConfig,
    sink: Option<SinkChoice>,
    ratio: RateRatio,
) -> bool {
    (sink == Some(SinkChoice::Direct) || !cfg.dsp_enabled) && !ratio.is_unity()
}
pub(crate) fn chain_has_effect(cfg: &EngineConfig) -> bool {
    if !cfg.dsp_enabled {
        return false;
    }
    let a_active = !cfg.chain.is_passthrough();
    let b_active = cfg
        .ab
        .as_ref()
        .is_some_and(|ab| !ab.chain_b.is_passthrough());
    // B's own bits or dither quantize differently from A even when
    // neither side has a stage (an output compare).
    let b_quantizes = cfg.ab.as_ref().is_some_and(|ab| {
        let (a, b) = (&cfg.chain.output, &ab.chain_b.output);
        a.bits != b.bits || a.dither != b.dither
    });
    a_active || b_active || b_quantizes || cfg.ab.as_ref().is_some_and(ab_cuts)
}
/// B's new fixed offset when `next` differs from `old` only in A/B's level
/// and that level is a fixed offset (`measured`, `manual` or `off`).
pub(crate) fn ab_level_only_offset(old: &EngineConfig, next: &EngineConfig) -> Option<f64> {
    use audivane_protocol::ipc::LevelMatch;
    let (Some(old_ab), Some(next_ab)) = (&old.ab, &next.ab) else {
        return None;
    };
    let offset_db = match next_ab.level {
        LevelMatch::Measured { offset_db, .. } | LevelMatch::Manual { offset_db } => offset_db,
        LevelMatch::Off => 0.0,
        LevelMatch::Analytic { .. } => return None,
    };
    let mut same = old.clone();
    if let Some(ab) = &mut same.ab {
        ab.level = next_ab.level;
    }
    (old_ab.level != next_ab.level && same == *next).then_some(offset_db)
}

/// Whether an A/B pair attenuates even when both sides are passthrough: an
/// analytic offset and an `auto` headroom are 0 dB there, a manual offset
/// or a fixed headroom are not.
pub(crate) fn ab_cuts(ab: &audivane_protocol::ipc::AbConfig) -> bool {
    use audivane_protocol::ipc::{AbHeadroom, LevelMatch};
    let offset = matches!(
        ab.level,
        LevelMatch::Manual { offset_db } | LevelMatch::Measured { offset_db, .. } if offset_db != 0.0
    );
    let headroom = matches!(ab.headroom, AbHeadroom::Fixed { db } if db > 0.0);
    offset || headroom
}

/// Bypass away from x1 (Direct after a switch from the DSP sink, or DSP
/// off, until the x1 reopen) writes silence: say so while playing instead
/// of playing nothing without a word.
pub(crate) fn bypass_muted_error(
    meters: &MeterBank,
    drv: &audivane_io_core::driver::EngineDriverSnapshot,
) -> Option<String> {
    (drv.state == EngineState::Playing && meters.bypass_muted()).then(|| {
        format!(
            "Output muted: bypass cannot play {} Hz to {} Hz unchanged; waiting for the device to reopen at {} Hz",
            drv.graph_rate, drv.output_rate, drv.graph_rate
        )
    })
}

/// A custom Harmonics circuit latched muted: say so while playing (the
/// devices and channels are in status, `custom_circuit_faults`).
pub(crate) fn circuit_unstable_error(
    drv: &audivane_io_core::driver::EngineDriverSnapshot,
) -> Option<String> {
    use audivane_dsp_core::harmonics::circuit::custom::play;
    if drv.state != EngineState::Playing {
        return None;
    }
    let lanes = play::lanes();
    if lanes.iter().any(|lane| {
        matches!(
            lane.latched,
            Some(play::Latched::Runaway | play::Latched::RepeatedFault)
        )
    }) {
        return Some(play::UNSTABLE.into());
    }
    if lanes
        .iter()
        .any(|lane| lane.latched == Some(play::Latched::Overload))
    {
        return Some("Custom circuit muted after sustained CPU overload. Reset to retry.".into());
    }
    lanes
        .iter()
        .any(|lane| lane.latched.is_some())
        .then(|| play::UNSTABLE.into())
}

/// `software_db`: the digital master gain actually applied on the DSP path.
pub(crate) fn dsp_has_effect(cfg: &EngineConfig, software_db: f64) -> bool {
    if !cfg.dsp_enabled {
        return false;
    }
    if chain_has_effect(cfg) {
        return true;
    }
    let digital_vol = software_db != 0.0;
    let digital_bal = cfg.volume.balance_db != 0.0;
    digital_vol || digital_bal
}

pub(crate) fn desired_ratio_for(cfg: &EngineConfig, rate: u32) -> RateRatio {
    to_driver_config(cfg)
        .desired_dsp(0)
        .resolve_ratio_for(SinkChoice::Dsp, rate)
}

/// Follower ladder with its own device capabilities and chain A or patch.
pub(crate) fn follower_ladder_for(
    cfg: &EngineConfig,
    rate: u32,
    caps: Option<&audivane_protocol::ipc::DeviceCapabilities>,
) -> Vec<RateRatio> {
    to_driver_config(cfg).desired_dsp(0).ratio_ladder_for(
        SinkChoice::Dsp,
        rate,
        caps,
        &audivane_io_core::output_plan::FORMAT_PREFERENCE,
    )
}

/// A follower has to use the master's graph rate. Its own probe picks
/// only the PCM landing, including the device's channel mode and format.
pub(crate) fn follower_landings(
    cfg: &EngineConfig,
    caps: Option<&audivane_protocol::ipc::DeviceCapabilities>,
) -> Vec<(u32, RateRatio, Option<SampleFormat>)> {
    use crate::control::follower_chain::{output_view, probed_landing};
    use audivane_io_core::output_plan::FORMAT_PREFERENCE;

    let caps = caps.filter(|c| c.device == cfg.device);
    let view = caps.map(|c| output_view(c, cfg.output_channels));
    let desired = to_driver_config(cfg).desired_dsp(0);
    cfg.rate
        .allowed_rates
        .iter()
        .copied()
        .filter_map(|rate| {
            let ladder =
                desired.ratio_ladder_for(SinkChoice::Dsp, rate, view.as_ref(), &FORMAT_PREFERENCE);
            match caps.and_then(|c| probed_landing(c, cfg, rate, &ladder)) {
                Some(Ok((ratio, format))) => Some((rate, ratio, Some(format))),
                Some(Err(_)) => None,
                None => ladder.first().copied().map(|ratio| (rate, ratio, None)),
            }
        })
        .collect()
}

/// The ratio a follower asks its device for at `rate`: the top of the
/// master's ladder without a probe (the ratios chain A's upsamplers build
/// at, [`crate::control::config::engine_buildable_rate_pairs`]), so a
/// follower does not open a rung the master skips; the device then steps
/// down from it as it can.
pub(crate) fn follower_ratio_for(cfg: &EngineConfig, rate: u32) -> RateRatio {
    let drv = to_driver_config(cfg);
    drv.desired_dsp(0)
        .ladder(SinkChoice::Dsp, rate, None)
        .as_slice()
        .first()
        .copied()
        .unwrap_or_else(|| desired_ratio_for(cfg, rate))
}

/// The ratio the DSP chain is kept warm for while Direct plays: where a
/// switch to the DSP sink would land ([`open_landing`], as the RT thread
/// predicts it), so a switch that needs no reopen finds its chain.
pub(crate) fn warm_dsp_ratio(
    cfg: &EngineConfig,
    rate: u32,
    key: Option<&NegotiatedKey>,
) -> RateRatio {
    open_landing(&to_driver_config(cfg), rate, key, Some(SinkChoice::Dsp))
        .unwrap_or_else(|| desired_ratio_for(cfg, rate))
}

/// Where a fresh open of `sink` (the DSP sink when unknown) for `cfg` at
/// `rate` would land, as the driver predicts it from what the last open
/// found (`key`): the first ladder entry the device plays in a configured
/// format, or, without a probe, the first one the last open did not see
/// refused ([`audivane_io_core::lifecycle::DesiredDspConfig::open_landing`]).
pub(crate) fn open_landing(
    drv: &EngineDriverConfig,
    rate: u32,
    key: Option<&NegotiatedKey>,
    sink: Option<SinkChoice>,
) -> Option<RateRatio> {
    let rates = key.and_then(|k| k.rates);
    let refused = key
        .filter(|k| k.graph_rate == rate)
        .map_or(Rungs::EMPTY, |k| k.refused);
    drv.desired_dsp(0)
        .open_landing(sink.unwrap_or(SinkChoice::Dsp), rate, rates, &refused)
}

/// Whether going from `old` to `new` needs the device reopened, while it
/// runs at `running` from `current_rate` (`key`: what the open of the
/// device found, when there is one; `sink`: the sink the driver plays).
///
/// A change of device, formats, quantum or period count always reopens
/// (real ALSA parameters). Edits that steer the ratio ladder (the upsampler target,
/// DSP on or off, a change of the rate pairs the chains can be built for:
/// a preset change, A/B on or off) reopen only when a fresh open would
/// land elsewhere than `running`, so the rate never depends on whether a
/// reopen happened since an edit, and an edit that lands where the device
/// already runs (a 48 kHz-only DAC asked for x4 or x6) never interrupts
/// playback. A running pair the chain can no longer be built for always
/// reopens.
pub(crate) fn diff_requires_reopen(
    old: &EngineConfig,
    new: &EngineConfig,
    current_rate: u32,
    key: Option<&NegotiatedKey>,
    running: RateRatio,
    sink: Option<SinkChoice>,
    defer_fixed_rate: bool,
) -> bool {
    if old.device != new.device
        || old.output_channels != new.output_channels
        || old.formats != new.formats
        || old.quantum != new.quantum
        || old.alsa_periods != new.alsa_periods
    {
        return true;
    }
    let (drv_old, drv_new) = (to_driver_config(old), to_driver_config(new));
    let flipped = old.dsp_enabled != new.dsp_enabled;
    let target_changed = old.chain.upsampler.target != new.chain.upsampler.target
        || desired_ratio_for(old, current_rate) != desired_ratio_for(new, current_rate);
    let mask_changed = drv_old
        .dsp_buildable
        .differs_from(drv_new.dsp_buildable, current_rate);
    // The engine bypass resampler on or off, or the pairs it builds.
    let bypass_changed = old.rate.bypass_resampler != new.rate.bypass_resampler
        || drv_old
            .bypass_buildable
            .differs_from(drv_new.bypass_buildable, current_rate);
    let dsp_path = sink != Some(SinkChoice::Direct) && new.dsp_enabled;
    if dsp_path && mask_changed && !drv_new.dsp_buildable.allows_ratio(current_rate, running) {
        return true;
    }
    if (flipped || target_changed || mask_changed || bypass_changed)
        && open_landing(&drv_new, current_rate, key, sink).is_some_and(|q| q != running)
    {
        return true;
    }
    // A fixed graph rate moved: PipeWire runs the graph at the new rate.
    if !defer_fixed_rate
        && old.rate != new.rate
        && !new.rate.follow_source
        && new.rate.default_rate != current_rate
    {
        return true;
    }
    false
}

/// What our sinks show for an effective master volume: the desktop's 100 %
/// is the ceiling.
pub(crate) fn sink_view(
    v: &audivane_protocol::ipc::VolumeConfig,
    volume_db: f64,
) -> SinkVolumeView {
    SinkVolumeView {
        volume_db,
        balance_db: v.balance_db,
        muted: v.muted,
        ceiling_db: v
            .max_volume_db
            .map_or(0.0, |c| c.clamp(VOLUME_MIN_DB, VOLUME_MAX_DB)),
    }
}

/// Where the engine would land the DSP sink for `cfg` on a device with
/// `caps`: `(graph rate, ratio)` for every graph rate the driver would
/// offer, from the driver's own rate policy and ratio ladder
/// ([`audivane_io_core::driver::predicted_dsp_landings`]). The CPU admission check
/// prices designs at these landings; the overload fallback only takes a
/// step whose config has one. Empty: nothing would play.
pub fn predicted_landings(
    cfg: &EngineConfig,
    caps: Option<&audivane_protocol::ipc::DeviceCapabilities>,
) -> Result<Vec<(u32, RateRatio)>, String> {
    let caps = caps.filter(|c| c.device == cfg.device);
    let mut landings =
        audivane_io_core::driver::predicted_dsp_landings(&to_driver_config(cfg), caps)?;
    // A fixed graph policy can still list Direct's other native rates.
    // Price the speaker renderer and live codec only on their 48 kHz graph.
    if cfg.dsp_enabled && (speaker::any_active(cfg) || codec::any_active(cfg)) {
        landings.retain(|&(rate, _)| rate == 48_000);
    }
    Ok(landings)
}

/// `cfg` previewing upsampler `up` with DSP on, and the probe of its
/// device; `None` without a usable probe of the configured device (the
/// previews then resolve the target as `resolve_rate_ratio` does).
pub(crate) fn preview_config<'a>(
    cfg: &EngineConfig,
    up: &UpsamplerConfig,
    caps: Option<&'a audivane_protocol::ipc::DeviceCapabilities>,
) -> Option<(EngineConfig, &'a audivane_protocol::ipc::DeviceCapabilities)> {
    let caps = caps.filter(|c| c.device == cfg.device)?;
    audivane_io_core::lifecycle::DeviceRates::playable(Some(caps), &cfg.formats)?;
    let mut cfg = cfg.clone();
    cfg.dsp_enabled = true;
    cfg.chain.upsampler = up.clone();
    Some((cfg, caps))
}

/// [`predicted_landings`] for upsampler `up` in place of chain A's, DSP on:
/// where the engine would land each offered source rate on the probed
/// device. `None` without a probe (or when nothing would play).
pub fn preview_landings(
    cfg: &EngineConfig,
    up: &UpsamplerConfig,
    caps: Option<&audivane_protocol::ipc::DeviceCapabilities>,
) -> Option<Vec<(u32, RateRatio)>> {
    let (cfg, caps) = preview_config(cfg, up, caps)?;
    predicted_landings(&cfg, Some(caps)).ok()
}
/// Cap of the "Best for DAC" alternative for a `ratio` target.
pub(crate) const BEST_FOR_DAC_CAP: u32 = 768_000;

/// Where the engine plays a stream at each of `rates` with upsampler `up`
/// (DSP on) on the probed device ([`audivane_io_core::driver::predicted_dsp_landing`]),
/// with a "Best for DAC" alternative where `up`'s target lands 1:1 or is
/// converted and that one would upsample. Empty without a probe.
pub fn source_landings(
    cfg: &EngineConfig,
    up: &UpsamplerConfig,
    caps: Option<&audivane_protocol::ipc::DeviceCapabilities>,
    rates: &[u32],
) -> Vec<audivane_protocol::ipc::SourceLanding> {
    use audivane_io_core::driver::DspLanding;
    use audivane_protocol::ipc::{BestForDac, SourceLanding};
    let Some((preview, caps)) = preview_config(cfg, up, caps) else {
        return Vec::new();
    };
    let driver = to_driver_config(&preview);
    let best_target = match up.target {
        RateTarget::Off | RateTarget::Rate(_) | RateTarget::MaxRateAny(_) => None,
        RateTarget::MaxRate(cap) => Some(RateTarget::MaxRateAny(cap)),
        RateTarget::Ratio(_) => Some(RateTarget::MaxRateAny(BEST_FOR_DAC_CAP)),
    };
    // Made at the first rate that lands 1:1, if any: its driver config
    // checks every pair the other family could reach, a search per pair for
    // an automatic design (tens of seconds for a long least-squares one).
    let mut best = None;
    let mut best_for = |preview: &EngineConfig| {
        best.get_or_insert_with(|| {
            best_target.map(|target| {
                let mut alt = preview.clone();
                alt.chain.upsampler.target = target;
                (target, to_driver_config(&alt))
            })
        })
        .clone()
    };
    let mut out = Vec::new();
    for &rate in rates {
        let Ok(landing) =
            audivane_io_core::driver::predicted_dsp_landing(&driver, Some(caps), rate)
        else {
            return Vec::new();
        };
        let (ratio, converted_to) = match landing {
            DspLanding::Opens(r) => (r, None),
            DspLanding::Converted(to) => (RateRatio::ONE, Some(to)),
        };
        let best_for_dac = ratio
            .is_unity()
            .then(|| best_for(&preview))
            .flatten()
            .and_then(|(target, alt)| {
                match audivane_io_core::driver::predicted_dsp_landing(&alt, Some(caps), rate) {
                    Ok(DspLanding::Opens(r)) if !r.is_unity() => {
                        Some(BestForDac { target, ratio: r })
                    }
                    _ => None,
                }
            });
        out.push(SourceLanding {
            source_rate: rate,
            ratio,
            requested: resolve_rate_ratio(up.target, rate),
            converted_to,
            best_for_dac,
        });
    }
    out
}
pub(crate) fn to_driver_config(cfg: &EngineConfig) -> EngineDriverConfig {
    EngineDriverConfig {
        device: cfg.device.clone(),
        output_request: 0,
        formats: cfg.formats.clone(),
        channels: DEFAULT_CHANNELS as u32,
        output_channels: cfg.output_channels,
        quantum: cfg.quantum.max(MIN_QUANTUM),
        buffer_periods: cfg.alsa_periods,
        keep_dac_awake: cfg!(target_os = "linux") && cfg.outputs.keep_dac_awake,
        dsp_enabled: cfg.dsp_enabled,
        dsp_rate_target: cfg.chain.upsampler.target,
        max_dsp_ratio: MAX_DSP_RATIO as u32,
        dsp_buildable: crate::control::config::engine_buildable_rate_pairs(cfg),
        bypass_buildable: crate::control::config::bypass_buildable_rate_pairs(cfg),
        rate_policy: cfg.rate.clone(),
        reserve_device: true,
        reserve_priority: DEFAULT_RESERVE_PRIORITY,
        rt_priority: DEFAULT_RT_PRIORITY,
        sink_volume: (cfg.volume.sink_volume == SinkVolumePolicy::Follow)
            .then(|| sink_view(&cfg.volume, volume::target_db(&cfg.volume))),
    }
}

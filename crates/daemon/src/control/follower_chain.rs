//! A follower's own chain (`outputs.followers[].chain_patch`): chain A with
//! a JSON merge patch, applied as A/B side B's patch is
//! ([`super::ab_side::apply_patch`]) and re-applied on every edit of chain
//! A, so the follower keeps following A wherever its patch does not reach.
//!
//! Without a patch a follower plays chain A without its Harmonics path (a
//! sub through the mains' amp is rarely wanted; its patch can add one). A/B
//! stays on the master: a follower's config never carries it.

use super::ab_side;
use audivane_io_core::output_plan::{FORMAT_PREFERENCE, plan_modes};
use audivane_protocol::ipc::{
    DeviceCapabilities, EngineConfig, FollowerConfig, OutputChannels, OutputEqMode,
};
use audivane_protocol::{ChainConfig, RateRatio, SampleFormat};

/// Where follower `i`'s patch sits in the config, for error messages.
pub fn patch_path(i: usize) -> String {
    format!("outputs.followers[{i}].chain_patch")
}

/// Follower `i`'s chain: chain A of `cfg`, with its patch when it has one,
/// or why the patch does not apply.
///
/// The master's room-calibration item (tagged `calibration`) and its
/// Harmonics path never reach a follower: both are left out of the chain A
/// a follower inherits, before its own patch (a calibrated follower's patch
/// carries its own part; a patch may give it a Harmonics path of its own).
fn inherited_chain(cfg: &EngineConfig) -> ChainConfig {
    let mut base = cfg.chain.clone();
    base.convolution.retain(|c| !c.calibration);
    base.harmonics = None;
    base.speaker = None;
    base.codec = None;
    if let Some(upsampler) = &cfg.follower_upsampler {
        base.upsampler = upsampler.clone();
    }
    base
}

pub fn chain(cfg: &EngineConfig, f: &FollowerConfig, i: usize) -> Result<ChainConfig, String> {
    let mut base = inherited_chain(cfg);
    // A complete profile omits absent tone, tilt and per-ear fields.
    // Merging onto the main EQ would let those fields leak back in.
    if f.eq_mode() == OutputEqMode::Own {
        base.eq = None;
    }
    match &f.chain_patch {
        None => Ok(base),
        Some(patch) => {
            let at = patch_path(i);
            if patch.get("codec").is_some_and(|c| !c.is_null()) {
                return Err(format!("{at}.codec: Live codec cannot run on a follower"));
            }
            if patch.get("speaker").is_some_and(|s| !s.is_null()) {
                return Err(format!(
                    "{at}.speaker: Speaker Lab cannot run on a follower"
                ));
            }
            if !patch.is_object() {
                return Err(format!(
                    "{at} must be a JSON object (a merge patch on chain A)"
                ));
            }
            ab_side::apply_patch(&base, patch, &at)
        }
    }
}

/// The config a follower's chain is built from: `cfg` with its own chain
/// and without A/B. A patch that no longer applies (validated on every edit,
/// so only a hand-edited file) plays chain A, logged.
pub fn config(cfg: &EngineConfig, f: &FollowerConfig) -> EngineConfig {
    let i = cfg
        .outputs
        .followers
        .iter()
        .position(|g| g.device == f.device)
        .unwrap_or(0);
    let mut out = cfg.clone();
    out.device.clone_from(&f.device);
    out.device_identity.clone_from(&f.identity);
    out.formats = FORMAT_PREFERENCE.to_vec();
    out.ab = None;
    out.follower_upsampler = None;
    out.auto_solver_landing = None;
    out.output_channels = f.output_channels;
    match chain(cfg, f, i) {
        Ok(c) => out.chain = c,
        Err(e) => {
            log::warn!("follower {}: its chain patch is not applied: {e}", f.device);
            out.chain = inherited_chain(cfg);
        }
    }
    out
}

fn min_channels(pair: Option<OutputChannels>) -> u32 {
    audivane_io_core::output_plan::min_device_channels(2, pair.as_ref().map_or(&[], |p| &p.0))
}

/// A follower probe on this platform tests only the width it is asked for
/// and the device's own layout (WASAPI exclusive), not every width the
/// device takes (ALSA).
const PROBE_PER_WIDTH: bool = cfg!(windows);

/// The channel count a follower's probe starts at for output `pair`: the
/// pair's own width where a probe tests only the widths it is asked for,
/// else two (the ALSA probe covers every width from there).
#[cfg(windows)]
pub(crate) fn probe_width(pair: Option<OutputChannels>) -> u32 {
    width_for(pair, PROBE_PER_WIDTH)
}

fn width_for(pair: Option<OutputChannels>, per_width: bool) -> u32 {
    if per_width { min_channels(pair) } else { 2 }
}

/// Whether follower probe `caps` describes output `pair`. A probe that
/// tests only the widths it is asked for does when it has a mode at the
/// pair's width (its wider modes are then the ones a fresh probe would
/// find); a probe taken for another pair can otherwise only offer a wider
/// mode with fewer rates. A probe without modes is its own view.
pub(crate) fn probe_fits(caps: &DeviceCapabilities, pair: Option<OutputChannels>) -> bool {
    fits_for(caps, pair, PROBE_PER_WIDTH)
}

/// [`probe_fits`] for a probe that tests only the widths it is asked for
/// (`per_width`) or every width from two.
fn fits_for(caps: &DeviceCapabilities, pair: Option<OutputChannels>, per_width: bool) -> bool {
    if !per_width || caps.modes.is_empty() {
        return true;
    }
    let width = width_for(pair, per_width);
    caps.modes.iter().any(|m| m.channels == width)
}

/// The probe view the PCM open uses to order the follower's ladder.
pub(crate) fn output_view(
    caps: &DeviceCapabilities,
    pair: Option<OutputChannels>,
) -> DeviceCapabilities {
    caps.for_output(min_channels(pair), &FORMAT_PREFERENCE)
}

/// The ratio and format the PCM would open from this probe. With no
/// usable channel mode, the PCM tries the ladder without a plan.
pub(crate) fn probed_landing(
    caps: &DeviceCapabilities,
    cfg: &EngineConfig,
    rate: u32,
    ladder: &[RateRatio],
) -> Option<Result<(RateRatio, SampleFormat), audivane_io_core::output_plan::Unsupported>> {
    plan_modes(
        caps,
        min_channels(cfg.output_channels),
        rate,
        ladder,
        &FORMAT_PREFERENCE,
    )
    .map(|plan| plan.map(|(_, ratio, format)| (ratio, format)))
}

/// The top-level fields where follower `f`'s chain differs from chain A
/// (empty without a patch).
pub fn differing(cfg: &EngineConfig, f: &FollowerConfig) -> Vec<String> {
    if f.chain_patch.is_none() {
        return Vec::new();
    }
    let own = config(cfg, f);
    ab_side::differing_fields(&cfg.chain, &own.chain)
}

/// Normalise a patch a client sends: `{}` or `null` clears it.
pub fn normalise(patch: Option<serde_json::Value>) -> Option<serde_json::Value> {
    match patch {
        Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Object(m)) if m.is_empty() => None,
        p => p,
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cfg_with(patch: Option<serde_json::Value>) -> EngineConfig {
        let mut cfg: EngineConfig = serde_json::from_str(r#"{"device":"hw:0,0"}"#).unwrap();
        let mut f = FollowerConfig::new("hw:CARD=USB,DEV=0");
        f.chain_patch = patch;
        cfg.outputs.followers = vec![f];
        cfg
    }

    #[test]
    fn a_complete_eq_stays_independent_of_later_main_edits() {
        use audivane_protocol::{ChannelEq, EqProfile, ToneConfig};

        let profile = EqProfile {
            preamp_db: -4.0,
            ..EqProfile::default()
        };
        let mut cfg = cfg_with(Some(json!({"eq": profile})));
        cfg.chain.eq = Some(profile.clone());
        cfg.outputs.followers[0].replace_eq = true;
        let f = &cfg.outputs.followers[0];
        assert_eq!(f.eq_mode(), OutputEqMode::Own);
        assert!(differing(&cfg, f).is_empty());
        let main = cfg.chain.eq.as_mut().unwrap();
        main.tone = Some(ToneConfig {
            bass_db: 2.0,
            treble_db: 0.0,
        });
        main.left = Some(ChannelEq::default());
        assert_eq!(chain(&cfg, f, 0).unwrap().eq, Some(profile));
        let mut partial = f.clone();
        partial.replace_eq = false;
        assert_eq!(partial.eq_mode(), OutputEqMode::Custom);
        assert_eq!(chain(&cfg, &partial, 0).unwrap().eq, cfg.chain.eq);
    }

    #[test]
    fn a_patch_overrides_only_what_it_names_and_follows_a_elsewhere() {
        let mut cfg = cfg_with(Some(
            json!({"convolution": [], "limiter": {"mode": "limit"}}),
        ));
        cfg.chain.output.bits = 20;
        let f = cfg.outputs.followers[0].clone();
        let own = config(&cfg, &f);
        assert_eq!(own.chain.output.bits, 20, "A's edit reaches it");
        assert_eq!(differing(&cfg, &f), vec!["limiter".to_string()]);
        // An edit of A that the patch overrides does not.
        cfg.chain.limiter.mode = audivane_protocol::LimiterMode::AutoHeadroom;
        assert_eq!(
            config(&cfg, &f).chain.limiter.mode,
            audivane_protocol::LimiterMode::Limit
        );
    }

    #[test]
    fn a_follower_plays_no_harmonics_unless_its_patch_gives_it_a_path() {
        let mut h = audivane_protocol::harmonics_system("set_amp")
            .unwrap()
            .to_config();
        h.enabled = true;
        let mut cfg = cfg_with(None);
        cfg.chain.harmonics = Some(h.clone());
        let f = cfg.outputs.followers[0].clone();
        assert_eq!(config(&cfg, &f).chain.harmonics, None);
        let own = cfg_with(Some(json!({ "harmonics": h })));
        let f = own.outputs.followers[0].clone();
        assert_eq!(config(&own, &f).chain.harmonics, Some(h));
    }
}

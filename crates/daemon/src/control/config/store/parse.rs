//! Parsing the versioned config envelope and older bare configs.

use super::{ParseWarnings, drop_crossfeed_level, migrate_follow_volume, migrate_volume_modes};
use crate::control::config::{CONFIG_VERSION, validate_harmonics};
use crate::control::{ab_side, follower_chain};
use audivane_protocol::HarmonicsConfig;
use audivane_protocol::ipc::{EngineConfig, FollowerConfig, OutputsConfig};
use serde_json::Value;

/// Parse the versioned envelope, or a bare [`EngineConfig`] for older/hand
/// written files. The warnings identify fields recovered locally, the flag
/// whether the stored format or settings changed (the caller writes it
/// back once).
pub(in crate::control::config) fn parse_migrating(
    text: &str,
) -> Result<(EngineConfig, ParseWarnings, bool), String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|err| format!("not valid JSON: {err}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "top level must be a JSON object".to_string())?;
    let version = object
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(1);
    if version > u64::from(CONFIG_VERSION) {
        log::warn!(
            "config version {version} is newer than this daemon understands ({}); \
             reading it anyway",
            CONFIG_VERSION
        );
    }
    let mut cfg_value = object
        .get("config")
        .cloned()
        .unwrap_or_else(|| value.clone());
    let migrated = migrate_volume_modes(&mut cfg_value);
    let migrated = migrate_follow_volume(&mut cfg_value) || migrated;
    let migrated = drop_crossfeed_level(&mut cfg_value, "config") || migrated;
    let mut migrated = drop_invalid_harmonics(&mut cfg_value) || migrated;
    // Recover this field locally on disk only. Invalid RPC values still fail to decode.
    let mut warnings = ParseWarnings::default();
    if let Some(limit) = cfg_value.pointer_mut("/outputs/max_followers")
        && limit.as_u64().is_none_or(|n| n > u64::from(u32::MAX))
    {
        // The default is provisional until the saved outputs pass admission.
        warnings.invalid_limit = true;
        *limit = OutputsConfig::default().max_followers.into();
        migrated = true;
    }
    // Decode follower slots separately. A malformed entry must not
    // discard the main volume or turn into a default, enabled output.
    let slots = cfg_value
        .pointer_mut("/outputs/followers")
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
        .unwrap_or_default();
    let mut cfg = match serde_json::from_value::<EngineConfig>(cfg_value.clone()) {
        Ok(cfg) => cfg,
        Err(err) => {
            // An A/B setup from an earlier version (0.9.x wrote `chain_b`)
            // must not cost the rest of the settings: drop only that section.
            let dropped = cfg_value
                .as_object_mut()
                .and_then(|o| o.remove("ab"))
                .is_some_and(|ab| !ab.is_null());
            if !dropped {
                return Err(format!("bad config: {err}"));
            }
            let cfg = serde_json::from_value::<EngineConfig>(cfg_value)
                .map_err(|_| format!("bad config: {err}"))?;
            warnings.dropped_ab = Some(format!(
                "the A/B setup could not be read ({err}) and was dropped"
            ));
            cfg
        }
    };
    let slot_count = slots.len();
    for (i, slot) in slots.into_iter().enumerate() {
        let result = serde_json::from_value::<FollowerConfig>(slot)
            .map_err(|err| err.to_string())
            .and_then(|f| {
                if f.chain_patch.is_some() {
                    follower_chain::chain(&cfg, &f, i)?;
                }
                Ok(f)
            });
        match result {
            Ok(mut f) => {
                // Use the original position. Skipping an unreadable earlier
                // slot must never bring a parked device back audibly.
                if i >= cfg.outputs.max_followers as usize && f.enabled {
                    f.enabled = false;
                    migrated = true;
                }
                cfg.outputs.followers.push(f);
            }
            Err(err) => {
                log::warn!("config: skipping outputs.followers[{i}] ({err})");
                migrated = true;
            }
        }
    }
    if cfg.outputs.followers.len() != slot_count {
        super::discard_orphaned_parts(&mut cfg);
    }
    migrated |= crate::control::id::ensure_outputs(&mut cfg.outputs.followers);
    Ok((cfg, warnings, migrated))
}

/// Keep the readable settings in a saved config when a Harmonics path
/// cannot be loaded. Check patches against the graph they really inherit.
fn drop_invalid_harmonics(config: &mut Value) -> bool {
    let mut dropped = false;
    for at in ["/chain", "/ab/b/chain", "/ab/chain_b"] {
        if let Some(chain) = config.pointer_mut(at) {
            dropped |= check_harmonics(chain, at, None);
        }
    }
    if config.pointer("/ab/b/patch/harmonics").is_some() {
        let base = config
            .pointer("/chain/harmonics")
            .cloned()
            .and_then(|graph| serde_json::from_value::<HarmonicsConfig>(graph).ok())
            .and_then(|graph| serde_json::to_value(graph).ok())
            .unwrap_or(Value::Null);
        if let Some(patch) = config.pointer_mut("/ab/b/patch") {
            dropped |= check_harmonics(patch, "ab.b.patch", Some(&base));
        }
    }
    if let Some(followers) = config
        .pointer_mut("/outputs/followers")
        .and_then(Value::as_array_mut)
    {
        for (index, follower) in followers.iter_mut().enumerate() {
            if let Some(patch) = follower.get_mut("chain_patch") {
                dropped |= check_harmonics(
                    patch,
                    &follower_chain::patch_path(index),
                    Some(&Value::Null),
                );
            }
        }
    }
    dropped
}

fn check_harmonics(chain: &mut Value, at: &str, inherited: Option<&Value>) -> bool {
    let Some(chain) = chain.as_object_mut() else {
        return false;
    };
    let Some(harmonics) = chain.get("harmonics") else {
        return false;
    };
    let graph = match inherited {
        Some(base) => {
            let mut merged = base.clone();
            ab_side::merge(&mut merged, harmonics);
            merged
        }
        None => harmonics.clone(),
    };
    let result = serde_json::from_value::<Option<HarmonicsConfig>>(graph)
        .map_err(|err| err.to_string())
        .and_then(|config| match config {
            Some(config) => validate_harmonics("harmonics", &config),
            None => Ok(()),
        });
    if let Err(err) = result {
        log::warn!("{at}: skipping Harmonics ({err})");
        chain.remove("harmonics");
        return true;
    }
    false
}

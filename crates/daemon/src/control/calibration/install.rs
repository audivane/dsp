//! Installing calibration parts and restoring the settings they replaced.

use super::manifest::{Loaded, check_files, ir_files_readable};
use crate::control::follower_chain;
use audivane_protocol::ConvolutionConfig;
use audivane_protocol::ipc::{
    AbCalibration, CalibrationConfig, EngineConfig, FollowerConfig, OutputsConfig,
};
use serde_json::Value;

/// Check the final list after installation, replacement or any output edit.
/// A disabled calibration keeps its bindings even when its outputs are parked.
pub(crate) fn validate_follower_limit(cfg: &EngineConfig) -> Result<(), String> {
    if let Some(cal) = cfg.calibration.as_ref().filter(|cal| cal.enabled) {
        check_capacity(cal, &cfg.outputs)?;
    }
    Ok(())
}

fn check_capacity(cal: &CalibrationConfig, outputs: &OutputsConfig) -> Result<(), String> {
    // The last bound slot sets the minimum, including any unrelated outputs
    // ahead of it. A removed part reserves no slot, even if its name is reused.
    if let Some((i, f)) = outputs
        .followers
        .iter()
        .enumerate()
        .skip(outputs.playing().len())
        .rfind(|(_, f)| {
            cal.followers
                .iter()
                .any(|part| part.removed.is_none() && part.device == f.device)
        })
    {
        return Err(format!(
            "Room calibration {:?} needs {}, which falls outside the limit of {}. \
             Set Maximum extra outputs to at least {}.",
            cal.label,
            f.device,
            outputs.max_followers,
            i + 1
        ));
    }
    Ok(())
}

/// Install `cal` on `cfg`, replacing the loaded calibration (which is
/// removed first, as [`uninstall`] does): each follower part records what
/// it replaces (its trim, its patch's `convolution`, whether the config had
/// it) and sets its trim; [`normalize`] then puts the items in place.
/// A follower the replaced calibration added and this one calibrates too
/// stays as it is (its entry, level and following; only its convolution
/// and trim change), still the calibration's to remove. A calibrated
/// follower follows the main volume: one that does not yet starts from the
/// level it plays at, against `master_db` (the master's played level).
pub fn install(cfg: &mut EngineConfig, mut cal: CalibrationConfig, master_db: f64) {
    let carried: Vec<String> = cfg
        .calibration
        .as_ref()
        .map(|old| {
            old.followers
                .iter()
                .filter(|p| {
                    p.removed.is_none()
                        && p.restore.added
                        && cal
                            .followers
                            .iter()
                            .any(|n| n.removed.is_none() && n.device == p.device)
                })
                .map(|p| p.device.clone())
                .collect()
        })
        .unwrap_or_default();
    let _ = uninstall_keeping(cfg, &carried);
    for part in cal.followers.iter_mut().filter(|p| p.removed.is_none()) {
        let f = match cfg
            .outputs
            .followers
            .iter_mut()
            .position(|f| f.device == part.device)
        {
            Some(i) => &mut cfg.outputs.followers[i],
            None => {
                cfg.outputs
                    .followers
                    .push(FollowerConfig::new(part.device.clone()));
                part.restore.added = true;
                cfg.outputs.followers.last_mut().expect("just pushed")
            }
        };
        part.restore.trim_ms = f.trim_ms;
        part.restore.convolution = f
            .chain_patch
            .as_ref()
            .and_then(|p| p.get("convolution"))
            .cloned();
        f.trim_ms = part.trim_ms;
        if carried.contains(&part.device) {
            part.restore.added = true;
        }
        // A calibrated follower keeps its level to the master's: the main
        // volume moves it too (from the level it has now).
        if !f.follow_volume {
            f.follow_volume = true;
            f.follow_ref_db = Some(master_db);
        }
    }
    cfg.calibration = Some(cal);
    normalize(cfg);
}

/// The level of one part of the loaded calibration (`bundle_gain`): its
/// item's gain, `gain_db` (`None`: the manifest's). `device` names a
/// follower part; `None` or `"master"` the master's. The manifest's gain
/// is kept beside it while they differ, so a reset finds it; a new load
/// starts from the manifest again. [`normalize`] then puts the item in
/// place (chain A, or that follower's patch only).
pub fn set_gain(
    cfg: &mut EngineConfig,
    device: Option<&str>,
    gain_db: Option<f64>,
) -> Result<(), String> {
    if let Some(g) = gain_db
        && (!g.is_finite() || !(-60.0..=24.0).contains(&g))
    {
        return Err(format!("gain_db must be between -60 and 24 dB (got {g})"));
    }
    let Some(cal) = cfg.calibration.as_mut() else {
        return Err("no room calibration is loaded".into());
    };
    let device = device.map(str::trim).filter(|d| !d.is_empty());
    let main = device.is_none_or(|d| d == "master" || d == cfg.device);
    let (item, manifest) = if main {
        let Some(item) = cal.master.as_mut() else {
            return Err("the loaded calibration has no master part".into());
        };
        (item, &mut cal.master_manifest_gain_db)
    } else {
        let d = device.unwrap_or_default();
        let Some(p) = cal.followers.iter_mut().find(|p| p.device == d) else {
            return Err(format!("{d} is not a part of the loaded calibration"));
        };
        (&mut p.item, &mut p.manifest_gain_db)
    };
    let base = manifest.unwrap_or(item.gain_db);
    item.gain_db = gain_db.unwrap_or(base);
    *manifest = (item.gain_db != base).then_some(base);
    normalize(cfg);
    Ok(())
}

/// Switch the loaded calibration on or off (`bundle_enable`): the placed
/// items follow on [`normalize`], the stored parts as they were. Off, each
/// calibrated follower is also muted at runtime
/// ([`crate::engine::follower::muted_by_calibration`]). `None` loaded: an
/// error.
pub fn set_enabled(cfg: &mut EngineConfig, on: bool) -> Result<(), String> {
    let Some(cal) = cfg.calibration.as_mut() else {
        return Err("no room calibration is loaded".into());
    };
    if on {
        check_capacity(cal, &cfg.outputs)?;
    }
    cal.enabled = on;
    normalize(cfg);
    Ok(())
}

/// Remove the loaded calibration from `cfg`: exactly what it installed
/// (chain A's tagged item, each follower's patch `convolution` and trim
/// put back, the followers it added removed). What it would put back but
/// is no longer valid is skipped, with a warning each: a convolution item
/// whose IR is missing or unreadable, a trim out of range. A follower's
/// level and following are left as they are (a follower that follows keeps
/// following, the master's mute and balance with it): unloading never
/// moves or unmutes it. `None`: none was loaded.
pub fn uninstall(cfg: &mut EngineConfig) -> Option<Vec<String>> {
    uninstall_keeping(cfg, &[])
}

/// [`uninstall`], leaving the followers in `keep` that it added exactly as
/// they are (a replacing calibration takes them over).
fn uninstall_keeping(cfg: &mut EngineConfig, keep: &[String]) -> Option<Vec<String>> {
    let cal = cfg.calibration.take()?;
    let mut warnings = Vec::new();
    for part in cal.followers.iter().filter(|p| p.removed.is_none()) {
        let Some(i) = cfg
            .outputs
            .followers
            .iter()
            .position(|f| f.device == part.device)
        else {
            continue;
        };
        if part.restore.added {
            if !keep.contains(&part.device) {
                cfg.outputs.followers.remove(i);
            }
            continue;
        }
        let f = &mut cfg.outputs.followers[i];
        let max = crate::engine::follower::MAX_TRIM_MS;
        if part.restore.trim_ms.is_finite() && part.restore.trim_ms.abs() <= max {
            f.trim_ms = part.restore.trim_ms;
        } else {
            warnings.push(format!(
                "{}: its trim before the calibration ({} ms) is out of range; kept {} ms",
                part.device, part.restore.trim_ms, f.trim_ms
            ));
        }
        let mut patch = match f.chain_patch.take() {
            Some(Value::Object(m)) => m,
            _ => serde_json::Map::new(),
        };
        match &part.restore.convolution {
            Some(v) => {
                let v = valid_items(v, &part.device, &mut warnings);
                match v {
                    Some(v) => patch.insert("convolution".into(), v),
                    None => patch.remove("convolution"),
                };
            }
            None => {
                patch.remove("convolution");
            }
        }
        f.chain_patch = follower_chain::normalise(Some(Value::Object(patch)));
    }
    normalize(cfg);
    Some(warnings)
}

/// A saved patch `convolution` with the items whose IR files are gone or
/// unreadable left out (warned). `None`: nothing valid is left (the key
/// goes: the follower follows chain A's convolution).
fn valid_items(v: &Value, device: &str, warnings: &mut Vec<String>) -> Option<Value> {
    let Value::Array(items) = v else {
        return Some(v.clone());
    };
    if items.is_empty() {
        return Some(v.clone());
    }
    let mut kept = Vec::new();
    for item in items {
        match serde_json::from_value::<ConvolutionConfig>(item.clone()) {
            Ok(c) => match ir_files_readable(&c) {
                Ok(()) => kept.push(item.clone()),
                Err(e) => warnings.push(format!(
                    "{device}: its convolution before the calibration is not put back: {e}"
                )),
            },
            Err(e) => warnings.push(format!(
                "{device}: its convolution before the calibration is not put back: {e}"
            )),
        }
    }
    (!kept.is_empty()).then_some(Value::Array(kept))
}

/// At start-up: a calibration whose IR files are not all readable is
/// dropped (unloaded, the followers' settings from before it put back
/// where valid), the rest of the config kept. Side B's own calibration
/// (`ab.calibration_b`) is dropped the same way when its master's IRs
/// are unreadable. The warnings say why.
pub fn drop_if_unreadable(cfg: &mut EngineConfig) -> Vec<String> {
    let mut warnings = Vec::new();
    if let Some(cal) = &cfg.calibration {
        match check_files(cal) {
            Ok(()) => {
                warnings.extend(
                    cal.followers
                        .iter()
                        .filter(|p| p.removed.is_some())
                        .filter_map(|p| ir_files_readable(&p.item).err())
                        .map(|e| {
                            format!("a removed room-calibration part is waiting for its IR: {e}")
                        }),
                );
            }
            Err(e) => {
                let label = cal.label.clone();
                warnings.push(format!(
                    "the room calibration {label:?} is not loaded: {e}; load it again once its files are back"
                ));
                warnings.extend(uninstall(cfg).unwrap_or_default());
            }
        }
    }
    let dropped_b = cfg
        .ab
        .as_ref()
        .and_then(|ab| ab.calibration_b.as_ref())
        .and_then(|side| {
            side.master
                .as_ref()
                .and_then(|m| ir_files_readable(m).err())
        });
    if let Some(e) = dropped_b {
        warnings.push(format!(
            "the A/B side B room calibration is not loaded: {e}; load side B again once its files are back"
        ));
        if let Some(ab) = cfg.ab.as_mut() {
            ab.calibration_b = None;
        }
    }
    warnings
}

/// Put `item` in `list` where the calibration's item is (the first tagged
/// one), or at the end; every other tagged item goes. `None` removes them.
/// The copy placed is tagged, and plays only while the calibration is on
/// (`enabled`).
pub fn place(list: &mut Vec<ConvolutionConfig>, item: Option<&ConvolutionConfig>, enabled: bool) {
    let at = list.iter().position(|c| c.calibration);
    list.retain(|c| !c.calibration);
    if let Some(item) = item {
        let mut item = item.clone();
        item.calibration = true;
        item.enabled = enabled;
        let at = at.unwrap_or(list.len()).min(list.len());
        list.insert(at, item);
    }
}

/// Keep the calibration's items where they belong, after any edit: chain
/// A's tagged item is the master part (none without one); each bundled
/// follower's patch `convolution` is its part; a tagged item anywhere else
/// goes. Chain A's copy (and B's, [`place_b`]) plays only while the
/// calibration is on; a follower's part always plays (off mutes the
/// follower). Side B is
/// placed by [`place_b`] once materialised.
pub fn normalize(cfg: &mut EngineConfig) {
    let cal = cfg.calibration.clone();
    let on = cal.as_ref().is_none_or(|c| c.enabled);
    place(
        &mut cfg.chain.convolution,
        cal.as_ref().and_then(|c| c.master.as_ref()),
        on,
    );
    for f in &mut cfg.outputs.followers {
        let part = cal.as_ref().and_then(|c| {
            c.followers
                .iter()
                .find(|p| p.removed.is_none() && p.device == f.device)
        });
        match part {
            Some(p) => {
                let mut item = p.item.clone();
                item.calibration = true;
                // A follower's part keeps playing while the calibration is
                // off: the follower is muted instead
                // (`muted_by_calibration`), so its chain never changes and
                // a sub never plays without its low-pass, not even while a
                // chain is rebuilt.
                let mut patch = match f.chain_patch.take() {
                    Some(Value::Object(m)) => m,
                    _ => serde_json::Map::new(),
                };
                patch.insert(
                    "convolution".into(),
                    serde_json::to_value(vec![item]).unwrap_or(Value::Null),
                );
                f.chain_patch = Some(Value::Object(patch));
            }
            None => strip_patch(f),
        }
    }
}

fn is_calibration_item(v: &Value) -> bool {
    v.get("calibration").and_then(Value::as_bool) == Some(true)
        || serde_json::from_value::<ConvolutionConfig>(v.clone()).is_ok_and(|c| c.calibration)
}

/// A follower outside the calibration keeps no tagged item in its patch (a
/// hand-edited config).
fn strip_patch(f: &mut FollowerConfig) {
    let Some(Value::Object(patch)) = f.chain_patch.as_mut() else {
        return;
    };
    let Some(Value::Array(list)) = patch.get_mut("convolution") else {
        return;
    };
    let before = list.len();
    list.retain(|v| !is_calibration_item(v));
    if list.len() != before && list.is_empty() {
        patch.remove("convolution");
        let p = f.chain_patch.take();
        f.chain_patch = follower_chain::normalise(p);
    }
}

/// Side B's convolution once materialised: B's own calibration
/// (`calibration_b`: another bundle's master part, or none), else chain
/// A's, in the place of the tagged item. B with its own bundle keeps that
/// item's state; B with A's calibration follows A's switch.
pub fn place_b(
    chain_b: &mut audivane_protocol::ChainConfig,
    cal: Option<&CalibrationConfig>,
    b: Option<&AbCalibration>,
) {
    let (item, on) = match b {
        Some(b) => (
            b.master.as_ref(),
            b.master.as_ref().is_none_or(|m| m.enabled),
        ),
        None => (
            cal.and_then(|c| c.master.as_ref()),
            cal.is_none_or(|c| c.enabled),
        ),
    };
    place(&mut chain_b.convolution, item, on);
}

/// Side B for `bundle_ab`: the bundle's master part (`None`: without a
/// calibration).
pub fn ab_side(loaded: Option<&Loaded>) -> AbCalibration {
    match loaded {
        Some(l) => AbCalibration {
            path: Some(l.calibration.path.clone()),
            label: Some(l.calibration.label.clone()),
            master: l.calibration.master.clone(),
        },
        None => AbCalibration::default(),
    }
}

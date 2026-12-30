//! Binding calibration parts to physical outputs through replacement and rejoin.

use super::{lead, manifest::same_matrix};
use crate::control::device_identity;
use audivane_protocol::ipc::{
    CalibrationConfig, CalibrationFollower, CalibrationRemoved, CalibrationRestore, DeviceIdentity,
    EngineConfig,
};

/// Resolve saved manifest slots before consulting ALSA names and check
/// that the new bundle fits the outputs. The slot identifies the previous
/// part, and its binding identifies the DAC even when another card now
/// has that name.
pub fn bind_replacement(
    cal: &mut CalibrationConfig,
    cfg: &EngineConfig,
    cards: &[crate::platform::devices::CardFacts],
) -> Result<(), String> {
    let Some(old) = cfg.calibration.as_ref() else {
        return check_install_outputs(cal, &cfg.device);
    };
    fn binding<'a>(
        cfg: &'a EngineConfig,
        part: &'a CalibrationFollower,
    ) -> Option<&'a DeviceIdentity> {
        if let Some(removed) = &part.removed {
            removed.identity.as_ref()
        } else {
            cfg.outputs
                .followers
                .iter()
                .find(|f| f.device == part.device)
                .and_then(|f| f.identity.as_ref())
        }
    }

    let mut selected = Vec::with_capacity(cal.followers.len());
    let mut carried = Vec::new();
    let mut unmatched_slot = false;
    for part in &cal.followers {
        let mut matches: Vec<_> = old
            .followers
            .iter()
            .enumerate()
            .filter(|(_, previous)| match previous.manifest_device.as_deref() {
                // A Windows name may have resolved to a different id since
                // installation. Match the original slot before the new id.
                Some(slot) => slot == part.manifest_device.as_deref().unwrap_or(&part.device),
                // A same-file reload can recover a slot even if the
                // original manifest was unavailable at startup.
                None => cal.path == old.path && same_matrix(&previous.item, &part.item),
            })
            .collect();
        if matches.is_empty() {
            unmatched_slot = true;
            let identity = device_identity::identity_of(cards, &part.device);
            matches.extend(old.followers.iter().enumerate().filter(|(_, previous)| {
                match binding(cfg, previous) {
                    Some(saved) => identity
                        .as_ref()
                        .is_some_and(|id| same_endpoint(&previous.device, saved, &part.device, id)),
                    None => previous.device == part.device,
                }
            }));
        }
        match matches.as_slice() {
            [] => selected.push(None),
            [(index, previous)] if !carried.contains(index) => {
                carried.push(*index);
                selected.push(Some(*previous));
            }
            _ => {
                return Err(format!(
                    "{}: ambiguous saved calibration binding",
                    part.device
                ));
            }
        }
    }
    if unmatched_slot
        && let Some((_, part)) = old.followers.iter().enumerate().find(|(index, part)| {
            part.manifest_device.is_none()
                && binding(cfg, part).is_some()
                && !carried.contains(index)
        })
    {
        return Err(format!(
            "cannot resolve an older calibration binding to this manifest: {}",
            part.device
        ));
    }

    for (part, previous) in cal.followers.iter_mut().zip(selected) {
        if let Some(previous) = previous {
            part.removed.clone_from(&previous.removed);
            part.follow_on_rejoin = previous.follow_on_rejoin;
            // A Windows endpoint id is itself the binding: the part stays
            // on it even if the manifest's name now resolves elsewhere.
            if binding(cfg, previous).is_some()
                || part.removed.is_some()
                || device_identity::endpoints::is_endpoint_id(&previous.device)
            {
                part.device.clone_from(&previous.device);
            }
            if part.removed.is_none()
                && let Some(saved) = binding(cfg, previous)
                && let Some(card) = device_identity::card_named(cards, &part.device)
                && !card
                    .identity()
                    .is_some_and(|id| same_endpoint(&previous.device, saved, &part.device, &id))
            {
                return Err(format!(
                    "{}: the calibrated DAC has moved. Reload after output reconciliation.",
                    part.device
                ));
            }
        }
    }
    check_install_outputs(cal, &cfg.device)
}

fn check_install_outputs(cal: &CalibrationConfig, main: &str) -> Result<(), String> {
    use device_identity::same_output;
    let mut installed: Vec<&str> = Vec::new();
    for part in cal.followers.iter().filter(|part| part.removed.is_none()) {
        let device = part.device.as_str();
        if same_output(device, main) {
            return Err(format!(
                "{device}: conflicting calibration output, the follower resolves to the main device"
            ));
        }
        if installed.iter().any(|d| same_output(d, device)) {
            return Err(format!("{device}: conflicting calibration output"));
        }
        installed.push(device);
    }
    Ok(())
}

/// Match a physical card and its PCM endpoint. A recycled ALSA name
/// cannot claim a part carrying another identity.
fn removed_matches(
    part: &CalibrationFollower,
    removed: &CalibrationRemoved,
    device: &str,
    identity: Option<&DeviceIdentity>,
) -> bool {
    let Some(old) = &removed.identity else {
        return part.device == device;
    };
    let Some(new) = identity else { return false };
    same_endpoint(&part.device, old, device, new)
}

fn same_endpoint(
    old_device: &str,
    old: &DeviceIdentity,
    device: &str,
    new: &DeviceIdentity,
) -> bool {
    old.usb_id == new.usb_id
        && match (&old.serial, &new.serial) {
            (Some(a), Some(b)) => a == b,
            (None, None) => old.port.is_some() && old.port == new.port,
            _ => false,
        }
        && device_identity::renamed(old_device, "USB") == device_identity::renamed(device, "USB")
}

/// Follow explicit slot removals and additions after the daemon has filled
/// the devices' identities. Existing slots can edit their saved patch.
pub fn follow_edits(old: &EngineConfig, cfg: &mut EngineConfig) -> Result<(), String> {
    let Some(cal) = cfg.calibration.as_mut() else {
        return Ok(());
    };
    let followers = &mut cfg.outputs.followers;
    for part in cal.followers.iter_mut().filter(|p| p.removed.is_none()) {
        let Some(f) = followers.iter().find(|f| f.device == part.device) else {
            let previous = old
                .outputs
                .followers
                .iter()
                .find(|f| f.device == part.device);
            let remember_level = part.restore.added || part.follow_on_rejoin;
            part.removed = Some(CalibrationRemoved {
                identity: previous.and_then(|f| f.identity.clone()),
                volume_db: previous.filter(|_| remember_level).map(|f| f.volume_db),
                follow_volume: previous.filter(|_| remember_level).map(|f| f.follow_volume),
                follow_ref_db: previous
                    .filter(|_| remember_level)
                    .and_then(|f| f.follow_ref_db),
            });
            if let Some(previous) = previous {
                part.trim_ms = previous.trim_ms;
            }
            part.restore = CalibrationRestore::default();
            continue;
        };
        let conv = f.chain_patch.as_ref().and_then(|p| p.get("convolution"));
        let mut item = part.item.clone();
        item.calibration = true;
        let ours = serde_json::to_value(vec![item]).ok();
        if conv != ours.as_ref() {
            part.restore.convolution = conv.cloned();
        }
    }

    for f in followers
        .iter_mut()
        .filter(|f| !old.outputs.followers.iter().any(|g| g.device == f.device))
    {
        if cal
            .followers
            .iter()
            .any(|p| p.removed.is_none() && p.device == f.device)
        {
            continue;
        }
        let mut matches = cal.followers.iter_mut().filter(|p| {
            p.removed
                .as_ref()
                .is_some_and(|removed| removed_matches(p, removed, &f.device, f.identity.as_ref()))
        });
        let Some(part) = matches.next() else { continue };
        if matches.next().is_some() {
            continue;
        }
        lead::check_rejoin(&part.item)?;
        let removed = part.removed.take().expect("matched a removed part");
        part.device.clone_from(&f.device);
        part.restore.trim_ms = f.trim_ms;
        part.restore.convolution = f
            .chain_patch
            .as_ref()
            .and_then(|p| p.get("convolution"))
            .cloned();
        f.trim_ms = part.trim_ms;
        if let Some(volume_db) = removed.volume_db {
            f.volume_db = volume_db;
        }
        if let Some(follow) = removed
            .follow_volume
            .or_else(|| removed.volume_db.map(|_| removed.follow_ref_db.is_some()))
        {
            part.follow_on_rejoin = true;
            f.follow_volume = follow;
            f.follow_ref_db = removed.follow_ref_db.filter(|_| follow);
        }
    }
    if cfg.outputs.max_followers < old.outputs.max_followers
        && let Err(err) = super::validate_follower_limit(cfg)
    {
        return Err(format!(
            "{err} To use the lower limit, disable the calibration first."
        ));
    }
    Ok(())
}

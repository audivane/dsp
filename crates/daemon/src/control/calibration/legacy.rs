//! Repairing saved manifest bindings and IR lead metadata at startup.

use super::{
    lead,
    manifest::{read, read_checked, same_matrix},
};
use audivane_protocol::ipc::EngineConfig;

/// Recover the original manifest slot from a unique matrix match in both
/// directions. The saved endpoint may already have been renamed by ALSA.
fn migrate_manifest_slots(cfg: &mut EngineConfig, warnings: &mut Vec<String>) -> bool {
    let Some(cal) = cfg.calibration.as_ref().filter(|cal| {
        cal.followers
            .iter()
            .any(|part| part.manifest_device.is_none())
    }) else {
        return false;
    };
    let saved = match read_checked(
        &cal.path.to_string_lossy(),
        cfg,
        crate::engine::DEFAULT_CHANNELS,
    ) {
        Ok(saved) => saved.calibration,
        Err(e) => {
            warnings.push(format!("could not recover older calibration bindings: {e}"));
            return false;
        }
    };
    let recovered: Vec<_> = cal
        .followers
        .iter()
        .enumerate()
        .map(|(i, part)| {
            if part.manifest_device.is_some() {
                return None;
            }
            let mut matches = saved
                .followers
                .iter()
                .filter(|source| same_matrix(&part.item, &source.item));
            let source = matches.next()?;
            let shared = cal.followers.iter().enumerate().any(|(j, other)| {
                i != j
                    && match other.manifest_device.as_deref() {
                        Some(slot) => slot == source.device,
                        None => same_matrix(&other.item, &source.item),
                    }
            });
            if shared || matches.next().is_some() {
                return None;
            }
            Some(source.device.clone())
        })
        .collect();
    let cal = cfg
        .calibration
        .as_mut()
        .expect("calibration being migrated");
    let mut changed = false;
    for (part, slot) in cal.followers.iter_mut().zip(recovered) {
        if part.manifest_device.is_some() {
            continue;
        }
        if let Some(slot) = slot {
            part.manifest_device = Some(slot);
            changed = true;
        } else {
            warnings.push(format!(
                "could not recover older calibration binding for {} from {}",
                part.device,
                cal.path.display()
            ));
        }
    }
    changed
}

/// Best-effort migration of manifest bindings and IR lead metadata.
pub fn prepare_legacy(cfg: &mut EngineConfig, warnings: &mut Vec<String>) -> bool {
    let mut changed = migrate_manifest_slots(cfg, warnings);
    if let Some(cal) = cfg.calibration.as_mut().filter(|cal| {
        cal.master
            .iter()
            .chain(cal.followers.iter().map(|p| &p.item))
            .any(lead::needs_prepare)
    }) {
        match lead::prepare(cal) {
            Ok(()) => changed = true,
            Err(e) => {
                warnings.push(format!(
                    "could not verify the room calibration's shared IR lead: {e}"
                ));
                changed |= lead::clear_cut(cal);
            }
        }
    }
    let old_b = cfg
        .ab
        .as_ref()
        .and_then(|ab| ab.calibration_b.as_ref())
        .filter(|b| b.master.as_ref().is_some_and(lead::needs_prepare));
    if let Some(old_b) = old_b {
        let original = old_b.master.as_ref().expect("filtered for the master item");
        let result = old_b
            .path
            .as_deref()
            .ok_or_else(|| "missing bundle path".to_string())
            .and_then(|path| {
                read(
                    &path.to_string_lossy(),
                    cfg,
                    crate::engine::DEFAULT_CHANNELS,
                )
            })
            .and_then(|loaded| {
                loaded
                    .calibration
                    .master
                    .filter(|master| same_matrix(master, original))
                    .ok_or_else(|| "the bundle's master matrix has changed".to_string())
            });
        let item = cfg
            .ab
            .as_mut()
            .and_then(|ab| ab.calibration_b.as_mut())
            .and_then(|b| b.master.as_mut())
            .expect("the side B item being migrated");
        match result {
            Ok(master) => {
                item.ir_lead = master.ir_lead;
                item.matrix = master.matrix;
                changed = true;
            }
            Err(e) => {
                warnings.push(format!("could not verify side B's shared IR lead: {e}"));
                changed |= item.ir_lead.take().is_some();
            }
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::{prepare_legacy, read, read_checked};
    use crate::control::calibration::{
        ab_side, lead,
        tests::{bundle, cfg, dir, manifest, write_ir},
    };
    use audivane_protocol::ipc::AbConfig;
    use std::path::Path;

    fn delayed_bundle(directory: &Path) -> String {
        let mut taps = vec![0.0; 1024];
        taps[500] = 0.25;
        write_ir(&directory.join("ll.wav"), 1, &taps);
        write_ir(&directory.join("rr.wav"), 1, &taps);
        write_ir(&directory.join("sub.wav"), 2, &taps);
        manifest(directory, bundle())
    }

    #[test]
    fn legacy_repair_recovers_the_manifest_slot_and_shared_ir_lead() {
        let directory = dir("legacy-slot-and-lead");
        let path = delayed_bundle(&directory);
        let mut config = cfg();
        let mut saved = read_checked(&path, &config, 2).unwrap().calibration;
        let renamed = "hw:CARD=USB_2,DEV=0";
        let slot = saved.followers[0].manifest_device.take().unwrap();
        saved.followers[0].device = renamed.into();
        config.calibration = Some(saved);

        let mut warnings = Vec::new();
        assert!(prepare_legacy(&mut config, &mut warnings));
        assert!(warnings.is_empty(), "{warnings:?}");
        let cal = config.calibration.as_ref().unwrap();
        let lead = lead::recorded(cal).unwrap();
        assert!(lead.frames > 0);
        let part = &cal.followers[0];
        assert_eq!(part.device, renamed);
        assert_eq!(part.manifest_device.as_deref(), Some(slot.as_str()));
        assert_eq!(part.item.ir_lead, Some(lead));
        assert!(
            part.item
                .matrix
                .iter()
                .flatten()
                .all(|entry| entry.ir_digest.is_some())
        );
        assert!(!prepare_legacy(&mut config, &mut warnings));
        assert!(warnings.is_empty(), "{warnings:?}");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn legacy_repair_clears_side_b_lead_when_its_matrix_differs_from_the_manifest() {
        let directory = dir("legacy-side-b-matrix");
        let path = delayed_bundle(&directory);
        let mut config = cfg();
        let loaded = read(&path, &config, 2).unwrap();
        let mut side = ab_side(Some(&loaded));
        let item = side.master.as_mut().unwrap();
        assert!(item.ir_lead.unwrap().frames > 0);
        let entry = &mut item.matrix.as_mut().unwrap()[0];
        entry.gain_db = -3.0;
        entry.ir_digest = None;
        let matrix = item.matrix.clone();
        config.ab = Some(AbConfig {
            calibration_b: Some(side),
            ..AbConfig::chain(config.chain.clone())
        });

        let mut warnings = Vec::new();
        assert!(prepare_legacy(&mut config, &mut warnings));
        assert_eq!(
            warnings,
            ["could not verify side B's shared IR lead: the bundle's master matrix has changed"]
        );
        let item = config.ab.unwrap().calibration_b.unwrap().master.unwrap();
        assert!(item.ir_lead.is_none());
        assert_eq!(item.matrix, matrix);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

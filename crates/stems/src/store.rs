//! Installed models: one folder per model under the engine's data folder
//! (`stems/<id>/` with `stems-model.json` and its model files).

use crate::manifest::{MANIFEST_FILE, Manifest, check_id};
use audivane_protocol::ipc::StemsModelInfo;
use std::path::Path;

/// Pin the checksum list separately so an ONNX manifest cannot select
/// the native loader. The list pins both the directory and the payload.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NativeRecord {
    pub native_r48_sums: crate::manifest::FileEntry,
}

fn read_record(root: &Path, id: &str) -> Result<Vec<u8>, String> {
    check_id(id)?;
    crate::safe_fs::read(root, &format!("{id}/{MANIFEST_FILE}"), 4 << 20)
        .map_err(|_| format!("model {id} is not installed"))
}

/// Read an installed model's manifest (no graph or weights are read).
pub fn read(root: &Path, id: &str) -> Result<Manifest, String> {
    let bytes = read_record(root, id)?;
    let m: Manifest = if let Ok(record) = serde_json::from_slice::<NativeRecord>(&bytes) {
        let m = crate::bundled::managed_native(&root.join(id))?;
        if m.files[crate::bundled::SUMS_FILE] != record.native_r48_sums {
            return Err(format!("model {id}: checksum list changed"));
        }
        m
    } else {
        serde_json::from_slice(&bytes).map_err(|e| format!("model {id}: {e}"))?
    };
    if m.id != id {
        return Err(format!("model {id}: manifest names {}", m.id));
    }
    m.check().map_err(|e| format!("model {id}: {e}"))?;
    Ok(m)
}

/// Every installed model, best effort: unreadable ones are logged and
/// skipped; models with missing or resized files are listed with an
/// error.
pub fn list(root: &Path) -> Vec<StemsModelInfo> {
    let Ok(dir) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in dir.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !e.path().is_dir() {
            continue;
        }
        if crate::bundled::is_bundled_id(&name) {
            log::warn!("stems: skipping {name}: the name is reserved for bundled models");
            continue;
        }
        match read(root, &name) {
            Ok(m) => {
                let error = m.files.iter().find_map(|(f, entry)| {
                    match std::fs::metadata(root.join(&name).join(f)) {
                        Ok(meta) if meta.len() == entry.bytes => None,
                        _ => Some(format!("{f} is missing or changed; import the model again")),
                    }
                });
                out.push(info(&m, error));
            }
            // A native manifest is derived from the export. Keep a damaged
            // installation removable even when that derivation fails.
            Err(err)
                if read_record(root, &name)
                    .is_ok_and(|bytes| serde_json::from_slice::<NativeRecord>(&bytes).is_ok()) =>
            {
                out.push(StemsModelInfo {
                    id: name.clone(),
                    name: format!("Audivane Stems 1.0 ({name})"),
                    notice: String::new(),
                    layouts: Vec::new(),
                    stage1: "r48".into(),
                    alignment: 0,
                    sample_rate: 0,
                    bytes: 0,
                    bundled: false,
                    error: Some(format!("{err}; remove and import the model again")),
                });
            }
            Err(err) => log::warn!("stems: skipping {name}: {err}"),
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

pub fn info(m: &Manifest, error: Option<String>) -> StemsModelInfo {
    StemsModelInfo {
        id: m.id.clone(),
        name: m.name.clone(),
        notice: m.notice.clone(),
        layouts: m.layouts(),
        stage1: m.stage1_kind().into(),
        alignment: m.alignment,
        sample_rate: m.sample_rate,
        bytes: m.total_bytes(),
        bundled: false,
        error,
    }
}

/// Remove an installed model's folder.
pub fn remove(root: &Path, id: &str) -> Result<(), String> {
    check_id(id)?;
    let dir = root.join(id);
    if !dir.join(MANIFEST_FILE).is_file() {
        return Err(format!("model {id} is not installed"));
    }
    // Chromium OPFS does not implement directory rename. The WASI host
    // supports recursive deletion through the normal WASI filesystem calls.
    // Never copy the weights to a second directory just to delete them:
    // a full origin still needs to be able to free space.
    if cfg!(target_os = "wasi") {
        return std::fs::remove_dir_all(&dir).map_err(|e| format!("remove {id}: {e}"));
    }
    // Rename first so a half-removed folder is never listed.
    let gone = root.join(format!(".remove-{id}-{}", crate::process_id()));
    std::fs::rename(&dir, &gone).map_err(|e| format!("remove {id}: {e}"))?;
    std::fs::remove_dir_all(&gone).map_err(|e| format!("remove {id}: {e}"))
}

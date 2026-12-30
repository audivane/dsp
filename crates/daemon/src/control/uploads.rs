//! Uploaded files: what references them, the engine's listing and removal
//! path rules, and the order in which a removal renames before deleting.
//!
//! Uploads live in `<data>/files/<kind>/<name>`: files under `ir` and
//! `binaural`, and bundle folders under `room`. The engine decides use from
//! its current config (the chains it plays, A/B, followers, the loaded
//! calibration and its saved restores, side B's calibration) and from stored
//! presets. Path identity is shared with the web gateway
//! ([`audivane_platform::identity`]).

use crate::control::{ab_side, follower_chain, presets::PresetStore};
use audivane_platform::identity::{Named, canonical, canonical_dir, lexical};
use audivane_protocol::ipc::{
    EngineConfig, PresetPart, RpcError, UPLOAD_KINDS, UploadEntry, UploadKind, UploadUse,
    UploadUseKind, UploadsList,
};
use audivane_protocol::{ChainConfig, ConvolutionConfig};
use serde_json::Value;
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

mod snapshot;
pub(crate) use snapshot::{Reservations, regular_file};

pub use snapshot::{
    BundleMapping, SnapshotTracker, apply_bundle_mapping, migrate_startup, snapshot_ab_calibration,
    snapshot_bundle, snapshot_calibration, snapshot_chain, snapshot_config, snapshot_convolutions,
    snapshot_crossfeed, snapshot_file, snapshot_patch,
};

pub const REFUSED: &str = "That file is not in this box's uploads.";
pub const ALREADY_REMOVED: &str = "That file was already removed.";
pub const BUSY: &str = "A filter is still building. Try again in a moment.";

pub fn invalid(message: &str) -> RpcError {
    RpcError {
        code: RpcError::INVALID_PARAMS,
        message: message.into(),
    }
}

pub fn refused() -> RpcError {
    invalid(REFUSED)
}

pub fn already_removed() -> RpcError {
    invalid(ALREADY_REMOVED)
}

pub fn busy() -> RpcError {
    RpcError {
        code: RpcError::BAD_STATE,
        message: BUSY.into(),
    }
}

/// The uploads folder in the data directory.
pub fn default_root() -> PathBuf {
    audivane_platform::paths::data_dir()
        .map(|d| d.join("files"))
        .unwrap_or_else(|| PathBuf::from("files"))
}

fn use_convolution() -> UploadUse {
    UploadUse {
        kind: UploadUseKind::Convolution,
        detail: None,
    }
}

fn use_crossfeed() -> UploadUse {
    UploadUse {
        kind: UploadUseKind::Crossfeed,
        detail: None,
    }
}

fn use_ab_b() -> UploadUse {
    UploadUse {
        kind: UploadUseKind::AbB,
        detail: None,
    }
}

fn use_follower(device: &str) -> UploadUse {
    UploadUse {
        kind: UploadUseKind::Follower,
        detail: Some(device.to_string()),
    }
}

fn use_calibration() -> UploadUse {
    UploadUse {
        kind: UploadUseKind::Calibration,
        detail: None,
    }
}

fn use_calibration_b() -> UploadUse {
    UploadUse {
        kind: UploadUseKind::CalibrationB,
        detail: None,
    }
}

fn use_preset(name: &str) -> UploadUse {
    UploadUse {
        kind: UploadUseKind::Preset,
        detail: Some(name.to_string()),
    }
}

/// The visible name of a use (the engine's error message and the UI tags).
pub fn use_label(u: &UploadUse) -> String {
    match u.kind {
        UploadUseKind::Convolution => "Convolution".into(),
        UploadUseKind::Crossfeed => "Crossfeed".into(),
        UploadUseKind::AbB => "A/B side B".into(),
        UploadUseKind::Follower => {
            format!("Follower: {}", u.detail.as_deref().unwrap_or("?"))
        }
        UploadUseKind::Calibration => "Room calibration".into(),
        UploadUseKind::CalibrationB => "Room calibration (A/B side B)".into(),
        UploadUseKind::Preset => format!("Preset: {}", u.detail.as_deref().unwrap_or("?")),
    }
}

pub fn in_use(uses: &[UploadUse]) -> RpcError {
    let labels: Vec<String> = uses.iter().map(use_label).collect();
    RpcError {
        code: RpcError::BAD_STATE,
        message: format!("In use: {}", labels.join(", ")),
    }
}

fn push(out: &mut Vec<(PathBuf, UploadUse)>, path: &Path, u: &UploadUse) {
    if !path.as_os_str().is_empty() {
        out.push((path.to_path_buf(), u.clone()));
    }
}

fn push_conv(out: &mut Vec<(PathBuf, UploadUse)>, item: &ConvolutionConfig, u: &UploadUse) {
    push(out, &item.ir_path, u);
    for entry in item.matrix.iter().flatten() {
        push(out, &entry.ir_path, u);
    }
}

fn chain_refs(
    chain: &ChainConfig,
    out: &mut Vec<(PathBuf, UploadUse)>,
    conv: UploadUse,
    cross: UploadUse,
) {
    for item in &chain.convolution {
        push_conv(out, item, &conv);
    }
    if let Some(c) = &chain.crossfeed {
        push(out, &c.binaural_path, &cross);
    }
}

/// A saved calibration patch `convolution` value: each item read as the
/// engine reads it back (an array item by item, anything else as the
/// list's own value).
fn restore_refs(value: &Value, out: &mut Vec<(PathBuf, UploadUse)>, u: &UploadUse) {
    match value {
        Value::Array(items) => {
            for item in items {
                if let Ok(c) = serde_json::from_value::<ConvolutionConfig>(item.clone()) {
                    push_conv(out, &c, u);
                }
            }
        }
        v => {
            let chain = serde_json::json!({ "convolution": v });
            if let Ok(c) = serde_json::from_value::<ChainConfig>(chain) {
                for item in &c.convolution {
                    push_conv(out, item, u);
                }
            }
        }
    }
}

/// Path-looking fields of a raw chain patch, for a hand-edited patch the
/// typed merge refuses: conservative, it still keeps every file it names.
fn raw_patch_refs(value: &Value, out: &mut Vec<(PathBuf, UploadUse)>, u: &UploadUse) {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                if matches!(k.as_str(), "ir_path" | "binaural_path") {
                    if let Value::String(s) = v
                        && !s.is_empty()
                    {
                        out.push((PathBuf::from(s), u.clone()));
                    }
                } else {
                    raw_patch_refs(v, out, u);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                raw_patch_refs(item, out, u);
            }
        }
        _ => {}
    }
}

/// Every file the engine's current configuration needs: chain A, the
/// materialized A/B side B and its own calibration, each follower's
/// materialized chain, the loaded calibration (manifest, master and follower
/// parts, and the saved restores of set-aside parts) and any conversion
/// references inside them. Presets are added by [`preset_files`].
pub fn referenced_files(cfg: &EngineConfig) -> Vec<(PathBuf, UploadUse)> {
    let mut out = Vec::new();
    chain_refs(&cfg.chain, &mut out, use_convolution(), use_crossfeed());

    if let Some(ab) = &cfg.ab {
        // The materialized chain is the one the engine plays. If it could
        // not be materialized (a hand-edited patch), the stored `chain_b`
        // and the raw patch are read instead.
        match ab_side::materialize(&cfg.chain, &ab.b) {
            Ok(chain) => chain_refs(&chain, &mut out, use_ab_b(), use_ab_b()),
            Err(_) => {
                chain_refs(&ab.chain_b, &mut out, use_ab_b(), use_ab_b());
                if let audivane_protocol::ipc::AbB::Patch(patch) = &ab.b {
                    raw_patch_refs(patch, &mut out, &use_ab_b());
                }
            }
        }
        if let Some(side) = &ab.calibration_b {
            let u = use_calibration_b();
            if let Some(path) = &side.path {
                push(&mut out, path, &u);
            }
            if let Some(master) = &side.master {
                push_conv(&mut out, master, &u);
            }
        }
    }

    for (i, f) in cfg.outputs.followers.iter().enumerate() {
        let u = use_follower(&f.device);
        match follower_chain::chain(cfg, f, i) {
            Ok(chain) => chain_refs(&chain, &mut out, u.clone(), u),
            Err(_) => {
                if let Some(patch) = &f.chain_patch {
                    raw_patch_refs(patch, &mut out, &u);
                }
            }
        }
    }

    if let Some(cal) = &cfg.calibration {
        let u = use_calibration();
        push(&mut out, &cal.path, &u);
        if let Some(master) = &cal.master {
            push_conv(&mut out, master, &u);
        }
        for part in &cal.followers {
            push_conv(&mut out, &part.item, &u);
            if let Some(restore) = &part.restore.convolution {
                restore_refs(restore, &mut out, &u);
            }
        }
    }

    out
}

/// Files named by stored presets, with the preset's name as use detail.
pub fn preset_files(store: &PresetStore) -> Vec<(PathBuf, UploadUse)> {
    let mut out = Vec::new();
    for preset in store.all_presets() {
        let covers = preset.covers();
        let u = use_preset(&preset.name);
        if covers.contains(&PresetPart::Convolution) {
            for item in &preset.chain.convolution {
                push_conv(&mut out, item, &u);
            }
        }
        if covers.contains(&PresetPart::Stereo)
            && let Some(c) = &preset.chain.crossfeed
        {
            push(&mut out, &c.binaural_path, &u);
        }
    }
    out
}

struct Matcher {
    use_: UploadUse,
    named: Named,
}

fn matchers(refs: &[(PathBuf, UploadUse)]) -> Vec<Matcher> {
    refs.iter()
        .map(|(path, use_)| {
            let text = path.to_string_lossy().into_owned();
            Matcher {
                use_: use_.clone(),
                named: Named::new(&HashSet::from([text])),
            }
        })
        .collect()
}

/// The uses of any of `files`, deduplicated in reference order.
pub fn uses_for_files(files: &[PathBuf], refs: &[(PathBuf, UploadUse)]) -> Vec<UploadUse> {
    let matchers = matchers(refs);
    let mut out = Vec::new();
    for m in &matchers {
        if files.iter().any(|f| m.named.names(f)) && !out.contains(&m.use_) {
            out.push(m.use_.clone());
        }
    }
    out
}

fn plain_dir(p: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(p) {
        Ok(m) => {
            if m.file_type().is_symlink() || !m.is_dir() {
                return Err(std::io::Error::other(format!(
                    "{} is a link or not a folder; the uploads folder must be a plain folder",
                    p.display()
                )));
            }
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn io_error(e: std::io::Error) -> RpcError {
    RpcError {
        code: RpcError::IO,
        message: format!("The uploads folder cannot be read: {e}"),
    }
}

/// Every path under `target`: the file itself, or every file in a room
/// bundle folder, without following links.
pub fn target_files(target: &Path) -> Vec<PathBuf> {
    fn walk(p: &Path, out: &mut Vec<PathBuf>) {
        let Ok(meta) = std::fs::symlink_metadata(p) else {
            return;
        };
        if meta.is_dir() {
            if let Ok(entries) = std::fs::read_dir(p) {
                for e in entries.flatten() {
                    walk(&e.path(), out);
                }
            }
        } else {
            out.push(p.to_path_buf());
        }
    }
    let mut out = Vec::new();
    walk(target, &mut out);
    out
}

fn regular_files(dir: &Path) -> Vec<(PathBuf, u64)> {
    fn walk(p: &Path, out: &mut Vec<(PathBuf, u64)>) {
        let Ok(meta) = std::fs::symlink_metadata(p) else {
            return;
        };
        if meta.is_dir() {
            if let Ok(entries) = std::fs::read_dir(p) {
                for e in entries.flatten() {
                    walk(&e.path(), out);
                }
            }
        } else if meta.is_file() {
            out.push((p.to_path_buf(), meta.len()));
        }
    }
    let mut out = Vec::new();
    walk(dir, &mut out);
    out
}

fn bundle_label(folder: &Path) -> Option<String> {
    let text = regular_file(&folder.join("bundle.json"))
        .and_then(std::io::read_to_string)
        .ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let label = value.get("label")?.as_str()?.trim();
    (!label.is_empty()).then(|| label.to_string())
}

/// List the finished uploads under `root`. `refs` is the current
/// configuration plus presets. The root and kind folders are checked to be
/// plain folders; a missing kind folder is simply empty.
pub fn list_uploads(
    configured_root: &Path,
    refs: &[(PathBuf, UploadUse)],
) -> Result<UploadsList, RpcError> {
    let configured = configured_root;
    if plain_dir(configured).map_err(io_error)? {
        // canonical_dir resolves a parent link too; the folder itself is
        // checked above.
    }
    let root = canonical_dir(configured);
    let mut entries = Vec::new();
    for kind in UploadKind::ALL {
        let dir = root.join(kind.name());
        if !plain_dir(&dir).map_err(io_error)? {
            continue;
        }
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in read.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || name.ends_with(".part") {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            match kind {
                UploadKind::Ir | UploadKind::Binaural => {
                    if !meta.is_file() {
                        continue;
                    }
                    let uses = uses_for_files(std::slice::from_ref(&p), refs);
                    entries.push(UploadEntry {
                        kind,
                        name,
                        path: p,
                        bytes: meta.len(),
                        files: 1,
                        label: None,
                        uses,
                    });
                }
                UploadKind::Room => {
                    if !meta.is_dir() {
                        continue;
                    }
                    let files = regular_files(&p);
                    let bytes = files.iter().map(|(_, n)| *n).sum();
                    let paths: Vec<PathBuf> = files.into_iter().map(|(p, _)| p).collect();
                    let uses = uses_for_files(&paths, refs);
                    entries.push(UploadEntry {
                        kind,
                        name,
                        path: p.clone(),
                        bytes,
                        files: paths.len().min(u32::MAX as usize) as u32,
                        label: bundle_label(&p),
                        uses,
                    });
                }
            }
        }
    }
    entries.sort_by(|a, b| {
        (a.kind.name(), a.name.to_lowercase()).cmp(&(b.kind.name(), b.name.to_lowercase()))
    });
    Ok(UploadsList {
        folder: root,
        entries,
    })
}

fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

fn relative_to_root(p: &Path, root: &Path, configured: &Path) -> Option<(PathBuf, PathBuf)> {
    let np = normalize(p);
    for base in [root, configured] {
        let rl = lexical(base);
        if lexical(&np).starts_with(&rl) {
            let skip = rl.components().count();
            let rel: PathBuf = np.components().skip(skip).collect();
            return Some((rel, base.to_path_buf()));
        }
    }
    None
}

/// A checked path in the uploads folder.
pub enum CheckedTarget {
    /// The canonical target exists and is a plain file or room bundle folder.
    Target { path: PathBuf, kind: UploadKind },
    /// The path has the uploads shape but nothing is there.
    AlreadyRemoved,
}

/// The engine's removal path rule: only `<data>/files/<kind>/<name>` after
/// canonicalisation, no hidden names, no links on the way, a file only in
/// `ir`/`binaural` and a folder only in `room` (a file inside a bundle is
/// refused). A missing path with that shape is `AlreadyRemoved`.
pub fn check_removal_path(configured_root: &Path, raw: &str) -> Result<CheckedTarget, RpcError> {
    if raw.contains('\0') {
        return Err(refused());
    }
    let p = Path::new(raw);
    if !p.is_absolute() {
        return Err(refused());
    }
    // The root and its parent must be plain folders; the root itself must
    // not be a link.
    match std::fs::symlink_metadata(configured_root) {
        Ok(m) => {
            if m.file_type().is_symlink() || !m.is_dir() {
                return Err(refused());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(refused()),
    }
    let root = canonical_dir(configured_root);
    let Some((rel, base)) = relative_to_root(p, &root, configured_root) else {
        return Err(refused());
    };
    let parts: Vec<OsString> = rel
        .components()
        .map(|c| match c {
            Component::Normal(name) => Some(name.to_os_string()),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(refused)?;
    if parts.len() != 2 {
        return Err(refused());
    }
    let hidden = |name: &OsString| name.to_string_lossy().starts_with('.');
    // A `.part` file is an upload or hand copy still being written, hidden
    // from the listing, so it cannot be removed either.
    let partial = parts[1].to_string_lossy().ends_with(".part");
    if hidden(&parts[0]) || hidden(&parts[1]) || partial {
        return Err(refused());
    }
    let kind_name = parts[0].to_string_lossy();
    let Some(kind) = UploadKind::from_name(&kind_name) else {
        return Err(refused());
    };
    if !UPLOAD_KINDS.contains(&kind_name.as_ref()) {
        return Err(refused());
    }
    let kind_dir = base.join(&parts[0]);
    match std::fs::symlink_metadata(&kind_dir) {
        Ok(m) => {
            if m.file_type().is_symlink() || !m.is_dir() {
                return Err(refused());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(CheckedTarget::AlreadyRemoved);
        }
        Err(_) => return Err(refused()),
    }
    let target = kind_dir.join(&parts[1]);
    match std::fs::symlink_metadata(&target) {
        Ok(m) => {
            if m.file_type().is_symlink() {
                return Err(refused());
            }
            match kind {
                UploadKind::Room if !m.is_dir() => return Err(refused()),
                UploadKind::Room => {}
                _ if !m.is_file() => return Err(refused()),
                _ => {}
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(CheckedTarget::AlreadyRemoved);
        }
        Err(_) => return Err(refused()),
    }
    // Resolve the canonical spelling after the link checks.
    let canon = canonical(&target).ok_or_else(refused)?;
    let root_canon = canonical(&root).ok_or_else(refused)?;
    let rel_canon = canon.strip_prefix(&root_canon).map_err(|_| refused())?;
    let names: Vec<_> = rel_canon
        .components()
        .filter_map(|c| match c {
            Component::Normal(n) => Some(n.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if names.len() != 2 || names[0] != kind_name || names[1].starts_with('.') || names[1].is_empty()
    {
        return Err(refused());
    }
    Ok(CheckedTarget::Target { path: canon, kind })
}

/// Delete a file, link or folder tree without following links. Folders go
/// through `remove_dir_all`, which never follows a link or junction inside
/// the tree and is hardened against one swapped in during the walk.
pub fn remove_any(p: &Path) -> std::io::Result<()> {
    let meta = match std::fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if meta.is_dir() {
        return std::fs::remove_dir_all(p);
    }
    match std::fs::remove_file(p) {
        // A Windows directory link or junction is removed as a folder.
        Err(e) if cfg!(windows) && meta.file_type().is_symlink() => {
            std::fs::remove_dir(p).map_err(|_| e)
        }
        other => other,
    }
}

/// Delete leftover `.removing-*` entries at the uploads folder root. Called
/// at start and after each removal.
pub fn clean_removing(configured_root: &Path) {
    match std::fs::symlink_metadata(configured_root) {
        Ok(m) if !m.file_type().is_symlink() && m.is_dir() => {}
        _ => return,
    }
    let Ok(entries) = std::fs::read_dir(configured_root) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        if !name.to_string_lossy().starts_with(".removing-") {
            continue;
        }
        let p = e.path();
        if let Err(err) = remove_any(&p) {
            log::warn!("cannot delete {}: {err}", p.display());
        }
    }
}

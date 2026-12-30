//! Snapshotting external files into the uploads folder.
//!
//! A path a caller names may live anywhere on disk (or be a link). Once an
//! edit commits, the daemon must not depend on that path staying put, so
//! the file's bytes are copied into `<uploads_root>/<kind>/` (a room bundle
//! into `<uploads_root>/room/<folder>/`) and the caller rewrites its path
//! to the copy. Files already plainly inside the uploads folder are left
//! unchanged, and identical content already there is reused (dedupe by
//! size and SHA-256 for files, by the sorted `(name, sha256)` list for
//! bundles), so reloading the same source does not duplicate it.
//!
//! Each tracker reserves all chosen targets until commit or rollback.
//! Only newly created targets are eligible for rollback, and only when
//! no other tracker, preset or current config needs them.

use super::{EngineConfig, UploadKind, invalid, remove_any};
use audivane_platform::identity::canonical_dir;
use audivane_protocol::ipc::{AbB, AbCalibration, CalibrationConfig, RpcError};
use audivane_protocol::{ChainConfig, ConvolutionConfig, CrossfeedConfig};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Last in lock order after chain_edit and mutation. Selection and reservation
/// are one operation, including when reusing an existing managed target.
pub(crate) type Reservations = Arc<Mutex<HashMap<PathBuf, usize>>>;

/// Files and folders created by one call's snapshotting, for rollback.
pub struct SnapshotTracker {
    root: PathBuf,
    created_files: Vec<PathBuf>,
    created_dirs: Vec<PathBuf>,
    /// Source (canonical) path to the managed copy chosen for it in this
    /// call, so a file named twice is copied once.
    cache: HashMap<(UploadKind, PathBuf), PathBuf>,
    reservations: Reservations,
    held: HashSet<PathBuf>,
}

impl Drop for SnapshotTracker {
    fn drop(&mut self) {
        let mut counts = self.reservations.lock().unwrap_or_else(|e| e.into_inner());
        for path in self.held.drain() {
            if let Some(n) = counts.get_mut(&path) {
                *n -= 1;
                if *n == 0 {
                    counts.remove(&path);
                }
            }
        }
    }
}

impl SnapshotTracker {
    fn reserve(&mut self, counts: &mut HashMap<PathBuf, usize>, path: &Path) {
        let target = canonical_dir(path);
        if self.held.insert(target.clone()) {
            *counts.entry(target).or_default() += 1;
        }
    }

    pub fn new(root: PathBuf) -> Self {
        Self::shared(root, Default::default())
    }

    pub(crate) fn shared(root: PathBuf, reservations: Reservations) -> Self {
        Self {
            reservations,
            held: HashSet::new(),
            root,
            created_files: Vec::new(),
            created_dirs: Vec::new(),
            cache: HashMap::new(),
        }
    }

    /// Remove the files and folders this call created that `referenced`
    /// does not name (a folder is kept while anything inside it is named).
    pub fn rollback(&mut self, referenced: &[PathBuf]) {
        let counts = self.reservations.lock().unwrap_or_else(|e| e.into_inner());
        let shared = |p: &Path| counts.get(&canonical_dir(p)).copied().unwrap_or_default() > 1;
        for dir in std::mem::take(&mut self.created_dirs) {
            if !shared(&dir)
                && !is_referenced(&dir, referenced)
                && let Err(e) = remove_any(&dir)
            {
                log::warn!("cannot delete {}: {e}", dir.display());
            }
        }
        for file in std::mem::take(&mut self.created_files) {
            if !shared(&file)
                && !is_referenced(&file, referenced)
                && let Err(e) = std::fs::remove_file(&file)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                log::warn!("cannot delete {}: {e}", file.display());
            }
        }
    }
}

fn is_referenced(path: &Path, referenced: &[PathBuf]) -> bool {
    let canon = std::fs::canonicalize(path).ok();
    referenced.iter().any(|r| {
        r == path
            || canon.as_ref().is_some_and(|c| {
                std::fs::canonicalize(r).is_ok_and(|rc| rc == *c || rc.starts_with(c))
            })
            || r.starts_with(path)
    })
}

fn bad(path: &Path, e: &std::io::Error) -> RpcError {
    invalid(&format!("{}: {e}", path.display()))
}

/// Create the uploads root and the named subfolders, refusing any that is
/// a link or not a folder. Returns the root in canonical form.
fn ensure_dirs(root: &Path, kinds: &[&str]) -> Result<PathBuf, RpcError> {
    let plain = |p: &Path| -> Result<(), RpcError> {
        match std::fs::symlink_metadata(p) {
            Ok(m) if m.file_type().is_symlink() || !m.is_dir() => Err(invalid(&format!(
                "{} is a link or not a folder; the uploads folder must be a plain folder",
                p.display()
            ))),
            Ok(_) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(bad(p, &e)),
            Err(e) => Err(bad(p, &e)),
        }
    };
    match std::fs::symlink_metadata(root) {
        Ok(_) => plain(root)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(root).map_err(|e| bad(root, &e))?;
        }
        Err(e) => return Err(bad(root, &e)),
    }
    for sub in std::iter::once(".daemon-partial").chain(kinds.iter().copied()) {
        let p = root.join(sub);
        match std::fs::symlink_metadata(&p) {
            Ok(_) => plain(&p)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => match std::fs::create_dir(&p) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => plain(&p)?,
                Err(e) => return Err(bad(&p, &e)),
            },
            Err(e) => return Err(bad(&p, &e)),
        }
    }
    Ok(canonical_dir(root))
}

fn canon_of(path: &Path) -> Result<PathBuf, RpcError> {
    audivane_platform::identity::canonical(path)
        .ok_or_else(|| invalid(&format!("{}: cannot resolve file", path.display())))
}

pub(crate) fn regular_file(path: &Path) -> std::io::Result<std::fs::File> {
    let check = |meta: std::fs::Metadata| {
        if meta.is_file() {
            Ok(())
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "expected a regular file",
            ))
        }
    };
    check(std::fs::metadata(path)?)?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    check(file.metadata()?)?;
    Ok(file)
}

fn sha256_of(p: &Path) -> Result<[u8; 32], RpcError> {
    let mut f = regular_file(p).map_err(|e| bad(p, &e))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf).map_err(|e| bad(p, &e))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().into())
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().into()
}

/// Copy `src` (links followed) to a fresh file at `dst`, hashing as it
/// goes and syncing before returning.
fn copy_to(src: &Path, dst: &Path) -> Result<(u64, [u8; 32]), RpcError> {
    let mut input = regular_file(src).map_err(|e| bad(src, &e))?;
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)
        .map_err(|e| bad(dst, &e))?;
    let mut h = Sha256::new();
    let mut total = 0u64;
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = input.read(&mut buf).map_err(|e| bad(src, &e))?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n]).map_err(|e| bad(dst, &e))?;
        h.update(&buf[..n]);
        total += n as u64;
    }
    out.sync_all().map_err(|e| bad(dst, &e))?;
    Ok((total, h.finalize().into()))
}

/// A safe file name from a source name: the last segment only, control
/// characters and separators replaced, no leading dot, never `.part`.
fn sanitize_file_name(raw: &str) -> String {
    let segment = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let cleaned: String = segment
        .chars()
        .map(|c| {
            if c.is_control() || c == '/' || c == '\\' {
                '_'
            } else {
                c
            }
        })
        .collect();
    let mut name = cleaned.trim_start_matches(['.', ' ']).to_string();
    if name.len() >= 5 && name.to_ascii_lowercase().ends_with(".part") {
        name.truncate(name.len() - 5);
    }
    let name = name.trim_end_matches(['.', ' ']);
    if name.is_empty() {
        return "upload".into();
    }
    let (stem, ext) = name
        .rfind('.')
        .filter(|i| name.len() - i <= 196)
        .map_or((name, ""), |i| name.split_at(i));
    let limit = 200 - ext.len() - usize::from(is_reserved_name(name));
    let stem = &stem[..stem.floor_char_boundary(limit)];
    let mut name = format!("{}{ext}", stem.trim_end_matches(['.', ' ']));
    if is_reserved_name(&name) {
        name.insert(0, '_');
    }
    name
}

fn numbered_name(base: &str, n: usize) -> String {
    if n <= 1 {
        return base.to_owned();
    }
    match base.rsplit_once('.') {
        Some((stem, ext)) => format!("{stem} ({n}).{ext}"),
        None => format!("{base} ({n})"),
    }
}

/// A safe folder name from a bundle label (letters, digits, space, `.`,
/// `-`, `_`, `(`, `)`; others become `_`), as the web gateway makes one.
fn sanitize_label(label: &str) -> String {
    let cleaned: String = label
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '-' | '_' | '(' | ')') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut name: String = cleaned
        .trim_start_matches(['.', ' '])
        .chars()
        .take(100)
        .collect();
    name = name.trim_end_matches(['.', ' ']).to_string();
    if name.is_empty() || is_reserved_name(&name) {
        return "bundle".into();
    }
    name
}

fn is_reserved_name(name: &str) -> bool {
    let base = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    if matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let rest = base
        .strip_prefix("COM")
        .or_else(|| base.strip_prefix("LPT"));
    matches!(rest, Some(r) if r.len() == 1 && r.as_bytes()[0].is_ascii_digit() && r != "0")
}

fn bundle_folder_name(base: &str, n: usize) -> String {
    if n <= 1 {
        return base.to_string();
    }
    let suffix = format!(" ({n})");
    let room = 100usize.saturating_sub(suffix.chars().count());
    let stem: String = base.chars().take(room).collect();
    format!("{}{suffix}", stem.trim_end_matches([' ', '.']))
}

/// Move a file without replacing anything: `Ok(false)` when the target
/// was taken.
fn move_file_no_replace(from: &Path, to: &Path) -> std::io::Result<bool> {
    match rename_file_no_replace(from, to) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e),
    }
}

/// Move a folder without replacing anything: `Ok(false)` when taken.
fn move_dir_no_replace(from: &Path, to: &Path) -> std::io::Result<bool> {
    match rename_dir_no_replace(from, to) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(target_os = "linux")]
fn c_string(p: &Path) -> std::io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(p.as_os_str().as_bytes())
        .map_err(|_| std::io::ErrorKind::InvalidInput.into())
}

#[cfg(target_os = "linux")]
fn rename_no_replace_syscall(from: &Path, to: &Path) -> std::io::Result<()> {
    let (f, t) = (c_string(from)?, c_string(to)?);
    // SAFETY: both strings are NUL terminated and outlive the call.
    let r = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            f.as_ptr(),
            libc::AT_FDCWD,
            t.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if r == 0 {
        return Ok(());
    }
    Err(std::io::Error::last_os_error())
}

#[cfg(unix)]
fn rename_file_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    match rename_no_replace_syscall(from, to) {
        Err(e)
            if matches!(
                e.raw_os_error(),
                Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)
            ) => {}
        result => return result,
    }
    std::fs::hard_link(from, to)?;
    if let Err(e) = std::fs::remove_file(from) {
        log::warn!("cannot remove {}: {e}", from.display());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
use rename_no_replace_syscall as rename_dir_no_replace;

#[cfg(windows)]
fn rename_dir_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let (src, dst) = (wide(from), wide(to));
    // SAFETY: both paths remain live and NUL terminated throughout the call.
    if unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), 0) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", windows)))]
fn rename_dir_no_replace(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(not(unix))]
use rename_dir_no_replace as rename_file_no_replace;

fn is_plain_file(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
}

/// Snapshot one file into `<root>/<kind>/`, rewriting `path` in place.
/// An empty path stays empty.
pub fn snapshot_file(
    tracker: &mut SnapshotTracker,
    kind: UploadKind,
    path: &mut PathBuf,
) -> Result<(), RpcError> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    let shared = tracker.reservations.clone();
    let mut counts = shared.lock().unwrap_or_else(|e| e.into_inner());
    let canon = canon_of(path)?;
    let key = (kind, canon.clone());
    let kind = kind.name();
    if let Some(managed) = tracker.cache.get(&key) {
        *path = managed.clone();
        return Ok(());
    }
    let root = ensure_dirs(&tracker.root, &[kind])?;
    let kind_dir = root.join(kind);
    // Already a plain file directly in the kind folder: leave it.
    if is_plain_file(path) && canon.parent() == Some(kind_dir.as_path()) {
        *path = canon;
        tracker.reserve(&mut counts, path);
        tracker.cache.insert(key, path.clone());
        return Ok(());
    }
    let size = std::fs::metadata(&canon).map_err(|e| bad(path, &e))?.len();
    let sha = sha256_of(&canon)?;
    // Dedupe against the plain files already in the kind folder.
    if let Ok(entries) = std::fs::read_dir(&kind_dir) {
        for e in entries.flatten() {
            let p = e.path();
            let Ok(meta) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_file() || meta.len() != size {
                continue;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || name.to_ascii_lowercase().ends_with(".part") {
                continue;
            }
            if sha256_of(&p).ok() == Some(sha) {
                let managed = kind_dir.join(&name);
                tracker.reserve(&mut counts, &managed);
                tracker.cache.insert(key, managed.clone());
                *path = managed;
                return Ok(());
            }
        }
    }
    let part = root
        .join(".daemon-partial")
        .join(format!("{}.part", crate::control::id::fresh()));
    if let Err(e) = copy_to(&canon, &part) {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    let desired = sanitize_file_name(&canon.file_name().unwrap_or_default().to_string_lossy());
    for n in 1..10_000 {
        let candidate = kind_dir.join(numbered_name(&desired, n));
        if std::fs::symlink_metadata(&candidate).is_ok() {
            continue;
        }
        match move_file_no_replace(&part, &candidate) {
            Ok(true) => {
                tracker.created_files.push(candidate.clone());
                tracker.reserve(&mut counts, &candidate);
                tracker.cache.insert(key, candidate.clone());
                *path = candidate;
                return Ok(());
            }
            Ok(false) => continue,
            Err(e) => {
                let _ = std::fs::remove_file(&part);
                return Err(bad(path, &e));
            }
        }
    }
    let _ = std::fs::remove_file(&part);
    Err(invalid(&format!(
        "{}: too many files with that name",
        path.display()
    )))
}

/// Snapshot every convolution item's files (skipping the daemon's own
/// calibration items, whose paths it owns).
pub fn snapshot_convolutions(
    tracker: &mut SnapshotTracker,
    items: &mut [ConvolutionConfig],
) -> Result<(), RpcError> {
    snapshot_items(tracker, items, &[])
}

fn snapshot_items(
    tracker: &mut SnapshotTracker,
    items: &mut [ConvolutionConfig],
    old: &[ConvolutionConfig],
) -> Result<(), RpcError> {
    for (i, item) in items.iter_mut().enumerate() {
        if !item.calibration {
            snapshot_item(tracker, item, old.get(i))?;
        }
    }
    Ok(())
}

fn snapshot_changed(
    tracker: &mut SnapshotTracker,
    kind: UploadKind,
    path: &mut PathBuf,
    old: Option<&PathBuf>,
) -> Result<(), RpcError> {
    if old == Some(path)
        && let Err(e) = regular_file(path)
    {
        if e.kind() == std::io::ErrorKind::NotFound {
            return Ok(());
        }
        return Err(bad(path, &e));
    }
    snapshot_file(tracker, kind, path)
}

fn snapshot_item(
    tracker: &mut SnapshotTracker,
    item: &mut ConvolutionConfig,
    old: Option<&ConvolutionConfig>,
) -> Result<(), RpcError> {
    snapshot_changed(
        tracker,
        UploadKind::Ir,
        &mut item.ir_path,
        old.map(|c| &c.ir_path),
    )?;
    for (i, entry) in item.matrix.iter_mut().flatten().enumerate() {
        let previous = old
            .and_then(|c| c.matrix.as_ref()?.get(i))
            .map(|e| &e.ir_path);
        snapshot_changed(tracker, UploadKind::Ir, &mut entry.ir_path, previous)?;
    }
    Ok(())
}

pub fn snapshot_crossfeed(
    tracker: &mut SnapshotTracker,
    crossfeed: &mut Option<CrossfeedConfig>,
) -> Result<(), RpcError> {
    if let Some(c) = crossfeed.as_mut() {
        snapshot_file(tracker, UploadKind::Binaural, &mut c.binaural_path)?;
    }
    Ok(())
}

pub fn snapshot_chain(
    tracker: &mut SnapshotTracker,
    chain: &mut ChainConfig,
) -> Result<(), RpcError> {
    snapshot_convolutions(tracker, &mut chain.convolution)?;
    snapshot_crossfeed(tracker, &mut chain.crossfeed)
}

/// Rewrite the `ir_path`/`binaural_path` strings of a raw chain patch (or
/// follower patch) to their snapshots. An item tagged `calibration` is
/// the daemon's own; its paths are left alone.
pub fn snapshot_patch(tracker: &mut SnapshotTracker, value: &mut Value) -> Result<(), RpcError> {
    patch_against(tracker, value, None)
}

fn patch_against(
    tracker: &mut SnapshotTracker,
    value: &mut Value,
    old: Option<&Value>,
) -> Result<(), RpcError> {
    let err = |e: serde_json::Error| invalid(&e.to_string());
    if let Some(raw) = value.get_mut("convolution").filter(|v| !v.is_null()) {
        let mut items: Vec<ConvolutionConfig> = serde_json::from_value(raw.clone()).map_err(err)?;
        let before = items.clone();
        let previous: Vec<ConvolutionConfig> = old
            .and_then(|v| serde_json::from_value(v.get("convolution")?.clone()).ok())
            .unwrap_or_default();
        snapshot_items(tracker, &mut items, &previous)?;
        if items != before {
            *raw = serde_json::to_value(items).map_err(err)?;
        }
    }
    if let Some(raw) = value.get_mut("crossfeed").filter(|v| !v.is_null()) {
        // Object merge patches inherit omitted fields and may delete others
        // with null (for example `"width": null`), so read only the path.
        if raw.is_object() {
            if let Some(raw_path) = raw.get_mut("binaural_path").filter(|v| !v.is_null()) {
                let mut path: PathBuf = serde_json::from_value(raw_path.clone()).map_err(err)?;
                let previous = previous_binaural_path(old);
                snapshot_changed(tracker, UploadKind::Binaural, &mut path, previous.as_ref())?;
                *raw_path = serde_json::to_value(path).map_err(err)?;
            }
        } else {
            let mut c: CrossfeedConfig = serde_json::from_value(raw.clone()).map_err(err)?;
            let previous = previous_binaural_path(old);
            snapshot_changed(
                tracker,
                UploadKind::Binaural,
                &mut c.binaural_path,
                previous.as_ref(),
            )?;
            *raw = serde_json::to_value(c).map_err(err)?;
        }
    }
    Ok(())
}

fn previous_binaural_path(old: Option<&Value>) -> Option<PathBuf> {
    let raw = old?.get("crossfeed")?;
    if raw.is_object() {
        serde_json::from_value(raw.get("binaural_path")?.clone()).ok()
    } else {
        serde_json::from_value::<CrossfeedConfig>(raw.clone())
            .ok()
            .map(|c| c.binaural_path)
    }
}

pub struct BundleMapping {
    pub manifest: PathBuf,
    pub by_source: HashMap<PathBuf, PathBuf>,
}

pub fn apply_bundle_mapping(
    item: &mut ConvolutionConfig,
    mapping: &BundleMapping,
) -> Result<(), RpcError> {
    let rewrite = |path: &mut PathBuf| -> Result<(), RpcError> {
        if !path.as_os_str().is_empty() {
            *path = mapping
                .by_source
                .get(path)
                .cloned()
                .ok_or_else(|| invalid("missing bundle IR mapping"))?;
        }
        Ok(())
    };
    rewrite(&mut item.ir_path)?;
    for entry in item.matrix.iter_mut().flatten() {
        rewrite(&mut entry.ir_path)?;
    }
    Ok(())
}

fn conv_sources(items: &[&ConvolutionConfig]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for item in items {
        if !item.ir_path.as_os_str().is_empty() {
            out.push(item.ir_path.clone());
        }
        if let Some(matrix) = &item.matrix {
            for e in matrix {
                out.push(e.ir_path.clone());
            }
        }
    }
    out
}

/// Snapshot a calibration bundle: stage its IRs flat with a rewritten
/// manifest under `room/`, rewrite `*path` to the staged manifest and
/// return the mapping for the caller to apply to its items.
pub fn snapshot_bundle(
    tracker: &mut SnapshotTracker,
    path: &mut PathBuf,
    label: &str,
    item_sources: &[PathBuf],
) -> Result<BundleMapping, RpcError> {
    let shared = tracker.reservations.clone();
    let mut counts = shared.lock().unwrap_or_else(|e| e.into_inner());
    let manifest_canon = canon_of(path)?;
    let text = regular_file(&manifest_canon)
        .and_then(std::io::read_to_string)
        .map_err(|e| bad(path, &e))?;
    let mut manifest: Value = serde_json::from_str(&text).map_err(|e| bad(path, &serde_err(e)))?;
    let manifest_dir = path.parent().unwrap_or(Path::new(""));
    let mut ordered = Vec::new();
    let mut resolved = HashMap::new();
    let mut resolve = |source: PathBuf| -> Result<PathBuf, RpcError> {
        if let Some(c) = resolved.get(&source) {
            return Ok(PathBuf::clone(c));
        }
        let c = canon_of(&source)?;
        if !ordered.contains(&c) {
            ordered.push(c.clone());
        }
        resolved.insert(source, c.clone());
        Ok(c)
    };
    let mut entries = Vec::new();
    for device in manifest
        .get_mut("devices")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| invalid("missing bundle devices"))?
    {
        for entry in device
            .get_mut("matrix")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| invalid("missing bundle matrix"))?
        {
            let ir = entry
                .get("ir")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| invalid("missing bundle IR"))?;
            let c = resolve(manifest_dir.join(ir))?;
            entries.push((entry, c));
        }
    }
    for src in item_sources.iter().filter(|s| !s.as_os_str().is_empty()) {
        resolve(src.clone())?;
    }
    let root = ensure_dirs(&tracker.root, &["room"])?;
    let room_dir = root.join("room");
    if let Some(dir) = manifest_canon.parent()
        && dir.parent() == Some(room_dir.as_path())
        && is_plain_file(path)
        && resolved
            .iter()
            .all(|(src, c)| c.parent() == Some(dir) && is_plain_file(src))
        && entries.iter().all(|(e, _)| {
            e["ir"]
                .as_str()
                .is_some_and(|ir| Path::new(ir).file_name() == Some(ir.as_ref()))
        })
    {
        tracker.reserve(&mut counts, dir);
        *path = manifest_canon;
        return Ok(BundleMapping {
            manifest: path.clone(),
            by_source: resolved,
        });
    }

    // Flat staged names, disambiguating collisions between different files.
    let key = |name: &str| -> String {
        if cfg!(windows) {
            name.to_ascii_lowercase()
        } else {
            name.to_string()
        }
    };
    let mut used: HashSet<String> = HashSet::from([key("bundle.json")]);
    let mut staged_names: HashMap<PathBuf, String> = HashMap::new();
    for src in &ordered {
        let desired = sanitize_file_name(&src.file_name().unwrap_or_default().to_string_lossy());
        let mut n = 1;
        loop {
            let name = numbered_name(&desired, n);
            if used.insert(key(&name)) {
                staged_names.insert(src.clone(), name);
                break;
            }
            n += 1;
        }
    }

    for (entry, c) in entries {
        let name = staged_names
            .get(&c)
            .ok_or_else(|| invalid("missing bundle IR mapping"))?;
        entry["ir"] = Value::String(name.clone());
    }
    let mapping_for = |folder: &Path| BundleMapping {
        manifest: folder.join("bundle.json"),
        by_source: resolved
            .iter()
            .map(|(src, c)| (src.clone(), folder.join(&staged_names[c])))
            .collect(),
    };
    let staging = root
        .join(".daemon-partial")
        .join(crate::control::id::fresh());
    std::fs::create_dir(&staging).map_err(|e| bad(&staging, &e))?;
    let cleanup = |staging: &Path| {
        if let Err(e) = remove_any(staging) {
            log::warn!("cannot delete {}: {e}", staging.display());
        }
    };
    let mut staged: Vec<(String, [u8; 32])> = Vec::new();
    for src in &ordered {
        let name = &staged_names[src];
        match copy_to(src, &staging.join(name)) {
            Ok((_, sha)) => staged.push((name.clone(), sha)),
            Err(e) => {
                cleanup(&staging);
                return Err(e);
            }
        }
    }
    let manifest_bytes = match serde_json::to_vec_pretty(&manifest) {
        Ok(mut b) => {
            b.push(b'\n');
            b
        }
        Err(e) => {
            cleanup(&staging);
            return Err(bad(path, &serde_err(e)));
        }
    };
    let staged_manifest = staging.join("bundle.json");
    if let Err(e) = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged_manifest)
        .and_then(|mut f| f.write_all(&manifest_bytes).and_then(|()| f.sync_all()))
    {
        cleanup(&staging);
        return Err(bad(&staged_manifest, &e));
    }
    staged.push(("bundle.json".into(), sha256_bytes(&manifest_bytes)));
    staged.sort();

    // Dedupe against the plain bundle folders already in `room/`.
    let stored = |dir: &Path| -> Option<Vec<(String, [u8; 32])>> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).ok()?.flatten() {
            let p = e.path();
            let m = std::fs::symlink_metadata(&p).ok()?;
            if m.file_type().is_symlink() || !m.is_file() {
                return None;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || name.to_ascii_lowercase().ends_with(".part") {
                return None;
            }
            out.push((name, sha256_of(&p).ok()?));
        }
        out.sort();
        Some(out)
    };
    let mut existing: Vec<(String, PathBuf)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&room_dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let Ok(m) = std::fs::symlink_metadata(e.path()) else {
                continue;
            };
            if m.file_type().is_symlink() || !m.is_dir() {
                continue;
            }
            existing.push((name, e.path()));
        }
    }
    existing.sort();
    for (_, folder) in &existing {
        if stored(folder).as_ref() == Some(&staged) {
            cleanup(&staging);
            tracker.reserve(&mut counts, folder);
            let mapping = mapping_for(folder);
            *path = mapping.manifest.clone();
            return Ok(mapping);
        }
    }

    // Place by one no-replace folder rename under the sanitized label.
    let base = sanitize_label(label);
    for n in 1..10_000 {
        let name = bundle_folder_name(&base, n);
        let candidate = room_dir.join(&name);
        if std::fs::symlink_metadata(&candidate).is_ok() {
            continue;
        }
        match move_dir_no_replace(&staging, &candidate) {
            Ok(true) => {
                tracker.created_dirs.push(candidate.clone());
                tracker.reserve(&mut counts, &candidate);
                let mapping = mapping_for(&candidate);
                *path = mapping.manifest.clone();
                return Ok(mapping);
            }
            Ok(false) => continue,
            Err(e) => {
                cleanup(&staging);
                return Err(bad(path, &e));
            }
        }
    }
    cleanup(&staging);
    Err(invalid(&format!(
        "{}: too many folders with that name",
        path.display()
    )))
}

fn serde_err(e: serde_json::Error) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, e)
}

/// Snapshot a loaded calibration (its manifest and every part's IRs).
pub fn snapshot_calibration(
    tracker: &mut SnapshotTracker,
    cal: &mut CalibrationConfig,
) -> Result<(), RpcError> {
    let items: Vec<&ConvolutionConfig> = cal
        .master
        .iter()
        .chain(cal.followers.iter().map(|p| &p.item))
        .collect();
    let sources = conv_sources(&items);
    let mapping = snapshot_bundle(tracker, &mut cal.path, &cal.label.clone(), &sources)?;
    if let Some(master) = cal.master.as_mut() {
        apply_bundle_mapping(master, &mapping)?;
    }
    for part in cal.followers.iter_mut() {
        apply_bundle_mapping(&mut part.item, &mapping)?;
    }
    Ok(())
}

/// Snapshot side B's own calibration (its bundle and master part). With
/// no bundle path, the master's files snapshot as ordinary IRs.
pub fn snapshot_ab_calibration(
    tracker: &mut SnapshotTracker,
    side: &mut AbCalibration,
) -> Result<(), RpcError> {
    if let Some(path) = side.path.as_mut().filter(|p| !p.as_os_str().is_empty()) {
        let sources = conv_sources(&side.master.iter().collect::<Vec<_>>());
        let mapping = snapshot_bundle(
            tracker,
            path,
            side.label.as_deref().unwrap_or("bundle"),
            &sources,
        )?;
        if let Some(master) = &mut side.master {
            apply_bundle_mapping(master, &mapping)?;
        }
    } else if let Some(master) = &mut side.master {
        snapshot_item(tracker, master, None)?;
    }
    Ok(())
}

fn chain_against(
    tracker: &mut SnapshotTracker,
    chain: &mut ChainConfig,
    old: Option<&ChainConfig>,
) -> Result<(), RpcError> {
    snapshot_items(
        tracker,
        &mut chain.convolution,
        old.map_or(&[], |c| c.convolution.as_slice()),
    )?;
    if let Some(c) = &mut chain.crossfeed {
        snapshot_changed(
            tracker,
            UploadKind::Binaural,
            &mut c.binaural_path,
            old.and_then(|c| c.crossfeed.as_ref())
                .map(|c| &c.binaural_path),
        )?;
    }
    Ok(())
}

fn bundle_has_missing_file(path: &Path, item_sources: &[PathBuf]) -> Result<bool, RpcError> {
    let mut missing = false;
    let text = match regular_file(path).and_then(std::io::read_to_string) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            missing = true;
            None
        }
        Err(e) => return Err(bad(path, &e)),
    };
    if let Some(text) = text {
        if let Ok(manifest) = serde_json::from_str::<Value>(&text)
            && let Some(devices) = manifest.get("devices").and_then(Value::as_array)
        {
            let manifest_dir = path.parent().unwrap_or(Path::new(""));
            for device in devices {
                let Some(matrix) = device.get("matrix").and_then(Value::as_array) else {
                    missing = true;
                    continue;
                };
                for entry in matrix {
                    let Some(ir) = entry
                        .get("ir")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    else {
                        missing = true;
                        continue;
                    };
                    let ir_path = manifest_dir.join(ir);
                    match regular_file(&ir_path) {
                        Ok(_) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => missing = true,
                        Err(e) => return Err(bad(&ir_path, &e)),
                    }
                }
            }
        } else {
            missing = true;
        }
    }
    for src in item_sources.iter().filter(|s| !s.as_os_str().is_empty()) {
        match regular_file(src) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => missing = true,
            Err(e) => return Err(bad(src, &e)),
        }
    }
    Ok(missing)
}

fn snapshot_ab_side(
    tracker: &mut SnapshotTracker,
    side: &mut AbCalibration,
    previous: Option<&AbCalibration>,
) -> Result<(), RpcError> {
    let unchanged_manifest = previous.is_some_and(|prev| prev.path == side.path);
    let empty_manifest = side.path.as_ref().is_none_or(|p| p.as_os_str().is_empty());
    if empty_manifest {
        if let Some(master) = &mut side.master {
            snapshot_item(tracker, master, previous.and_then(|s| s.master.as_ref()))?;
        }
        return Ok(());
    }
    if unchanged_manifest {
        let sources = conv_sources(&side.master.iter().collect::<Vec<_>>());
        let path = side.path.as_deref().unwrap_or(Path::new(""));
        if bundle_has_missing_file(path, &sources)? {
            if let Some(master) = &mut side.master {
                snapshot_item(tracker, master, previous.and_then(|s| s.master.as_ref()))?;
            }
            return Ok(());
        }
    }
    snapshot_ab_calibration(tracker, side)
}

pub fn snapshot_config(
    tracker: &mut SnapshotTracker,
    cfg: &mut EngineConfig,
    current: &EngineConfig,
) -> Result<(), RpcError> {
    chain_against(tracker, &mut cfg.chain, Some(&current.chain))?;
    if let Some(ab) = &mut cfg.ab {
        let old = current.ab.as_ref();
        match (&mut ab.b, old.map(|a| &a.b)) {
            (AbB::Patch(p), Some(AbB::Patch(prev))) => patch_against(tracker, p, Some(prev))?,
            (AbB::Chain(c), Some(AbB::Chain(prev))) => chain_against(tracker, c, Some(prev))?,
            (AbB::Patch(p), _) => snapshot_patch(tracker, p)?,
            (AbB::Chain(c), _) => snapshot_chain(tracker, c)?,
        }
        if let Some(side) = &mut ab.calibration_b {
            snapshot_ab_side(tracker, side, old.and_then(|a| a.calibration_b.as_ref()))?;
        }
    }
    for f in &mut cfg.outputs.followers {
        if let Some(patch) = &mut f.chain_patch {
            let old = current
                .outputs
                .followers
                .iter()
                .find(|o| o.device == f.device)
                .and_then(|o| o.chain_patch.as_ref());
            patch_against(tracker, patch, old)?;
        }
    }
    Ok(())
}

/// Run once before the real engine opens the config. Existing unavailable
/// files retain their usual validation and recovery behavior.
pub fn migrate_startup(cfg: &mut EngineConfig, root: &Path) -> bool {
    if std::fs::symlink_metadata(root).is_ok_and(|m| m.is_dir()) {
        let partial = root.join(".daemon-partial");
        if std::fs::symlink_metadata(&partial).is_ok_and(|m| m.is_dir())
            && let Err(e) = remove_any(&partial)
        {
            log::warn!("cannot clean {}: {e}", partial.display());
        }
    }
    let old = cfg.clone();
    let mut tracker = SnapshotTracker::new(root.to_owned());
    if let Err(e) = chain_against(&mut tracker, &mut cfg.chain, Some(&old.chain)) {
        log::warn!("cannot migrate chain uploads: {}", e.message);
    }
    if let Some(ab) = &mut cfg.ab {
        let old_ab = old.ab.as_ref();
        let ab_res = match (&mut ab.b, old_ab.map(|a| &a.b)) {
            (AbB::Patch(p), Some(AbB::Patch(prev))) => patch_against(&mut tracker, p, Some(prev)),
            (AbB::Chain(c), Some(AbB::Chain(prev))) => chain_against(&mut tracker, c, Some(prev)),
            (AbB::Patch(p), _) => snapshot_patch(&mut tracker, p),
            (AbB::Chain(c), _) => snapshot_chain(&mut tracker, c),
        };
        if let Err(e) = ab_res {
            log::warn!("cannot migrate A/B uploads: {}", e.message);
        }
        if let Some(side) = &mut ab.calibration_b
            && let Err(e) = snapshot_ab_side(
                &mut tracker,
                side,
                old_ab.and_then(|a| a.calibration_b.as_ref()),
            )
        {
            log::warn!("cannot migrate side B calibration: {}", e.message);
        }
    }
    for f in &mut cfg.outputs.followers {
        if let Some(patch) = &mut f.chain_patch {
            let prev = old
                .outputs
                .followers
                .iter()
                .find(|o| o.device == f.device)
                .and_then(|o| o.chain_patch.as_ref());
            if let Err(e) = patch_against(&mut tracker, patch, prev) {
                log::warn!(
                    "cannot migrate follower {} uploads: {}",
                    f.device,
                    e.message
                );
            }
        }
    }
    if let Some(cal) = &mut cfg.calibration {
        if let Err(e) = snapshot_calibration(&mut tracker, cal) {
            log::warn!("cannot migrate calibration bundle: {}", e.message);
            // A legacy config may still play its saved IRs after the manifest
            // or a removed follower's files have disappeared.
            for item in cal
                .master
                .iter_mut()
                .chain(cal.followers.iter_mut().map(|f| &mut f.item))
            {
                let previous = item.clone();
                if let Err(e) = snapshot_item(&mut tracker, item, Some(&previous)) {
                    log::warn!("cannot migrate calibration IR: {}", e.message);
                }
            }
        }
        for part in &mut cal.followers {
            if let Some(raw) = &mut part.restore.convolution {
                let mut patch = serde_json::json!({"convolution":raw});
                let previous = patch.clone();
                match patch_against(&mut tracker, &mut patch, Some(&previous)) {
                    Ok(()) => *raw = patch["convolution"].take(),
                    Err(e) => log::warn!("cannot migrate saved convolution: {}", e.message),
                }
            }
        }
    }
    if *cfg == old {
        return false;
    }
    crate::control::config::normalize_config(cfg);
    true
}

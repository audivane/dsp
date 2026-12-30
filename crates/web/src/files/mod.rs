//! Uploaded files and the path rule.
//!
//! Uploads live in `<data_dir>/files/<kind>/`, and unfinished ones in the
//! gateway's own `<data_dir>/files/.partial/`. A browser may name a file
//! path only when its canonical form is inside that folder, and then the
//! canonical form is what goes to the engine, or when the same string is
//! already in the engine config the gateway last saw and does not lie in
//! the uploads folder by its text.
//!
//! Finished uploads are listed and removed by the engine (`uploads_list`,
//! `uploads_remove`); the gateway proxies those calls and keeps only its
//! upload writing and fallback listing for an older engine.

mod paths;
mod rename;

#[cfg(test)]
mod tests;

#[cfg(feature = "stems")]
pub use paths::model_path_ok;
pub use paths::{
    SNIFF_LEN, Sniff, bundle_folder_name, bundle_ir_name_ok, check_path, check_typed, config_paths,
    content_ok, forward_paths, name_ok, raw_paths, request_paths, reserved_name, same_file_name,
    sanitize, sanitize_label, set_name_ok, sniff,
};
use rename::remove_dir_retrying;
pub use rename::{free_space, move_dir_no_replace, move_no_replace};

use audivane_dsp_ui::client::CallError;
use audivane_platform::identity::{Named, canonical, canonical_dir, lexical};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

pub const KINDS: [&str; 3] = audivane_protocol::ipc::UPLOAD_KINDS;
/// The folder of unfinished uploads, inside the uploads folder so the final
/// move stays on one file system. Hidden, so never listed or served.
pub const PARTIAL: &str = ".partial";
pub const REFUSED: &str = "That file is not in this box's uploads.";
const MAX_NAME: usize = 100;

/// Caps for one room bundle upload set.
pub const ROOM_SET_MAX_BYTES: u64 = 256 << 20;
pub const ROOM_WAV_MAX_BYTES: u64 = 128 << 20;
pub const ROOM_MANIFEST_MAX_BYTES: u64 = 1 << 20;
#[cfg(feature = "stems")]
/// Caps for one stem model upload set (the bundled model's graphs are about
/// 47 MB, the largest 15 MB).
pub const MODEL_SET_MAX_BYTES: u64 = 1 << 30;
#[cfg(feature = "stems")]
pub const MODEL_GRAPH_MAX_BYTES: u64 = 512 << 20;
#[cfg(feature = "stems")]
pub const MODEL_JSON_MAX_BYTES: u64 = 4 << 20;
pub const SET_MAX_FILES: usize = 64;
/// A set with no request for this long is abandoned.
pub const SET_IDLE: std::time::Duration = std::time::Duration::from_secs(120);

/// Size and space limits for uploads.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub ir: u64,
    pub binaural: u64,
    pub folder: u64,
    pub reserve: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            ir: 128 << 20,
            binaural: 256 << 20,
            folder: 4 << 30,
            reserve: 1 << 30,
        }
    }
}

impl Limits {
    pub fn cap(&self, kind: &str) -> u64 {
        if kind == "ir" { self.ir } else { self.binaural }
    }
}

fn refused() -> CallError {
    CallError {
        code: audivane_protocol::ipc::RpcError::INVALID_PARAMS,
        message: REFUSED.into(),
    }
}

pub struct Files {
    /// The uploads folder as configured. It and its kind folders must be
    /// plain folders, checked before anything in them is touched.
    configured: PathBuf,
    /// The uploads folder in canonical form, so every path handed out has
    /// one spelling.
    root: PathBuf,
    pub limits: Limits,
    /// Space promised to running uploads, by ticket.
    space: Arc<Mutex<Space>>,
    /// Held while a finished upload is matched against stored files and
    /// given its name, so two uploads never interleave there.
    publish: Mutex<()>,
    /// Staging folders of model sets whose engine import is still running:
    /// the partial cleaner leaves them alone.
    protected_sets: Mutex<HashSet<PathBuf>>,
}

#[derive(Default)]
struct Space {
    next: u64,
    held: HashMap<u64, Hold>,
}

struct Hold {
    want: u64,
    /// The upload's partial file, or a set's staging folder, once it has
    /// one.
    part: Option<PathBuf>,
}

/// One upload's promised space. Dropping it gives the promise back, so a
/// ticket nobody holds any more (a cancelled request, a worker whose
/// result was dropped) never keeps space.
pub struct Ticket {
    space: Arc<Mutex<Space>>,
    id: u64,
}

impl Ticket {
    /// The partial file or staging folder the upload writes: its bytes are
    /// already off the free space, so [`Files::reserve`] adds them back
    /// while the ticket is held.
    pub fn set_part(&self, part: PathBuf) {
        if let Some(h) = lock(&self.space).held.get_mut(&self.id) {
            h.part = Some(part);
        }
    }
}

/// Bytes of a regular file or of every regular file under a folder, without
/// following links.
fn path_bytes(p: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(p) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let mut total = 0u64;
    if let Ok(entries) = std::fs::read_dir(p) {
        for e in entries.flatten() {
            total = total.saturating_add(path_bytes(&e.path()));
        }
    }
    total
}

impl Drop for Ticket {
    fn drop(&mut self) {
        lock(&self.space).held.remove(&self.id);
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Why an upload cannot start.
#[derive(Debug)]
pub enum NoRoom {
    /// Over the folder cap or the free-space reserve.
    Full,
    Io(std::io::Error),
}

#[derive(Serialize, Debug, PartialEq)]
pub struct Entry {
    pub kind: &'static str,
    pub name: String,
    pub path: String,
    pub bytes: u64,
    pub in_use: bool,
}

fn is_part(p: &Path) -> bool {
    p.extension().and_then(|x| x.to_str()) == Some("part")
}

/// Refuse a folder that is a link or not a folder.
fn plain_dir(p: &Path) -> std::io::Result<()> {
    let m = std::fs::symlink_metadata(p)?;
    if m.file_type().is_symlink() || !m.is_dir() {
        return Err(std::io::Error::other(format!(
            "{} is a link or not a folder; the uploads folder must be a plain folder",
            p.display()
        )));
    }
    Ok(())
}

impl Files {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root: canonical_dir(&root),
            configured: root,
            limits: Limits::default(),
            space: Arc::default(),
            publish: Mutex::default(),
            protected_sets: Mutex::default(),
        }
    }

    fn free(&self) -> Option<u64> {
        free_space(&self.root)
    }

    fn lock_space(&self) -> MutexGuard<'_, Space> {
        lock(&self.space)
    }

    fn lock_publish(&self) -> MutexGuard<'_, ()> {
        lock(&self.publish)
    }

    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn kind_dir(&self, kind: &str) -> PathBuf {
        self.root.join(kind)
    }

    /// Where unfinished uploads are written.
    pub fn part_dir(&self) -> PathBuf {
        self.root.join(PARTIAL)
    }

    /// The configured folder, its kind folders and the partial folder, as
    /// configured.
    fn configured_dirs(&self) -> [PathBuf; 5] {
        let [a, b, c] = KINDS.map(|k| self.configured.join(k));
        [
            self.configured.clone(),
            a,
            b,
            c,
            self.configured.join(PARTIAL),
        ]
    }

    /// Create the folders. Refuses a folder that is a link or not a folder,
    /// checked before anything inside is created or resolved.
    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        for (i, dir) in self.configured_dirs().iter().enumerate() {
            match std::fs::symlink_metadata(dir) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if i == 0 {
                        std::fs::create_dir_all(dir)?;
                    } else {
                        std::fs::create_dir(dir)?;
                    }
                }
                _ => {}
            }
            plain_dir(dir)?;
        }
        Ok(())
    }

    /// Check that the configured folder and its kind folders are still
    /// plain folders, before anything in them is touched.
    pub fn check_dirs(&self) -> std::io::Result<()> {
        self.configured_dirs().iter().try_for_each(|d| plain_dir(d))
    }

    #[cfg(feature = "stems")]
    /// Keep a staging folder out of [`Self::clean_parts`] while a model
    /// import reads it.
    pub fn protect_set(&self, dir: &Path) {
        lock(&self.protected_sets).insert(dir.to_path_buf());
    }

    /// Stop protecting a staging folder.
    pub fn unprotect_set(&self, dir: &Path) {
        lock(&self.protected_sets).remove(dir);
    }

    /// The plain `set-*` staging folders directly under the partial folder.
    pub fn set_dirs(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Err(e) = self.check_dirs() {
            log::warn!("partial folders not listed: {e}");
            return out;
        }
        let Ok(entries) = std::fs::read_dir(self.part_dir()) else {
            return out;
        };
        for e in entries.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with("set-")
                && std::fs::symlink_metadata(&p)
                    .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
            {
                out.push(p);
            }
        }
        out
    }

    /// Delete partial uploads: all of them (`None`, at start) or those older
    /// than `age`. Regular files and our own `set-*` staging folders in the
    /// partial folder are touched; nothing in the kind folders is. A staging
    /// folder protected by [`Self::protect_set`] (a live model import) is
    /// left alone.
    pub fn clean_parts(&self, age: Option<Duration>) {
        self.clean_parts_inner(age, false);
    }

    /// [`Self::clean_parts`] leaving every `set-*` staging folder alone (at
    /// start while the engine may still be importing one).
    pub fn clean_parts_keep_sets(&self, age: Option<Duration>) {
        self.clean_parts_inner(age, true);
    }

    fn clean_parts_inner(&self, age: Option<Duration>, keep_sets: bool) {
        if let Err(e) = self.check_dirs() {
            log::warn!("partial uploads not cleaned: {e}");
            return;
        }
        let now = SystemTime::now();
        let Ok(entries) = std::fs::read_dir(self.part_dir()) else {
            return;
        };
        for e in entries.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            // Not followed: a link here is left alone.
            let Ok(meta) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            let old = |modified: Option<SystemTime>| match age {
                None => true,
                Some(age) => modified
                    .and_then(|m| now.duration_since(m).ok())
                    .is_some_and(|d| d >= age),
            };
            if meta.is_file() {
                if old(meta.modified().ok())
                    && let Err(err) = std::fs::remove_file(&p)
                {
                    log::warn!("cannot delete {}: {err}", p.display());
                }
            } else if !keep_sets
                && meta.is_dir()
                && !meta.file_type().is_symlink()
                && name.starts_with("set-")
                && !lock(&self.protected_sets).contains(&p)
                && old(latest_modified(&p, meta.modified().ok()))
                && let Err(err) = remove_dir_retrying(&p)
            {
                log::warn!("cannot delete {}: {err}", p.display());
            }
        }
    }

    /// Create the staging folder of an upload set under the partial folder.
    /// `None` when `id` is already taken.
    pub fn create_set_dir(&self, id: &str) -> std::io::Result<Option<PathBuf>> {
        self.ensure_dirs()?;
        let dir = self.part_dir().join(format!("set-{id}"));
        match std::fs::create_dir(&dir) {
            Ok(()) => Ok(Some(dir)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Remove an upload set's staging folder when it is still a plain
    /// folder directly under the partial folder.
    pub fn remove_set_dir(&self, dir: &Path) {
        if dir.parent() != Some(self.part_dir().as_path()) {
            return;
        }
        let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
            return;
        };
        if !name.starts_with("set-") {
            return;
        }
        if let Err(e) = self.check_dirs() {
            log::warn!("upload set not removed: {e}");
            return;
        }
        if std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
            && let Err(e) = remove_dir_retrying(dir)
        {
            log::warn!("cannot delete {}: {e}", dir.display());
        }
    }

    /// Remove one upload's partial file, when the folders are still plain
    /// folders and it is still a regular file in the partial folder. A
    /// folder replaced during the upload is left alone.
    pub fn remove_part(&self, part: &Path) {
        if part.parent() != Some(self.part_dir().as_path()) {
            return;
        }
        if let Err(e) = self.check_dirs() {
            log::warn!("partial upload not removed: {e}");
            return;
        }
        if std::fs::symlink_metadata(part).is_ok_and(|m| m.is_file())
            && let Err(e) = std::fs::remove_file(part)
        {
            log::warn!("cannot delete {}: {e}", part.display());
        }
    }

    /// Whether `p` lies in the uploads folder by its text alone (as
    /// configured or in canonical form), whatever is on the disk.
    fn under_root(&self, p: &str) -> bool {
        let p = lexical(Path::new(p));
        [&self.configured, &self.root]
            .into_iter()
            .any(|r| p.starts_with(lexical(r)))
    }

    /// The canonical form of `p` when that is a plain file inside the
    /// uploads folder with nothing hidden on the way. A link that leads
    /// out of the folder is resolved, so it is refused.
    pub fn inside(&self, p: &str) -> Option<PathBuf> {
        let path = Path::new(p);
        if !path.is_absolute() || p.contains('\0') || self.check_dirs().is_err() {
            return None;
        }
        let canon = canonical(path)?;
        let rel = canon.strip_prefix(&self.root).ok()?;
        let mut parts = 0;
        for c in rel.components() {
            let Component::Normal(name) = c else {
                return None;
            };
            if name.to_string_lossy().starts_with('.') {
                return None;
            }
            parts += 1;
        }
        let meta = std::fs::metadata(&canon).ok()?;
        (parts >= 1 && meta.is_file()).then_some(canon)
    }

    /// The path rule: the path to forward for one a browser names, or
    /// `None` when it is refused. A file inside the uploads folder goes in
    /// canonical form; a path the last config seen names goes as written,
    /// unless its text puts it in the uploads folder: such a path is judged
    /// by the folder rules alone, so a failed folder check refuses it.
    pub fn resolve(&self, p: &str, known: &HashSet<String>) -> Option<String> {
        if let Some(c) = self.inside(p).and_then(|c| c.to_str().map(str::to_owned)) {
            return Some(c);
        }
        if p.contains('\0') || self.under_root(p) {
            return None;
        }
        known.contains(p).then(|| p.to_string())
    }

    /// Bytes in the finished uploads (`.part` files in the kind folders are
    /// not the gateway's and not counted, as they are not listed). A room
    /// bundle counts all its files, and `.removing-*` entries at the uploads
    /// root count until the engine finishes deleting them.
    pub fn usage(&self) -> u64 {
        fn files_under(dir: &Path, skip_parts: bool, total: &mut u64) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for e in entries.flatten() {
                let p = e.path();
                let Ok(meta) = std::fs::symlink_metadata(&p) else {
                    continue;
                };
                if meta.is_dir() {
                    files_under(&p, skip_parts, total);
                } else if meta.is_file() && (!skip_parts || !is_part(&p)) {
                    *total = total.saturating_add(meta.len());
                }
            }
        }
        let mut total = 0;
        for kind in KINDS {
            files_under(&self.kind_dir(kind), true, &mut total);
        }
        if let Ok(entries) = std::fs::read_dir(&self.root) {
            for e in entries.flatten() {
                if !e.file_name().to_string_lossy().starts_with(".removing-") {
                    continue;
                }
                let p = e.path();
                let Ok(meta) = std::fs::symlink_metadata(&p) else {
                    continue;
                };
                if meta.is_dir() {
                    files_under(&p, false, &mut total);
                } else if meta.is_file() {
                    total = total.saturating_add(meta.len());
                }
            }
        }
        total
    }

    /// Promise `want` bytes to one upload, against the folder cap and the
    /// free-space reserve, counting what running uploads were promised. The
    /// promise goes back when the ticket is dropped or the upload is
    /// published.
    ///
    /// The partial files of running uploads are already off the free space,
    /// so they are added back before their promises are taken off. Only
    /// the files of held tickets count: a partial file left behind is
    /// just used space. Part sizes are read before the free space so a
    /// write in between only makes the answer stricter. Publication moves
    /// a file and drops its promise under the same lock, so the two are
    /// never both counted or both missed.
    pub fn reserve(&self, want: u64) -> Result<Ticket, NoRoom> {
        let mut space = self.lock_space();
        self.ensure_dirs().map_err(NoRoom::Io)?;
        let finished = self.usage();
        let parts: u64 = space
            .held
            .values()
            .filter_map(|h| Some(path_bytes(h.part.as_ref()?).min(h.want)))
            .sum();
        let free = self.free();
        let promised: u64 = space.held.values().map(|h| h.want).sum();
        let over_cap = finished.saturating_add(promised).saturating_add(want) > self.limits.folder;
        let over_disk = free.is_some_and(|f| {
            f.saturating_add(parts).saturating_sub(promised)
                < want.saturating_add(self.limits.reserve)
        });
        if over_cap || over_disk {
            return Err(NoRoom::Full);
        }
        space.next += 1;
        let id = space.next;
        space.held.insert(id, Hold { want, part: None });
        Ok(Ticket {
            space: self.space.clone(),
            id,
        })
    }

    /// Run a step that turns a promise into a finished file under the space
    /// lock; `Some` means it did, and the promise goes with it.
    fn settle<T>(
        &self,
        ticket: Option<&Ticket>,
        step: impl FnOnce() -> std::io::Result<Option<T>>,
    ) -> std::io::Result<Option<T>> {
        let mut space = self.lock_space();
        let r = step();
        if let (Ok(Some(_)), Some(t)) = (&r, ticket) {
            space.held.remove(&t.id);
        }
        r
    }

    /// The finished uploads. `known` is the config the gateway last saw,
    /// for `in_use`, which is information only.
    pub fn list(&self, known: &HashSet<String>) -> std::io::Result<Vec<Entry>> {
        self.check_dirs()?;
        let named = Named::new(known);
        let mut out = Vec::new();
        for kind in KINDS {
            let Ok(entries) = std::fs::read_dir(self.kind_dir(kind)) else {
                continue;
            };
            for e in entries.flatten() {
                let p = e.path();
                let Ok(meta) = std::fs::symlink_metadata(&p) else {
                    continue;
                };
                let name = e.file_name().to_string_lossy().into_owned();
                if !meta.is_file() || name.ends_with(".part") || name.starts_with('.') {
                    continue;
                }
                out.push(Entry {
                    kind,
                    in_use: named.names(&p),
                    path: p.to_string_lossy().into_owned(),
                    name,
                    bytes: meta.len(),
                });
            }
        }
        out.sort_by(|a, b| (a.kind, a.name.to_lowercase()).cmp(&(b.kind, b.name.to_lowercase())));
        Ok(out)
    }

    /// Move a finished partial file to its place: the existing file when one
    /// in the folder has the same content, else `name` or `name (2)` and so
    /// on. A taken name is never used, even when another upload takes it
    /// between the check and the move: the move fails and the next name is
    /// tried.
    ///
    /// The step that makes the file finished also gives back `ticket`'s
    /// promise, under the space lock.
    pub fn publish(
        &self,
        dir: &Path,
        part: &Path,
        name: &str,
        bytes: u64,
        sha: [u8; 32],
        ticket: Option<&Ticket>,
    ) -> std::io::Result<PathBuf> {
        let _publish = self.lock_publish();
        self.check_dirs()?;
        if !KINDS.into_iter().any(|k| dir == self.kind_dir(k)) {
            return Err(std::io::Error::other("not an uploads folder"));
        }
        if part.parent() != Some(self.part_dir().as_path()) {
            return Err(std::io::Error::other("not a partial upload"));
        }
        let same = |p: &Path| {
            std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file() && m.len() == bytes)
                && file_sha256(p).ok() == Some(sha)
        };
        for e in std::fs::read_dir(dir)?.flatten() {
            let p = e.path();
            if p == part || is_part(&p) {
                continue;
            }
            if same(&p) {
                let step = || std::fs::remove_file(part).map(|()| Some(p.clone()));
                if let Some(p) = self.settle(ticket, step)? {
                    return Ok(p);
                }
            }
        }
        let (stem, ext) = name.rsplit_once('.').unwrap_or((name, ""));
        for n in 1..10_000 {
            let file = if n == 1 {
                name.to_string()
            } else {
                format!("{stem} ({n}).{ext}")
            };
            let candidate = dir.join(&file);
            if std::fs::symlink_metadata(&candidate).is_ok() {
                continue;
            }
            let step = || Ok(move_no_replace(part, &candidate)?.then(|| candidate.clone()));
            if let Some(p) = self.settle(ticket, step)? {
                return Ok(p);
            }
        }
        Err(std::io::Error::other("too many files with that name"))
    }

    /// Place a finished room bundle staging folder under `room/` by one
    /// no-replace folder rename, named from the sanitized label (`name`,
    /// `name (2)` and so on). A set whose sorted file list matches a stored
    /// bundle returns that bundle and deletes the staging folder, after
    /// confirming the stored bundle still exists; if it vanished the staged
    /// set is placed instead. The step that places (or drops) the staging
    /// folder gives back `ticket`'s promise under the space lock.
    pub fn publish_room_bundle(
        &self,
        staging: &Path,
        files: &[(String, [u8; 32])],
        label: &str,
        ticket: Option<&Ticket>,
    ) -> std::io::Result<PlacedBundle> {
        self.publish_room_bundle_with_hook(staging, files, label, ticket, |_| {})
    }

    /// [`Files::publish_room_bundle`], with a test hook that runs on a dedupe
    /// hit before the stored bundle is confirmed to still exist.
    fn publish_room_bundle_with_hook(
        &self,
        staging: &Path,
        files: &[(String, [u8; 32])],
        label: &str,
        ticket: Option<&Ticket>,
        mut before_confirm: impl FnMut(&Path),
    ) -> std::io::Result<PlacedBundle> {
        let _publish = self.lock_publish();
        self.check_dirs()?;
        if staging.parent() != Some(self.part_dir().as_path()) {
            return Err(std::io::Error::other("not a partial upload set"));
        }
        let meta = std::fs::symlink_metadata(staging)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(std::io::Error::other("not a partial upload set"));
        }
        let room = self.kind_dir("room");
        let key = |name: &str| -> String {
            if cfg!(windows) {
                name.to_ascii_lowercase()
            } else {
                name.to_string()
            }
        };
        let mut want: Vec<(String, [u8; 32])> =
            files.iter().map(|(n, sha)| (key(n), *sha)).collect();
        want.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        let stored = |dir: &Path| -> Option<Vec<(String, [u8; 32])>> {
            let mut out = Vec::new();
            for e in std::fs::read_dir(dir).ok()?.flatten() {
                let p = e.path();
                let m = std::fs::symlink_metadata(&p).ok()?;
                if m.file_type().is_symlink() || !m.is_file() {
                    return None;
                }
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') || name.ends_with(".part") {
                    return None;
                }
                out.push((key(&name), file_sha256(&p).ok()?));
            }
            out.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
            Some(out)
        };
        let mut existing = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&room) {
            for e in entries.flatten() {
                let p = e.path();
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    continue;
                }
                let Ok(m) = std::fs::symlink_metadata(&p) else {
                    continue;
                };
                if m.file_type().is_symlink() || !m.is_dir() {
                    continue;
                }
                existing.push((name, p));
            }
        }
        existing.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, folder) in existing {
            let Some(have) = stored(&folder) else {
                continue;
            };
            if have == want {
                before_confirm(&folder);
                let keep = folder.clone();
                let step = || {
                    if !std::fs::symlink_metadata(&keep)
                        .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
                    {
                        return Ok(None);
                    }
                    remove_dir_retrying(staging)?;
                    Ok(Some(keep.clone()))
                };
                if let Some(folder) = self.settle(ticket, step)? {
                    return Ok(PlacedBundle { folder, name });
                }
            }
        }
        let base = sanitize_label(label);
        for n in 1..10_000 {
            let name = bundle_folder_name(&base, n);
            let candidate = room.join(&name);
            if std::fs::symlink_metadata(&candidate).is_ok() {
                continue;
            }
            let step = || Ok(move_dir_no_replace(staging, &candidate)?.then(|| candidate.clone()));
            if let Some(folder) = self.settle(ticket, step)? {
                return Ok(PlacedBundle { folder, name });
            }
        }
        Err(std::io::Error::other("too many folders with that name"))
    }
}

/// A room bundle placed under `room/`.
pub struct PlacedBundle {
    pub folder: PathBuf,
    pub name: String,
}

fn file_sha256(p: &Path) -> std::io::Result<[u8; 32]> {
    let mut f = std::fs::File::open(p)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().into())
}

/// The newest modification time of a folder tree, without following links.
fn latest_modified(dir: &Path, own: Option<SystemTime>) -> Option<SystemTime> {
    let mut best = own;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return best;
    };
    for e in entries.flatten() {
        let p = e.path();
        let Ok(m) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if m.file_type().is_symlink() {
            continue;
        }
        let at = if m.is_dir() {
            latest_modified(&p, m.modified().ok())
        } else {
            m.modified().ok()
        };
        if let Some(at) = at
            && best.is_none_or(|b| at > b)
        {
            best = Some(at);
        }
    }
    best
}

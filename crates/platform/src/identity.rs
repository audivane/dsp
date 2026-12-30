//! File identity shared by the web gateway's path rule and the engine's use
//! check: when two paths name the same file.
//!
//! Comparisons go through canonical paths: links, `.` and `..` resolved,
//! repeated separators removed and names spelled as stored on disk. On Unix
//! the device and inode settle a case-only difference on a case-insensitive
//! folder too. A relative or unresolvable path (missing, unreadable, relative
//! to the engine's working folder) keeps the conservative same-file-name
//! rule: it names every file with that last name, ignoring case.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

/// `p` with `.` and `..` taken away by its text alone, nothing resolved.
pub fn lexical(p: &Path) -> PathBuf {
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
    fold_case(out)
}

/// Case folded where the file system usually ignores case.
#[cfg(any(windows, target_os = "macos"))]
fn fold_case(p: PathBuf) -> PathBuf {
    PathBuf::from(p.to_string_lossy().to_lowercase())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn fold_case(p: PathBuf) -> PathBuf {
    p
}

/// A path's canonical form: links, `.` and `..` resolved, repeated
/// separators removed and each name spelled as stored on disk. `None`
/// when the file is missing.
pub fn canonical(p: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(p).ok().map(plain)
}

/// The canonical form of a folder that may not exist yet: its deepest
/// existing ancestor in canonical form, then the rest as written.
pub fn canonical_dir(dir: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut cur = dir;
    loop {
        if let Some(c) = canonical(cur) {
            return rest.iter().rev().fold(c, |p, n| p.join(n));
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                cur = parent;
            }
            _ => return dir.to_path_buf(),
        }
    }
}

/// `\\?\C:\x` as `C:\x`, the spelling the rest of the system uses.
#[cfg(windows)]
fn plain(p: PathBuf) -> PathBuf {
    match p.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => p,
    }
}

#[cfg(not(windows))]
fn plain(p: PathBuf) -> PathBuf {
    p
}

/// What makes two paths one file.
#[derive(Clone, Debug)]
pub struct FileId {
    path: PathBuf,
    /// Device and inode: one file under two spellings that differ only in
    /// case, on a folder that ignores case.
    #[cfg(unix)]
    node: (u64, u64),
}

impl FileId {
    /// `None` when `p` is relative or cannot be resolved.
    pub fn of(p: &Path) -> Option<Self> {
        if !p.is_absolute() {
            return None;
        }
        let path = canonical(p)?;
        #[cfg(unix)]
        let node = {
            use std::os::unix::fs::MetadataExt;
            let m = std::fs::metadata(&path).ok()?;
            (m.dev(), m.ino())
        };
        Some(Self {
            path,
            #[cfg(unix)]
            node,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn same(&self, other: &Self) -> bool {
        #[cfg(unix)]
        if self.node == other.node {
            return true;
        }
        self.path == other.path
    }
}

/// A path without an identity: its file name and, when it has one, the
/// folder that holds it, in lower case.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Unresolved {
    file: String,
    parent: Option<String>,
}

/// The files a set of config paths names. A path that is relative or
/// cannot be resolved (missing, unreadable, relative to the engine's
/// working folder) names every file with its file name, since the caller
/// cannot tell. For a file inside a room bundle folder the bundle folder
/// name must match too: manifests all share `bundle.json` and Roomcal
/// names its IRs `F_<x>.wav`, so a bare name would make every bundle
/// look in use.
#[derive(Clone, Debug, Default)]
pub struct Named {
    ids: Vec<FileId>,
    /// Paths without an identity, with the folder name when they have one.
    names: HashSet<Unresolved>,
}

impl Named {
    pub fn new(config_paths: &HashSet<String>) -> Self {
        let mut ids = Vec::new();
        let mut names = HashSet::new();
        for p in config_paths {
            let p = Path::new(p);
            match FileId::of(p) {
                Some(id) => ids.push(id),
                None => {
                    if let Some((file, parent)) = file_and_parent(p) {
                        names.insert(Unresolved { file, parent });
                    }
                }
            }
        }
        Self { ids, names }
    }

    /// Whether these config paths name the file at `candidate`. Every
    /// comparison between a config path and a file goes through here.
    pub fn names(&self, candidate: &Path) -> bool {
        if !self.ids.is_empty()
            && FileId::of(candidate).is_some_and(|u| self.ids.iter().any(|n| n.same(&u)))
        {
            return true;
        }
        let Some((file, _parent)) = file_and_parent(candidate) else {
            return false;
        };
        if let Some(bundle) = room_bundle(candidate) {
            return self
                .names
                .iter()
                .any(|n| n.file == file && n.parent.as_deref() == Some(bundle.as_str()));
        }
        self.names.iter().any(|n| n.file == file)
    }
}

/// The last name of a path, in lower case, whichever separator it uses.
pub fn file_name(p: &Path) -> Option<String> {
    file_and_parent(p).map(|(file, _)| file)
}

/// The last name and the name of the folder holding it, in lower case.
fn file_and_parent(p: &Path) -> Option<(String, Option<String>)> {
    let s = p.to_str()?;
    let mut parts = s.rsplit(['/', '\\']);
    let file = parts.next()?;
    if file.is_empty() {
        return None;
    }
    let parent = parts.find(|part| !part.is_empty()).map(str::to_lowercase);
    Some((file.to_lowercase(), parent))
}

/// The bundle folder name when `p` lies directly in a room bundle folder
/// (`.../room/<bundle>/<file>`), in lower case.
fn room_bundle(p: &Path) -> Option<String> {
    let names: Vec<String> = p
        .components()
        .filter_map(|c| match c {
            Component::Normal(n) => Some(n.to_string_lossy().to_lowercase()),
            _ => None,
        })
        .collect();
    let n = names.len();
    if n >= 3 && names[n - 3] == "room" {
        Some(names[n - 2].clone())
    } else {
        None
    }
}

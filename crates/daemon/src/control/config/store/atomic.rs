//! Atomic writes for config and preset files.

use std::fs;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Suffix that keeps concurrent temp writes apart. WASI preview1 has no
/// pids (`std::process::id` panics there); a process-wide counter is enough.
#[cfg(target_os = "wasi")]
fn temp_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// See [`temp_id`].
#[cfg(not(target_os = "wasi"))]
fn temp_id() -> u32 {
    std::process::id()
}

pub(in crate::control::config) fn tmp_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.json".to_string());
    path.with_file_name(format!(".{name}.tmp.{}", temp_id()))
}

/// Write `bytes` to `path` atomically: a temp file in the same directory is
/// written and fsynced, then renamed over the target (and the directory is
/// fsynced, best effort). Shared by `config.json` and the preset files.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = tmp_path(path);
    {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        // Windows: the folder's access list (the user's profile) applies.
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    match fs::rename(&tmp, path) {
        Ok(()) => {}
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
    }
    // Best effort: make the rename durable. Directory fsync is not supported
    // everywhere (and not needed for correctness of the file contents), so a
    // failure here is not fatal.
    if let Some(parent) = path.parent()
        && let Ok(dir) = fs::File::open(parent)
    {
        let _ = dir.sync_all();
    }
    Ok(())
}

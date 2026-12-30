//! Reading model files without following links: every component of a
//! relative path must be a plain folder and the last a regular file, so a
//! symlinked `split/` (or a file swapped for a link) cannot pull in a file
//! from outside the model folder. On Linux each component is opened with
//! `O_NOFOLLOW` relative to the previous one and the file is read from
//! that handle, so the bytes checked are the bytes used.

use crate::manifest::check_rel_path;
use std::io::Read;
use std::path::Path;

/// Read `rel` (a `/`-separated path inside `root`) if it is a regular file
/// of at most `max` bytes, reached through plain folders only.
pub fn read(root: &Path, rel: &str, max: u64) -> Result<Vec<u8>, String> {
    check_rel_path(rel)?;
    let mut f = open(root, rel)?;
    let meta = f.metadata().map_err(|e| format!("{rel}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("{rel}: not a regular file"));
    }
    if meta.len() > max {
        return Err(format!("{rel}: too large"));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    // Never more than the limit, even if the file grows meanwhile.
    (&mut f)
        .take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{rel}: {e}"))?;
    if bytes.len() as u64 > max {
        return Err(format!("{rel}: too large"));
    }
    Ok(bytes)
}

/// The size and SHA-256 (hex) of `rel`, as [`read`] would return it,
/// streamed rather than held in memory.
pub fn hash(root: &Path, rel: &str, max: u64) -> Result<(u64, String), String> {
    use sha2::{Digest, Sha256};
    check_rel_path(rel)?;
    let f = open(root, rel)?;
    let meta = f.metadata().map_err(|e| format!("{rel}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("{rel}: not a regular file"));
    }
    let mut h = Sha256::new();
    let mut r = f.take(max + 1);
    let mut buf = vec![0u8; 1 << 20];
    let mut len = 0u64;
    loop {
        let n = r.read(&mut buf).map_err(|e| format!("{rel}: {e}"))?;
        if n == 0 {
            break;
        }
        len += n as u64;
        h.update(&buf[..n]);
    }
    if len > max {
        return Err(format!("{rel}: too large"));
    }
    let hex = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok((len, hex))
}

/// The size of the regular file `rel` inside `root`, reached through
/// plain folders only.
pub fn file_len(root: &Path, rel: &str) -> Result<u64, String> {
    check_rel_path(rel)?;
    let meta = open(root, rel)?
        .metadata()
        .map_err(|e| format!("{rel}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("{rel}: not a regular file"));
    }
    Ok(meta.len())
}

/// Whether `rel` exists inside `root` as a regular file reached through
/// plain folders (no link anywhere).
pub fn is_file(root: &Path, rel: &str) -> bool {
    check_rel_path(rel).is_ok()
        && open(root, rel)
            .and_then(|f| f.metadata().map_err(|e| e.to_string()))
            .is_ok_and(|m| m.is_file())
}

#[cfg(target_os = "linux")]
fn open(root: &Path, rel: &str) -> Result<std::fs::File, String> {
    use std::ffi::CString;
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let cpath = |p: &[u8]| CString::new(p).map_err(|_| format!("{rel}: invalid path"));
    let root_c = cpath(root.as_os_str().as_bytes())?;
    // SAFETY: a valid C string; the result is checked and owned below.
    let fd = unsafe {
        libc::open(
            root_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(format!("{rel}: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: fd is a fresh, owned descriptor.
    let mut dir = unsafe { OwnedFd::from_raw_fd(fd) };
    let parts: Vec<&str> = rel.split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        let name = cpath(part.as_bytes())?;
        // The file itself opens non-blocking: a FIFO or device there must
        // not hang the import (it is refused below).
        let flags = libc::O_RDONLY
            | libc::O_NOFOLLOW
            | libc::O_CLOEXEC
            | if last {
                libc::O_NONBLOCK
            } else {
                libc::O_DIRECTORY
            };
        use std::os::fd::AsRawFd;
        // SAFETY: dir is an open directory, name a valid C string.
        let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            let e = std::io::Error::last_os_error();
            return Err(match e.raw_os_error() {
                Some(libc::ELOOP) | Some(libc::ENOTDIR) => {
                    format!("{rel}: a link or not a plain folder on the way")
                }
                _ => format!("{rel}: {e}"),
            });
        }
        // SAFETY: fd is a fresh, owned descriptor.
        dir = unsafe { OwnedFd::from_raw_fd(fd) };
    }
    let f = std::fs::File::from(dir);
    regular(&f, rel)?;
    Ok(f)
}

/// Only regular files are read.
fn regular(f: &std::fs::File, rel: &str) -> Result<(), String> {
    let meta = f.metadata().map_err(|e| format!("{rel}: {e}"))?;
    if meta.is_file() {
        Ok(())
    } else {
        Err(format!("{rel}: not a regular file"))
    }
}

#[cfg(not(target_os = "linux"))]
fn open(root: &Path, rel: &str) -> Result<std::fs::File, String> {
    let mut p = root.to_path_buf();
    for part in rel.split('/') {
        p.push(part);
        let meta = std::fs::symlink_metadata(&p).map_err(|e| format!("{rel}: {e}"))?;
        if meta.file_type().is_symlink() {
            return Err(format!("{rel}: a link or not a plain folder on the way"));
        }
    }
    // Never open anything but a regular file (opening a pipe could block).
    if !std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_file()) {
        return Err(format!("{rel}: not a regular file"));
    }
    let f = std::fs::File::open(&p).map_err(|e| format!("{rel}: {e}"))?;
    regular(&f, rel)?;
    // The opened file must still be the one checked.
    let opened = f.metadata().map_err(|e| format!("{rel}: {e}"))?;
    let checked = std::fs::symlink_metadata(&p).map_err(|e| format!("{rel}: {e}"))?;
    if checked.file_type().is_symlink() || opened.len() != checked.len() {
        return Err(format!("{rel}: changed while it was opened"));
    }
    Ok(f)
}

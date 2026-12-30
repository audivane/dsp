//! Moving uploads into place without replacing, and free space.

use std::path::Path;

/// Move `from` to `to` unless `to` exists. `Ok(false)` when it does; an
/// existing file is never replaced.
pub fn move_no_replace(from: &Path, to: &Path) -> std::io::Result<bool> {
    match rename_no_replace(from, to) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e),
    }
}

/// Move a folder `from` to `to` unless `to` exists. `Ok(false)` when it
/// does; an existing folder is never replaced.
pub fn move_dir_no_replace(from: &Path, to: &Path) -> std::io::Result<bool> {
    match rename_dir_no_replace(from, to) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e),
    }
}

/// On Windows an antivirus scanner can hold a fresh file or folder open for
/// a moment: retry for up to a second, then answer WouldBlock (busy).
#[cfg(windows)]
fn av_held(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(5 | 32))
}

#[cfg(windows)]
fn retry_av<T>(mut f: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    for _ in 0..10 {
        match f() {
            Err(e) if av_held(&e) => std::thread::sleep(std::time::Duration::from_millis(100)),
            other => return other,
        }
    }
    match f() {
        Err(e) if av_held(&e) => Err(std::io::Error::new(std::io::ErrorKind::WouldBlock, e)),
        other => other,
    }
}

pub(super) fn remove_dir_retrying(p: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        retry_av(|| std::fs::remove_dir_all(p))
    }
    #[cfg(not(windows))]
    {
        std::fs::remove_dir_all(p)
    }
}

#[cfg(target_os = "linux")]
pub(super) fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c = |p: &Path| {
        std::ffi::CString::new(p.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))
    };
    let (f, t) = (c(from)?, c(to)?);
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
    let e = std::io::Error::last_os_error();
    match e.raw_os_error() {
        // A file system without the flag: a hard link fails the same way on
        // an existing name.
        Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP) => link_then_remove(from, to),
        _ => Err(e),
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(super) fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    link_then_remove(from, to)
}

#[cfg(unix)]
fn link_then_remove(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::hard_link(from, to)?;
    if let Err(e) = std::fs::remove_file(from) {
        log::warn!("cannot remove {}: {e}", from.display());
    }
    Ok(())
}

/// Linux: one `renameat2(RENAME_NOREPLACE)` for a folder. Where the file
/// system lacks the flag, a plain rename still fails on a non-empty folder;
/// the target is checked first so an existing empty folder is not replaced.
#[cfg(target_os = "linux")]
pub(super) fn rename_dir_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c = |p: &Path| {
        std::ffi::CString::new(p.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))
    };
    let (f, t) = (c(from)?, c(to)?);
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
    let e = std::io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP) => {
            if std::fs::symlink_metadata(to).is_ok() {
                return Err(std::io::ErrorKind::AlreadyExists.into());
            }
            match std::fs::rename(from, to) {
                Ok(()) => Ok(()),
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::DirectoryNotEmpty
                    ) =>
                {
                    Err(std::io::ErrorKind::AlreadyExists.into())
                }
                Err(err) => Err(err),
            }
        }
        Some(libc::EEXIST | libc::ENOTEMPTY) => Err(std::io::ErrorKind::AlreadyExists.into()),
        _ => Err(e),
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(super) fn rename_dir_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    if std::fs::symlink_metadata(to).is_ok() {
        return Err(std::io::ErrorKind::AlreadyExists.into());
    }
    match std::fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Err(std::io::ErrorKind::AlreadyExists.into())
        }
        Err(e) => Err(e),
    }
}

/// `\\?\` long-path form the Windows API needs for paths over 260
/// characters. UNC paths become `\\?\UNC\server\share\...`.
#[cfg(windows)]
pub(super) fn long_path_text(s: &str) -> String {
    if s.starts_with(r"\\?\") || s.starts_with(r"\\.\") {
        s.to_string()
    } else if let Some(unc) = s.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{unc}")
    } else {
        format!(r"\\?\{s}")
    }
}

#[cfg(windows)]
fn long_path_wide(p: &Path) -> Vec<u16> {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    long_path_text(&abs.to_string_lossy())
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}

/// `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING` fails on an existing
/// name, for a file and a folder alike. Paths are passed in long-path form.
/// A brief hold by antivirus is retried.
#[cfg(windows)]
fn rename_windows_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};
    let (f, t) = (long_path_wide(from), long_path_wide(to));
    retry_av(|| {
        if std::fs::symlink_metadata(to).is_ok() {
            return Err(std::io::ErrorKind::AlreadyExists.into());
        }
        // SAFETY: both strings are NUL terminated and outlive the call.
        let ok = unsafe { MoveFileExW(f.as_ptr(), t.as_ptr(), MOVEFILE_WRITE_THROUGH) };
        if ok != 0 {
            Ok(())
        } else {
            let e = std::io::Error::last_os_error();
            match e.raw_os_error() {
                Some(80 | 183) => Err(std::io::ErrorKind::AlreadyExists.into()),
                _ => Err(e),
            }
        }
    })
}

#[cfg(windows)]
pub(super) fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    rename_windows_no_replace(from, to)
}

#[cfg(windows)]
pub(super) fn rename_dir_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    rename_windows_no_replace(from, to)
}

#[cfg(not(any(unix, windows)))]
pub(super) fn rename_no_replace(_from: &Path, _to: &Path) -> std::io::Result<()> {
    Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
}

#[cfg(not(any(unix, windows)))]
pub(super) fn rename_dir_no_replace(_from: &Path, _to: &Path) -> std::io::Result<()> {
    Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
}

/// Free bytes for the user on the disk holding `dir`.
#[cfg(unix)]
pub fn free_space(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: `c` is NUL terminated and `st` is a valid out pointer.
    unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut st) != 0 {
            return None;
        }
        #[allow(clippy::unnecessary_cast)]
        Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
    }
}

#[cfg(windows)]
pub fn free_space(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = dir
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free: u64 = 0;
    // SAFETY: `wide` is NUL terminated; the out pointers are valid or null.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free)
}

#[cfg(not(any(unix, windows)))]
pub fn free_space(_dir: &Path) -> Option<u64> {
    None
}

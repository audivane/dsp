//! The local IPC transport: a stream socket bound to a path.
//!
//! [`Stream`] and [`Listener`] have the `std::os::unix::net` API on both
//! platforms (`connect`, `bind`, `accept`, `try_clone`, `shutdown`,
//! `set_read_timeout`, `set_write_timeout`, `pair`; `set_nonblocking` on
//! the listener), with the Linux behaviour the daemon and the clients rely
//! on: `shutdown` on one handle wakes a read or write blocked on a clone of
//! it. Winsock does not do that for AF_UNIX, so the Windows `Stream` is a
//! wrapper that provides it (see `transport/win_stream.rs`).

use std::io;
use std::path::Path;

#[cfg(target_os = "wasi")]
pub use ipc_ring::{Listener, Stream, player_listener};
#[cfg(unix)]
pub use std::os::unix::net::{UnixListener as Listener, UnixStream as Stream};
#[cfg(windows)]
pub use win_stream::{Listener, Stream};

#[cfg(windows)]
#[path = "transport/win_stream.rs"]
mod win_stream;

#[cfg(any(target_os = "wasi", test))]
mod ipc_ring;

/// Whether `path` is a socket file (without following links). False when it
/// does not exist.
pub fn is_socket(path: &Path) -> bool {
    imp::is_socket(path)
}

/// A failed `connect` means nothing listens at the path (no daemon), as
/// opposed to a problem worth showing as is (access denied, a bad path).
/// Windows reports a missing AF_UNIX socket as `WSAENETDOWN` (10050) or
/// `WSAECONNREFUSED` (10061).
pub fn nothing_listening(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    ) || (cfg!(windows) && matches!(err.raw_os_error(), Some(2 | 3 | 10050 | 10061)))
}

/// Limit a freshly bound socket to the current user. On Linux this is mode
/// `0600`. On Windows connecting needs write access to the socket file,
/// which it inherits from its directory; see [`restrict_dir_to_owner`].
pub fn restrict_socket(path: &Path) -> io::Result<()> {
    imp::restrict_socket(path)
}

/// Give `dir` an access list that admits only the current user (and, on
/// Windows, SYSTEM), not inherited from its parent. Windows only; a no-op
/// on Linux, where the socket's own mode is the boundary.
pub fn restrict_dir_to_owner(dir: &Path) -> io::Result<()> {
    imp::restrict_dir_to_owner(dir)
}

/// Give the file at `path` an access list that admits only the current user
/// and SYSTEM, not inherited from its folder. Windows only; a no-op on
/// Linux, where callers create the file with mode `0600`.
pub fn restrict_file_to_owner(path: &Path) -> io::Result<()> {
    imp::restrict_file_to_owner(path)
}

#[cfg(target_os = "wasi")]
mod imp {
    use std::io;
    use std::path::Path;

    pub fn is_socket(_path: &Path) -> bool {
        false
    }

    pub fn restrict_socket(_path: &Path) -> io::Result<()> {
        Ok(())
    }

    pub fn restrict_dir_to_owner(_dir: &Path) -> io::Result<()> {
        Ok(())
    }

    pub fn restrict_file_to_owner(_path: &Path) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(unix)]
mod imp {
    use std::fs;
    use std::io;
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    use std::path::Path;

    pub fn is_socket(path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket())
    }

    pub fn restrict_socket(path: &Path) -> io::Result<()> {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
    }

    pub fn restrict_dir_to_owner(_dir: &Path) -> io::Result<()> {
        Ok(())
    }

    pub fn restrict_file_to_owner(_path: &Path) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(windows)]
pub(crate) use imp::current_user_sid;

#[cfg(windows)]
mod imp {
    use std::ffi::OsStr;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_SUCCESS, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1, SE_FILE_OBJECT, SetNamedSecurityInfoW,
    };
    use windows_sys::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, GetTokenInformation,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, TOKEN_QUERY, TOKEN_USER,
        TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FindClose, FindFirstFileW, WIN32_FIND_DATAW,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// The reparse tag Windows puts on an AF_UNIX socket file.
    const IO_REPARSE_TAG_AF_UNIX: u32 = 0x8000_0023;

    fn wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    pub fn is_socket(path: &Path) -> bool {
        let name = wide(path.as_os_str());
        // SAFETY: `name` is NUL terminated and `data` is a valid out pointer.
        unsafe {
            let mut data: WIN32_FIND_DATAW = std::mem::zeroed();
            let handle = FindFirstFileW(name.as_ptr(), &mut data);
            if handle == INVALID_HANDLE_VALUE {
                return false;
            }
            FindClose(handle);
            data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
                && data.dwReserved0 == IO_REPARSE_TAG_AF_UNIX
        }
    }

    pub fn restrict_socket(_path: &Path) -> io::Result<()> {
        Ok(())
    }

    /// The current user's SID as an SDDL string (`S-1-5-21-...`).
    pub(crate) fn current_user_sid() -> io::Result<String> {
        // SAFETY: plain Win32 calls with valid out pointers; every handle and
        // allocation is released on all paths.
        unsafe {
            let mut token: HANDLE = ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut len = 0u32;
            GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut len);
            let mut buf = vec![0u64; (len as usize).div_ceil(8).max(1)];
            let ok = GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), len, &mut len);
            let err = io::Error::last_os_error();
            CloseHandle(token);
            if ok == 0 {
                return Err(err);
            }
            let user = &*(buf.as_ptr() as *const TOKEN_USER);
            let mut sid_str: *mut u16 = ptr::null_mut();
            if ConvertSidToStringSidW(user.User.Sid, &mut sid_str) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut n = 0;
            while *sid_str.add(n) != 0 {
                n += 1;
            }
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(sid_str, n));
            LocalFree(sid_str.cast());
            Ok(s)
        }
    }

    pub fn restrict_dir_to_owner(dir: &Path) -> io::Result<()> {
        // Inherited by files and subfolders.
        restrict_path(dir, "OICI")
    }

    pub fn restrict_file_to_owner(path: &Path) -> io::Result<()> {
        restrict_path(path, "")
    }

    /// Protected DACL: full access for the user and SYSTEM with the given
    /// inheritance flags; nothing from the parent.
    fn restrict_path(path: &Path, inherit: &str) -> io::Result<()> {
        let sid = current_user_sid()?;
        let sddl = format!("D:P(A;{inherit};FA;;;{sid})(A;{inherit};FA;;;SY)");
        let sddl_w = wide(OsStr::new(&sddl));
        let path_w = wide(path.as_os_str());
        // SAFETY: NUL-terminated inputs, valid out pointers; the descriptor is
        // freed with LocalFree after use and the DACL points into it.
        unsafe {
            let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl_w.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                ptr::null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let mut present = 0;
            let mut defaulted = 0;
            let mut dacl: *mut ACL = ptr::null_mut();
            if GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted) == 0 {
                let err = io::Error::last_os_error();
                LocalFree(sd);
                return Err(err);
            }
            let rc = SetNamedSecurityInfoW(
                path_w.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                dacl,
                ptr::null(),
            );
            LocalFree(sd);
            if rc != ERROR_SUCCESS {
                return Err(io::Error::from_raw_os_error(rc as i32));
            }
        }
        Ok(())
    }
}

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

#[cfg(unix)]
pub use std::os::unix::net::{UnixListener as Listener, UnixStream as Stream};
#[cfg(windows)]
pub use win_stream::{Listener, Stream};

#[cfg(windows)]
#[path = "transport/win_stream.rs"]
mod win_stream;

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
        let sid = current_user_sid()?;
        // Protected DACL: full access for the user and SYSTEM, inherited by
        // files and subfolders; nothing from the parent.
        let sddl = format!("D:P(A;OICI;FA;;;{sid})(A;OICI;FA;;;SY)");
        let sddl_w = wide(OsStr::new(&sddl));
        let path_w = wide(dir.as_os_str());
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    /// A fresh folder for one test's socket (short, for the 108-byte limit).
    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("avp-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_bound_socket_serves_lines_both_ways_on_cloned_handles() {
        let dir = scratch("echo");
        restrict_dir_to_owner(&dir).unwrap();
        let path = dir.join("s.sock");
        let listener = Listener::bind(&path).unwrap();
        restrict_socket(&path).unwrap();
        assert!(is_socket(&path));
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut writer = stream;
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 0 {
                writer.write_all(line.to_uppercase().as_bytes()).unwrap();
                line.clear();
            }
        });
        let client = Stream::connect(&path).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(client.try_clone().unwrap());
        let mut writer = client;
        for word in ["status\n", "ping\n"] {
            writer.write_all(word.as_bytes()).unwrap();
            let mut got = String::new();
            reader.read_line(&mut got).unwrap();
            assert_eq!(got, word.to_uppercase());
        }
        writer.shutdown(std::net::Shutdown::Both).unwrap();
        server.join().unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(!is_socket(&path));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shutting_down_the_read_half_wakes_a_blocked_reader() {
        let (a, _b) = Stream::pair().unwrap();
        let reader_side = a.try_clone().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0u8; 16];
            let r = (&reader_side).read(&mut buf);
            let _ = tx.send(r.map_err(|e| e.kind()));
        });
        std::thread::sleep(Duration::from_millis(100));
        a.shutdown(std::net::Shutdown::Read).unwrap();
        let woke = rx.recv_timeout(Duration::from_secs(3));
        assert!(
            woke.is_ok(),
            "the reader stayed blocked after shutdown(Read)"
        );
    }

    #[test]
    fn shutting_down_both_halves_wakes_a_blocked_reader_and_writer() {
        let (a, _b) = Stream::pair().unwrap();
        let reader_side = a.try_clone().unwrap();
        let writer_side = a.try_clone().unwrap();
        let (tx, rx) = mpsc::channel();
        let tx2 = tx.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 16];
            let _ = tx.send((&reader_side).read(&mut buf).map_err(|e| e.kind()));
        });
        // Fill the peer's buffer until the write blocks (nobody reads `_b`).
        std::thread::spawn(move || {
            let chunk = vec![0u8; 64 * 1024];
            loop {
                if let Err(e) = (&writer_side).write_all(&chunk) {
                    let _ = tx2.send(Err(e.kind()));
                    return;
                }
            }
        });
        std::thread::sleep(Duration::from_millis(300));
        a.shutdown(std::net::Shutdown::Both).unwrap();
        for _ in 0..2 {
            assert!(
                rx.recv_timeout(Duration::from_secs(3)).is_ok(),
                "a blocked call stayed blocked after shutdown(Both)"
            );
        }
    }

    #[test]
    fn a_read_timeout_ends_a_read_and_the_write_side_still_works() {
        let (a, b) = Stream::pair().unwrap();
        a.set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let start = Instant::now();
        let mut buf = [0u8; 4];
        let err = (&a).read(&mut buf).unwrap_err();
        assert!(matches!(
            err.kind(),
            ErrorKind::WouldBlock | ErrorKind::TimedOut
        ));
        assert!(start.elapsed() < Duration::from_secs(2));
        (&a).write_all(b"ok").unwrap();
        let mut got = [0u8; 2];
        (&b).read_exact(&mut got).unwrap();
        assert_eq!(&got, b"ok");
    }

    #[test]
    fn a_non_blocking_listener_reports_would_block() {
        let dir = scratch("nb");
        let path = dir.join("s.sock");
        let listener = Listener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let err = listener.accept().unwrap_err();
        assert_eq!(err.kind(), ErrorKind::WouldBlock);
        let _client = Stream::connect(&path).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match listener.accept() {
                Ok(_) => break,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("accept: {e}"),
            }
        }
        drop(listener);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_plain_file_is_not_a_socket() {
        let dir = scratch("file");
        let path = dir.join("f.txt");
        std::fs::write(&path, b"x").unwrap();
        assert!(!is_socket(&path));
        assert!(!is_socket(&dir.join("missing")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

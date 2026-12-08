//! Small helpers over the current user's registry hive (Windows only).
//! Nothing here touches `HKEY_LOCAL_MACHINE`.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_VALUE_TYPE, RRF_NOEXPAND, RegDeleteKeyValueW, RegGetValueW,
    RegSetKeyValueW,
};

/// No such value or key (`ERROR_FILE_NOT_FOUND`, `ERROR_PATH_NOT_FOUND`).
const NOT_FOUND: [u32; 2] = [2, 3];

pub(crate) fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// A value's raw bytes and type, if it exists and its type is one of
/// `flags` (`RRF_RT_*`). Strings are not expanded.
pub(crate) fn read(key: &str, value: &str, flags: u32) -> Option<(Vec<u8>, REG_VALUE_TYPE)> {
    let (key, value) = (wide(key), wide(value));
    let flags = flags | RRF_NOEXPAND;
    // The value may grow between the two calls; try a few times.
    for _ in 0..4 {
        let mut len = 0u32;
        // SAFETY: NUL-terminated names; the first call asks for the size only.
        let rc = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                value.as_ptr(),
                flags,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut len,
            )
        };
        if rc != ERROR_SUCCESS {
            return None;
        }
        let mut buf = vec![0u8; len as usize];
        let mut kind: REG_VALUE_TYPE = 0;
        // SAFETY: `buf` holds `len` bytes, as the first call reported.
        let rc = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                value.as_ptr(),
                flags,
                &mut kind,
                buf.as_mut_ptr().cast(),
                &mut len,
            )
        };
        if rc == ERROR_SUCCESS {
            buf.truncate(len as usize);
            return Some((buf, kind));
        }
        // ERROR_MORE_DATA: it grew; ask again.
        if rc != 234 {
            return None;
        }
    }
    None
}

/// A string value (REG_SZ or REG_EXPAND_SZ bytes) as text, without the NUL.
pub(crate) fn utf16_text(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

/// Write a string value of type `kind` (REG_SZ or REG_EXPAND_SZ), creating
/// the key when needed.
pub(crate) fn write_string(
    key: &str,
    value: &str,
    kind: REG_VALUE_TYPE,
    text: &str,
) -> Result<(), String> {
    let data = wide(text);
    let (k, v) = (wide(key), wide(value));
    // SAFETY: NUL-terminated names; `data` is a NUL-terminated UTF-16
    // string and the length counts its bytes including the NUL.
    let rc = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            k.as_ptr(),
            v.as_ptr(),
            kind,
            data.as_ptr().cast(),
            (data.len() * 2) as u32,
        )
    };
    if rc == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(format!(
            "cannot write HKCU\\{key}: {}",
            std::io::Error::from_raw_os_error(rc as i32)
        ))
    }
}

/// Remove a value; a value or key that is not there is fine.
pub(crate) fn delete(key: &str, value: &str) -> Result<(), String> {
    let (k, v) = (wide(key), wide(value));
    // SAFETY: NUL-terminated names.
    let rc = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, k.as_ptr(), v.as_ptr()) };
    if rc == ERROR_SUCCESS || NOT_FOUND.contains(&rc) {
        Ok(())
    } else {
        Err(format!(
            "cannot change HKCU\\{key}: {}",
            std::io::Error::from_raw_os_error(rc as i32)
        ))
    }
}

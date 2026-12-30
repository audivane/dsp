//! Host imports for the browser engine module (`wasm32-wasip1-threads`).
//!
//! The module imports these from the host module `audivane`; every function
//! here is a thin safe wrapper. On native builds the same names stay
//! available for shared control-plane code but are never reached: the wasi
//! arms are compile-time selected.

/// Hardware concurrency the host grants (`navigator.hardwareConcurrency`).
pub fn cpus() -> u32 {
    #[cfg(target_os = "wasi")]
    {
        // SAFETY: a plain host import; any engine thread may call it.
        unsafe { imp::cpus() }
    }
    #[cfg(not(target_os = "wasi"))]
    {
        std::thread::available_parallelism().map_or(1, |n| n.get() as u32)
    }
}

/// The maximum size in bytes of the `WebAssembly.Memory` the host created.
/// Zero when the host did not report one.
pub fn memory_max_bytes() -> u64 {
    #[cfg(target_os = "wasi")]
    {
        // SAFETY: a plain host import; any engine thread may call it.
        unsafe { imp::memory_max_bytes() }
    }
    #[cfg(not(target_os = "wasi"))]
    {
        0
    }
}

/// The host's output device list as JSON: an array of
/// `{"id":..,"label":..,"default":..}`. `None` when the host does not
/// answer (never on wasi) or the answer is too large to hold.
pub fn devices_json() -> Option<String> {
    #[cfg(target_os = "wasi")]
    {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            let cap = buf.len().min(i32::MAX as usize);
            // SAFETY: `buf` is valid for `cap` bytes; the host writes at
            // most `cap` bytes and returns the count or `-needed`.
            let rc = unsafe { imp::devices_json(buf.as_mut_ptr() as u32, cap as u32) };
            if rc >= 0 {
                buf.truncate((rc as usize).min(buf.len()));
                return String::from_utf8(buf).ok();
            }
            let need = rc.checked_neg().and_then(|n| usize::try_from(n).ok())?;
            if need == 0 || need > i32::MAX as usize {
                return None;
            }
            if need > buf.len() {
                buf.resize(need, 0);
            } else {
                let grown = buf.len().saturating_mul(2);
                if grown > 64 << 20 {
                    return None;
                }
                buf.resize(grown, 0);
            }
        }
    }
    #[cfg(not(target_os = "wasi"))]
    {
        None
    }
}

/// Publish the IPC table once: `table_ptr` is its byte address in wasm
/// linear memory, header word 0 holds `count` connection blocks.
#[cfg_attr(not(target_os = "wasi"), allow(dead_code))]
pub(crate) fn ipc_ready(table_ptr: u32, count: u32) {
    #[cfg(target_os = "wasi")]
    {
        // SAFETY: a plain host import, called once by the engine's listener.
        unsafe { imp::ipc_ready(table_ptr, count) }
    }
    #[cfg(not(target_os = "wasi"))]
    {
        let _ = (table_ptr, count);
    }
}

/// Publish the local player's control table once: `table_ptr` is its byte
/// address in wasm linear memory, header word 0 holds `count` connection
/// blocks. The table uses the same block layout as the daemon IPC table.
#[cfg_attr(not(target_os = "wasi"), allow(dead_code))]
pub(crate) fn player_ready(table_ptr: u32, count: u32) {
    #[cfg(target_os = "wasi")]
    {
        // SAFETY: a plain host import, called once by the player channel.
        unsafe { imp::player_ready(table_ptr, count) }
    }
    #[cfg(not(target_os = "wasi"))]
    {
        let _ = (table_ptr, count);
    }
}

#[cfg(target_os = "wasi")]
mod imp {
    #[link(wasm_import_module = "audivane")]
    unsafe extern "C" {
        pub fn cpus() -> u32;
        pub fn memory_max_bytes() -> u64;
        pub fn devices_json(out_ptr: u32, cap: u32) -> i32;
        pub fn ipc_ready(table_ptr: u32, count: u32);
        pub fn player_ready(table_ptr: u32, count: u32);
    }
}

//! The daemon's per-OS pieces outside the output driver: process lifecycle
//! (shutdown requests, restart) and the output devices the control plane
//! lists and identifies (`devices`), and real-time priority for the
//! engine's own threads (`rt`). Paths and the IPC
//! transport are shared with the CLI and the app (`audivane-platform`).

pub mod devices;
pub mod lifecycle;
pub mod rt;

/// CPUs this process may use: the host's `audivane::cpus` import on wasm
/// (std's `available_parallelism` returns 1 there), std otherwise.
pub(crate) fn cpus() -> usize {
    #[cfg(target_os = "wasi")]
    {
        audivane_platform::host::cpus().max(1) as usize
    }
    #[cfg(not(target_os = "wasi"))]
    {
        std::thread::available_parallelism().map_or(1, usize::from)
    }
}

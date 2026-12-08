//! The daemon's per-OS pieces outside the output driver: process lifecycle
//! (shutdown requests, restart) and the output devices the control plane
//! lists and identifies (`devices`), and real-time priority for the
//! engine's own threads (`rt`). Paths and the IPC
//! transport are shared with the CLI and the app (`audivane-platform`).

pub mod devices;
pub mod lifecycle;
pub mod rt;

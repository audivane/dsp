//! Browser (`target_os = "wasi"`) lifecycle: there are no OS signals and no
//! process restart; the host stops the module through the IPC `shutdown`
//! call (which requests the daemon's shutdown flag), or by tearing the
//! workers down.

use crate::control::ShutdownFlag;
use std::sync::Arc;

pub(super) fn install_shutdown_handlers(_shutdown: Arc<ShutdownFlag>) -> std::io::Result<()> {
    Ok(())
}

pub(super) fn restart_self() -> anyhow::Result<()> {
    anyhow::bail!("the browser engine cannot restart its own wasm module")
}

pub(super) fn finished() {}

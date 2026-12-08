//! Now playing where there is no MPRIS (Windows until its media session
//! watcher lands): nothing is ever playing and nothing can be paused.

use audivane_protocol::ipc::NowPlaying;
use std::sync::Arc;
use std::time::Duration;

/// Default poll interval (unused here; kept for the daemon's options).
pub const DEFAULT_INTERVAL: Duration = Duration::from_millis(500);

/// A watcher that watches nothing.
pub struct MprisWatcher;

impl MprisWatcher {
    pub fn spawn() -> Arc<Self> {
        Arc::new(Self)
    }

    pub fn spawn_with_interval(_interval: Duration) -> Arc<Self> {
        Arc::new(Self)
    }

    pub fn now_playing(&self) -> Option<NowPlaying> {
        None
    }

    pub fn shutdown(&self) {}
}

/// A stream on Audivane's sinks, as [`pause_playing`] matches players
/// against it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StreamOwner {
    pub pid: Option<u32>,
    pub names: Vec<String>,
}

/// No players to pause.
pub fn pause_playing(_streams: Option<&[StreamOwner]>) -> Vec<String> {
    Vec::new()
}

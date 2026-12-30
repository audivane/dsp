//! Now playing on wasi: the in-page local player published by `engine-web`
//! through [`crate::control::player_source`].

use audivane_protocol::ipc::NowPlaying;
use std::sync::Arc;
use std::time::Duration;

pub use crate::control::players::StreamOwner;

/// Default poll interval (the service reads the player source directly).
pub const DEFAULT_INTERVAL: Duration = Duration::from_millis(250);

/// A watcher that reports the in-page local player.
pub struct MprisWatcher;

impl MprisWatcher {
    pub fn spawn() -> Arc<Self> {
        Arc::new(Self)
    }

    pub fn spawn_with_interval(_interval: Duration) -> Arc<Self> {
        Arc::new(Self)
    }

    pub fn now_playing(&self) -> Option<NowPlaying> {
        crate::control::player_source::now_playing()
    }

    pub fn shutdown(&self) {}
}

/// No external players to pause in the browser.
pub fn pause_playing(_streams: Option<&[StreamOwner]>) -> Vec<String> {
    Vec::new()
}

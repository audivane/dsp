//! The in-page local player as the control plane sees it on wasi.
//!
//! `engine-web`'s player publishes what it is playing here; the wasi MPRIS
//! arm turns it into `now_playing` and the wasi service merges its stream
//! into `list_streams`/`status`. Native platforms never publish to it.

use audivane_protocol::ipc::NowPlaying;
use std::sync::Mutex;

/// What the local player is feeding to the DSP endpoint.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LocalPlayer {
    /// Engine path of the mounted file, `/music/<n>`.
    pub path: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    /// `Playing`, `Paused` or `Stopped`.
    pub status: String,
    pub rate: Option<u32>,
    pub bits: Option<u32>,
    pub channels: Option<u32>,
    /// Seconds into the current track as heard.
    pub position: f64,
}

static LOCAL: Mutex<Option<LocalPlayer>> = Mutex::new(None);

/// Publish the current local player state, or `None` when the queue has no
/// current track.
pub fn publish(player: Option<LocalPlayer>) {
    if let Ok(mut slot) = LOCAL.lock() {
        *slot = player;
    }
}

/// The last published local player state.
pub fn current() -> Option<LocalPlayer> {
    LOCAL.lock().ok().and_then(|slot| slot.clone())
}

/// The local player as a protocol `NowPlaying`, if it has a current track.
pub fn now_playing() -> Option<NowPlaying> {
    let local = current()?;
    Some(NowPlaying {
        player: "org.mpris.MediaPlayer2.audivane".into(),
        title: local.title,
        artist: local.artist,
        album: local.album,
        status: local.status,
        native_rate: local.rate,
        native_bits: local.bits,
        track_id: (!local.path.is_empty()).then_some(local.path),
    })
}

/// Add the local player's stream to the graph facts on wasi, so
/// `list_streams` and `status` see the track being played into the DSP
/// endpoint.
#[cfg(target_os = "wasi")]
pub fn extend_facts(facts: &mut crate::control::graph::Facts) {
    let Some(local) = current() else { return };
    if local.path.is_empty() {
        return;
    }
    facts.streams.push(crate::control::graph::StreamFact {
        node: 0x4155_0001,
        app_name: Some("Audivane".into()),
        binary: Some("audivane".into()),
        pid: None,
        media_name: local.title.clone().or_else(|| Some(local.path.clone())),
        rate: local.rate,
        channels: local.channels.or(Some(2)),
        format: Some("F32LE".into()),
        volume: None,
        muted: false,
        volume_db: None,
        sink: Some(audivane_protocol::ipc::SinkChoice::Dsp),
        sink_node: Some(1),
        running: local.status == "Playing",
    });
}

//! Media players as the now-playing watchers see them (MPRIS on Linux,
//! the system media transport controls on Windows): which player is
//! current, and the streams a player is matched against. Pure.

use audivane_protocol::ipc::NowPlaying;
use std::collections::HashMap;

/// A stream on Audivane's sinks, as `pause_playing` (in
/// [`crate::control::mpris`]) matches players against it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StreamOwner {
    /// The process (`application.process.id` on Linux).
    pub pid: Option<u32>,
    /// Names to match a player by: `application.process.binary` and
    /// `application.name` on Linux, the executable and session name on
    /// Windows.
    pub names: Vec<String>,
    #[cfg(windows)]
    pub app_id: Option<String>,
    /// Package family from the process, when available.
    #[cfg(windows)]
    pub package_family: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct PlayerSnapshot {
    pub(crate) name: String,
    /// `Playing`, `Paused`, `Stopped`, or empty when it could not be read.
    pub(crate) status: String,
    pub(crate) now: Option<NowPlaying>,
}

#[derive(Debug, Default)]
pub(crate) struct Tracker {
    current: Option<String>,
    statuses: HashMap<String, String>,
    /// Players in the order they last started playing (oldest first).
    order: Vec<String>,
}

impl Tracker {
    /// Feed one poll and return the track that should be reported.
    pub(crate) fn update(&mut self, players: Vec<PlayerSnapshot>) -> Option<NowPlaying> {
        for player in &players {
            let was_playing = self.statuses.get(&player.name).map(String::as_str);
            if player.status == "Playing" && was_playing != Some("Playing") {
                self.order.retain(|name| name != &player.name);
                self.order.push(player.name.clone());
                self.current = Some(player.name.clone());
            }
        }
        let present = |name: &String| players.iter().any(|p| &p.name == name);
        if self
            .current
            .as_ref()
            .is_some_and(|current| !present(current))
        {
            // The current player went away: fall back to the most recently
            // playing player that is still on the bus.
            self.current = self.order.iter().rev().find(|name| present(name)).cloned();
        }
        if self.current.is_none() {
            // Nothing has played since we started: show any player we can
            // read, so a paused track still appears in the UI.
            self.current = players
                .iter()
                .find(|p| p.now.is_some())
                .map(|p| p.name.clone());
        }
        self.statuses = players
            .iter()
            .map(|p| (p.name.clone(), p.status.clone()))
            .collect();
        let current = self.current.as_deref()?;
        players
            .iter()
            .find(|p| p.name == current)
            .and_then(|p| p.now.clone())
    }
}

//! Now playing on Windows, from the system media transport controls
//! (`GlobalSystemMediaTransportControlsSessionManager`), in place of MPRIS:
//! title, artist, album and playback status per media session, with the
//! same "most recently started player" choice as on Linux
//! ([`crate::control::players`]). Windows does not tell a session's sample
//! rate or bit depth, so those stay unknown.
//!
//! The watcher looks again when the session manager or a session reports
//! a change, and every few seconds besides.

pub use crate::control::players::StreamOwner;

use crate::control::media_session::{matching_session, player_name, status_name};
use crate::control::players::{PlayerSnapshot, Tracker};
use audivane_io_wasapi::ComApartment;
use audivane_protocol::ipc::NowPlaying;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows::Foundation::TypedEventHandler;
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as MediaSession,
    GlobalSystemMediaTransportControlsSessionManager as MediaManager,
};

/// How often the watcher looks without a change notification (and the
/// longest it takes to notice a shutdown).
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(2);

struct Shared {
    now: Mutex<Option<NowPlaying>>,
    quit: AtomicBool,
}

/// Handle to the watcher thread.
pub struct MprisWatcher {
    shared: Arc<Shared>,
    wake: mpsc::Sender<()>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl MprisWatcher {
    pub fn spawn() -> Arc<Self> {
        Self::spawn_with_interval(DEFAULT_INTERVAL)
    }

    pub fn spawn_with_interval(interval: Duration) -> Arc<Self> {
        let shared = Arc::new(Shared {
            now: Mutex::new(None),
            quit: AtomicBool::new(false),
        });
        let (tx, rx) = mpsc::channel();
        let thread_shared = Arc::clone(&shared);
        let thread_tx = tx.clone();
        let handle = thread::Builder::new()
            .name("avdsp-media".into())
            .spawn(move || watch(thread_shared, interval, thread_tx, rx))
            .ok();
        Arc::new(Self {
            shared,
            wake: tx,
            thread: Mutex::new(handle),
        })
    }

    /// The current track, if any player is (or was recently) playing.
    pub fn now_playing(&self) -> Option<NowPlaying> {
        self.shared
            .now
            .lock()
            .map(|n| n.clone())
            .unwrap_or_default()
    }

    pub fn shutdown(&self) {
        self.shared.quit.store(true, Ordering::SeqCst);
        let _ = self.wake.send(());
        let handle = self.thread.lock().map(|mut h| h.take()).unwrap_or(None);
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

impl Drop for MprisWatcher {
    fn drop(&mut self) {
        self.shared.quit.store(true, Ordering::SeqCst);
        let _ = self.wake.send(());
    }
}

fn manager() -> windows::core::Result<MediaManager> {
    MediaManager::RequestAsync()?.join()
}

/// Event registrations on one media session, removed on drop.
struct Watched {
    /// The app user model id: what tells sessions apart (the session
    /// objects themselves can differ between two `GetSessions`).
    app: String,
    session: MediaSession,
    playback: i64,
    media: i64,
}

impl Drop for Watched {
    fn drop(&mut self) {
        let _ = self.session.RemovePlaybackInfoChanged(self.playback);
        let _ = self.session.RemoveMediaPropertiesChanged(self.media);
    }
}

fn watch(shared: Arc<Shared>, interval: Duration, tx: mpsc::Sender<()>, rx: mpsc::Receiver<()>) {
    let _com = match ComApartment::mta() {
        Ok(com) => com,
        Err(err) => {
            log::warn!("now playing disabled: {err}");
            return;
        }
    };
    let manager = match manager() {
        Ok(manager) => manager,
        Err(err) => {
            log::warn!("now playing disabled: the media session manager is not available: {err}");
            return;
        }
    };
    let wake = tx.clone();
    let sessions_token = manager.SessionsChanged(&TypedEventHandler::new(move |_, _| {
        let _ = wake.send(());
        Ok(())
    }));
    let wake = tx.clone();
    let current_token = manager.CurrentSessionChanged(&TypedEventHandler::new(move |_, _| {
        let _ = wake.send(());
        Ok(())
    }));
    let mut watched: Vec<Watched> = Vec::new();
    let mut tracker = Tracker::default();
    while !shared.quit.load(Ordering::Relaxed) {
        let sessions = sessions_of(&manager);
        let apps: Vec<String> = sessions.iter().map(app_id).collect();
        // Follow each session's own changes (track, play/pause).
        watched.retain(|w| apps.contains(&w.app));
        for (session, app) in sessions.iter().zip(&apps) {
            if watched.iter().any(|w| &w.app == app) {
                continue;
            }
            let wake = tx.clone();
            let playback = session.PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
                let _ = wake.send(());
                Ok(())
            }));
            let wake = tx.clone();
            let media = session.MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| {
                let _ = wake.send(());
                Ok(())
            }));
            if let (Ok(playback), Ok(media)) = (playback, media) {
                watched.push(Watched {
                    app: app.clone(),
                    session: session.clone(),
                    playback,
                    media,
                });
            }
        }
        let players = sessions.iter().filter_map(snapshot).collect();
        let now = tracker.update(players);
        if let Ok(mut slot) = shared.now.lock() {
            *slot = now;
        }
        // Wait for a change (or the interval); take every queued wake.
        if rx.recv_timeout(interval) == Err(mpsc::RecvTimeoutError::Disconnected) {
            break;
        }
        while rx.try_recv().is_ok() {}
    }
    watched.clear();
    if let Ok(token) = sessions_token {
        let _ = manager.RemoveSessionsChanged(token);
    }
    if let Ok(token) = current_token {
        let _ = manager.RemoveCurrentSessionChanged(token);
    }
}

fn sessions_of(manager: &MediaManager) -> Vec<MediaSession> {
    manager
        .GetSessions()
        .map(|list| list.into_iter().collect())
        .unwrap_or_default()
}

fn app_id(session: &MediaSession) -> String {
    session
        .SourceAppUserModelId()
        .map(|id| id.to_string_lossy())
        .unwrap_or_default()
}

/// One media session as the tracker sees it.
fn snapshot(session: &MediaSession) -> Option<PlayerSnapshot> {
    let app = app_id(session);
    if app.is_empty() {
        return None;
    }
    let name = player_name(&app);
    let status = session
        .GetPlaybackInfo()
        .and_then(|info| info.PlaybackStatus())
        .map(|s| status_name(s.0))
        .unwrap_or("");
    let props = session
        .TryGetMediaPropertiesAsync()
        .and_then(|op| op.join())
        .ok();
    let text = |value: windows::core::Result<windows::core::HSTRING>| {
        value
            .ok()
            .map(|s| s.to_string_lossy().trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let (title, artist, album) = match &props {
        Some(p) => (text(p.Title()), text(p.Artist()), text(p.AlbumTitle())),
        None => (None, None, None),
    };
    let now =
        (title.is_some() || artist.is_some() || album.is_some() || !status.is_empty()).then(|| {
            NowPlaying {
                player: name.clone(),
                title,
                artist,
                album,
                status: if status.is_empty() {
                    "Unknown".into()
                } else {
                    status.into()
                },
                native_rate: None,
                native_bits: None,
                track_id: None,
            }
        });
    Some(PlayerSnapshot {
        name,
        status: status.to_string(),
        now,
    })
}

/// Pause unambiguously matched players when the output device goes away.
pub fn pause_playing(streams: Option<&[StreamOwner]>) -> Vec<String> {
    let streams = streams.unwrap_or_default();
    let sessions = ComApartment::mta()
        .map_err(anyhow::Error::from)
        .and_then(|com| Ok((com, manager()?.GetSessions()?)));
    let (_com, sessions) = match sessions {
        Ok(sessions) => sessions,
        Err(err) => {
            log::info!(
                "output device gone; no player paused ({} stream candidates, playing GSMTC sessions unavailable: {err})",
                streams.len()
            );
            return Vec::new();
        }
    };
    let sessions: Vec<_> = sessions
        .into_iter()
        .filter(|s| {
            s.GetPlaybackInfo()
                .and_then(|i| i.PlaybackStatus())
                .is_ok_and(|st| status_name(st.0) == "Playing")
        })
        .map(|s| {
            let app = app_id(&s);
            let name = player_name(&app);
            (app, name, s)
        })
        .collect();
    // GSMTC does not provide a Core Audio session ID. Pause each unique
    // match once, even if several streams belong to the same player.
    let mut matched = vec![false; sessions.len()];
    for owner in streams {
        if let Some(index) = matching_session(
            owner.app_id.as_deref(),
            owner.package_family.as_deref(),
            &owner.names,
            &sessions,
        ) {
            matched[index] = true;
        }
    }
    let mut paused = Vec::new();
    for ((_, name, session), matched) in sessions.iter().zip(matched) {
        if !matched {
            continue;
        }
        match session.TryPauseAsync().and_then(|op| op.join()) {
            Ok(true) => paused.push(name.clone()),
            Ok(false) => log::warn!("{name} did not accept pause"),
            Err(err) => log::warn!("cannot pause {name}: {err}"),
        }
    }
    if paused.is_empty() {
        log::info!(
            "output device gone; no player paused ({} stream candidates, {} playing GSMTC sessions)",
            streams.len(),
            sessions.len()
        );
    }
    paused
}

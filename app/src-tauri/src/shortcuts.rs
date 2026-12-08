//! Volume keys as global shortcuts, through the desktop's GlobalShortcuts
//! portal (`org.freedesktop.portal.GlobalShortcuts`, xdg-desktop-portal).
//! KDE Plasma implements it on Wayland and X11. The portal asks the user to
//! confirm (and may let them pick other keys); the desktop keeps the choice.
//!
//! What a press does is up to the caller: the app hands it to the main
//! window, whose store makes the guarded volume write. This module only
//! talks to the portal, and turns presses and releases into steps
//! (`Repeater`: a held key repeats, but only once the backend has shown it
//! reports releases). A
//! session that is lost (the desktop closes it, the portal restarts) shows
//! as inactive and is registered again when the portal is back.
//!
//! The X11 fallback (no portal) and the Windows hotkeys live in the GUI
//! shell (`app/keys.rs`), on Tauri's global-shortcut plugin. The portal
//! client (`shortcuts/portal.rs`) is Linux only; the key model and the
//! repeater are shared.

use serde::Serialize;
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
mod portal;
#[cfg(target_os = "linux")]
pub use portal::*;

/// A volume key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyAction {
    Up,
    Down,
    Mute,
}

impl KeyAction {
    pub const ALL: [KeyAction; 3] = [KeyAction::Up, KeyAction::Down, KeyAction::Mute];

    /// The shortcut id registered with the portal.
    pub fn id(self) -> &'static str {
        match self {
            KeyAction::Up => "volume-up",
            KeyAction::Down => "volume-down",
            KeyAction::Mute => "volume-mute",
        }
    }

    pub fn from_id(id: &str) -> Option<KeyAction> {
        KeyAction::ALL.into_iter().find(|a| a.id() == id)
    }

    /// What the desktop's dialog and shortcut settings show.
    pub fn description(self) -> &'static str {
        match self {
            KeyAction::Up => "Audivane DSP: volume up",
            KeyAction::Down => "Audivane DSP: volume down",
            KeyAction::Mute => "Audivane DSP: mute",
        }
    }

    /// The key we ask for (a keysym name, as the shortcuts spec writes them).
    pub fn preferred_trigger(self) -> &'static str {
        match self {
            KeyAction::Up => "XF86AudioRaiseVolume",
            KeyAction::Down => "XF86AudioLowerVolume",
            KeyAction::Mute => "XF86AudioMute",
        }
    }

    /// The key's name as Windows shows it (its global hotkeys).
    pub fn windows_key(self) -> &'static str {
        match self {
            KeyAction::Up => "Volume Up",
            KeyAction::Down => "Volume Down",
            KeyAction::Mute => "Volume Mute",
        }
    }

    pub fn repeats(self) -> bool {
        self != KeyAction::Mute
    }
}

/// Which mechanism carries the keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    Portal,
    X11,
    /// Windows global hotkeys (`RegisterHotKey`): Windows leaves its own
    /// volume alone while they are registered.
    Windows,
}

/// One bound shortcut: the key the desktop assigned, as it describes it
/// (empty when it assigned none, e.g. because the key is taken).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Bound {
    pub action: KeyAction,
    pub trigger: String,
}

/// Where the volume keys stand, for the settings view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum KeysState {
    Off,
    #[cfg(windows)]
    SystemEndpoint,
    /// Asking the desktop; it may be showing a dialog.
    Starting,
    Active {
        via: Backend,
        bound: Vec<Bound>,
    },
    /// The user said no in the desktop's dialog.
    Declined,
    /// No way to register them here, or the desktop refused.
    Unavailable {
        reason: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyEvent {
    Pressed(KeyAction),
    Released(KeyAction),
}

// ------------------------------------------------------------------ repeat

/// First repeat after this long held, then every `REPEAT_EVERY`.
pub const REPEAT_DELAY: Duration = Duration::from_millis(400);
pub const REPEAT_EVERY: Duration = Duration::from_millis(90);

/// Turns presses and releases into volume steps.
///
/// - A held up/down key repeats only after this backend has reported a
///   release at least once; one that never does gets one step per press.
///   A hold of either key keeps going until its release (the ceiling and
///   the max rise still bound volume up).
/// - A second press of the held key before its release (a duplicate) does
///   nothing: no step, and the hold's timing stays as it is.
#[derive(Debug, Default)]
pub struct Repeater {
    releases_seen: bool,
    held: Option<Held>,
}

#[derive(Debug)]
struct Held {
    action: KeyAction,
    next: Instant,
}

impl Repeater {
    /// A key event: returns the step to take now, if any.
    pub fn event(&mut self, e: KeyEvent, now: Instant) -> Option<KeyAction> {
        match e {
            KeyEvent::Pressed(a) => {
                if self.held.as_ref().is_some_and(|h| h.action == a) {
                    // Pressed again before its release: a duplicate.
                    return None;
                }
                self.held = (self.releases_seen && a.repeats()).then(|| Held {
                    action: a,
                    next: now + REPEAT_DELAY,
                });
                Some(a)
            }
            KeyEvent::Released(a) => {
                self.releases_seen = true;
                if self.held.as_ref().is_some_and(|h| h.action == a) {
                    self.held = None;
                }
                None
            }
        }
    }

    /// When the next repeat is due (to sleep until), if one can come.
    pub fn deadline(&self) -> Option<Instant> {
        self.held.as_ref().map(|h| h.next)
    }

    /// Time passed: the repeat step due now, if any.
    pub fn tick(&mut self, now: Instant) -> Option<KeyAction> {
        let h = self.held.as_mut()?;
        if now < h.next {
            return None;
        }
        h.next = now + REPEAT_EVERY;
        Some(h.action)
    }
}

/// Runs a `Repeater` on its own thread: events go in, steps come out
/// through `on_step`. Dropping the sender ends the thread.
pub fn spawn_repeater(
    on_step: impl Fn(KeyAction) + Send + 'static,
) -> std::sync::mpsc::Sender<KeyEvent> {
    let (tx, rx) = std::sync::mpsc::channel::<KeyEvent>();
    std::thread::Builder::new()
        .name("volume-keys".into())
        .spawn(move || {
            let mut r = Repeater::default();
            loop {
                let got = match r.deadline() {
                    Some(at) => rx.recv_timeout(at.saturating_duration_since(Instant::now())),
                    None => rx
                        .recv()
                        .map_err(|_| std::sync::mpsc::RecvTimeoutError::Disconnected),
                };
                match got {
                    Ok(e) => {
                        if let Some(a) = r.event(e, Instant::now()) {
                            on_step(a);
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        if let Some(a) = r.tick(Instant::now()) {
                            on_step(a);
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        })
        .expect("spawn the volume-keys thread");
    tx
}

// ------------------------------------------------------------------ elsewhere

/// No GlobalShortcuts portal outside Linux: on Windows the keys are global
/// hotkeys through Tauri's global-shortcut plugin (`app/keys.rs`).
#[cfg(not(target_os = "linux"))]
pub struct PortalKeys;

#[cfg(not(target_os = "linux"))]
impl PortalKeys {
    pub fn stop(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> Instant {
        Instant::now()
    }

    /// Every step a hold gives within `secs` seconds of ticks.
    fn run(r: &mut Repeater, start: Instant, secs: u64) -> Vec<KeyAction> {
        let mut out = Vec::new();
        let mut t = start;
        while t < start + Duration::from_secs(secs) {
            t += Duration::from_millis(10);
            if let Some(a) = r.tick(t) {
                out.push(a);
            }
        }
        out
    }

    #[test]
    fn a_press_steps_once_and_holds_repeat_only_after_a_release_was_seen() {
        let now = t0();
        let mut r = Repeater::default();
        assert_eq!(
            r.event(KeyEvent::Pressed(KeyAction::Up), now),
            Some(KeyAction::Up)
        );
        // No release seen yet: no repeat, however long it is held, and the
        // next press (an autorepeating backend without releases) steps again.
        assert_eq!(r.deadline(), None);
        assert!(run(&mut r, now, 2).is_empty());
        assert_eq!(
            r.event(KeyEvent::Pressed(KeyAction::Up), now),
            Some(KeyAction::Up)
        );
        assert_eq!(r.event(KeyEvent::Released(KeyAction::Up), now), None);
        // Now the backend has shown it reports releases.
        assert_eq!(
            r.event(KeyEvent::Pressed(KeyAction::Down), now),
            Some(KeyAction::Down)
        );
        assert_eq!(r.deadline(), Some(now + REPEAT_DELAY));
        assert_eq!(r.tick(now + Duration::from_millis(100)), None);
        assert_eq!(r.tick(now + REPEAT_DELAY), Some(KeyAction::Down));
        assert_eq!(r.tick(now + REPEAT_DELAY + Duration::from_millis(10)), None);
        assert_eq!(
            r.tick(now + REPEAT_DELAY + REPEAT_EVERY),
            Some(KeyAction::Down)
        );
        r.event(
            KeyEvent::Released(KeyAction::Down),
            now + Duration::from_secs(1),
        );
        assert_eq!(r.tick(now + Duration::from_secs(2)), None);
        assert_eq!(r.deadline(), None);
    }
}

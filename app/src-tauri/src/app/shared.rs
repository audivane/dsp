//! The state every part of the shell works on: one `Shared` per process.

use super::hub::Hub;
use super::keys::Keys;
use super::osd::Osd;
use super::windows::ShowRequest;
use crate::client::{DaemonClient, Subscription};
use crate::shortcuts::{KeyAction, KeyEvent};
use crate::sni_watch::TrayHost;
use crate::tray::{TrayHandle, TrayModel};
use crate::ui_settings::UiSettings;
use crate::volume_step;
use crate::wheel::WheelAccumulator;
use crate::window_life::{Closing, IdleReaper};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub(crate) struct Shared {
    pub(crate) client: Arc<DaemonClient>,
    pub(crate) hub: Arc<Hub>,
    pub(crate) tray: Mutex<TrayModel>,
    pub(crate) tray_handle: Mutex<Option<TrayHandle>>,
    pub(crate) subscription: Mutex<Option<Subscription>>,
    pub(crate) spectrum_wanted: AtomicBool,
    pub(crate) settings: Mutex<UiSettings>,
    pub(crate) settings_path: Option<PathBuf>,
    pub(crate) keys: Mutex<Keys>,
    /// Steps from presses and releases (with repeat); also fed by the X11 grabs.
    pub(crate) key_events: Mutex<Option<Sender<KeyEvent>>>,
    pub(crate) osd: Mutex<Osd>,
    pub(crate) osd_gen: AtomicU64,
    /// When the popup last hid because it lost the focus (a click on the
    /// tray icon while it is open lands just after that: it then stays shut).
    pub(crate) popup_hid_at: Mutex<Option<Instant>>,
    pub(crate) popup_shown_at: Mutex<Option<Instant>>,
    pub(crate) main_focused: AtomicBool,
    pub(crate) popup_focused: AtomicBool,
    /// What the StatusNotifier watcher says (is there a tray at all).
    pub(crate) tray_host: Mutex<TrayHost>,
    /// Wheel deltas over the tray icon, gathered into whole notches.
    #[cfg_attr(
        not(target_os = "linux"),
        allow(dead_code, reason = "only the Linux tray reads wheel deltas")
    )]
    pub(crate) wheel: Mutex<WheelAccumulator>,
    /// Started with `--hidden` and not shown since.
    pub(crate) hidden_at_start: AtomicBool,
    /// Tray item rebuilds still to finish (a change of the left-click
    /// action replaces the item): the view keeps saying there is a tray
    /// meanwhile.
    pub(crate) tray_respawns: AtomicUsize,
    /// One rebuild at a time, so quick toggles cannot leave two items.
    pub(crate) tray_respawn_lock: Mutex<()>,
    /// What the main page asked to get back when it is made again (its
    /// scroll position); kept here because its webview is destroyed.
    pub(crate) main_view: Mutex<Option<Value>>,
    pub(crate) popup_life: Mutex<IdleReaper>,
    pub(crate) osd_life: Mutex<IdleReaper>,
    /// The newest volume level seen, for volume keys while the main
    /// window is gone.
    pub(crate) levels: Mutex<volume_step::Tracker>,
    /// Those keys, in order, to the thread that writes them.
    pub(crate) native_steps: Mutex<Option<Sender<(KeyAction, f64, String)>>>,
    /// Windows being destroyed, by label, with the show request made meanwhile.
    pub(crate) closing: Mutex<BTreeMap<String, Closing<ShowRequest>>>,
    /// Which close of the main window its time-out belongs to.
    pub(crate) main_close_gen: AtomicU64,
    /// A package upgrade replaced the binary but relaunching into it
    /// failed: the window and the tray ask for a restart.
    pub(crate) update_pending: AtomicBool,
    /// A replaced binary is ready, but the main window had the focus: the
    /// relaunch waits until the user leaves it (`relaunch_when_away`).
    pub(crate) upgrade_waiting: AtomicBool,
    /// An upgrade check is running (one at a time).
    pub(crate) upgrade_checking: AtomicBool,
}

impl Shared {
    /// A tray icon can bring the window back: the watcher reports a host
    /// and our item is up.
    pub(crate) fn tray_live(&self) -> bool {
        self.tray_host
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .available
            && self
                .tray_handle
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()
    }

    /// What the settings view reports: a tray host, and our item up or
    /// being replaced right now.
    pub(crate) fn tray_shown(&self) -> bool {
        self.tray_live()
            || (self.tray_respawns.load(Ordering::SeqCst) > 0
                && self
                    .tray_host
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .available)
    }

    /// Close-to-tray follows the tray's liveness.
    pub(crate) fn sync_close_to_tray(&self) {
        self.hub.no_tray.store(!self.tray_live(), Ordering::Relaxed);
    }
}

pub(crate) type AppState = Arc<Shared>;

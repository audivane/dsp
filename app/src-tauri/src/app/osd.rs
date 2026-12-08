//! The volume on-screen display: Plasma's own when it has one, else our own
//! window (on Windows always ours), and the level changes in status events
//! that show it.

use super::shared::{AppState, Shared};
use super::windows::{ShowRequest, free_when_idle, place, show_request};
use super::{OSD, OSD_SHOW, OSD_SIZE};
use crate::placement;
use crate::plasma_osd;
use crate::ui_settings::OsdMode;
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

/// The volume level last seen in a status event (for the "any change" OSD).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SeenLevel {
    instance: Option<String>,
    volume_db: f64,
    muted: bool,
}

#[derive(Default)]
pub(crate) struct Osd {
    /// The last payload shown (a page that loads late asks for it).
    last: Option<Value>,
    /// The page has loaded and listens.
    pub(crate) ready: bool,
    /// Show once the page is ready.
    pub(crate) pending: bool,
    /// When a key or the tray wheel last showed it.
    key_at: Option<Instant>,
    pub(crate) seen: Option<SeenLevel>,
}

/// Show the on-screen display with `payload` (`volume_db`, `muted`,
/// `min_db`, `max_db`, optional `note`). `source` is `keys`/`scroll` (the
/// main window answering a step) or `other` (a level change seen in status).
pub(crate) fn osd_show_payload(app: &AppHandle, payload: Value, source: &str) {
    let state = app.state::<AppState>().inner().clone();
    let mode = state.settings.lock().unwrap_or_else(|e| e.into_inner()).osd;
    let from_keys = source != "other";
    match mode {
        OsdMode::Off => return,
        OsdMode::Keys if !from_keys => return,
        _ => {}
    }
    {
        let mut osd = state.osd.lock().unwrap_or_else(|e| e.into_inner());
        if from_keys {
            osd.key_at = Some(Instant::now());
        } else if osd
            .key_at
            .is_some_and(|t| t.elapsed() < Duration::from_millis(1500))
        {
            // The echo of a key step: the key's own OSD already shows it.
            return;
        }
        osd.last = Some(payload.clone());
    }
    let gen_ = state.osd_gen.fetch_add(1, Ordering::Relaxed) + 1;
    let app = app.clone();
    // Off the calling thread: the Plasma call may take up to its timeout.
    std::thread::spawn(move || {
        if plasma_osd::is_plasma(std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref()) {
            let display = plasma_osd_display(&payload);
            if plasma_osd::show(&display) {
                return;
            }
        }
        own_osd(&app, payload, gen_);
    });
}

/// Plasma's OSD display (icon, label and bar percent) for a payload.
fn plasma_osd_display(p: &Value) -> plasma_osd::Display {
    let db = p["volume_db"].as_f64();
    let lo = p["min_db"].as_f64().unwrap_or(-80.0);
    let hi = p["max_db"].as_f64().unwrap_or(0.0);
    plasma_osd::format(
        db,
        p["muted"].as_bool().unwrap_or(false),
        lo,
        hi,
        p["note"].as_str(),
    )
}

/// A Wayland session (GTK draws natively there). GTK3 cannot keep a new
/// window from taking the focus on Wayland, so our own OSD window is only
/// mapped there while an Audivane window has the focus anyway.
fn wayland_session() -> bool {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    if var("GDK_BACKEND").is_some_and(|b| b.starts_with("x11")) {
        return false;
    }
    var("XDG_SESSION_TYPE").as_deref() == Some("wayland") || var("WAYLAND_DISPLAY").is_some()
}

/// Our own OSD window (no Plasma OSD): shown for `OSD_SHOW`, then hidden.
pub(crate) fn own_osd(app: &AppHandle, payload: Value, gen_: u64) {
    let state = app.state::<AppState>().inner().clone();
    if wayland_session()
        && !state.main_focused.load(Ordering::Relaxed)
        && !state.popup_focused.load(Ordering::Relaxed)
    {
        log::debug!("OSD skipped: on Wayland it could take the focus from another app");
        return;
    }
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || {
        let st = app2.state::<AppState>();
        let Some(ShowRequest::Osd(payload, _)) =
            show_request(&st, OSD, ShowRequest::Osd(payload, gen_))
        else {
            // Being freed: shown in a new window once the old one is gone.
            return;
        };
        let w = match app2.get_webview_window(OSD) {
            Some(w) => w,
            None => match osd_window(&app2) {
                Ok(w) => w,
                Err(e) => {
                    log::warn!("cannot open the on-screen display: {e}");
                    return;
                }
            },
        };
        let ready = {
            let mut osd = st.osd.lock().unwrap_or_else(|e| e.into_inner());
            osd.pending = !osd.ready;
            osd.ready
        };
        st.osd_life
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .shown();
        let _ = app2.emit_to(OSD, "osd", payload);
        if ready && !w.is_visible().unwrap_or(false) {
            place(&app2, &w, None, OSD_SIZE, placement::osd);
            show_quietly(&w);
        }
    });
    let app3 = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(OSD_SHOW);
        let state = app3.state::<AppState>();
        if state.osd_gen.load(Ordering::Relaxed) != gen_ {
            return;
        }
        state.osd.lock().unwrap_or_else(|e| e.into_inner()).pending = false;
        let a = app3.clone();
        let _ = app3.run_on_main_thread(move || {
            if let Some(w) = a.get_webview_window(OSD) {
                hide_quietly(&w);
                let ticket = a
                    .state::<AppState>()
                    .osd_life
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .hidden();
                free_when_idle(&a, OSD, ticket, |s| &s.osd_life);
            }
        });
    });
}

/// Show the OSD without taking the focus. On Windows a window shown
/// through Tauri is activated even when it cannot be focused by a click,
/// so the OSD is shown and hidden with `ShowWindow` directly (its webview
/// stays visible; only the window is). Main thread.
pub(crate) fn show_quietly(w: &WebviewWindow) {
    #[cfg(windows)]
    if let Ok(hwnd) = w.hwnd() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{SW_SHOWNOACTIVATE, ShowWindow};
        // SAFETY: the OSD's own window handle, on the main thread.
        unsafe { ShowWindow(hwnd.0, SW_SHOWNOACTIVATE) };
        return;
    }
    let _ = w.show();
}

/// Hide the OSD (the counterpart of [`show_quietly`]). Main thread.
pub(crate) fn hide_quietly(w: &WebviewWindow) {
    #[cfg(windows)]
    if let Ok(hwnd) = w.hwnd() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};
        // SAFETY: the OSD's own window handle, on the main thread.
        unsafe { ShowWindow(hwnd.0, SW_HIDE) };
        return;
    }
    let _ = w.hide();
}

pub(crate) fn osd_window(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    WebviewWindowBuilder::new(app, OSD, WebviewUrl::App("index.html".into()))
        .title("Audivane DSP volume display")
        .inner_size(OSD_SIZE.0, OSD_SIZE.1)
        .resizable(false)
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible_on_all_workspaces(true)
        .focused(false)
        .focusable(false)
        .shadow(false)
        .visible(false)
        .build()
}

/// The main window answered a volume key: show what it set.
#[tauri::command]
pub(crate) fn osd_show(app: AppHandle, payload: Value, source: String) {
    osd_show_payload(&app, payload, &source);
}

/// The OSD page has loaded: it gets the latest payload, and is shown if a
/// change is waiting for it.
#[tauri::command]
pub(crate) fn osd_ready(app: AppHandle) -> Option<Value> {
    let state = app.state::<AppState>().inner().clone();
    let (last, show) = {
        let mut osd = state.osd.lock().unwrap_or_else(|e| e.into_inner());
        osd.ready = true;
        (osd.last.clone(), std::mem::replace(&mut osd.pending, false))
    };
    if show {
        let app2 = app.clone();
        let _ = app.run_on_main_thread(move || {
            if let Some(w) = app2.get_webview_window(OSD) {
                place(&app2, &w, None, OSD_SIZE, placement::osd);
                show_quietly(&w);
            }
        });
    }
    last
}

/// A status event: a level change from any source shows the OSD when the
/// user asked for that and none of our own windows has the focus (the
/// slider being dragged is already in view).
pub(crate) fn osd_from_status(app: &AppHandle, state: &Shared, status: &Value) {
    let v = &status["volume"];
    let (Some(db), Some(muted)) = (v["volume_db"].as_f64(), v["muted"].as_bool()) else {
        return;
    };
    let now = SeenLevel {
        instance: v["instance"].as_str().map(str::to_string),
        volume_db: db,
        muted,
    };
    let changed = {
        let mut osd = state.osd.lock().unwrap_or_else(|e| e.into_inner());
        let prev = osd.seen.replace(now.clone());
        // A first status, or another daemon: not a change anyone made.
        prev.is_some_and(|p| {
            p.instance == now.instance && (p.volume_db != now.volume_db || p.muted != now.muted)
        })
    };
    if !changed
        || state.main_focused.load(Ordering::Relaxed)
        || state.popup_focused.load(Ordering::Relaxed)
    {
        return;
    }
    osd_show_payload(
        app,
        json!({
            "volume_db": db,
            "muted": muted,
            "min_db": v["min_db"].as_f64(),
            "max_db": v["max_db"].as_f64(),
        }),
        "other",
    );
}

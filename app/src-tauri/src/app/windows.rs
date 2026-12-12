//! The three webviews: showing, placing, destroying and remaking them, and
//! the show requests made while one is being destroyed.

use super::osd::own_osd;
use super::shared::{AppState, Shared};
use super::{MAIN, MAIN_CLOSE_WAIT, OSD, POPUP, POPUP_SIZE};
use crate::placement;
use crate::ui_settings::TrayClick;
use crate::window_life::{Closing, IDLE_FREE, IdleReaper};
use serde_json::Value;
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, State, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder,
};
use tauri_plugin_window_state::{AppHandleExt, StateFlags};

/// A show request kept while its window is being destroyed (`Closing`),
/// replayed once it is gone.
#[derive(Debug)]
pub(crate) enum ShowRequest {
    Main(Option<String>),
    Popup(Option<(i32, i32)>, Option<String>),
    Osd(Value, u64),
}

pub(crate) fn show_main(app: &AppHandle) {
    present_main(app, None);
}

/// Show and raise a window. On Wayland a window may only take the focus
/// with an activation token from the user's action (the tray click); GTK
/// uses it through the startup id. Runs on the main thread.
pub(crate) fn present(w: &WebviewWindow, token: Option<&str>, focus: bool) {
    #[cfg(not(target_os = "linux"))]
    let _ = token;
    #[cfg(target_os = "linux")]
    if let Some(t) = token {
        use gtk::prelude::GtkWindowExt;
        if let Ok(gw) = w.gtk_window() {
            gw.set_startup_id(t);
        }
    }
    let _ = w.show();
    let _ = w.unminimize();
    if focus {
        let _ = w.set_focus();
    }
}

/// The main window, made from the app config when it is not there: at
/// start (unless `--hidden`), and after it was closed to the tray, which
/// destroys it. Main thread only.
pub(crate) fn main_window(app: &AppHandle) -> Option<WebviewWindow> {
    if let Some(w) = app.get_webview_window(MAIN) {
        return Some(w);
    }
    let mut cfg = app
        .config()
        .app
        .windows
        .iter()
        .find(|w| w.label == MAIN)?
        .clone();
    // First size: 75 % of the screen's height (and no wider than 90 % of
    // it). A size saved from an earlier run replaces it (window state).
    if let Ok(Some(m)) = app.primary_monitor() {
        let s = m.size().to_logical::<f64>(m.scale_factor());
        if s.height > 0.0 && s.width > 0.0 {
            cfg.height = (s.height * 0.75).max(cfg.min_height.unwrap_or(0.0));
            cfg.width = cfg
                .width
                .min(s.width * 0.9)
                .max(cfg.min_width.unwrap_or(0.0));
        }
    }
    match WebviewWindowBuilder::from_config(app, &cfg).and_then(|b| b.build()) {
        Ok(w) => {
            let zoom = app
                .state::<AppState>()
                .settings
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .zoom;
            apply_zoom(&w, zoom);
            // Its meters come back with it (the spectrum when its page
            // asks); at start the subscription is made after this and
            // asks for them itself.
            if let Some(sub) = app
                .state::<AppState>()
                .subscription
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                sub.set_meters(true);
            }
            Some(w)
        }
        Err(e) => {
            log::error!("cannot open the main window: {e}");
            None
        }
    }
}

/// Zoom the main window's page (the `zoom` setting): the webview's own zoom
/// (WebKitGTK's zoom level, WebView2's zoom factor), as a browser's Ctrl+=.
/// The popup and the on-screen display keep 100 %: their windows are sized
/// to their content.
pub(crate) fn apply_zoom(w: &WebviewWindow, zoom: f64) {
    if let Err(e) = w.set_zoom(zoom) {
        log::warn!("cannot zoom the main window: {e}");
    }
}

/// Close the main window to the tray: its size and place are saved, it is
/// hidden at once, and the meters and spectrum it showed are no longer
/// asked of the daemon. The page is asked for its scroll position
/// (`main-closing`); its answer (`main_close_ready`), or a short time-out,
/// destroys the window and its webview. Main thread only.
pub(crate) fn close_main_to_tray(app: &AppHandle, window: &tauri::Window) {
    let state = app.state::<AppState>().inner().clone();
    if !begin_closing(&state, MAIN) {
        return;
    }
    let _ = app.save_window_state(StateFlags::SIZE | StateFlags::POSITION | StateFlags::MAXIMIZED);
    main_gone(app);
    let _ = window.hide();
    let close = state.main_close_gen.fetch_add(1, Ordering::SeqCst) + 1;
    let _ = app.emit_to(MAIN, "main-closing", ());
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(MAIN_CLOSE_WAIT);
        let a = app.clone();
        let _ = app.run_on_main_thread(move || {
            let st = a.state::<AppState>();
            if st.main_close_gen.load(Ordering::SeqCst) == close {
                finish_main_close(&a);
            }
        });
    });
}

/// The page handed over its place (or did not answer in time): destroy the
/// main window, once per close. Main thread only.
fn finish_main_close(app: &AppHandle) {
    let state = app.state::<AppState>().inner().clone();
    if !queue_closing(&state, MAIN) {
        return;
    }
    match app.get_webview_window(MAIN) {
        Some(w) => destroy_webview_window(app, w),
        None => closing_done(app, MAIN),
    }
}

/// The closing main page's last place (its scroll position, or null);
/// the window is destroyed after this.
#[tauri::command]
pub(crate) fn main_close_ready(app: AppHandle, view: Option<Value>) {
    if let Some(v) = view {
        *app.state::<AppState>()
            .main_view
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(v);
    }
    let a = app.clone();
    let _ = app.run_on_main_thread(move || finish_main_close(&a));
}

/// Destroy a window with its webview, ending the web process first: WebKit
/// keeps a destroyed view's process alive, and a new view never reuses it. If
/// destroying fails, closing ends and a show request kept meanwhile runs on
/// the window as it is.
pub(crate) fn destroy_webview_window(app: &AppHandle, w: WebviewWindow) {
    let label = w.label().to_string();
    let (w2, a) = (w.clone(), app.clone());
    let queued = w.with_webview(move |pw| {
        #[cfg(target_os = "linux")]
        {
            use webkit2gtk::WebViewExt;
            pw.inner().terminate_web_process();
        }
        #[cfg(not(target_os = "linux"))]
        let _ = pw;
        if let Err(e) = w2.destroy() {
            log::warn!("cannot destroy the {} window: {e}", w2.label());
            closing_done(&a, w2.label());
        }
    });
    if queued.is_err() && w.destroy().is_err() {
        log::warn!("cannot destroy the {label} window");
        closing_done(app, &label);
    }
}

/// Mark `label` as closing; false when it already is.
pub(crate) fn begin_closing(state: &Shared, label: &str) -> bool {
    state
        .closing
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(label.to_string())
        .or_default()
        .begin()
}

/// The destruction of `label` may be queued now (once per close).
pub(crate) fn queue_closing(state: &Shared, label: &str) -> bool {
    state
        .closing
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(label.to_string())
        .or_default()
        .queue()
}

/// A show request for `label`: handed back when it may run now, kept
/// while the window is being destroyed. Main thread only, like the
/// `Destroyed` event that replays it.
pub(crate) fn show_request(state: &Shared, label: &str, req: ShowRequest) -> Option<ShowRequest> {
    state
        .closing
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(label.to_string())
        .or_default()
        .request(req)
}

/// `label` is gone (or could not be destroyed): replay what was asked
/// for meanwhile.
pub(crate) fn closing_done(app: &AppHandle, label: &str) {
    let req = app
        .state::<AppState>()
        .closing
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_mut(label)
        .and_then(Closing::done);
    match req {
        Some(ShowRequest::Main(token)) => present_main(app, token),
        Some(ShowRequest::Popup(click, token)) => open_popup(app, click, token),
        Some(ShowRequest::Osd(payload, gen_)) => own_osd(app, payload, gen_),
        None => {}
    }
}

/// The main webview is going or gone (closed to the tray, or destroyed any
/// other way): stop everything that only fed it.
pub(crate) fn main_gone(app: &AppHandle) {
    let state = app.state::<AppState>();
    state.hub.set_shown(false, false);
    state.hub.detach(MAIN);
    state.main_focused.store(false, Ordering::Relaxed);
    state.spectrum_wanted.store(false, Ordering::Relaxed);
    state.hub.clear_spectrum();
    if let Some(sub) = state
        .subscription
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        sub.set_spectrum(false);
        sub.set_meters(false);
    }
}

/// The main page keeps what it wants back after being made again (its
/// scroll position) here, since its webview does not outlive a close to
/// the tray.
#[tauri::command]
pub(crate) fn main_view_save(state: State<'_, AppState>, view: Value) {
    *state.main_view.lock().unwrap_or_else(|e| e.into_inner()) = Some(view);
}

#[tauri::command]
pub(crate) fn main_view_load(state: State<'_, AppState>) -> Option<Value> {
    state
        .main_view
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

pub(crate) fn present_main(app: &AppHandle, token: Option<String>) {
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || {
        let st = app2.state::<AppState>().inner().clone();
        let Some(ShowRequest::Main(token)) = show_request(&st, MAIN, ShowRequest::Main(token))
        else {
            // Being destroyed: shown again, made afresh, once it is gone.
            return;
        };
        if let Some(w) = main_window(&app2) {
            present(&w, token.as_deref(), true);
            let st = app2.state::<AppState>();
            st.hub.set_shown(true, false);
            st.hidden_at_start.store(false, Ordering::Relaxed);
        }
    });
}

// ---------------------------------------------------------------- popup

/// Left click on the tray icon.
pub(crate) fn on_tray_click(app: &AppHandle, click: (i32, i32), token: Option<String>) {
    let state = app.state::<AppState>();
    let action = state
        .settings
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .tray_click;
    match action {
        TrayClick::Popup => open_popup(app, Some(click), token),
        // With the menu on left click the host opens the menu itself and
        // never calls Activate; this is only reached in between, while the
        // item is being replaced.
        TrayClick::Menu => present_main(app, token),
    }
}

/// Open the popup near `click`, or close it when it is open (a click on
/// the icon while it shows closes it, even though the click took the focus
/// from it first).
pub(crate) fn open_popup(app: &AppHandle, click: Option<(i32, i32)>, token: Option<String>) {
    let state = app.state::<AppState>().inner().clone();
    let just_hid = state
        .popup_hid_at
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some_and(|t| t.elapsed() < Duration::from_millis(350));
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || {
        let Some(ShowRequest::Popup(click, token)) =
            show_request(&state, POPUP, ShowRequest::Popup(click, token))
        else {
            return;
        };
        let w = match app2.get_webview_window(POPUP) {
            Some(w) => w,
            None => match popup_window(&app2) {
                Ok(w) => w,
                Err(e) => {
                    log::warn!("cannot open the volume popup: {e}");
                    return;
                }
            },
        };
        if w.is_visible().unwrap_or(false) {
            hide_popup_window(&app2, &w);
            return;
        }
        if just_hid && click.is_some() {
            return;
        }
        place(&app2, &w, click, POPUP_SIZE, |area, size| {
            placement::popup(click, area, size)
        });
        *state
            .popup_shown_at
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        state
            .popup_life
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .shown();
        present(&w, token.as_deref(), true);
        let _ = app2.emit_to(POPUP, "popup-shown", ());
    });
}

/// Windows: make the popup and our OSD window (hidden) a few seconds after
/// start, so the first tray click or volume key shows a painted page.
#[cfg(windows)]
pub(crate) fn prewarm_helpers(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(3));
        let a = app.clone();
        let _ = app.run_on_main_thread(move || {
            if a.get_webview_window(POPUP).is_none()
                && let Err(e) = popup_window(&a)
            {
                log::warn!("cannot make the volume popup: {e}");
            }
            if a.get_webview_window(OSD).is_none()
                && let Err(e) = super::osd::osd_window(&a)
            {
                log::warn!("cannot make the on-screen display: {e}");
            }
        });
    });
}

fn popup_window(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    WebviewWindowBuilder::new(app, POPUP, WebviewUrl::App("index.html".into()))
        .title("Audivane DSP volume")
        .inner_size(POPUP_SIZE.0, POPUP_SIZE.1)
        .resizable(false)
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible(false)
        .build()
}

pub(crate) fn hide_popup_window(app: &AppHandle, w: &WebviewWindow) {
    let _ = w.hide();
    let state = app.state::<AppState>();
    state.popup_focused.store(false, Ordering::Relaxed);
    *state.popup_hid_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    let ticket = state
        .popup_life
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .hidden();
    free_when_idle(app, POPUP, ticket, |s| &s.popup_life);
}

/// Destroy the helper window `label` once `ticket` comes due, if it was not
/// shown again meanwhile (see `window_life`). Not on Windows: a new
/// WebView2 takes well over a second to paint there, so the popup and the
/// OSD are made once, soon after start ([`prewarm_helpers`]), and kept.
pub(crate) fn free_when_idle(
    app: &AppHandle,
    label: &'static str,
    ticket: u64,
    life: fn(&Shared) -> &Mutex<IdleReaper>,
) {
    if cfg!(windows) {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(IDLE_FREE);
        let a = app.clone();
        let _ = app.run_on_main_thread(move || {
            let state = a.state::<AppState>();
            let due = life(&state)
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .due(ticket);
            if !due {
                return;
            }
            if let Some(w) = a.get_webview_window(label)
                && !w.is_visible().unwrap_or(false)
                && begin_closing(&state, label)
                && queue_closing(&state, label)
            {
                log::debug!("freeing the {label} window");
                destroy_webview_window(&a, w);
            }
            // The `Destroyed` event does the rest.
        });
    });
}

/// A helper window is gone: its page no longer listens.
pub(crate) fn helper_gone(app: &AppHandle, label: &str) {
    let state = app.state::<AppState>();
    state.hub.detach(label);
    if label == POPUP {
        state.popup_focused.store(false, Ordering::Relaxed);
        state
            .popup_life
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .freed();
    } else if label == OSD {
        let mut osd = state.osd.lock().unwrap_or_else(|e| e.into_inner());
        osd.ready = false;
        osd.pending = false;
        drop(osd);
        state
            .osd_life
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .freed();
    }
}

/// Put a window where `pos` says on the monitor of `near` (else the
/// primary one). Wayland compositors ignore this and place it themselves.
pub(crate) fn place(
    app: &AppHandle,
    w: &WebviewWindow,
    near: Option<(i32, i32)>,
    size: (f64, f64),
    pos: impl Fn(placement::Area, (i32, i32)) -> (i32, i32),
) {
    let monitor = near
        .filter(|&p| p != (0, 0))
        .and_then(|(x, y)| app.monitor_from_point(x as f64, y as f64).ok().flatten())
        .or_else(|| app.primary_monitor().ok().flatten());
    let Some(m) = monitor else { return };
    let wa = m.work_area();
    let area = placement::Area {
        x: wa.position.x,
        y: wa.position.y,
        w: wa.size.width as i32,
        h: wa.size.height as i32,
    };
    let scale = m.scale_factor();
    let px = (
        (size.0 * scale).round() as i32,
        (size.1 * scale).round() as i32,
    );
    let (x, y) = pos(area, px);
    let _ = w.set_position(PhysicalPosition::new(x, y));
}

/// The popup's Escape, or its "Open Audivane" link.
#[tauri::command]
pub(crate) fn popup_hide(app: AppHandle) {
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(w) = app2.get_webview_window(POPUP) {
            hide_popup_window(&app2, &w);
        }
    });
}

#[tauri::command]
pub(crate) fn show_main_window(app: AppHandle) {
    show_main(&app);
}

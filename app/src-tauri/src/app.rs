//! Tauri shell: commands for the webviews, the event channel, the tray
//! (icon, menu, volume popup), the volume keys and on-screen display,
//! close-to-tray, single instance and remembered window size.
//!
//! Three webviews load the same frontend and pick their view by window
//! label: `main` (the app), `popup` (the tray's volume popup) and `osd` (the
//! on-screen volume display). Each has its own store and event channel; the
//! main one also gets meters and spectrum.
//!
//! Each webview is its own WebKit web process and is not kept while nobody
//! looks at it: closing the main window to the tray destroys it (and drops the
//! meters and spectrum topics), showing it makes it again; the popup and our
//! OSD window are made when first needed and destroyed
//! [`crate::window_life::IDLE_FREE`] after they were last hidden (on
//! Windows they are made soon after start and kept, see
//! `windows::prewarm_helpers`). While the
//! main window is gone the volume keys and the tray wheel are handled here
//! (`volume_step`) instead of by its store.
//!
//! The parts live in `app/`: `shared` (the state every one of them works on),
//! `hub` (the webview event channel), `commands`, `updates`, `tray`,
//! `windows`, `osd`, `keys`, `settings` and `phone` (phone control).

const MAIN: &str = "main";
const POPUP: &str = "popup";
const OSD: &str = "osd";
/// Popup and OSD sizes (logical pixels; the views are laid out for them).
const POPUP_SIZE: (f64, f64) = (320.0, 184.0);
const OSD_SIZE: (f64, f64) = (280.0, 104.0);
/// How long the OSD stays up after the last change.
const OSD_SHOW: Duration = Duration::from_millis(1200);
/// How long a closing main window waits for its page to hand over its
/// place (scroll position) before it is destroyed anyway.
const MAIN_CLOSE_WAIT: Duration = Duration::from_millis(500);

mod commands;
mod files;
mod hub;
mod keys;
mod osd;
mod phone;
mod settings;
mod shared;
mod tray;
mod updates;
mod windows;

// Called by the tray item. No wheel events reach a Windows tray icon.
#[cfg(target_os = "linux")]
pub(crate) use keys::on_tray_scroll;
pub(crate) use tray::tray_action;
pub(crate) use windows::{on_tray_click, present_main};

use crate::client::{DaemonClient, PathFn, SubMsg, Subscription};
use crate::sni_watch::TrayHost;
use crate::tray::TrayModel;
use crate::ui_settings::{self, TrayClick, UiSettings};
use crate::wheel::WheelAccumulator;
use crate::window_life::IdleReaper;
use crate::{autostart, paths, relaunch, volume_step};
use hub::Hub;
use keys::{Keys, start_keys};
use osd::{Osd, osd_from_status};
use serde_json::Value;
use shared::{AppState, Shared};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Manager, RunEvent, WindowEvent};
use tauri_plugin_window_state::{AppHandleExt, StateFlags};
use tray::{refresh_model, refresh_tray, start_tray, update_tray_from};
use updates::{UPGRADE_POLL, check_for_upgrade, relaunch_when_away};
use windows::{
    close_main_to_tray, closing_done, free_when_idle, helper_gone, hide_popup_window, main_gone,
    main_window, show_main,
};

/// The AppImage file the app runs from (`$APPIMAGE`, as Tauri resolved it).
pub(crate) fn env_appimage(env: &tauri::Env) -> Option<std::ffi::OsString> {
    #[cfg(target_os = "linux")]
    return env.appimage.clone();
    #[cfg(not(target_os = "linux"))]
    {
        let _ = env;
        None
    }
}

/// First run: start in the tray at login by default, and write the
/// settings so this happens once.
fn first_run_defaults(app: &AppHandle, settings: &UiSettings) {
    let env = app.env();
    if let (Ok(path), Ok(binary)) = (
        autostart::entry_path(),
        tauri::process::current_binary(&env),
    ) {
        let exe = autostart::launcher(env_appimage(&env), binary);
        if let Err(e) = autostart::set_enabled(&path, true, &exe) {
            log::warn!("start at login: {e}");
        }
    }
    if let Ok(p) = ui_settings::path()
        && let Err(e) = ui_settings::save(&p, settings)
    {
        log::warn!("{e}");
    }
}

pub fn run() {
    // stderr, which the session journal keeps for a desktop-launched app.
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .format_timestamp_millis()
        .init();
    let context = tauri::generate_context!();
    // Relaunched into a new binary (`relaunch_now`): the old image's
    // single-instance name may still look taken for a moment, its WebKit
    // processes are still our children, and its main view's place came along.
    let relaunched = std::env::var_os(relaunch::ENV_RELAUNCHED).is_some();
    let relaunched_view: Option<Value> = if relaunched {
        relaunch::wait_name_free(
            &format!("{}.SingleInstance", context.config().identifier),
            Duration::from_secs(3),
        );
        relaunch::reap(relaunch::parse_pids(
            &std::env::var(relaunch::ENV_REAP).unwrap_or_default(),
        ));
        std::env::var(relaunch::ENV_MAIN_VIEW)
            .ok()
            .and_then(|v| serde_json::from_str(&v).ok())
    } else {
        None
    };
    let path: PathFn = Arc::new(paths::socket_path);
    let settings_path = ui_settings::path().map_err(|e| log::warn!("{e}")).ok();
    // No settings file yet: the app's first run on this account.
    let first_run = settings_path.as_ref().is_some_and(|p| !p.exists());
    let settings = settings_path
        .as_deref()
        .map(ui_settings::load)
        .unwrap_or_default();
    let shared: AppState = Arc::new(Shared {
        client: Arc::new(DaemonClient::new(path.clone())),
        hub: Arc::new(Hub::default()),
        tray: Mutex::new(TrayModel::default()),
        tray_handle: Mutex::new(None),
        subscription: Mutex::new(None),
        spectrum_wanted: AtomicBool::new(false),
        settings: Mutex::new(settings.clone()),
        settings_path,
        keys: Mutex::new(Keys::default()),
        key_events: Mutex::new(None),
        osd: Mutex::new(Osd::default()),
        osd_gen: AtomicU64::new(0),
        popup_hid_at: Mutex::new(None),
        popup_shown_at: Mutex::new(None),
        main_focused: AtomicBool::new(false),
        popup_focused: AtomicBool::new(false),
        tray_host: Mutex::new(TrayHost::default()),
        wheel: Mutex::new(WheelAccumulator::default()),
        hidden_at_start: AtomicBool::new(false),
        tray_respawns: AtomicUsize::new(0),
        tray_respawn_lock: Mutex::new(()),
        main_view: Mutex::new(relaunched_view),
        popup_life: Mutex::new(IdleReaper::default()),
        osd_life: Mutex::new(IdleReaper::default()),
        levels: Mutex::new(volume_step::Tracker::default()),
        native_steps: Mutex::new(None),
        closing: Mutex::new(BTreeMap::new()),
        main_close_gen: AtomicU64::new(0),
        update_pending: AtomicBool::new(false),
        upgrade_waiting: AtomicBool::new(false),
        upgrade_checking: AtomicBool::new(false),
    });
    // Until the tray-host watch says otherwise there is no tray: closing
    // the window quits.
    shared.hub.no_tray.store(true, Ordering::Relaxed);
    let start_hidden = std::env::args().any(|a| a == "--hidden");

    let app = tauri::Builder::default()
        // Must be first: a second launch just shows the running window.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main(app)
        }))
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_state_flags(StateFlags::SIZE | StateFlags::POSITION | StateFlags::MAXIMIZED)
                // Only the main window: the popup and the OSD are placed
                // next to the tray each time.
                .with_denylist(&[POPUP, OSD])
                .build(),
        )
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .manage(shared.clone())
        .manage(phone::Phone::default())
        .manage(std::sync::Arc::new(crate::files::Deck::default()))
        .invoke_handler(tauri::generate_handler![
            commands::daemon_call,
            files::files_open,
            files::files_read,
            files::files_prepare,
            files::inspect_physical_design,
            files::files_export,
            files::files_save_json,
            files::files_cancel,
            files::files_close,
            hub::daemon_subscribe,
            hub::meters_ack,
            hub::spectrum_ack,
            hub::spectrum_enable,
            commands::start_engine,
            commands::engine_at_login,
            commands::set_engine_at_login,
            commands::engine_last_error,
            commands::restart_engine,
            commands::app_version,
            updates::restart_app,
            updates::app_update_pending,
            updates::appimage_setup,
            updates::appimage_install,
            commands::ir_info,
            commands::speaker_response,
            commands::overlays_list,
            commands::overlay_save,
            commands::overlay_delete,
            commands::impedance_import,
            commands::desktop_library,
            commands::companion_open,
            windows::popup_hide,
            windows::show_main_window,
            osd::osd_show,
            osd::osd_ready,
            settings::ui_settings,
            settings::set_ui_settings,
            settings::set_autostart,
            windows::main_view_save,
            windows::main_view_load,
            windows::main_close_ready,
            phone::phone_status,
            phone::phone_check,
            phone::phone_fix,
            phone::phone_off,
            phone::phone_pair,
            phone::phone_pair_cancel,
            phone::phone_devices,
            phone::phone_rename,
            phone::phone_unpair,
            phone::phone_watch,
            phone::phone_take_open
        ])
        .setup(move |app| {
            let handle = app.handle().clone();
            if first_run {
                first_run_defaults(&handle, &settings);
            }
            shared
                .tray
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pair_phone = phone::available(&handle);
            // The main window is not in the config's start-up windows
            // (`create: false`): with `--hidden` it is not made at all
            // until it is shown (after a few seconds if no tray comes up).
            if start_hidden {
                shared.hidden_at_start.store(true, Ordering::Relaxed);
            } else if main_window(&handle).is_some() {
                shared.hub.set_shown(true, false);
            }
            // The tray item and the tray-host watch run on their own
            // threads: nothing here waits on D-Bus.
            start_tray(
                &handle,
                settings.tray_click == TrayClick::Menu,
                start_hidden,
            );

            if settings.volume_keys {
                start_keys(&handle);
            }
            #[cfg(windows)]
            windows::prewarm_helpers(&handle);

            // Event subscription: forwards to the webviews and drives the tray.
            let state = shared.clone();
            let h = handle.clone();
            let sink = Arc::new(move |msg: SubMsg| {
                // Meter and spectrum frames go straight to the main window:
                // nothing below reads them.
                let Some(msg) = state.hub.take_frame(msg) else {
                    return;
                };
                state.hub.on_message(&msg);
                if let SubMsg::Event(v) = &msg
                    && v.get("event").and_then(Value::as_str) == Some("status")
                {
                    state
                        .levels
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .observe_status(&v["data"]);
                    osd_from_status(&h, &state, &v["data"]);
                    #[cfg(windows)]
                    keys::endpoint_keys(
                        &h,
                        v["data"]["endpoint_volume_keys"].as_bool().unwrap_or(false),
                    );
                }
                if matches!(msg, SubMsg::Down(_) | SubMsg::Connecting) {
                    #[cfg(windows)]
                    keys::endpoint_keys(&h, false);
                    state
                        .levels
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clear();
                }
                if !matches!(msg, SubMsg::Event(_) | SubMsg::Up) {
                    state.osd.lock().unwrap_or_else(|e| e.into_inner()).seen = None;
                }
                let mut changed = update_tray_from(&state, &msg);
                if msg == SubMsg::Up {
                    // The post-upgrade scriptlet restarts the engine: a
                    // reconnect is when a new app binary may be in place.
                    check_for_upgrade(&h);
                    let (st, h2) = (state.clone(), h.clone());
                    std::thread::spawn(move || {
                        refresh_model(&st);
                        refresh_tray(&h2);
                    });
                    changed = true;
                }
                if changed {
                    refresh_tray(&h);
                }
            });
            // Meters only while a main window exists to show them (none
            // with `--hidden`, or when making it failed).
            let has_main = handle.get_webview_window(MAIN).is_some();
            let sub = Subscription::spawn_with(path.clone(), sink, has_main);
            if shared.spectrum_wanted.load(Ordering::Relaxed) {
                sub.set_spectrum(true);
            }
            *shared
                .subscription
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(sub);
            // The fallback look for a replaced binary.
            let h = handle.clone();
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(UPGRADE_POLL);
                    check_for_upgrade(&h);
                }
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            let app = window.app_handle();
            let state = app.state::<AppState>();
            if let WindowEvent::Destroyed = event {
                match window.label() {
                    MAIN => {
                        main_gone(app);
                        app.state::<std::sync::Arc<crate::files::Deck>>()
                            .close(None);
                        phone::main_gone(app);
                        relaunch_when_away(app);
                    }
                    label => helper_gone(app, label),
                }
                // A show request made while it was going is made afresh now.
                closing_done(app, window.label());
                return;
            }
            if window.label() == POPUP {
                if let WindowEvent::Focused(focused) = event {
                    state.popup_focused.store(*focused, Ordering::Relaxed);
                    if !*focused {
                        relaunch_when_away(app);
                    }
                    // Focus loss closes it, like a menu. GTK can report a
                    // short focus-out while mapping; ignore one right after
                    // it opened.
                    let fresh = state
                        .popup_shown_at
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_some_and(|t| t.elapsed() < Duration::from_millis(150));
                    if !*focused
                        && !fresh
                        && let Some(w) = app.get_webview_window(POPUP)
                    {
                        hide_popup_window(app, &w);
                    }
                }
                if let WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    if let Some(w) = app.get_webview_window(POPUP) {
                        hide_popup_window(app, &w);
                    }
                }
                return;
            }
            if window.label() == OSD {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    if let Some(w) = app.get_webview_window(OSD) {
                        osd::hide_quietly(&w);
                    }
                    let ticket = state
                        .osd_life
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .hidden();
                    free_when_idle(app, OSD, ticket, |s| &s.osd_life);
                }
                return;
            }
            if window.label() != MAIN {
                return;
            }
            if let WindowEvent::Focused(focused) = event {
                state.main_focused.store(*focused, Ordering::Relaxed);
                if !*focused {
                    relaunch_when_away(app);
                }
            }
            // Minimizing has no event of its own. On GTK, (de)iconifying sends
            // Moved and Resized, and focus changes with it; read the state then.
            // (These handlers run on the main thread, where the getters answer at once.)
            if matches!(
                event,
                WindowEvent::Moved(_) | WindowEvent::Resized(_) | WindowEvent::Focused(_)
            ) {
                let visible = window.is_visible().unwrap_or(true);
                let minimized = window.is_minimized().unwrap_or(false);
                state.hub.set_shown(visible, minimized);
            }
            if let WindowEvent::CloseRequested { api, .. } = event {
                if state.hub.no_tray.load(Ordering::Relaxed) {
                    // Nowhere to hide to: closing the window quits the app,
                    // whatever helper windows (popup, OSD) still exist, so
                    // nothing is left running out of reach. The engine keeps
                    // running.
                    let _ = app.save_window_state(
                        StateFlags::SIZE | StateFlags::POSITION | StateFlags::MAXIMIZED,
                    );
                    app.exit(0);
                    return;
                }
                // Closing goes to the tray: the window and its webview are
                // destroyed (made again when shown); the engine is a separate
                // service and keeps running.
                api.prevent_close();
                close_main_to_tray(app, window);
            }
        })
        .build(context)
        .expect("failed to build the Audivane DSP window");

    app.run(|handle, event| {
        // The last window was destroyed (the main window closed to the
        // tray, the popup or OSD freed): the tray icon keeps the app.
        if let RunEvent::ExitRequested {
            code: None, api, ..
        } = &event
            && handle.state::<AppState>().tray_live()
        {
            api.prevent_exit();
            return;
        }
        if let RunEvent::Exit = event {
            let state = handle.state::<AppState>();
            if let Some(mut s) = state
                .subscription
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                s.stop();
            }
            state.client.reset();
            if let Some(mut p) = state
                .keys
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .portal
                .take()
            {
                p.stop();
            }
            if let Some(t) = state
                .tray_handle
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                // Asks the tray service to end; never waits on D-Bus.
                t.shutdown();
            }
        }
    });
}

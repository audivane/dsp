//! The tray: what its icon and menu show, what its items do, the item itself
//! and the watch on the tray host.

use super::settings::emit_settings;
use super::shared::{AppState, Shared};
use super::updates::relaunch_now;
use super::windows::{open_popup, present_main, show_main};
use crate::client::SubMsg;
use crate::sni_watch;
use crate::tray::{TrayHandle, TrayModel};
use crate::tray_text;
use crate::ui_settings::TrayClick;
use audivane_protocol::ipc::Status;
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use std::time::Duration;
use tauri::{AppHandle, Manager};

pub(crate) fn update_tray_from(state: &Shared, msg: &SubMsg) -> bool {
    let mut m = state.tray.lock().unwrap_or_else(|e| e.into_inner());
    let before = m.clone();
    match msg {
        SubMsg::Up => m.up = true,
        SubMsg::Down(_) | SubMsg::Connecting => {
            *m = TrayModel {
                update_pending: m.update_pending,
                pair_phone: m.pair_phone,
                ..TrayModel::default()
            };
        }
        SubMsg::Event(v) => match v.get("event").and_then(Value::as_str) {
            Some("status") => {
                if let Ok(st) = serde_json::from_value::<Status>(v["data"].clone()) {
                    m.line = tray_text::passthrough_line(&st);
                    m.dsp_enabled = st.dsp_enabled;
                    // "a", "b", or "blind" while a blind test hides the side.
                    m.ab = st.ab.filter(|a| a.enabled).map(|a| match a.current {
                        _ if a.blind => "blind".to_string(),
                        Some(side) => serde_json::to_value(side)
                            .ok()
                            .and_then(|s| s.as_str().map(str::to_string))
                            .unwrap_or_default(),
                        None => String::new(),
                    });
                }
                if let Some(name) = v["data"]["preset"]["name"].as_str() {
                    m.active_preset = Some(name.to_string());
                }
            }
            Some("config") => apply_config(&mut m, &v["data"]),
            Some("presets") => apply_presets(&mut m, &v["data"]),
            _ => {}
        },
    }
    *m != before
}

fn apply_config(m: &mut TrayModel, cfg: &Value) {
    m.routing_apps = cfg["routing"]["mode"] == "apps";
    m.rules = cfg["routing"]["rules"].clone();
    m.dsp_enabled = cfg["dsp_enabled"].as_bool().unwrap_or(m.dsp_enabled);
    if let Some(p) = cfg.get("active_preset") {
        m.active_preset = p.as_str().map(str::to_string);
    }
}

fn apply_presets(m: &mut TrayModel, list: &Value) {
    m.presets = list
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|p| p["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
}

pub(crate) fn refresh_tray(app: &AppHandle) {
    let state = app.state::<AppState>().inner().clone();
    let model = state.tray.lock().unwrap_or_else(|e| e.into_inner()).clone();
    // ksni's update blocks briefly: never on the main thread.
    std::thread::spawn(move || {
        if let Some(t) = state
            .tray_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            t.set_model(model);
        }
    });
}

/// A tray menu item was chosen. `token` is the click's Wayland activation
/// token, when the host gave one.
pub(crate) fn tray_action(app: &AppHandle, id: String, token: Option<String>) {
    match id.as_str() {
        "show" => present_main(app, token),
        "popup" => open_popup(app, None, token),
        "pair" => super::phone::open_section(app, token),
        "quit" => app.exit(0),
        "restart" => {
            let a = app.clone();
            let _ = app.run_on_main_thread(move || {
                let Err(e) = relaunch_now(&a);
                log::warn!("{e}");
            });
        }
        _ => {
            let state = app.state::<AppState>().inner().clone();
            let app = app.clone();
            std::thread::spawn(move || {
                let model = state.tray.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let c = &state.client;
                let r = match id.as_str() {
                    "bypass" => c.call(
                        "set_dsp_enabled",
                        Some(json!({"enabled": !model.dsp_enabled})),
                    ),
                    "ab-a" => c.call(
                        "ab_select",
                        Some(json!({"side": "a", "crossfade_ms": 10.0})),
                    ),
                    "ab-b" => c.call(
                        "ab_select",
                        Some(json!({"side": "b", "crossfade_ms": 10.0})),
                    ),
                    "routing-system" => c.call("set_routing_mode", Some(json!({"mode": "system"}))),
                    "routing-apps" => {
                        let rules = if model.rules.is_array() {
                            model.rules.clone()
                        } else {
                            json!([])
                        };
                        c.call(
                            "set_routing_mode",
                            Some(json!({"mode": "apps", "rules": rules})),
                        )
                    }
                    p if p.starts_with("preset:") => {
                        c.call("load_preset", Some(json!({"name": &p["preset:".len()..]})))
                    }
                    _ => return,
                };
                if let Err(e) = r {
                    log::warn!("tray action {id}: {e}");
                }
                // Old daemons have no config event: re-read what the menu shows.
                refresh_model(&state);
                // The check marks toggle locally on click; redraw from the model.
                refresh_tray(&app);
            });
        }
    }
}

/// Fetch config, status and presets (used on connect and after tray actions).
pub(crate) fn refresh_model(state: &Shared) {
    let c = &state.client;
    let cfg = c.call("get_config", None).ok();
    let status = c.call("status", None).ok();
    let presets = c.call("list_presets", None).ok();
    let mut m = state.tray.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cfg) = cfg {
        apply_config(&mut m, &cfg);
    }
    if let Some(list) = presets {
        apply_presets(&mut m, &list);
    }
    drop(m);
    if let Some(st) = status {
        update_tray_from(
            state,
            &SubMsg::Event(json!({"event": "status", "data": st})),
        );
    }
}

/// Replace the tray item so its left click matches the settings (popup or
/// menu). Off the main thread, one rebuild at a time; each rebuild reads
/// the setting when it runs, so the last change wins. The settings view is
/// sent again once the new item is up.
pub(crate) fn respawn_tray(app: &AppHandle) {
    let app = app.clone();
    let state = app.state::<AppState>().inner().clone();
    state.tray_respawns.fetch_add(1, Ordering::SeqCst);
    std::thread::spawn(move || {
        let state = app.state::<AppState>().inner().clone();
        {
            let _one = state
                .tray_respawn_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let menu_on_left = state
                .settings
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .tray_click
                == TrayClick::Menu;
            replace_tray_item(&app, &state, menu_on_left);
        }
        state.tray_respawns.fetch_sub(1, Ordering::SeqCst);
        state.sync_close_to_tray();
        emit_settings(&app);
    });
}

fn replace_tray_item(app: &AppHandle, state: &Shared, menu_on_left: bool) {
    {
        let old = state
            .tray_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(old) = old {
            // Windows switches the left click in place.
            #[cfg(windows)]
            old.set_menu_on_left(menu_on_left);
            if old.menu_on_left() == menu_on_left {
                *state.tray_handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(old);
                return;
            }
            old.shutdown_within(dbus_timeout());
        }
        let model = state.tray.lock().unwrap_or_else(|e| e.into_inner()).clone();
        match TrayHandle::spawn(app, menu_on_left, model, true) {
            Ok(h) => *state.tray_handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(h),
            Err(e) => log::warn!("tray icon: {e}"),
        }
    }
}

fn dbus_timeout() -> Duration {
    #[cfg(target_os = "linux")]
    return crate::dbus_util::CALL_TIMEOUT;
    #[cfg(not(target_os = "linux"))]
    return Duration::from_secs(2);
}

/// Start the tray item and the watch on the tray host, both off the UI
/// thread (an unresponsive watcher must not hold up the window). With
/// `--hidden` and no tray after a short wait, the window is shown instead
/// of staying hidden for good.
pub(crate) fn start_tray(app: &AppHandle, menu_on_left: bool, start_hidden: bool) {
    let state = app.state::<AppState>().inner().clone();
    {
        let (app, state) = (app.clone(), state.clone());
        std::thread::Builder::new()
            .name("tray-item".into())
            .spawn(move || {
                // `true`: a watcher that is missing now (late login, a
                // panel restart) is waited for; the item registers then.
                let (tx, rx) = std::sync::mpsc::channel();
                let a = app.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(TrayHandle::spawn(
                        &a,
                        menu_on_left,
                        TrayModel::default(),
                        true,
                    ));
                });
                let handle = match rx.recv_timeout(dbus_timeout()) {
                    Ok(r) => r,
                    Err(_) => {
                        log::warn!(
                            "the tray item is slow to register; going on without it for now"
                        );
                        rx.recv()
                            .unwrap_or_else(|_| Err("the tray thread ended".into()))
                    }
                };
                match handle {
                    Ok(h) => {
                        *state.tray_handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(h);
                        refresh_tray(&app);
                    }
                    Err(e) => log::warn!("no tray icon: {e}"),
                }
                state.sync_close_to_tray();
                emit_settings(&app);
            })
            .expect("spawn the tray thread");
    }
    {
        let (app, state) = (app.clone(), state.clone());
        sni_watch::watch(move |host| {
            if !host.available {
                log::info!("no tray host: closing the window quits until one is back");
            }
            *state.tray_host.lock().unwrap_or_else(|e| e.into_inner()) = host;
            state.sync_close_to_tray();
            emit_settings(&app);
        });
    }
    if start_hidden {
        let app = app.clone();
        std::thread::spawn(move || {
            // Long enough for the tray host and item to come up.
            std::thread::sleep(Duration::from_secs(3));
            let state = app.state::<AppState>();
            if state.hidden_at_start.load(Ordering::Relaxed) && !state.tray_live() {
                log::warn!("started hidden, but there is no tray: showing the window");
                show_main(&app);
            }
        });
    }
}

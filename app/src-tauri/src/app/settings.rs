//! The settings view (settings, autostart, keys, tray) and its commands.

use super::keys::{keys_state, start_keys, stop_keys};
use super::shared::{AppState, Shared};
use super::tray::respawn_tray;
use crate::autostart;
use crate::client::CallError;
use crate::plasma_osd;
use crate::ui_settings::{self, UiSettings};
use serde_json::{Value, json};
use tauri::{AppHandle, Emitter, Manager, State};

fn settings_view(state: &Shared) -> Value {
    let settings = state
        .settings
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let autostart = autostart::entry_path()
        .map(|p| autostart::is_enabled(&p))
        .unwrap_or(false);
    let tray = state.tray_shown();
    let kde = plasma_osd::is_plasma(std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref());
    json!({
        "settings": settings,
        "autostart": autostart,
        "keys": keys_state(state),
        "tray": tray,
        "kde": kde,
    })
}

/// Tell every window the settings view changed (the tray came or went,
/// or a setting changed).
pub(crate) fn emit_settings(app: &AppHandle) {
    let state = app.state::<AppState>().inner().clone();
    let _ = app.emit("ui-settings", settings_view(&state));
}

#[tauri::command]
pub(crate) fn ui_settings(state: State<'_, AppState>) -> Value {
    settings_view(&state)
}

#[tauri::command]
pub(crate) fn set_ui_settings(app: AppHandle, settings: UiSettings) -> Result<Value, CallError> {
    let state = app.state::<AppState>().inner().clone();
    let new = settings.normalized();
    let old = std::mem::replace(
        &mut *state.settings.lock().unwrap_or_else(|e| e.into_inner()),
        new.clone(),
    );
    if old.tray_click != new.tray_click {
        respawn_tray(&app);
    }
    if old.zoom != new.zoom
        && let Some(w) = app.get_webview_window(super::MAIN)
    {
        super::windows::apply_zoom(&w, new.zoom);
    }
    if old.volume_keys != new.volume_keys {
        if new.volume_keys {
            start_keys(&app);
        } else {
            stop_keys(&app);
        }
    }
    // In force now either way; a file that cannot be written only means
    // they are not kept for the next start, which the view says.
    let saved = match &state.settings_path {
        Some(p) => ui_settings::save(p, &new),
        None => Err("there is no config folder (neither XDG_CONFIG_HOME nor HOME is set)".into()),
    };
    let view = settings_view(&state);
    let _ = app.emit("ui-settings", view.clone());
    saved.map(|()| view).map_err(|e| {
        log::warn!("{e}");
        CallError {
            code: 2,
            message: format!("The setting applies now but was not saved for the next start: {e}"),
        }
    })
}

#[tauri::command]
pub(crate) fn set_autostart(app: AppHandle, enabled: bool) -> Result<Value, CallError> {
    let state = app.state::<AppState>().inner().clone();
    let err = |message: String| CallError { code: 2, message };
    let path = autostart::entry_path().map_err(err)?;
    // Tauri's resolver (as for Restart): the AppImage itself when the app
    // runs from one, never the binary in its temporary mount.
    let env = app.env();
    let binary = tauri::process::current_binary(&env)
        .map_err(|e| err(format!("cannot find the app's own binary: {e}")))?;
    let exe = autostart::launcher(super::env_appimage(&env), binary);
    autostart::set_enabled(&path, enabled, &exe).map_err(err)?;
    let view = settings_view(&state);
    let _ = app.emit("ui-settings", view.clone());
    Ok(view)
}

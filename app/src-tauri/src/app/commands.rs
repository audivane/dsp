//! Commands for daemon requests, the engine's systemd service, overlay
//! files, impedance imports and desktop companions.

use super::shared::AppState;
use crate::client::CallError;
use crate::{companions, irinfo, overlays, systemd};
use serde_json::Value;
use tauri::{State, WebviewWindow};
use tauri_plugin_dialog::DialogExt;

#[tauri::command]
pub(crate) async fn daemon_call(
    state: State<'_, AppState>,
    request: Value,
) -> Result<Value, CallError> {
    let client = state.client.clone();
    tauri::async_runtime::spawn_blocking(move || client.call_request(request))
        .await
        .map_err(|e| CallError {
            code: -32603,
            message: e.to_string(),
        })?
}

#[tauri::command]
pub(crate) async fn start_engine() -> Result<(), CallError> {
    tauri::async_runtime::spawn_blocking(systemd::start_engine)
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r.map(|_| ()))
        .map_err(|message| CallError { code: 2, message })
}

/// The engine's last error from the journal, when it failed to come up.
#[tauri::command]
pub(crate) async fn engine_last_error() -> Option<String> {
    tauri::async_runtime::spawn_blocking(systemd::last_engine_error)
        .await
        .ok()
        .flatten()
}

/// Whether the engine starts at login; null when systemd cannot say.
#[tauri::command]
pub(crate) async fn engine_at_login() -> Option<bool> {
    tauri::async_runtime::spawn_blocking(systemd::engine_at_login)
        .await
        .ok()
        .and_then(Result::ok)
}

#[tauri::command]
pub(crate) async fn set_engine_at_login(enabled: bool) -> Result<(), CallError> {
    tauri::async_runtime::spawn_blocking(move || systemd::set_engine_at_login(enabled))
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r)
        .map_err(|message| CallError { code: 2, message })
}

#[tauri::command]
pub(crate) async fn restart_engine() -> Result<(), CallError> {
    tauri::async_runtime::spawn_blocking(systemd::restart_engine)
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r.map(|_| ()))
        .map_err(|message| CallError { code: 2, message })
}

/// This app's version, to compare with the engine's (`status.version`).
#[tauri::command]
pub(crate) fn app_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[tauri::command]
pub(crate) async fn ir_info(path: String) -> Option<irinfo::IrInfo> {
    tauri::async_runtime::spawn_blocking(move || irinfo::read(std::path::Path::new(&path)))
        .await
        .ok()
        .flatten()
}

// Overlay curves (targets, bounds, measurements) are the webview's: it parses
// and draws them. This side stores one JSON file per overlay in the config
// directory. File I/O off the main thread, like the daemon calls above.

#[tauri::command]
pub(crate) async fn overlays_list() -> Result<Vec<Value>, CallError> {
    tauri::async_runtime::spawn_blocking(|| overlays::dir().and_then(|d| overlays::list(&d)))
        .await
        .map_err(|e| CallError {
            code: -32603,
            message: e.to_string(),
        })?
}

#[tauri::command]
pub(crate) async fn overlay_save(name: String, data: Value) -> Result<(), CallError> {
    tauri::async_runtime::spawn_blocking(move || {
        overlays::dir().and_then(|d| overlays::save(&d, &name, &data))
    })
    .await
    .map_err(|e| CallError {
        code: -32603,
        message: e.to_string(),
    })?
}

#[tauri::command]
pub(crate) async fn overlay_delete(name: String) -> Result<(), CallError> {
    tauri::async_runtime::spawn_blocking(move || {
        overlays::dir().and_then(|d| overlays::remove(&d, &name))
    })
    .await
    .map_err(|e| CallError {
        code: -32603,
        message: e.to_string(),
    })?
}

/// An impedance curve parsed from text (REW, ZMA, CSV), for the harmonics
/// output stage's load.
#[derive(serde::Serialize)]
pub(crate) struct ParsedImpedanceView {
    curve: audivane_protocol::ImpedanceCurve,
    raw_points: usize,
    clamped_phase_points: usize,
    thinned: bool,
}

/// Read only the file the user selected in the native dialog.
#[tauri::command]
pub(crate) async fn impedance_import(
    window: WebviewWindow,
) -> Result<Option<ParsedImpedanceView>, CallError> {
    tauri::async_runtime::spawn_blocking(move || {
        let picked = window
            .dialog()
            .file()
            .set_parent(&window)
            .set_title("Import impedance curve")
            .add_filter("Impedance curves", &["txt", "zma", "csv", "frd", "dat"])
            .blocking_pick_file();
        let Some(picked) = picked else {
            return Ok(None);
        };
        let path = picked.into_path().map_err(|e| CallError {
            code: 2,
            message: e.to_string(),
        })?;
        let text = std::fs::read(&path).map_err(|e| CallError {
            code: 2,
            message: format!("Could not read the selected file: {e}"),
        })?;
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        let name = stem.trim();
        let name = if name.is_empty() || name.starts_with('.') {
            "Imported curve"
        } else {
            name
        };
        let name: String = name
            .chars()
            .take(audivane_protocol::output_stage::IMPEDANCE_MAX_NAME)
            .collect();
        let p = audivane_protocol::parse_impedance_text(&String::from_utf8_lossy(&text), name)
            .map_err(|message| CallError {
                code: -32602,
                message,
            })?;
        Ok(Some(ParsedImpedanceView {
            curve: p.curve,
            raw_points: p.raw_points,
            clamped_phase_points: p.clamped_phase_points,
            thinned: p.thinned,
        }))
    })
    .await
    .map_err(|e| CallError {
        code: -32603,
        message: e.to_string(),
    })?
}

#[tauri::command]
pub(crate) async fn desktop_library() -> Result<companions::DesktopLibrary, CallError> {
    tauri::async_runtime::spawn_blocking(companions::discover)
        .await
        .map_err(|e| CallError {
            code: -32603,
            message: e.to_string(),
        })
}

#[tauri::command]
pub(crate) async fn companion_open(app: companions::Companion) -> Result<(), CallError> {
    tauri::async_runtime::spawn_blocking(move || app.open())
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r)
        .map_err(|message| CallError { code: 2, message })
}

#[tauri::command]
pub(crate) async fn speaker_response(
    path: String,
    level: f64,
    gains: [f64; 2],
) -> Result<audivane_dsp_core::coupled_fit::response::Response, String> {
    tauri::async_runtime::spawn_blocking(move || {
        crate::speaker_response::read(std::path::Path::new(&path), level, gains)
    })
    .await
    .map_err(|e| e.to_string())?
}

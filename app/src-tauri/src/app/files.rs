//! Local-only desktop commands. File names and paths are selected by native
//! dialogs, never accepted from the webview or exposed on the daemon socket.
use super::{AppState, MAIN};
use crate::files::{Deck, Export, Overview, Pair, Result};
use audivane_protocol::{ChainConfig, ipc::EngineConfig};
use serde_json::Value;
use std::{io::Write, path::PathBuf, sync::Arc};
use tauri::{State, WebviewWindow, ipc::Response};
use tauri_plugin_dialog::DialogExt;

type Files<'a> = State<'a, Arc<Deck>>;

fn main_only(window: &WebviewWindow) -> Result<()> {
    if window.label() == MAIN {
        Ok(())
    } else {
        Err("Open Files in the main window.".into())
    }
}

async fn background<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|e| e.to_string())?
}

fn destination(window: &WebviewWindow, name: &str, ext: &str) -> Result<Option<PathBuf>> {
    let choice = window
        .dialog()
        .file()
        .set_parent(window)
        .set_file_name(format!("{name}.{ext}"))
        .add_filter(ext.to_ascii_uppercase(), &[ext])
        .blocking_save_file();
    let Some(choice) = choice else {
        return Ok(None);
    };
    let mut path = choice.into_path().map_err(|e| e.to_string())?;
    if path.extension().is_none() {
        path.set_extension(ext);
    }
    if !path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(ext))
    {
        return Err(format!("Choose a .{ext} filename."));
    }
    Ok(Some(path))
}

// Only the installed configuration can supply IR paths. Freeze the settings
// before the dialog, including during a concurrent preset switch.
#[derive(serde::Deserialize)]
pub struct Expected {
    chain: ChainConfig,
    quantum: u32,
    drive: f64,
}
fn snapshot(state: &AppState, expected: Option<Expected>) -> Result<EngineConfig> {
    let Some(expected) = expected else {
        return Ok(EngineConfig::default());
    };
    let value = state
        .client
        .call("get_config", None)
        .map_err(|e| e.message)?;
    let config: EngineConfig = serde_json::from_value(value).map_err(|e| e.to_string())?;
    let drive = config
        .volume
        .volume_db
        .min(config.volume.max_volume_db.unwrap_or(0.0));
    if config.chain != expected.chain
        || config.quantum != expected.quantum
        || (drive - expected.drive).abs() > 1e-6
    {
        return Err("DSP settings changed. Try again once the engine has synced.".into());
    }
    Ok(config)
}

#[tauri::command]
pub async fn files_open(
    window: WebviewWindow,
    deck: Files<'_>,
    owner: String,
) -> Result<Option<Overview>> {
    main_only(&window)?;
    let job = deck.start(owner)?;
    background(move || {
        let selected = window
            .dialog()
            .file()
            .set_parent(&window)
            .set_title("Open audio")
            .add_filter(
                "Audio",
                &[
                    "wav", "wave", "flac", "mp3", "m4a", "aac", "aif", "aiff", "ogg", "opus",
                    "webm", "mka", "wv", "ape", "caf",
                ],
            )
            .blocking_pick_file();
        let Some(file) = selected else {
            return Ok(None);
        };
        job.open(&file.into_path().map_err(|e| e.to_string())?)
            .map(Some)
    })
    .await
}

#[tauri::command]
pub async fn files_read(
    window: WebviewWindow,
    deck: Files<'_>,
    owner: String,
    digest: String,
    start: u64,
    frames: u32,
) -> Result<Response> {
    main_only(&window)?;
    let deck = deck.inner().clone();
    background(move || deck.read(&owner, &digest, start, frames).map(Response::new)).await
}

#[tauri::command]
pub async fn files_prepare(
    window: WebviewWindow,
    deck: Files<'_>,
    state: State<'_, AppState>,
    owner: String,
    digest: String,
    pair: Pair,
    chain: Option<Expected>,
) -> Result<Response> {
    main_only(&window)?;
    let job = deck.start(owner)?;
    let state = state.inner().clone();
    background(move || {
        job.pair(&digest, pair, &snapshot(&state, chain)?)
            .map(Response::new)
    })
    .await
}

#[tauri::command]
pub async fn inspect_physical_design(
    window: WebviewWindow,
    path: String,
) -> Result<crate::files::physical::Inspection> {
    main_only(&window)?;
    background(move || crate::files::physical::inspect(&path)).await
}

#[tauri::command]
pub async fn files_export(
    window: WebviewWindow,
    deck: Files<'_>,
    state: State<'_, AppState>,
    owner: String,
    digest: String,
    options: Export,
    chain: Option<Expected>,
) -> Result<Option<Value>> {
    main_only(&window)?;
    let job = deck.start(owner)?;
    let state = state.inner().clone();
    background(move || {
        let config = snapshot(&state, chain)?;
        let ext = match options.format.as_str() {
            "wav32" | "wav24" => "wav",
            "flac24" => "flac",
            _ => return Err("Unknown format".into()),
        };
        let Some(path) = destination(&window, "Audivane render", ext)? else {
            return Ok(None);
        };
        job.export(&digest, options, &config, &path).map(Some)
    })
    .await
}

#[tauri::command]
pub async fn files_save_json(window: WebviewWindow, value: Value, recipe: bool) -> Result<()> {
    main_only(&window)?;
    background(move || {
        let data = serde_json::to_vec_pretty(&value).map_err(|e| e.to_string())?;
        if data.len() > 1024 * 1024 {
            return Err("Report too large.".into());
        }
        let name = if recipe {
            "Audivane recipe"
        } else {
            "Audivane ABX"
        };
        if let Some(path) = destination(&window, name, "json")? {
            let mut tmp = tempfile::NamedTempFile::new_in(path.parent().ok_or("Invalid folder")?)
                .map_err(|e| e.to_string())?;
            tmp.write_all(&data).map_err(|e| e.to_string())?;
            tmp.as_file().sync_all().map_err(|e| e.to_string())?;
            tmp.persist_noclobber(path).map_err(|e| e.to_string())?;
        }
        Ok(())
    })
    .await
}

#[tauri::command]
pub fn files_cancel(window: WebviewWindow, deck: Files<'_>, owner: String) -> Result<()> {
    main_only(&window)?;
    deck.cancel(&owner);
    Ok(())
}
#[tauri::command]
pub fn files_close(window: WebviewWindow, deck: Files<'_>, owner: String) -> Result<()> {
    main_only(&window)?;
    deck.close(Some(&owner));
    Ok(())
}

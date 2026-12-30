//! Upload sets: several files sent to a staging folder, checked together and
//! placed as one unit (room calibration bundles and stem models).
//!
//! A set takes its device's upload slot and promises its declared bytes
//! (twice them for a stem model, for the engine's copy) against the folder cap
//! and free space. Its staging folder lives in
//! `<data>/files/.partial/set-<id>/`; abandoning it, finishing it, or 120 s
//! with no request removes it and gives the promise back.

use crate::files::{
    self, Files, ROOM_MANIFEST_MAX_BYTES, ROOM_SET_MAX_BYTES, ROOM_WAV_MAX_BYTES, SET_IDLE,
    SET_MAX_FILES, Ticket,
};
#[cfg(feature = "stems")]
use crate::files::{MODEL_GRAPH_MAX_BYTES, MODEL_JSON_MAX_BYTES, MODEL_SET_MAX_BYTES};
use crate::gateway::Gateway;
use crate::pairing::random_bytes;
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Deserialize, Debug)]
pub struct StartBody {
    pub kind: String,
    pub files: Vec<StartFile>,
}

#[derive(Deserialize, Debug, Clone)]
pub struct StartFile {
    pub path: String,
    pub bytes: u64,
}

/// Why a set route refused, as the page shows it.
#[derive(Debug)]
pub struct SetProblem {
    pub status: StatusCode,
    pub message: String,
    pub name: Option<String>,
}

impl SetProblem {
    pub fn bad(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
            name: None,
        }
    }

    pub fn unprocessable(message: impl Into<String>, name: Option<&str>) -> Self {
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: message.into(),
            name: name.map(str::to_string),
        }
    }

    pub fn busy(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            message: message.into(),
            name: None,
        }
    }

    pub fn storage(e: &std::io::Error) -> Self {
        let status = if e.kind() == std::io::ErrorKind::WouldBlock {
            StatusCode::CONFLICT
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        };
        let message = if e.kind() == std::io::ErrorKind::WouldBlock {
            "The files are in use by another program. Try again in a moment.".to_string()
        } else {
            format!("The bundle could not be stored: {e}")
        };
        Self {
            status,
            message,
            name: None,
        }
    }
}

/// What a room upload set declares.
#[derive(Clone, Debug)]
pub struct RoomPlan {
    /// The uploaded manifest name (a `.json` file; normalized to
    /// `bundle.json` when placed).
    pub manifest: String,
    /// Declared file sizes by uploaded name.
    pub files: HashMap<String, u64>,
    pub total: u64,
}

#[cfg(feature = "stems")]
/// What a stem model upload set declares.
#[derive(Clone, Debug)]
pub struct ModelPlan {
    /// Declared file sizes by relative path.
    pub files: HashMap<String, u64>,
    pub total: u64,
}

/// What an upload set is (room bundle or stem model).
#[derive(Clone, Debug)]
pub enum SetPlan {
    Room(RoomPlan),
    #[cfg(feature = "stems")]
    Model(ModelPlan),
}

impl SetPlan {
    pub fn files(&self) -> &HashMap<String, u64> {
        match self {
            SetPlan::Room(p) => &p.files,
            #[cfg(feature = "stems")]
            SetPlan::Model(p) => &p.files,
        }
    }

    pub fn total(&self) -> u64 {
        match self {
            SetPlan::Room(p) => p.total,
            #[cfg(feature = "stems")]
            SetPlan::Model(p) => p.total,
        }
    }
}

/// Validate a room set's declared list before any byte moves.
pub fn plan_room(files: &[StartFile]) -> Result<RoomPlan, SetProblem> {
    if files.is_empty() {
        return Err(SetProblem::bad("The upload set has no files."));
    }
    if files.len() > SET_MAX_FILES {
        return Err(SetProblem::bad(format!(
            "A room bundle has at most {SET_MAX_FILES} files."
        )));
    }
    let mut seen = HashSet::new();
    let mut declared = HashMap::new();
    let mut manifest: Option<String> = None;
    let mut total = 0u64;
    for f in files {
        if !files::set_name_ok(&f.path) {
            let name = Some(f.path.as_str());
            return Err(SetProblem {
                status: StatusCode::BAD_REQUEST,
                message: format!("That file name cannot be uploaded: {}", f.path),
                name: name.map(str::to_string),
            });
        }
        let folded = f.path.to_lowercase();
        if !seen.insert(folded) {
            return Err(SetProblem {
                status: StatusCode::BAD_REQUEST,
                message: format!("The bundle lists {} more than once.", f.path),
                name: Some(f.path.clone()),
            });
        }
        let ext = extension(&f.path);
        match ext.as_deref() {
            Some("json") => {
                if manifest.is_some() {
                    return Err(SetProblem::bad("A room bundle has one JSON manifest."));
                }
                if f.bytes > ROOM_MANIFEST_MAX_BYTES {
                    return Err(SetProblem::bad(format!(
                        "{} is larger than 1 MiB, too large for a room bundle manifest.",
                        f.path
                    )));
                }
                manifest = Some(f.path.clone());
            }
            Some("wav") => {
                if f.bytes > ROOM_WAV_MAX_BYTES {
                    return Err(SetProblem::bad(format!(
                        "{} is larger than 128 MiB, too large for a room bundle.",
                        f.path
                    )));
                }
            }
            _ => {
                return Err(SetProblem::bad(format!(
                    "A room bundle has a JSON manifest and WAV files; {} is neither.",
                    f.path
                )));
            }
        }
        total = total
            .checked_add(f.bytes)
            .filter(|n| *n <= ROOM_SET_MAX_BYTES)
            .ok_or_else(|| SetProblem::bad("A room bundle is at most 256 MiB."))?;
        declared.insert(f.path.clone(), f.bytes);
    }
    let Some(manifest) = manifest else {
        return Err(SetProblem::bad("A room bundle needs a JSON manifest."));
    };
    Ok(RoomPlan {
        manifest,
        files: declared,
        total,
    })
}

#[cfg(feature = "stems")]
fn plan_native_model(files: &[StartFile]) -> Result<ModelPlan, SetProblem> {
    // Match the native tensor reader and checksum file limits. Only these
    // exact root names can enter staging, including on case-insensitive disks.
    let required = [
        ("model.json", 64 << 10),
        ("weights.bin", 36 << 20),
        ("SHA256SUMS", 4 << 20),
    ];
    let invalid = || {
        SetProblem::bad(
            "Choose one Audivane Stems 1.0 tier with model.json, weights.bin and SHA256SUMS, or an ONNX folder with stems-model.json or independent.json.",
        )
    };
    if files.len() != required.len() {
        return Err(invalid());
    }
    let mut declared = HashMap::new();
    for (name, limit) in required {
        let file = files.iter().find(|f| f.path == name).ok_or_else(invalid)?;
        if file.bytes == 0 || file.bytes > limit {
            return Err(SetProblem::bad(format!(
                "{name} must contain between 1 and {limit} bytes."
            )));
        }
        declared.insert(file.path.clone(), file.bytes);
    }
    Ok(ModelPlan {
        total: declared.values().sum(),
        files: declared,
    })
}

#[cfg(feature = "stems")]
/// Validate a stem model set's declared list before any byte moves.
pub fn plan_model(files: &[StartFile]) -> Result<ModelPlan, SetProblem> {
    if files.is_empty() {
        return Err(SetProblem::bad("The upload set has no files."));
    }
    if files.len() > SET_MAX_FILES {
        return Err(SetProblem::bad(format!(
            "A stem model has at most {SET_MAX_FILES} files."
        )));
    }
    if !files
        .iter()
        .any(|f| matches!(f.path.as_str(), "stems-model.json" | "independent.json"))
    {
        return plan_native_model(files);
    }
    let mut seen = HashSet::new();
    let mut declared = HashMap::new();
    let mut total = 0u64;
    for f in files {
        if !files::model_path_ok(&f.path) {
            return Err(SetProblem {
                status: StatusCode::BAD_REQUEST,
                message: format!("That file path cannot be uploaded: {}", f.path),
                name: Some(f.path.clone()),
            });
        }
        let folded = f.path.to_lowercase();
        if !seen.insert(folded) {
            return Err(SetProblem {
                status: StatusCode::BAD_REQUEST,
                message: format!("The model lists {} more than once.", f.path),
                name: Some(f.path.clone()),
            });
        }
        match extension(&f.path).as_deref() {
            Some("json") => {
                if f.bytes > MODEL_JSON_MAX_BYTES {
                    return Err(SetProblem::bad(format!(
                        "{} is larger than 4 MiB, too large for a model description.",
                        f.path
                    )));
                }
            }
            Some("onnx") => {
                if f.bytes > MODEL_GRAPH_MAX_BYTES {
                    return Err(SetProblem::bad(format!(
                        "{} is larger than 512 MiB, too large for a stem model graph.",
                        f.path
                    )));
                }
            }
            _ => {
                return Err(SetProblem::bad(format!(
                    "Only JSON descriptions and ONNX graphs belong in an ONNX upload. Remove {}.",
                    f.path
                )));
            }
        }
        total = total
            .checked_add(f.bytes)
            .filter(|n| *n <= MODEL_SET_MAX_BYTES)
            .ok_or_else(|| SetProblem::bad("A stem model is at most 1 GiB."))?;
        declared.insert(f.path.clone(), f.bytes);
    }
    // A path cannot be both a file and a folder in the staged tree
    // (`a.onnx` and `a.onnx/b.onnx`), case-insensitively as on Windows.
    let paths: Vec<&String> = declared.keys().collect();
    for (i, a) in paths.iter().enumerate() {
        let la = a.to_lowercase();
        for b in paths.iter().skip(i + 1) {
            let lb = b.to_lowercase();
            let parent = if lb.starts_with(&format!("{la}/")) {
                Some(a.as_str())
            } else if la.starts_with(&format!("{lb}/")) {
                Some(b.as_str())
            } else {
                None
            };
            if let Some(parent) = parent {
                return Err(SetProblem {
                    status: StatusCode::BAD_REQUEST,
                    message: format!("The model lists {parent} both as a file and as a folder."),
                    name: Some(parent.to_string()),
                });
            }
        }
    }
    Ok(ModelPlan {
        files: declared,
        total,
    })
}

fn extension(name: &str) -> Option<String> {
    name.rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
}

/// One uploaded file of a set: what arrived and its SHA-256.
#[derive(Clone, Debug)]
pub struct UploadedFile {
    pub bytes: u64,
    pub sha: [u8; 32],
}

/// One live upload set.
pub struct SetSession {
    pub id: String,
    pub device: String,
    pub kind: String,
    pub plan: SetPlan,
    pub uploaded: HashMap<String, UploadedFile>,
    pub uploading: HashSet<String>,
    pub staging: PathBuf,
    pub ticket: Option<Ticket>,
    pub last: tokio::time::Instant,
    pub alive: bool,
    pub finishing: bool,
    /// The engine import number of a model set whose staging folder is kept
    /// until the import finishes.
    pub import: Option<u64>,
    /// A status event has shown this import running.
    pub seen_running: bool,
    /// The engine instance the import was accepted by.
    pub engine_instance: Option<String>,
}

/// All live upload sets, by id. Each session has its own lock so a file
/// upload does not hold the map.
#[derive(Default)]
pub struct Sets {
    map: Mutex<HashMap<String, Arc<Mutex<SetSession>>>>,
}

impl Sets {
    pub fn insert(&self, id: String, session: SetSession) {
        lock(&self.map).insert(id, Arc::new(Mutex::new(session)));
    }

    pub fn get(&self, id: &str) -> Option<Arc<Mutex<SetSession>>> {
        lock(&self.map).get(id).cloned()
    }

    pub fn remove(&self, id: &str) -> Option<Arc<Mutex<SetSession>>> {
        lock(&self.map).remove(id)
    }

    /// Every live set session.
    pub fn all(&self) -> Vec<Arc<Mutex<SetSession>>> {
        lock(&self.map).values().cloned().collect()
    }
}

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A fresh set id (128 random bits, hex).
pub fn new_id() -> String {
    random_bytes::<16>()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The reply of a finished room bundle placement.
#[derive(Debug)]
pub struct FinishReply {
    pub path: String,
    pub label: String,
}

/// Validate a room set as a whole, drop the WAVs its manifest does not name,
/// normalize the manifest to `bundle.json`, and place the folder. The step
/// that places or dedupes also gives back the ticket's promise.
pub fn finish_room(
    files: &Files,
    staging: &Path,
    plan: &RoomPlan,
    uploaded: &HashMap<String, UploadedFile>,
    ticket: Option<&Ticket>,
) -> Result<FinishReply, SetProblem> {
    files.check_dirs().map_err(|e| SetProblem::storage(&e))?;
    if staging.parent() != Some(files.part_dir().as_path()) {
        return Err(SetProblem::bad("The upload set is not ready."));
    }
    let meta = std::fs::symlink_metadata(staging).map_err(|e| SetProblem::storage(&e))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(SetProblem::bad("The upload set is not ready."));
    }
    for (name, bytes) in &plan.files {
        let Some(up) = uploaded.get(name) else {
            return Err(SetProblem::bad("The upload set is incomplete."));
        };
        if up.bytes != *bytes {
            return Err(SetProblem::bad("The upload set is incomplete."));
        }
        let p = staging.join(name);
        let Ok(m) = std::fs::symlink_metadata(&p) else {
            return Err(SetProblem::bad("The upload set is incomplete."));
        };
        if m.file_type().is_symlink() || !m.is_file() || m.len() != *bytes {
            return Err(SetProblem::bad("The upload set is incomplete."));
        }
    }
    let manifest_path = staging.join(&plan.manifest);
    let manifest_bytes = std::fs::read(&manifest_path).map_err(|e| SetProblem::storage(&e))?;
    if manifest_bytes.len() as u64 > ROOM_MANIFEST_MAX_BYTES {
        return Err(SetProblem::unprocessable(
            "The manifest is larger than 1 MiB.",
            None,
        ));
    }
    let value: Value = serde_json::from_slice(&manifest_bytes)
        .map_err(|_| SetProblem::unprocessable("The manifest is not valid JSON.", None))?;
    let Value::Object(obj) = value else {
        return Err(SetProblem::unprocessable(
            "The manifest is not a JSON object.",
            None,
        ));
    };
    if obj.get("bundle_version").and_then(Value::as_u64) != Some(1) {
        return Err(SetProblem::unprocessable(
            "The manifest bundle_version is not 1.",
            None,
        ));
    }
    let label = obj
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("");
    let folder_label = if label.is_empty() {
        "bundle".to_string()
    } else {
        label.to_string()
    };
    let reply_label = if label.is_empty() {
        files::sanitize_label(label)
    } else {
        label.to_string()
    };

    let mut needed: HashSet<String> = HashSet::new();
    if let Some(devices) = obj.get("devices").and_then(Value::as_array) {
        for device in devices {
            let Some(matrix) = device.get("matrix").and_then(Value::as_array) else {
                continue;
            };
            for entry in matrix {
                let Some(ir) = entry.get("ir").and_then(Value::as_str) else {
                    continue;
                };
                if !files::bundle_ir_name_ok(ir) {
                    return Err(SetProblem::unprocessable(
                        format!("The manifest names a file outside the bundle: {ir}"),
                        Some(ir),
                    ));
                }
                let found = plan.files.keys().find(|name| {
                    extension(name).as_deref() == Some("wav") && files::same_file_name(name, ir)
                });
                let Some(actual) = found else {
                    return Err(SetProblem::unprocessable(
                        format!("The manifest names a WAV that is not in the bundle: {ir}"),
                        Some(ir),
                    ));
                };
                needed.insert(actual.clone());
            }
        }
    }
    let manifest_sha = uploaded
        .get(&plan.manifest)
        .ok_or_else(|| SetProblem::bad("The upload set is incomplete."))?
        .sha;
    let mut final_files: Vec<(String, [u8; 32])> = vec![("bundle.json".to_string(), manifest_sha)];
    for name in &needed {
        if let Some(up) = uploaded.get(name) {
            final_files.push((name.clone(), up.sha));
        }
    }
    // Build the folder to place separately, with the manifest named
    // bundle.json and only the WAVs it names. A failed placement removes this
    // folder and leaves the staged set untouched, so finish can be retried.
    let place = loop {
        let dir = files.part_dir().join(format!("set-place-{}", new_id()));
        match std::fs::create_dir(&dir) {
            Ok(()) => break dir,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(SetProblem::storage(&e)),
        }
    };
    let result = (|| -> Result<FinishReply, SetProblem> {
        std::fs::write(place.join("bundle.json"), &manifest_bytes)
            .map_err(|e| SetProblem::storage(&e))?;
        for name in &needed {
            let from = staging.join(name);
            let to = place.join(name);
            if std::fs::hard_link(&from, &to).is_err()
                && let Err(e) = std::fs::copy(&from, &to)
            {
                return Err(SetProblem::storage(&e));
            }
        }
        let placed = files
            .publish_room_bundle(&place, &final_files, &folder_label, ticket)
            .map_err(|e| SetProblem::storage(&e))?;
        files.remove_set_dir(staging);
        Ok(FinishReply {
            path: placed
                .folder
                .join("bundle.json")
                .to_string_lossy()
                .into_owned(),
            label: reply_label,
        })
    })();
    if result.is_err() {
        files.remove_set_dir(&place);
    }
    result
}

#[cfg(feature = "stems")]
/// Validate a model set as a whole before handing its staging folder to the
/// engine: every declared file is staged, and each JSON description is valid
/// JSON of at most 4 MiB.
pub fn validate_model_set(
    files: &Files,
    staging: &Path,
    plan: &ModelPlan,
    uploaded: &HashMap<String, UploadedFile>,
) -> Result<(), SetProblem> {
    files.check_dirs().map_err(|e| SetProblem::storage(&e))?;
    if staging.parent() != Some(files.part_dir().as_path()) {
        return Err(SetProblem::bad("The upload set is not ready."));
    }
    let meta = std::fs::symlink_metadata(staging).map_err(|e| SetProblem::storage(&e))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(SetProblem::bad("The upload set is not ready."));
    }
    for (name, bytes) in &plan.files {
        let Some(up) = uploaded.get(name) else {
            return Err(SetProblem::bad("The upload set is incomplete."));
        };
        if up.bytes != *bytes {
            return Err(SetProblem::bad("The upload set is incomplete."));
        }
        let p = staging.join(name);
        let Ok(m) = std::fs::symlink_metadata(&p) else {
            return Err(SetProblem::bad("The upload set is incomplete."));
        };
        if m.file_type().is_symlink() || !m.is_file() || m.len() != *bytes {
            return Err(SetProblem::bad("The upload set is incomplete."));
        }
        if extension(name).as_deref() == Some("json") {
            if *bytes > MODEL_JSON_MAX_BYTES {
                return Err(SetProblem::unprocessable(
                    format!("{name} is larger than 4 MiB."),
                    Some(name),
                ));
            }
            let bytes = std::fs::read(&p).map_err(|e| SetProblem::storage(&e))?;
            if serde_json::from_slice::<Value>(&bytes).is_err() {
                return Err(SetProblem::unprocessable(
                    format!("The model file {name} is not valid JSON."),
                    Some(name),
                ));
            }
        }
    }
    Ok(())
}

/// Clean up a finished model import: remove its staging folder, give back its
/// promise and forget the set. Called once when the engine import with the
/// set's number is no longer running (or its engine instance changed).
pub fn cleanup_imported_model(gw: &Arc<Gateway>, session: &Arc<Mutex<SetSession>>) {
    let (id, staging, ticket) = {
        let mut s = lock(session);
        if !s.alive || s.import.is_none() {
            return;
        }
        s.alive = false;
        s.finishing = false;
        (s.id.clone(), s.staging.clone(), s.ticket.take())
    };
    gw.sets.remove(&id);
    // The removal can retry for up to 1 s on Windows: keep it off the
    // hub event and request paths, holding the promise until it is done.
    let gw2 = Arc::clone(gw);
    gw.spawn_blocking(move || {
        gw2.files.remove_set_dir(&staging);
        gw2.files.unprotect_set(&staging);
        drop(ticket);
    });
}

/// Watch a hub `status` event for model imports whose staging folders can go:
/// the import with the set's number is done or failed, it is no longer
/// running after having been seen running, or the engine instance changed.
pub fn on_status(gw: &Arc<Gateway>, data: &Value) {
    let import = data.pointer("/stems/import");
    let state = import.and_then(|v| v.get("state")).and_then(Value::as_str);
    let n = import.and_then(|v| v.get("n")).and_then(Value::as_u64);
    let running_n = (state == Some("running")).then_some(n).flatten();
    let finished_n = matches!(state, Some("done") | Some("failed"))
        .then_some(n)
        .flatten();
    let instance = data
        .pointer("/volume/instance")
        .and_then(Value::as_str)
        .map(str::to_owned);
    for session in gw.sets.all() {
        let cleanup = {
            let mut s = lock(&session);
            if !s.alive || s.import.is_none() {
                continue;
            }
            let target = s.import.expect("checked above");
            if s.engine_instance.is_none() && instance.is_some() {
                // We accepted the import without knowing the instance (the
                // status check failed): the first known one is a change.
                true
            } else if let (Some(tracked), Some(cur)) =
                (s.engine_instance.as_deref(), instance.as_deref())
                && tracked != cur
            {
                true
            } else if running_n == Some(target) {
                s.seen_running = true;
                if s.engine_instance.is_none() {
                    s.engine_instance = instance.clone();
                }
                false
            } else {
                // Any later import number from the same instance means ours
                // has finished (done, failed, or superseded by a newer one
                // whose event we see first).
                let same_instance = s.engine_instance.is_some()
                    && s.engine_instance.as_deref() == instance.as_deref();
                let higher = |n: Option<u64>| n.is_some_and(|n| n > target);
                finished_n == Some(target)
                    || s.seen_running
                    || (same_instance && (higher(running_n) || higher(finished_n)))
            }
        };
        if cleanup {
            cleanup_imported_model(gw, &session);
        }
    }
}

/// SHA-256 of a file as it is written to a staging folder.
pub struct Hasher(Sha256);

impl Default for Hasher {
    fn default() -> Self {
        Self(Sha256::new())
    }
}

impl Hasher {
    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    pub fn finish(self) -> [u8; 32] {
        self.0.finalize().into()
    }
}

/// Remove a set's staging folder, give its promise back and free its
/// device's upload slot. False when the set is missing or finishing.
///
/// A set with a file still uploading stops accepting data and keeps its
/// slot, promise and staging folder until that file's guard drops.
pub fn abandon(gw: &Gateway, id: &str) -> bool {
    let Some(session) = gw.sets.get(id) else {
        return false;
    };
    let cleanup = {
        let mut s = lock(&session);
        if !s.alive || s.finishing {
            return false;
        }
        s.alive = false;
        s.uploading.is_empty()
    };
    if cleanup {
        cleanup_abandoned(gw, &session);
    }
    true
}

/// Finish abandoning a set once no file of it is still uploading: remove
/// its staging folder, give its promise back and free its device slot.
pub fn cleanup_abandoned(gw: &Gateway, session: &Arc<Mutex<SetSession>>) {
    let (id, staging, ticket, device) = {
        let mut s = lock(session);
        if s.alive || !s.uploading.is_empty() {
            return;
        }
        (
            s.id.clone(),
            s.staging.clone(),
            s.ticket.take(),
            s.device.clone(),
        )
    };
    gw.sets.remove(&id);
    gw.files.remove_set_dir(&staging);
    drop(ticket);
    lock(&gw.uploads).remove(&device);
}

/// Watch a set for 120 s with no request; if it is still idle, abandon it.
/// A file still uploading or a finish in progress keeps it alive.
pub fn spawn_expiry(gw: Arc<Gateway>, id: String) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(SET_IDLE).await;
            let Some(session) = gw.sets.get(&id) else {
                return;
            };
            enum Next {
                Wait(std::time::Duration),
                Skip,
                Expire(PathBuf, Option<Ticket>, String),
            }
            let next = {
                let mut s = lock(&session);
                if !s.alive || s.finishing || !s.uploading.is_empty() {
                    Next::Skip
                } else {
                    let now = tokio::time::Instant::now();
                    let elapsed = now.saturating_duration_since(s.last);
                    if elapsed < SET_IDLE {
                        Next::Wait(SET_IDLE - elapsed)
                    } else {
                        s.alive = false;
                        Next::Expire(s.staging.clone(), s.ticket.take(), s.device.clone())
                    }
                }
            };
            match next {
                Next::Wait(d) => tokio::time::sleep(d).await,
                Next::Skip => continue,
                Next::Expire(staging, ticket, device) => {
                    gw.sets.remove(&id);
                    let gw2 = gw.clone();
                    let _ = tokio::task::spawn_blocking(move || gw2.files.remove_set_dir(&staging))
                        .await;
                    drop(ticket);
                    lock(&gw.uploads).remove(&device);
                    return;
                }
            }
        }
    });
}

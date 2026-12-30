//! Presets: parts of chain A's signal path, stored by the daemon.
//!
//! One JSON file per preset next to `config.json`
//! (`$XDG_CONFIG_HOME/audivane-dsp/presets/`, or the directory of a
//! `--config` override). Global presets sit in `presets/`, each page's own in
//! `presets/<part>/` (`presets/eq/`, `presets/upsampling/`, …):
//!
//! ```json
//! { "version": 1, "name": "HD 650", "parts": ["eq", "upsampling"], "chain": { "eq": { … }, "upsampler": { … } } }
//! { "version": 1, "name": "HD 650", "part": "eq", "chain": { "eq": { … } } }
//! ```
//!
//! A file holds only the chain keys of its parts; a global preset without
//! `parts` holds every part. The directory decides the page: a file's own
//! `part` is overridden by it.
//!
//! The file name is a safe slug of the name (lowercase ascii, digits, `-`);
//! the authoritative name is the `name` field, so two names that slug the same
//! get distinct files. Writes are atomic, exactly like `config.json` (temp
//! file + fsync + rename + directory fsync) and synchronous, because saving a
//! preset is an explicit user action.
//!
//! The preset store handles disk migrations before the chain is decoded.
//! It counts EQ bands and convolution entries for `PresetInfo`.

use crate::control::config::{self, ConfigStore, write_atomic};
use audivane_protocol::ChainConfig;
use audivane_protocol::ipc::{Preset, PresetInfo, PresetPart};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Longest accepted preset name, in characters (after trimming).
pub const MAX_NAME_CHARS: usize = 64;
/// Longest slug we generate for a file name.
const MAX_SLUG_CHARS: usize = 48;

#[derive(Debug)]
pub enum PresetError {
    NotFound(String),
    Exists(String),
    InvalidName(String),
    Io(io::Error),
}

impl fmt::Display for PresetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(name) => write!(f, "no preset named {name:?}"),
            Self::Exists(name) => write!(
                f,
                "a preset named {name:?} already exists; pass overwrite to replace it"
            ),
            Self::InvalidName(message) => write!(f, "{message}"),
            Self::Io(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for PresetError {}

impl From<io::Error> for PresetError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Trim and validate a preset name: 1–64 characters, no control characters.
pub fn normalize_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("preset name must not be empty".into());
    }
    if trimmed.chars().count() > MAX_NAME_CHARS {
        return Err(format!(
            "preset name is longer than {MAX_NAME_CHARS} characters"
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err("preset name must not contain control characters".into());
    }
    Ok(trimmed.to_string())
}

/// A file-name-safe form of `name`: lowercase ascii letters, digits and `-`.
fn slug(name: &str) -> String {
    let mut out = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let shortened: String = out.chars().take(MAX_SLUG_CHARS).collect();
    let trimmed = shortened.trim_matches('-');
    if trimmed.is_empty() {
        "preset".to_string()
    } else {
        trimmed.to_string()
    }
}

/// `(EQ bands, convolution impulse responses)` in `chain`, for `PresetInfo`.
///
/// The convolution stage's IRs are counted through serialization, which accepts
/// either a single IR or a list.
pub fn chain_stats(chain: &ChainConfig) -> (u32, u32) {
    let bands = chain.eq.as_ref().map_or(0, |eq| {
        (eq.bands.len()
            + eq.left.as_ref().map_or(0, |l| l.bands.len())
            + eq.right.as_ref().map_or(0, |r| r.bands.len())) as u32
    });
    let convolution = serde_json::to_value(chain)
        .ok()
        .and_then(|value| value.get("convolution").cloned())
        .map(|value| match value {
            serde_json::Value::Null => 0,
            serde_json::Value::Array(items) => items.len() as u32,
            _ => 1,
        })
        .unwrap_or(0);
    (bands, convolution)
}

/// The chain JSON of `preset` reduced to the keys of the parts it holds.
fn stripped_chain(preset: &Preset) -> io::Result<serde_json::Value> {
    use serde_json::{Map, Value};
    let full = serde_json::to_value(&preset.chain)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let Value::Object(full) = full else {
        return Ok(full);
    };
    let mut out = Map::new();
    for part in preset.covers() {
        for (key, field) in part.json_paths() {
            let Some(value) = full.get(*key) else {
                continue;
            };
            match field {
                None => {
                    out.insert((*key).to_string(), value.clone());
                }
                Some(field) => {
                    if let Some(inner) = value.get(*field) {
                        let entry = out
                            .entry((*key).to_string())
                            .or_insert_with(|| Value::Object(Map::new()));
                        if let Value::Object(entry) = entry {
                            entry.insert((*field).to_string(), inner.clone());
                        }
                    }
                }
            }
        }
    }
    Ok(Value::Object(out))
}

/// A preset directory: the global presets (`part: None`) or one page's.
#[derive(Clone, Debug)]
pub struct PresetStore {
    dir: PathBuf,
    part: Option<PresetPart>,
}

impl PresetStore {
    /// The global presets in `dir`.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            part: None,
        }
    }

    /// `presets/` in the directory that holds `config.json`, so `--config`
    /// moves both.
    pub fn alongside(store: &ConfigStore) -> Self {
        let parent = store.path().parent().unwrap_or(Path::new("."));
        Self::new(parent.join("presets"))
    }

    /// The store for `part`'s presets (`<dir>/<part>/`), or the global one.
    /// Call it on the global store.
    pub fn scoped(&self, part: Option<PresetPart>) -> Self {
        match part {
            None => self.clone(),
            Some(part) => Self {
                dir: self.dir.join(part.name()),
                part: Some(part),
            },
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Every preset: the global ones, then each part's, each sorted by name.
    /// Call it on the global store.
    pub fn list_all(&self) -> Vec<PresetInfo> {
        let mut all = self.list();
        for part in PresetPart::ALL {
            all.extend(self.scoped(Some(part)).list());
        }
        all
    }

    /// Every readable preset's contents (the global ones and each page's
    /// own), as the uploads use check scans them. Unreadable files are logged
    /// and skipped.
    pub fn all_presets(&self) -> Vec<Preset> {
        let mut out = Vec::new();
        let scopes = std::iter::once(None).chain(PresetPart::ALL.into_iter().map(Some));
        for scope in scopes {
            out.extend(
                self.scoped(scope)
                    .entries()
                    .into_iter()
                    .map(|(_, preset, _)| preset),
            );
        }
        out
    }

    /// Every readable preset, sorted by name. Unreadable files are logged and
    /// skipped rather than failing the whole list.
    pub fn list(&self) -> Vec<PresetInfo> {
        let mut infos: Vec<PresetInfo> = self
            .entries()
            .into_iter()
            .map(|(_, _, info)| info)
            .collect();
        infos.sort_by(|a, b| {
            (a.name.to_ascii_lowercase(), &a.name).cmp(&(b.name.to_ascii_lowercase(), &b.name))
        });
        infos
    }

    /// The preset named `name`, or `NotFound`.
    pub fn load(&self, name: &str) -> Result<Preset, PresetError> {
        let name = normalize_name(name).map_err(PresetError::InvalidName)?;
        let (_, mut preset) = self.find(&name)?;
        identify_legacy_imports(&mut preset.chain);
        Ok(preset)
    }

    /// Write `preset` (creating `presets/` if needed) and return its info.
    pub fn save(&self, preset: &Preset) -> Result<PresetInfo, PresetError> {
        let name = normalize_name(&preset.name).map_err(PresetError::InvalidName)?;
        let mut preset = preset.clone();
        preset.name = name.clone();
        preset.part = self.part;
        if self.part.is_some() {
            preset.parts = None;
        }
        let path = match self.find_path(&name) {
            Some(path) => path,
            None => self.free_path(&name),
        };
        let mut value = serde_json::to_value(&preset)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        value["chain"] = stripped_chain(&preset)?;
        let mut json = serde_json::to_vec_pretty(&value)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        json.push(b'\n');
        write_atomic(&path, &json)?;
        Ok(info_with_mtime(&preset, &path))
    }

    /// Remove `name`. Fails with `NotFound` when it does not exist.
    pub fn delete(&self, name: &str) -> Result<(), PresetError> {
        let name = normalize_name(name).map_err(PresetError::InvalidName)?;
        let (path, _) = self.find(&name)?;
        fs::remove_file(&path).map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                PresetError::NotFound(name.clone())
            } else {
                PresetError::Io(err)
            }
        })
    }

    /// Rename `from` to `to`, keeping the same chain.
    pub fn rename(&self, from: &str, to: &str) -> Result<PresetInfo, PresetError> {
        let from = normalize_name(from).map_err(PresetError::InvalidName)?;
        let to = normalize_name(to).map_err(PresetError::InvalidName)?;
        let (path, mut preset) = self.find(&from)?;
        if from == to {
            return Ok(info_with_mtime(&preset, &path));
        }
        if self.find_path(&to).is_some() {
            return Err(PresetError::Exists(to));
        }
        preset.name = to;
        let info = self.save(&preset)?;
        fs::remove_file(&path).map_err(PresetError::Io)?;
        Ok(info)
    }

    /// Files in the directory, sorted by file name, with their parsed preset.
    fn entries(&self) -> Vec<(PathBuf, Preset, PresetInfo)> {
        let read = match fs::read_dir(&self.dir) {
            Ok(read) => read,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Vec::new(),
            Err(err) => {
                log::warn!("cannot read {}: {err}", self.dir.display());
                return Vec::new();
            }
        };
        let mut entries = Vec::new();
        for entry in read.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || !name.ends_with(".json") {
                continue;
            }
            match fs::read_to_string(&path)
                .map_err(|err| format!("cannot read {}: {err}", path.display()))
                .and_then(|text| {
                    let mut value: serde_json::Value = serde_json::from_str(&text)
                        .map_err(|err| format!("{} is not a preset: {err}", path.display()))?;
                    let migrated =
                        config::migrate_chain_fields(&mut value, &path.display().to_string());
                    let preset = serde_json::from_value::<Preset>(value.clone())
                        .map_err(|err| format!("{} is not a preset: {err}", path.display()))?;
                    if let Some(harmonics) = &preset.chain.harmonics {
                        config::validate_harmonics("chain.harmonics", harmonics).map_err(
                            |err| format!("{}: skipping preset ({err})", path.display()),
                        )?;
                    }
                    if migrated {
                        // Written back once, best effort (it migrates again
                        // on the next read otherwise).
                        let written = serde_json::to_vec_pretty(&value)
                            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
                            .and_then(|mut json| {
                                json.push(b'\n');
                                write_atomic(&path, &json)
                            });
                        match written {
                            Ok(()) => log::info!("preset {} migrated and saved", path.display()),
                            Err(err) => log::warn!(
                                "preset {} migrated but not saved ({err})",
                                path.display()
                            ),
                        }
                    }
                    Ok(preset)
                }) {
                Ok(mut preset) => {
                    // The directory decides the page.
                    preset.part = self.part;
                    let info = info_with_mtime(&preset, &path);
                    entries.push((path, preset, info));
                }
                Err(err) => log::warn!("{err}"),
            }
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        entries
    }

    fn find(&self, name: &str) -> Result<(PathBuf, Preset), PresetError> {
        self.entries()
            .into_iter()
            .find(|(_, preset, _)| preset.name == name)
            .map(|(path, preset, _)| (path, preset))
            .ok_or_else(|| PresetError::NotFound(name.to_string()))
    }

    fn find_path(&self, name: &str) -> Option<PathBuf> {
        self.entries()
            .into_iter()
            .find(|(_, preset, _)| preset.name == name)
            .map(|(path, _, _)| path)
    }

    /// First free `<slug>.json` (or `-2`, `-3`, …) for a new preset.
    fn free_path(&self, name: &str) -> PathBuf {
        let base = slug(name);
        let mut candidate = self.dir.join(format!("{base}.json"));
        let mut suffix = 1;
        while candidate.exists() {
            suffix += 1;
            candidate = self.dir.join(format!("{base}-{suffix}.json"));
        }
        candidate
    }
}

fn info_for(preset: &Preset, modified_unix: u64) -> PresetInfo {
    let parts = preset.covers();
    let (bands, convolution) = chain_stats(&preset.chain);
    let bands = if parts.contains(&PresetPart::Eq) {
        bands
    } else {
        0
    };
    let convolution = if parts.contains(&PresetPart::Convolution) {
        convolution
    } else {
        0
    };
    PresetInfo {
        name: preset.name.clone(),
        part: preset.part,
        parts,
        modified_unix,
        bands,
        convolution,
    }
}

fn info_with_mtime(preset: &Preset, path: &Path) -> PresetInfo {
    let modified_unix = fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_secs())
                .unwrap_or(0)
        });
    info_for(preset, modified_unix)
}

/// Validate a preset read from disk or received over IPC before it is loaded:
/// the name and its chain (same rules as `config.json`, prefixed with
/// `preset`). Rational upsampler ratios depend on the rate policy a preset
/// is loaded under, so they are checked when it is loaded into the config.
pub fn validate(preset: &Preset) -> Result<(), String> {
    normalize_name(&preset.name)?;
    if preset.covers().is_empty() {
        return Err("a preset must hold at least one part".into());
    }
    config::validate_chain_at("preset.chain", &preset.chain, &[], 1)
}

// Two old presets can use the same device IDs and wiring but very different
// component values. Give each saved deck a stable identity at restore time.
// Ordinary edits retain it. Reading the preset never rewrites the file.
fn identify_legacy_imports(chain: &mut ChainConfig) {
    use audivane_protocol::{CircuitModel, HarmonicsDeviceKind};
    use std::hash::{DefaultHasher, Hash, Hasher};
    let Some(h) = &mut chain.harmonics else {
        return;
    };
    for d in &mut h.devices {
        let HarmonicsDeviceKind::Amplifier(a) = &mut d.kind else {
            continue;
        };
        if a.import_revision.is_some() {
            continue;
        }
        if let Some(c) = &a.circuit
            && matches!(c.model, CircuitModel::Custom(_))
        {
            let mut hash = DefaultHasher::new();
            format!("{a:?}:{:?}:{:?}", d.inputs, d.outputs).hash(&mut hash);
            a.import_revision = Some(format!("legacy-{:016x}", hash.finish()));
        }
    }
}

#[test]
fn legacy_import_identity_follows_the_saved_circuit() {
    use crate::harmonics_test_wiring::{amplifier, custom_circuit_config};
    let restored = |r, gain| {
        let mut h = custom_circuit_config();
        let a = amplifier(&mut h);
        let audivane_protocol::CircuitModel::Custom(deck) = &mut a.circuit.as_mut().unwrap().model
        else {
            unreachable!()
        };
        let audivane_protocol::circuit::CustomPart::Resistor { ohm, .. } = &mut deck.parts[1]
        else {
            unreachable!()
        };
        *ohm = r;
        a.input_gain_db = gain;
        a.import_revision = None;
        let mut chain = ChainConfig {
            harmonics: Some(h),
            ..Default::default()
        };
        identify_legacy_imports(&mut chain);
        amplifier(chain.harmonics.as_mut().unwrap())
            .import_revision
            .clone()
            .unwrap()
    };
    assert_eq!(restored(22000., 0.), restored(22000., 0.));
    assert_ne!(restored(22000., 0.), restored(23000., 0.));
    assert_ne!(restored(22000., 0.), restored(22000., 13.41));
}

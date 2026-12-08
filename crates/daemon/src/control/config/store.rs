//! Loading, saving and migrating `config.json`.

use super::*;

#[derive(Serialize, Deserialize)]
pub(super) struct ConfigFile {
    pub(super) version: u32,
    pub(super) config: EngineConfig,
}

/// Outcome of loading the config: always yields a usable config plus an
/// optional human-readable warning (missing file, corrupt file, no device).
#[derive(Debug)]
pub struct Loaded {
    pub config: EngineConfig,
    pub warning: Option<String>,
}

/// A config file location. Cheap to clone and share.
#[derive(Clone, Debug)]
pub struct ConfigStore {
    path: PathBuf,
}

impl ConfigStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// `$XDG_CONFIG_HOME/audivane-dsp/config.json` (Windows:
    /// `%APPDATA%\Audivane\DSP\config.json`).
    pub fn default_path() -> PathBuf {
        audivane_platform::paths::config_dir()
            .unwrap_or_else(|| PathBuf::from(".config").join("audivane-dsp"))
            .join("config.json")
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load the config, falling back to defaults (and preserving a corrupted
    /// file) when anything is wrong.
    pub fn load(&self) -> Loaded {
        let mut warnings = Vec::new();
        let mut migrated = false;
        let mut config = match fs::read_to_string(&self.path) {
            Ok(text) => match parse_migrating(&text) {
                Ok((mut cfg, dropped, was_migrated)) => {
                    migrated = was_migrated;
                    if let Some(note) = dropped {
                        warnings.push(format!("{}: {note}", self.path.display()));
                    }
                    // Chain B follows chain A; an older file may still carry a
                    // chain B from before the upsampler/output changed, which
                    // would otherwise look "invalid" and be moved aside.
                    if let Some(note) = normalize_config(&mut cfg) {
                        warnings.push(format!("{}: {note}", self.path.display()));
                    }
                    // A room calibration whose files are gone is dropped on
                    // its own (the followers' settings from before it put
                    // back), not the whole config with it.
                    for w in crate::control::calibration::drop_if_unreadable(&mut cfg) {
                        warnings.push(format!("{}: {w}", self.path.display()));
                    }
                    // A file can parse and still be unusable (e.g. an empty
                    // device copied from another machine). Repair what we can,
                    // otherwise fall back to defaults like a corrupt file.
                    if let Err(err) = validate(&cfg) {
                        let mut repaired = cfg;
                        if !repair(&mut repaired) || validate(&repaired).is_err() {
                            warnings.push(format!(
                                "{} is invalid ({err}); using defaults{}",
                                self.path.display(),
                                match self.backup_corrupt() {
                                    Some(p) => format!(" (moved to {})", p.display()),
                                    None => String::new(),
                                }
                            ));
                            migrated = false;
                            EngineConfig::default()
                        } else {
                            warnings.push(format!(
                                "{}: filled in a missing device; it is saved on the next change",
                                self.path.display()
                            ));
                            repaired
                        }
                    } else {
                        cfg
                    }
                }
                Err(err) => {
                    warnings.push(format!(
                        "{} is invalid ({err}); using defaults{}",
                        self.path.display(),
                        match self.backup_corrupt() {
                            Some(p) => format!(" (moved to {})", p.display()),
                            None => String::new(),
                        }
                    ));
                    EngineConfig::default()
                }
            },
            Err(err) if err.kind() == io::ErrorKind::NotFound => first_run_config(),
            Err(err) => {
                warnings.push(format!(
                    "cannot read {}: {err}; using defaults",
                    self.path.display()
                ));
                EngineConfig::default()
            }
        };

        // Without an output driver (`HAS_OUTPUT_DRIVER`) there is no
        // device to pick, and none is needed.
        if config.device.is_empty() && crate::engine::HAS_OUTPUT_DRIVER {
            match default_playback_device() {
                Some(device) => config.device = device,
                None => warnings.push(if cfg!(windows) {
                    "no active output device found; the engine waits for one".to_string()
                } else {
                    "no ALSA playback device found; set `device` in the config file".to_string()
                }),
            }
        }
        // A migrated file is written back once, so the next start reads the
        // new format (best effort: a failed write migrates again next time).
        if migrated {
            match self.save(&config) {
                Ok(()) => log::info!("config: {} migrated and saved", self.path.display()),
                Err(err) => log::warn!(
                    "config: {} migrated but not saved ({err}); it migrates again next start",
                    self.path.display()
                ),
            }
        }

        Loaded {
            config,
            warning: if warnings.is_empty() {
                None
            } else {
                Some(warnings.join("; "))
            },
        }
    }

    /// Write `cfg` atomically (temp file + fsync + rename).
    pub fn save(&self, cfg: &EngineConfig) -> io::Result<()> {
        let doc = ConfigFile {
            version: CONFIG_VERSION,
            config: cfg.clone(),
        };
        let mut json = serde_json::to_vec_pretty(&doc)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        json.push(b'\n');
        write_atomic(&self.path, &json)
    }

    fn backup_corrupt(&self) -> Option<PathBuf> {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut candidate = self.path.with_extension(format!("json.corrupt-{secs}"));
        if candidate.exists() {
            candidate = self
                .path
                .with_extension(format!("json.corrupt-{secs}-{}", std::process::id()));
        }
        match fs::rename(&self.path, &candidate) {
            Ok(()) => Some(candidate),
            Err(err) => {
                log::warn!(
                    "cannot move corrupt config {} aside: {err}",
                    self.path.display()
                );
                None
            }
        }
    }
}

pub(super) fn tmp_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.json".to_string());
    path.with_file_name(format!(".{name}.tmp.{}", std::process::id()))
}

/// Write `bytes` to `path` atomically: a temp file in the same directory is
/// written and fsynced, then renamed over the target (and the directory is
/// fsynced, best effort). Shared by `config.json` and the preset files.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = tmp_path(path);
    {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        // Windows: the folder's access list (the user's profile) applies.
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    match fs::rename(&tmp, path) {
        Ok(()) => {}
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
    }
    // Best effort: make the rename durable. Directory fsync is not supported
    // everywhere (and not needed for correctness of the file contents), so a
    // failure here is not fatal.
    if let Some(parent) = path.parent()
        && let Ok(dir) = fs::File::open(parent)
    {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Parse the versioned envelope, or a bare [`EngineConfig`] for older/hand
/// written files. The note says what was dropped to read it, the flag
/// whether a format migration changed what was read (the caller writes it
/// back once).
pub(super) fn parse_migrating(text: &str) -> Result<(EngineConfig, Option<String>, bool), String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|err| format!("not valid JSON: {err}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "top level must be a JSON object".to_string())?;
    let version = object
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(1);
    if version > u64::from(CONFIG_VERSION) {
        log::warn!(
            "config version {version} is newer than this daemon understands ({}); \
             reading it anyway",
            CONFIG_VERSION
        );
    }
    let mut cfg_value = object
        .get("config")
        .cloned()
        .unwrap_or_else(|| value.clone());
    let migrated = migrate_volume_modes(&mut cfg_value);
    let migrated = migrate_follow_volume(&mut cfg_value) || migrated;
    let migrated = migrate_safety_modes(&mut cfg_value) || migrated;
    let migrated = super::harmonics_migration::migrate_config(&mut cfg_value) || migrated;
    match serde_json::from_value::<EngineConfig>(cfg_value.clone()) {
        Ok(cfg) => Ok((cfg, None, migrated)),
        Err(err) => {
            // An A/B setup from an earlier version (0.9.x wrote `chain_b`)
            // must not cost the rest of the settings: drop only that section.
            let dropped = cfg_value
                .as_object_mut()
                .and_then(|o| o.remove("ab"))
                .is_some_and(|ab| !ab.is_null());
            if dropped && let Ok(cfg) = serde_json::from_value::<EngineConfig>(cfg_value) {
                return Ok((
                    cfg,
                    Some(format!(
                        "the A/B setup could not be read ({err}) and was dropped"
                    )),
                    migrated,
                ));
            }
            Err(format!("bad config: {err}"))
        }
    }
}

/// The level an old volume mode was heard at, volume `v` (after the
/// ceiling): the card's level plus the digital part. `software` held the
/// card at its fixed level (`hw`, if any) and played `v` digitally on top;
/// `hybrid`, `auto` and `hardware` played `v` in all.
pub(crate) fn old_heard_db(mode: &str, hw: Option<f64>, v: f64) -> f64 {
    match mode {
        "software" => hw.unwrap_or(0.0) + v,
        _ => v,
    }
}

/// A config from before the software-only volume (`volume.mode`,
/// `volume.hardware_db`): the knob becomes the level the old mode was
/// heard at ([`old_heard_db`]). The engine no longer writes the mixer, and
/// it stays where the old engine (or the desktop) left it, at or below
/// 0 dB: the output is never heard louder than before, and quieter where
/// the mixer still holds a level of its own. The ceiling allows no more
/// than it did, and following outputs keep their level. Best effort: an
/// unreadable section is left to the defaults. Returns whether it changed
/// anything.
pub(super) fn migrate_volume_modes(cfg: &mut serde_json::Value) -> bool {
    use audivane_protocol::ipc::VOLUME_MIN_DB;
    use serde_json::Value;
    let Some(vol) = cfg.get("volume").and_then(Value::as_object) else {
        return false;
    };
    if !vol.contains_key("mode") && !vol.contains_key("hardware_db") {
        return false;
    }
    let mode = vol
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("auto")
        .to_string();
    let db = |v: Option<f64>| {
        v.filter(|x| x.is_finite())
            .map(|x| x.clamp(VOLUME_MIN_DB, 0.0))
    };
    let hw = db(vol.get("hardware_db").and_then(Value::as_f64));
    let ceiling = db(vol.get("max_volume_db").and_then(Value::as_f64));
    let raw = db(vol.get("volume_db").and_then(Value::as_f64)).unwrap_or(0.0);
    // The level in force (after the ceiling), as the old engine played it.
    let v = ceiling.map_or(raw, |c| raw.min(c));
    let knob = old_heard_db(&mode, hw, v).clamp(VOLUME_MIN_DB, 0.0);
    let Some(vol) = cfg.get_mut("volume").and_then(Value::as_object_mut) else {
        return false;
    };
    vol.remove("mode");
    vol.remove("hardware_db");
    vol.insert("volume_db".into(), knob.into());
    if let Some(c) = ceiling {
        let at_ceiling = old_heard_db(&mode, hw, c).clamp(VOLUME_MIN_DB, 0.0);
        vol.insert("max_volume_db".into(), at_ceiling.into());
    }
    // Followers that follow the master keep their level: it was their
    // volume plus the master's volume since their reference, and the
    // master's volume is now the knob (never above the old volume, so the
    // reference stays at or below 0 dB).
    let delta = knob - v;
    if let Some(followers) = cfg
        .pointer_mut("/outputs/followers")
        .and_then(Value::as_array_mut)
    {
        for f in followers.iter_mut().filter_map(Value::as_object_mut) {
            let Some(r) = f.get("follow_ref_db").and_then(Value::as_f64) else {
                continue;
            };
            let r2 = (r + delta).min(0.0);
            let own = f.get("volume_db").and_then(Value::as_f64).unwrap_or(0.0);
            let own2 = (own + (r2 - (r + delta))).max(VOLUME_MIN_DB);
            f.insert("follow_ref_db".into(), r2.into());
            f.insert("volume_db".into(), own2.into());
        }
    }
    log::info!("config: volume mode {mode:?} migrated to a software volume of {knob:.2} dB");
    true
}

/// A config from before `follow_volume` (a follower without the field):
/// the followers a room calibration calibrates follow the master's volume
/// (a subwoofer must keep its level to the mains), the others keep their
/// own, as they did. Their reference is the master's level now
/// ([`normalize_followers`]). Returns whether it changed anything (the
/// file is then written back once, [`ConfigStore::load`]).
pub(super) fn migrate_follow_volume(cfg: &mut serde_json::Value) -> bool {
    let calibrated: Vec<String> = cfg
        .pointer("/calibration/followers")
        .and_then(serde_json::Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(|p| p.get("device")?.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let Some(list) = cfg
        .pointer_mut("/outputs/followers")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return false;
    };
    let mut changed = false;
    for f in list {
        let Some(o) = f.as_object_mut() else {
            continue;
        };
        if o.contains_key("follow_volume") {
            continue;
        }
        let device = o.get("device").and_then(|d| d.as_str()).unwrap_or("");
        let on = calibrated.iter().any(|d| d == device);
        log::info!(
            "config: follower {device} {}",
            if on {
                "is calibrated: it follows the main volume"
            } else {
                "keeps its own volume"
            }
        );
        o.insert("follow_volume".into(), serde_json::Value::Bool(on));
        changed = true;
    }
    changed
}

/// Drop the old crossfeed level mode across chains, patches and presets.
/// Crossfeed always plays at its matched level now.
pub(crate) fn migrate_safety_modes(value: &mut serde_json::Value) -> bool {
    let mut changed = false;
    match value {
        serde_json::Value::Object(o) => {
            if let Some(level) = o
                .get_mut("crossfeed")
                .and_then(serde_json::Value::as_object_mut)
                .and_then(|xf| xf.remove("level"))
            {
                if level.as_str() == Some("peak_safe") {
                    log::info!(
                        "config: crossfeed `peak_safe` level dropped; it plays at its matched level (the limiter and output headroom handle peaks)"
                    );
                }
                changed = true;
            }
            for v in o.values_mut() {
                changed |= migrate_safety_modes(v);
            }
        }
        serde_json::Value::Array(a) => {
            for v in a {
                changed |= migrate_safety_modes(v);
            }
        }
        _ => {}
    }
    changed
}

/// A 0.10 harmonics stage (`character` with `h2_db`..`h5_db`, no `layers`)
/// becomes one Chebyshev layer with the same levels and signs (H3
/// negative, the others positive). The old fields are dropped. Returns
/// whether it changed anything.
pub(super) fn migrate_legacy_harmonics(h: &mut serde_json::Map<String, serde_json::Value>) -> bool {
    const OLD: [&str; 5] = ["character", "h2_db", "h3_db", "h4_db", "h5_db"];
    if h.contains_key("layers") || !OLD.iter().any(|k| h.contains_key(*k)) {
        return false;
    }
    let num = |k: &str| h.get(k).and_then(serde_json::Value::as_f64);
    let (h2, h3, h4, h5) = match h.get("character").and_then(|c| c.as_str()) {
        Some("pentode") => (Some(-56.0), Some(-42.0), None, Some(-66.0)),
        Some("custom") => (
            Some(num("h2_db").unwrap_or(-40.0)),
            Some(num("h3_db").unwrap_or(-58.0)),
            num("h4_db"),
            num("h5_db"),
        ),
        _ => (Some(-40.0), Some(-58.0), Some(-72.0), None),
    };
    let mut levels = vec![serde_json::Value::Null; audivane_protocol::HARMONICS_ORDERS];
    for (slot, db) in levels.iter_mut().zip([h2, h3, h4, h5]) {
        if let Some(db) = db {
            *slot = serde_json::json!(db.clamp(-120.0, -20.0));
        }
    }
    for k in OLD {
        h.remove(k);
    }
    h.insert(
        "layers".into(),
        serde_json::json!([{ "kind": "chebyshev", "levels_db": levels }]),
    );
    log::info!(
        "config: the 0.10 harmonics setting is now one Chebyshev layer with the same levels"
    );
    true
}

/// Transformer layers from before the voltage-driven core, changed one
/// field group at a time so edits elsewhere in the stage survive:
/// - a flux layer from the `output_transformer` or `pp_output_transformer`
///   preset with no `transformer` field (its numbers meant the record-head
///   form) takes the layer preset's core, keeping its on/off and its link's
///   switch and headroom;
/// - the shipped one-layer `pp_amp` / `pp_amp_tube_rectifier` layout (the
///   core's bass rise folded into the pentode layer's low tilt, 12 dB at
///   45 Hz) gets its tilt back to 0 dB and the layer preset's core after it;
/// - then, only in a stage changed above, an output stage still on its
///   preset's old numbers takes the new ones (`pp_feedback`: 0.8 ohm with
///   the loop folded in becomes 2 ohm with 14 dB of feedback; `pp_triode`:
///   the 10 Hz corner becomes 5 Hz).
///
/// Other layers and the rest of the output stage are left
/// alone. Returns whether it changed anything.
pub(super) fn migrate_transformer_cores(
    h: &mut serde_json::Map<String, serde_json::Value>,
) -> bool {
    use serde_json::{Value, json};
    const CORES: [&str; 2] = ["output_transformer", "pp_output_transformer"];
    const PP_AMPS: [&str; 2] = ["pp_amp", "pp_amp_tube_rectifier"];
    let preset_of = |l: &Value| l.get("preset").and_then(Value::as_str).map(String::from);
    let is_flux = |l: &Value| l.get("kind").and_then(Value::as_str) == Some("flux");
    let old_core = |l: &Value| {
        is_flux(l)
            && l.get("transformer").is_none()
            && preset_of(l).is_some_and(|p| CORES.contains(&p.as_str()))
    };
    let Some(mut layers) = h.get("layers").and_then(Value::as_array).cloned() else {
        return false;
    };
    let system = h.get("system").and_then(Value::as_str);
    let core_for = |id: &str| -> Option<Value> {
        serde_json::to_value(audivane_protocol::harmonics_preset(id)?.to_layer()).ok()
    };
    let mut changed = false;
    for (i, l) in layers.iter_mut().enumerate() {
        if !old_core(l) {
            continue;
        }
        let id = preset_of(l).unwrap_or_default();
        let Some(mut v) = core_for(&id) else {
            log::warn!("config: harmonics layer {i} ({id}) could not be migrated; left as it was");
            continue;
        };
        if let Some(o) = v.as_object_mut() {
            match l.get("enabled") {
                Some(e) => o.insert("enabled".into(), e.clone()),
                None => o.remove("enabled"),
            };
        }
        if let Some(link) = l.get("follow_output").and_then(Value::as_object) {
            // The link keeps its switch and headroom; the power ratio's
            // meaning changed with the core, so it takes the new layer's
            // (or the default).
            let ratio = v
                .pointer("/follow_output/power_ratio")
                .cloned()
                .unwrap_or_else(|| json!(audivane_protocol::FluxOutputLink::default().power_ratio));
            let mut link = link.clone();
            link.insert("power_ratio".into(), ratio);
            if let Some(o) = v.as_object_mut() {
                o.insert("follow_output".into(), Value::Object(link));
            }
        }
        *l = v;
        changed = true;
        log::info!("config: harmonics layer {i} ({id}) takes the new transformer core");
    }
    // The old pp_amp layout: the pentode layer still carrying the core's
    // tilt, and no core after it.
    if let Some(sys) = system.filter(|id| PP_AMPS.contains(id))
        && !layers
            .iter()
            .any(|l| is_flux(l) && preset_of(l).as_deref() == Some("pp_output_transformer"))
        && let Some(at) = layers.iter().position(|l| {
            preset_of(l).as_deref() == Some("pp_pentode_feedback")
                && l.pointer("/tilt/low/hz").and_then(Value::as_f64) == Some(45.0)
                && l.pointer("/tilt/low/db").and_then(Value::as_f64) == Some(12.0)
        })
        && let Some(core) = core_for("pp_output_transformer")
    {
        if let Some(db) = layers[at].pointer_mut("/tilt/low/db") {
            *db = json!(0.0);
        }
        layers.insert(at + 1, core);
        changed = true;
        log::info!(
            "config: harmonics system {sys}: the core's bass rise moves from the pentode layer's tilt to a transformer core after it"
        );
    }
    if !changed {
        return false;
    }
    h.insert("layers".into(), Value::Array(layers));
    if let Some(stage) = h.get_mut("output_stage").and_then(Value::as_object_mut) {
        let num = |s: &serde_json::Map<String, Value>, k: &str| s.get(k).and_then(Value::as_f64);
        match stage.get("preset").and_then(Value::as_str) {
            Some("pp_feedback")
                if num(stage, "source_ohm") == Some(0.8)
                    && stage.get("feedback").is_none_or(Value::is_null) =>
            {
                stage.insert("source_ohm".into(), json!(2.0));
                stage.insert(
                    "feedback".into(),
                    json!({"db": 14.0, "open_loop_low_hz": 6.0}),
                );
                log::info!("config: output stage pp_feedback takes 2 ohm with 14 dB of feedback");
            }
            Some("pp_triode") if num(stage, "low_hz") == Some(10.0) => {
                stage.insert("low_hz".into(), json!(5.0));
                log::info!("config: output stage pp_triode takes its 5 Hz corner");
            }
            _ => {}
        }
    }
    true
}

/// Fill in a missing device. Returns true when something was changed.
pub(super) fn repair(cfg: &mut EngineConfig) -> bool {
    if cfg.device.is_empty()
        && let Some(device) = default_playback_device()
    {
        cfg.device = device;
        return true;
    }
    false
}

/// A new install's config (no config file yet): the defaults, upsampling
/// off with the Recommended filter picked for when it is turned on.
pub fn first_run_config() -> EngineConfig {
    let mut cfg = EngineConfig::default();
    cfg.chain.upsampler.preset = Some(catalogue::RECOMMENDED.to_string());
    cfg
}

//! Loading, saving and migrating `config.json`.

mod atomic;
mod parse;

use super::validate::validate_base;
use super::{
    CONFIG_VERSION, catalogue, default_playback_device, normalize_config, validate_outputs,
};
use audivane_protocol::ipc::EngineConfig;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(test)]
pub(super) use atomic::tmp_path;
pub(crate) use atomic::write_atomic;
pub(super) use parse::parse_migrating;

#[derive(Default)]
pub(super) struct ParseWarnings {
    dropped_ab: Option<String>,
    invalid_limit: bool,
}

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
    #[cfg(test)]
    test_default_device: Option<fn() -> Option<String>>,
}

impl ConfigStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            #[cfg(test)]
            test_default_device: None,
        }
    }

    #[cfg(test)]
    pub(super) fn with_default_device(mut self, pick: fn() -> Option<String>) -> Self {
        self.test_default_device = Some(pick);
        self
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
                Ok((mut cfg, parsed, was_migrated)) => {
                    migrated = was_migrated;
                    if let Some(note) = parsed.dropped_ab {
                        warnings.push(format!("{}: {note}", self.path.display()));
                    }
                    // A room calibration whose files are gone is dropped on
                    // its own (the followers' settings from before it put
                    // back), not the whole config with it. This runs before
                    // normalization so `normalize_config` rematerializes
                    // chain B from what remains: `ab.chain_b` never keeps a
                    // stale copy of a dropped calibration's IR.
                    for w in crate::control::calibration::drop_if_unreadable(&mut cfg) {
                        warnings.push(format!("{}: {w}", self.path.display()));
                    }
                    // Chain B follows chain A; an older file may still carry a
                    // chain B from before the upsampler/output changed, which
                    // would otherwise look "invalid" and be moved aside.
                    if let Some(note) = normalize_config(&mut cfg) {
                        warnings.push(format!("{}: {note}", self.path.display()));
                    }
                    migrated |= disable_split_room(&mut cfg, &mut warnings);
                    if crate::control::calibration::prepare_legacy(&mut cfg, &mut warnings) {
                        migrated = true;
                        normalize_config(&mut cfg);
                    }
                    // Keep the editable deck and unrelated settings when
                    // the saved route cannot activate on this machine.
                    if let Err(reason) = super::expert::validate(&cfg) {
                        if let Some(h) = cfg.chain.harmonics.as_mut()
                            && super::expert::active(h)
                        {
                            h.enabled = false;
                        }
                        cfg.ab = None;
                        warnings.push(format!("Expert playback disabled: {reason}"));
                    }
                    // A file can parse and still be unusable (e.g. an empty
                    // device copied from another machine). Repair what we can,
                    // otherwise fall back to defaults like a corrupt file.
                    if let Err(err) = validate_base(&cfg) {
                        let mut repaired = cfg;
                        if !repair(&mut repaired) || validate_base(&repaired).is_err() {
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
                            migrated |= recover_followers(
                                &mut repaired,
                                parsed.invalid_limit,
                                &mut warnings,
                            );
                            repaired
                        }
                    } else {
                        migrated |=
                            recover_followers(&mut cfg, parsed.invalid_limit, &mut warnings);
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
            #[cfg(test)]
            let default_playback_device =
                self.test_default_device.unwrap_or(default_playback_device);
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
/// ([`super::normalize_followers`]). Returns whether it changed anything (the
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

/// Migrate a stored config or preset in place so the saved JSON is
/// updated once. Only chain roots can contain the retired standalone stage.
pub(crate) fn migrate_chain_fields(value: &mut serde_json::Value, at: &str) -> bool {
    fn drop_stage(chain: &mut serde_json::Value) -> bool {
        chain
            .as_object_mut()
            .and_then(|fields| fields.remove("dc_block"))
            .is_some()
    }

    let mut changed = drop_crossfeed_level(value, at);
    for path in ["/chain", "/ab/b/chain", "/ab/chain_b", "/ab/b/patch"] {
        changed |= value.pointer_mut(path).is_some_and(drop_stage);
    }
    if let Some(followers) = value
        .pointer_mut("/outputs/followers")
        .and_then(serde_json::Value::as_array_mut)
    {
        for follower in followers {
            changed |= follower.get_mut("chain_patch").is_some_and(drop_stage);
        }
    }
    changed
}

/// Drop the old crossfeed level mode across chains, patches and presets.
/// Crossfeed always plays at its matched level now.
fn drop_crossfeed_level(value: &mut serde_json::Value, at: &str) -> bool {
    let mut changed = false;
    match value {
        serde_json::Value::Object(o) => {
            if let Some(level) = o
                .get_mut("crossfeed")
                .and_then(serde_json::Value::as_object_mut)
                .and_then(|xf| xf.remove("level"))
            {
                log::warn!(
                    "{at}: dropping retired crossfeed level {level}. Crossfeed plays at its matched level"
                );
                changed = true;
            }
            for v in o.values_mut() {
                changed |= drop_crossfeed_level(v, at);
            }
        }
        serde_json::Value::Array(a) => {
            for v in a {
                changed |= drop_crossfeed_level(v, at);
            }
        }
        _ => {}
    }
    changed
}

/// A hand-edited or recovered limit can split a saved room. Disable
/// it as a unit before recovery tries individual slots.
fn disable_split_room(cfg: &mut EngineConfig, warnings: &mut Vec<String>) -> bool {
    if let Err(err) = crate::control::calibration::validate_follower_limit(cfg)
        && let Some(cal) = &mut cfg.calibration
    {
        cal.enabled = false;
        warnings.push(format!("room calibration disabled ({err})"));
        normalize_config(cfg);
        return true;
    }
    false
}

/// Only discard individual slots after resolving the playing limit. A
/// provisional limit can expose parked slots to clock and CPU checks that
/// never applied to their saved profiles.
fn recover_followers(
    cfg: &mut EngineConfig,
    invalid_limit: bool,
    warnings: &mut Vec<String>,
) -> bool {
    match validate_outputs(cfg) {
        Ok(()) => {
            if invalid_limit {
                warnings.push(format!(
                    "invalid outputs.max_followers, using {}",
                    cfg.outputs.max_followers
                ));
            }
            return invalid_limit;
        }
        Err(err) if invalid_limit => {
            cfg.outputs.max_followers = 0;
            cfg.outputs.park_excess();
            warnings.push(format!(
                "invalid outputs.max_followers, using 0 to keep saved followers parked ({err})"
            ));
            disable_split_room(cfg, warnings);
            if validate_outputs(cfg).is_ok() {
                return true;
            }
        }
        Err(_) => {}
    }
    let mut skipped = false;
    for (i, f) in std::mem::take(&mut cfg.outputs.followers)
        .into_iter()
        .enumerate()
    {
        cfg.outputs.followers.push(f);
        if let Err(err) = validate_outputs(cfg) {
            let bad = cfg.outputs.followers.pop().expect("just pushed");
            log::warn!(
                "config: skipping saved follower {i} ({}) ({err})",
                bad.device
            );
            skipped = true;
        }
    }
    if skipped {
        discard_orphaned_parts(cfg);
    }
    skipped
}

/// Never leave a skipped slot's calibration active by ALSA name, or save
/// its invalid settings for automatic rejoin. Preserve existing standby
/// records and every part that still has its output.
fn discard_orphaned_parts(cfg: &mut EngineConfig) {
    let Some(cal) = cfg.calibration.as_mut() else {
        return;
    };
    cal.followers.retain(|part| {
        if part.removed.is_some()
            || cfg
                .outputs
                .followers
                .iter()
                .any(|f| f.device == part.device)
        {
            return true;
        }
        log::warn!(
            "config: skipping calibration for missing follower {}",
            part.device
        );
        false
    });
    if cal.master.is_none() && cal.followers.is_empty() {
        cfg.calibration = None;
    }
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

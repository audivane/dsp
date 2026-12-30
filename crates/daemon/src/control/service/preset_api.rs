//! Preset RPC operations and the active preset cache.

use super::helpers::*;
use super::*;
use audivane_protocol::ipc::ConvWarning;

/// Names are part of the candidate config. Publish the matching cache
/// entries under the config lock only after the engine accepts it.
pub(super) struct PresetChange {
    /// Saving under the active name can change the file without a config edit.
    pub(super) generation: u64,
    loaded: Option<Box<Preset>>,
    cleared: Vec<PresetPart>,
}

impl PresetChange {
    pub(super) fn commit(self, cache: &mut PresetCache) {
        if let Some(preset) = self.loaded {
            cache.set(preset.part, Some(*preset));
        }
        for part in self.cleared {
            cache.set(Some(part), None);
        }
    }
}

fn snapshot_preset(
    tracker: &mut crate::control::uploads::SnapshotTracker,
    preset: &mut Preset,
) -> Result<(), RpcError> {
    use crate::control::uploads::{snapshot_convolutions, snapshot_crossfeed};
    let covered = preset.covers();
    if covered.contains(&PresetPart::Convolution) {
        snapshot_convolutions(tracker, &mut preset.chain.convolution)?;
    }
    if covered.contains(&PresetPart::Stereo) {
        snapshot_crossfeed(tracker, &mut preset.chain.crossfeed)?;
    }
    Ok(())
}

impl Service {
    /// Presets live next to `config.json`; without a store (tests, `--config`
    /// in memory only) the calls answer `BAD_STATE`.
    pub(super) fn preset_store(&self) -> Result<PresetStore, RpcError> {
        self.store
            .as_ref()
            .map(|store| PresetStore::alongside(store))
            .ok_or_else(|| RpcError {
                code: RpcError::BAD_STATE,
                message: "preset storage is disabled (the daemon has no config file)".into(),
            })
    }

    pub fn list_presets(&self) -> Result<Vec<PresetInfo>, RpcError> {
        Ok(self.preset_store()?.list_all())
    }

    /// Preset list for events/snapshots; never fails (an unreadable directory
    /// is logged and reads as empty).
    pub fn presets_info(&self) -> Vec<PresetInfo> {
        self.preset_store()
            .map(|store| store.list_all())
            .unwrap_or_default()
    }

    pub(super) fn lock_presets(&self) -> MutexGuard<'_, PresetCache> {
        self.preset_cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn get_preset(
        &self,
        name: &str,
        part: Option<PresetPart>,
    ) -> Result<Preset, RpcError> {
        self.preset_store()?
            .scoped(part)
            .load(name)
            .map_err(preset_error)
    }

    /// Point `scope`'s active name at `name` (and its cache at `preset`),
    /// persisting the config when the name changed.
    pub(super) fn set_active_preset(
        &self,
        scope: Option<PresetPart>,
        name: Option<String>,
        preset: Option<Preset>,
    ) -> Result<(), RpcError> {
        let changed_cfg = {
            let mut guard = self.lock_config();
            self.lock_presets().set(scope, preset);
            if active_name(&guard, scope) == name.as_ref() {
                None
            } else {
                set_active_name(&mut guard, scope, name);
                Some(guard.clone())
            }
        };
        if let Some(cfg) = changed_cfg {
            self.note_config_change();
            self.persist(&cfg)?;
        }
        Ok(())
    }

    pub(super) fn save_preset(
        &self,
        name: &str,
        overwrite: bool,
        part: Option<PresetPart>,
        parts: Option<Vec<PresetPart>>,
    ) -> Result<PresetInfo, RpcError> {
        let _mutation = self.lock_mutation();
        let store = self.preset_store()?.scoped(part);
        let name = presets::normalize_name(name).map_err(invalid_params)?;
        let mut chain = self.config().chain;
        // The room calibration belongs to the room: a preset never holds it.
        chain.convolution.retain(|c| !c.calibration);
        let exists = store.load(&name).is_ok();
        if exists && !overwrite {
            return Err(RpcError {
                code: RpcError::BAD_STATE,
                message: format!(
                    "a preset named {name:?} already exists; pass overwrite to replace it"
                ),
            });
        }
        let mut preset = match part {
            Some(part) => Preset::for_part(name.clone(), part, chain),
            None => {
                let mut preset = Preset::new(name.clone(), chain);
                // Every part ticked stores no list: the file is today's.
                preset.parts =
                    parts.filter(|parts| !PresetPart::ALL.iter().all(|part| parts.contains(part)));
                preset
            }
        };
        presets::validate(&preset).map_err(invalid_params)?;
        let mut tracker = self.snapshot_tracker();
        let info = snapshot_preset(&mut tracker, &mut preset)
            .and_then(|()| store.save(&preset).map_err(preset_error))
            .inspect_err(|_| self.rollback_snapshot_locked(tracker))?;
        self.set_active_preset(part, Some(name), Some(preset))?;
        self.presets_gen.fetch_add(1, Ordering::Relaxed);
        Ok(info)
    }

    pub(super) fn load_preset(
        &self,
        name: &str,
        part: Option<PresetPart>,
    ) -> Result<Vec<ConvWarning>, RpcError> {
        let mut tracker = self.snapshot_tracker();
        let result = self.edit_chain_with_presets(|cfg| {
            let store = self.preset_store()?.scoped(part);
            let name = presets::normalize_name(name).map_err(invalid_params)?;
            let mut preset = store.load(&name).map_err(preset_error)?;
            presets::validate(&preset).map_err(invalid_params)?;
            let before = preset.chain.clone();
            snapshot_preset(&mut tracker, &mut preset)?;
            if before != preset.chain {
                store.save(&preset).map_err(preset_error)?;
                if active_name(cfg, part) == Some(&name) {
                    self.lock_presets().set(part, Some(preset.clone()));
                }
                self.presets_gen.fetch_add(1, Ordering::Relaxed);
            }
            cfg.chain = preset.apply_to(&cfg.chain);
            set_active_name(cfg, part, Some(preset.name.clone()));
            // A global preset replaces only the pages it covers.
            let cleared = if part.is_none() {
                preset.covers()
            } else {
                Vec::new()
            };
            for &covered in &cleared {
                set_active_name(cfg, Some(covered), None);
            }
            Ok(Some(PresetChange {
                generation: self.presets_generation(),
                loaded: Some(Box::new(preset)),
                cleared,
            }))
        });
        result.inspect_err(|_| self.rollback_snapshot(tracker))
    }

    /// [`Call::BlankPreset`]: `part` back to its defaults, unnamed.
    pub(super) fn blank_preset(&self, part: PresetPart) -> Result<Vec<ConvWarning>, RpcError> {
        self.edit_chain_with_presets(|cfg| {
            // A blank EQ is an empty one that is on (no EQ reads as switched off).
            let chain = ChainConfig {
                eq: Some(audivane_protocol::EqProfile::default()),
                ..ChainConfig::default()
            };
            part.copy(&chain, &mut cfg.chain);
            set_active_name(cfg, Some(part), None);
            Ok(Some(PresetChange {
                generation: self.presets_generation(),
                loaded: None,
                cleared: vec![part],
            }))
        })
    }

    pub(super) fn delete_preset(
        &self,
        name: &str,
        part: Option<PresetPart>,
    ) -> Result<(), RpcError> {
        let _mutation = self.lock_mutation();
        let store = self.preset_store()?.scoped(part);
        let name = presets::normalize_name(name).map_err(invalid_params)?;
        let was_active = active_name(&self.config(), part) == Some(&name);
        store.delete(&name).map_err(preset_error)?;
        if was_active {
            self.set_active_preset(part, None, None)?;
        }
        self.presets_gen.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    pub(super) fn rename_preset(
        &self,
        from: &str,
        to: &str,
        part: Option<PresetPart>,
    ) -> Result<PresetInfo, RpcError> {
        let _mutation = self.lock_mutation();
        let store = self.preset_store()?.scoped(part);
        let from = presets::normalize_name(from).map_err(invalid_params)?;
        let to = presets::normalize_name(to).map_err(invalid_params)?;
        let was_active = active_name(&self.config(), part) == Some(&from);
        let info = store.rename(&from, &to).map_err(preset_error)?;
        if was_active {
            let cached = self.lock_presets().get(part).cloned().map(|mut preset| {
                preset.name = info.name.clone();
                preset
            });
            self.set_active_preset(part, Some(info.name.clone()), cached)?;
        }
        self.presets_gen.fetch_add(1, Ordering::Relaxed);
        Ok(info)
    }

    /// Equalizer APO / AutoEQ text → an EQ preset (`presets/eq/`). It does
    /// not load it and never touches the other parts of chain A.
    pub(super) fn import_apo(&self, name: &str, text: &str) -> Result<PresetInfo, RpcError> {
        let _mutation = self.lock_mutation();
        let store = self.preset_store()?.scoped(Some(PresetPart::Eq));
        let name = presets::normalize_name(name).map_err(invalid_params)?;
        let parsed = audivane_dsp_core::eq::apo::parse(text)
            .map_err(|err| invalid_params(format!("cannot parse the EQ text: {err}")))?;
        for warning in &parsed.warnings {
            log::warn!("import_apo: {warning}");
        }
        let mut profile = parsed.profile;
        if profile.name.is_empty() {
            profile.name = name.clone();
        }
        let chain = ChainConfig {
            eq: Some(profile),
            ..ChainConfig::default()
        };
        let preset = Preset::for_part(name.clone(), PresetPart::Eq, chain);
        presets::validate(&preset).map_err(invalid_params)?;
        let info = store.save(&preset).map_err(preset_error)?;
        {
            let guard = self.lock_config();
            if active_name(&guard, Some(PresetPart::Eq)) == Some(&name) {
                self.lock_presets().set(Some(PresetPart::Eq), Some(preset));
            }
        }
        self.presets_gen.fetch_add(1, Ordering::Relaxed);
        Ok(info)
    }
}

/// The active presets' contents, keyed by scope (`None` = global).
#[derive(Clone, Debug, Default)]
pub(super) struct PresetCache {
    pub(super) global: Option<Preset>,
    pub(super) parts: std::collections::BTreeMap<PresetPart, Preset>,
}

impl PresetCache {
    pub(super) fn get(&self, scope: Option<PresetPart>) -> Option<&Preset> {
        match scope {
            None => self.global.as_ref(),
            Some(part) => self.parts.get(&part),
        }
    }

    pub(super) fn set(&mut self, scope: Option<PresetPart>, preset: Option<Preset>) {
        match (scope, preset) {
            (None, preset) => self.global = preset,
            (Some(part), Some(preset)) => {
                self.parts.insert(part, preset);
            }
            (Some(part), None) => {
                self.parts.remove(&part);
            }
        }
    }

    /// This cache matched to the names `cfg` makes active: entries whose
    /// name still matches are kept, the others read from disk (a missing or
    /// unreadable one is logged and left out).
    pub(super) fn refreshed(self, store: Option<&Arc<ConfigStore>>, cfg: &EngineConfig) -> Self {
        let root = store.map(|store| PresetStore::alongside(store));
        let mut out = Self::default();
        let scopes = std::iter::once(None).chain(PresetPart::ALL.into_iter().map(Some));
        for scope in scopes {
            let Some(name) = active_name(cfg, scope) else {
                continue;
            };
            let kept = self
                .get(scope)
                .filter(|preset| &preset.name == name)
                .cloned();
            let preset = kept.or_else(|| {
                let root = root.as_ref()?;
                match root.scoped(scope).load(name) {
                    Ok(preset) => Some(preset),
                    Err(err) => {
                        log::warn!("active preset {name:?}: {err}");
                        None
                    }
                }
            });
            out.set(scope, preset);
        }
        out
    }
}

/// The active preset name of `scope` (`None` = global) in `cfg`.
pub(super) fn active_name(cfg: &EngineConfig, scope: Option<PresetPart>) -> Option<&String> {
    match scope {
        None => cfg.active_preset.as_ref(),
        Some(part) => cfg.active_part_presets.get(&part),
    }
}

pub(super) fn set_active_name(
    cfg: &mut EngineConfig,
    scope: Option<PresetPart>,
    name: Option<String>,
) {
    match (scope, name) {
        (None, name) => cfg.active_preset = name,
        (Some(part), Some(name)) => {
            cfg.active_part_presets.insert(part, name);
        }
        (Some(part), None) => {
            cfg.active_part_presets.remove(&part);
        }
    }
}

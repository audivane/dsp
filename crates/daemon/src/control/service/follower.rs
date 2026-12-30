//! Multi-device followers: edits and their status.

use super::helpers::*;
use super::*;
use crate::control::follower_chain;
use audivane_protocol::EqProfile;
use audivane_protocol::ipc::{FollowerLimit, OutputEqEntry, OutputEqMode, OutputEqState};

impl Service {
    /// Compute the CPU estimate only on request, after releasing the mutation lock.
    pub(super) fn follower_limit(&self, limit: Option<u32>) -> Result<Value, RpcError> {
        let cfg = if let Some(max_followers) = limit {
            let _mutation = self.lock_mutation();
            if self.lock_config().outputs.max_followers == max_followers {
                self.config()
            } else {
                self.edit_locked(|cfg| cfg.outputs.max_followers = max_followers, None)?
            }
        } else {
            self.config()
        };
        to_value(&FollowerLimit {
            max_followers: cfg.outputs.max_followers,
            suggested_max_followers: config::suggested_max_followers(&cfg),
        })
    }

    /// Multi-device: add (a device not listed yet), edit or remove one
    /// follower, through the ordinary config edit (validated, applied,
    /// persisted). The master is not rebuilt.
    pub(super) fn set_follower(
        &self,
        device: String,
        if_output_id: Option<&str>,
        remove: bool,
        edit: FollowerEdit,
    ) -> Result<Value, RpcError> {
        let FollowerEdit {
            enabled,
            trim_ms,
            volume_db,
            output_channels,
            follow_volume,
            mut chain_patch,
            period_ms,
        } = edit;
        let _mutation = self.lock_mutation();
        let current = self.config();
        let followers = &current.outputs.followers;
        // Windows: the saved slot's endpoint id, whatever spelling the
        // client sent (a new name resolves to the id it is stored as).
        let device = self.follower_selector(followers, device);
        let at = followers.iter().position(|f| f.device == device);
        // A queued edit must never become an add or follow a recycled
        // device name. Check before consulting the device's channel limits.
        if let Some(id) = if_output_id
            && (id.trim().is_empty() || at.is_none_or(|i| followers[i].output_id != id))
        {
            return Err(RpcError {
                code: RpcError::STALE_REVISION,
                message: "the follower no longer matches this device and output ID".into(),
            });
        }
        if !remove {
            let limit = current.outputs.max_followers;
            if at.is_none() && followers.len() >= limit as usize {
                return Err(limit_reached(limit));
            }
            if enabled == Some(true) && at.is_some_and(|i| i >= limit as usize) {
                return Err(parked(&device));
            }
        }
        if let Some(pair) = output_channels {
            if let Some(e) = pair.error() {
                return Err(invalid_params(e));
            }
            // Known once the follower has opened its device.
            let max = self.engine.outputs().and_then(|o| {
                o.followers
                    .iter()
                    .find(|f| f.device == device)
                    .map(|f| f.device_channels_max)
            });
            if let Some(e) = max.and_then(|m| pair.fit_error(&device, m)) {
                return Err(invalid_params(e));
            }
        }
        // Snapshot the patch's files into the uploads folder before the
        // edit; the mutation lock is held throughout, so rollback keeps
        // anything the current config references.
        let mut tracker = self.snapshot_tracker();
        if !remove
            && let Some(patch) = chain_patch.as_mut()
            && let Err(e) = crate::control::uploads::snapshot_patch(&mut tracker, patch)
        {
            self.rollback_snapshot_locked(tracker);
            return Err(e);
        }
        let master_db = self.master_level_db(&current);
        let mut outputs = current.outputs;
        let level_at = match (at, remove) {
            (None, true) => {
                return Err(invalid_params(format!("{device} is not a follower")));
            }
            (Some(i), true) => {
                outputs.followers.remove(i);
                None
            }
            (at, false) => {
                let i = at.unwrap_or_else(|| {
                    // Only manual additions get these defaults. A calibration
                    // can still restore its saved level and reference below.
                    let mut f = FollowerConfig::new(device);
                    f.enabled = false;
                    if follow_volume != Some(false) {
                        f.follow_volume = true;
                        f.volume_db = master_db;
                        f.follow_ref_db = Some(master_db);
                    }
                    outputs.followers.push(f);
                    outputs.followers.len() - 1
                });
                let f = &mut outputs.followers[i];
                if let Some(e) = enabled {
                    f.enabled = e;
                }
                if let Some(t) = trim_ms {
                    f.trim_ms = t;
                }
                if let Some(p) = output_channels {
                    f.output_channels = Some(p);
                }
                if chain_patch.is_some() {
                    f.chain_patch = follower_chain::normalise(chain_patch);
                    f.replace_eq = false;
                }
                // 0: the default period again.
                if let Some(p) = period_ms {
                    f.period_ms = (p != 0.0).then_some(p);
                }
                Some(i)
            }
        };
        let cfg = match self.edit_locked_kind(
            |cfg| cfg.outputs = outputs,
            None,
            ApplyKind::Edit,
            |cfg| {
                let Some(i) = level_at else { return };
                let f = &mut cfg.outputs.followers[i];
                // A rejoin first restores the saved level. Apply any
                // explicit choices to that level as for an existing slot.
                // Following, its level is relative to the master's: set (or
                // turned on) now, against the master's level now; turned
                // off, it keeps the level it plays at.
                let was = f.follow_volume;
                let follow = follow_volume.unwrap_or(was);
                if was && !follow && volume_db.is_none() {
                    f.volume_db = crate::engine::follower::followed_level_db(f, master_db);
                }
                if let Some(v) = volume_db {
                    f.volume_db = v;
                }
                f.follow_volume = follow;
                f.follow_ref_db = match (follow, was && volume_db.is_none()) {
                    (false, _) => None,
                    (true, true) => f.follow_ref_db,
                    (true, false) => Some(master_db),
                };
            },
        ) {
            Ok(cfg) => cfg,
            Err(e) => {
                self.rollback_snapshot_locked(tracker);
                return Err(e);
            }
        };
        to_value(&self.outputs_status(&cfg))
    }

    fn output_eq_revision(&self) -> String {
        format!(
            "{}-{}",
            self.instance,
            self.structural_revision.load(Ordering::Relaxed)
        )
    }

    /// Snapshot the ownership and resolved EQ under the same mutation
    /// guard as the revision. Equality with chain A says nothing about
    /// ownership, even immediately after copying a profile.
    fn output_eq_state(&self, cfg: &EngineConfig) -> Result<Value, RpcError> {
        let mut followers = Vec::with_capacity(cfg.outputs.followers.len());
        for (i, f) in cfg.outputs.followers.iter().enumerate() {
            followers.push(OutputEqEntry {
                output_id: f.output_id.clone(),
                device: f.device.clone(),
                mode: f.eq_mode(),
                profile: follower_chain::chain(cfg, f, i).map_err(invalid_params)?.eq,
            });
        }
        to_value(&OutputEqState {
            revision: self.output_eq_revision(),
            followers,
        })
    }

    pub(super) fn get_output_eq(&self) -> Result<Value, RpcError> {
        let _mutation = self.lock_mutation();
        self.output_eq_state(&self.config())
    }

    pub(super) fn set_output_eq(
        &self,
        output_id: &str,
        revision: &str,
        mode: OutputEqMode,
        profile: Option<EqProfile>,
    ) -> Result<Value, RpcError> {
        let _mutation = self.lock_mutation();
        if revision != self.output_eq_revision() {
            return Err(RpcError {
                code: RpcError::STALE_REVISION,
                message: "the output configuration changed. Refresh the output EQ state".into(),
            });
        }
        let at = self
            .lock_config()
            .outputs
            .followers
            .iter()
            .position(|f| f.output_id == output_id)
            .ok_or_else(|| invalid_params("unknown follower output_id"))?;
        let eq = match (mode, profile) {
            (OutputEqMode::Inherit, None) => None,
            (OutputEqMode::Off, None) => Some(Value::Null),
            (OutputEqMode::Own, Some(profile)) => Some(to_value(&profile)?),
            (OutputEqMode::Custom, _) => return Err(invalid_params("custom EQ is read only")),
            (OutputEqMode::Own, None) => return Err(invalid_params("own EQ requires a profile")),
            _ => return Err(invalid_params("omit profile for inherit and off")),
        };
        let cfg = self.edit_locked(
            |cfg| {
                let f = &mut cfg.outputs.followers[at];
                let mut patch = match f.chain_patch.take() {
                    Some(Value::Object(map)) => map,
                    _ => serde_json::Map::new(),
                };
                if let Some(eq) = eq {
                    patch.insert("eq".into(), eq);
                } else {
                    patch.remove("eq");
                }
                f.replace_eq = mode == OutputEqMode::Own;
                f.chain_patch = follower_chain::normalise(Some(Value::Object(patch)));
            },
            None,
        )?;
        self.output_eq_state(&cfg)
    }

    /// The master's level as its DAC plays it (the effective volume, after
    /// the hardware's quantization: what a following follower tracks), or
    /// its configured level before the engine reports one.
    pub(super) fn master_level_db(&self, cfg: &EngineConfig) -> f64 {
        self.engine
            .volume_state()
            .0
            .map(|v| v.volume_db)
            .filter(|v| v.is_finite())
            .unwrap_or_else(|| crate::engine::volume::target_db(&cfg.volume))
    }

    pub(super) fn outputs_status(&self, cfg: &EngineConfig) -> OutputsStatus {
        self.engine
            .outputs()
            .unwrap_or_else(|| OutputsStatus::from_config(&cfg.outputs))
    }
}

pub(super) fn limit_reached(limit: u32) -> RpcError {
    invalid_params(format!(
        "Extra output limit reached ({limit}). Increase outputs.max_followers before adding a follower."
    ))
}

pub(super) fn parked(device: &str) -> RpcError {
    invalid_params(format!(
        "{device} is parked. Increase outputs.max_followers before enabling it."
    ))
}

/// The fields a [`Call::SetFollower`] edit sets (`None`: kept).
pub(super) struct FollowerEdit {
    pub(super) enabled: Option<bool>,
    pub(super) trim_ms: Option<f64>,
    pub(super) volume_db: Option<f64>,
    pub(super) output_channels: Option<audivane_protocol::ipc::OutputChannels>,
    pub(super) follow_volume: Option<bool>,
    pub(super) chain_patch: Option<Value>,
    pub(super) period_ms: Option<f64>,
}

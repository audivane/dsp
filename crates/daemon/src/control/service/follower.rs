//! Multi-device followers: edits and their status.

use super::helpers::*;
use super::*;

impl Service {
    /// Multi-device: add (a device not listed yet), edit or remove one
    /// follower, through the ordinary config edit (validated, applied,
    /// persisted). The master is not rebuilt.
    pub(super) fn set_follower(
        &self,
        device: String,
        remove: bool,
        edit: FollowerEdit,
    ) -> Result<Value, RpcError> {
        let FollowerEdit {
            enabled,
            trim_ms,
            volume_db,
            output_channels,
            follow_volume,
            chain_patch,
            period_ms,
        } = edit;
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
        let _mutation = self.lock_mutation();
        let current = self.config();
        let master_db = self.master_level_db(&current);
        let mut outputs = current.outputs;
        let at = outputs.followers.iter().position(|f| f.device == device);
        match (at, remove) {
            (None, true) => {
                return Err(invalid_params(format!("{device} is not a follower")));
            }
            (Some(i), true) => {
                outputs.followers.remove(i);
            }
            (at, false) => {
                let i = at.unwrap_or_else(|| {
                    outputs.followers.push(FollowerConfig::new(device));
                    outputs.followers.len() - 1
                });
                let f = &mut outputs.followers[i];
                if let Some(e) = enabled {
                    f.enabled = e;
                }
                if let Some(t) = trim_ms {
                    f.trim_ms = t;
                }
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
                if let Some(p) = output_channels {
                    f.output_channels = Some(p);
                }
                f.follow_volume = follow;
                f.follow_ref_db = match (follow, was && volume_db.is_none()) {
                    (false, _) => None,
                    (true, true) => f.follow_ref_db,
                    (true, false) => Some(master_db),
                };
                if chain_patch.is_some() {
                    f.chain_patch = crate::control::follower_chain::normalise(chain_patch);
                }
                // 0: the default period again.
                if let Some(p) = period_ms {
                    f.period_ms = (p != 0.0).then_some(p);
                }
            }
        }
        let cfg = self.edit_locked(|cfg| cfg.outputs = outputs, None)?;
        to_value(&self.outputs_status(&cfg))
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

/// `value` with `notes` added (additive: clients that only want the plain
/// reply ignore it); unchanged without notes or when not an object.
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

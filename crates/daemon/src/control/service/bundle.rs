//! Room calibration bundles and the calibration status.

use super::helpers::*;
use super::*;

impl Service {
    /// The loaded room calibration as it plays now.
    pub(super) fn calibration_status(
        &self,
        cfg: &EngineConfig,
    ) -> Option<audivane_protocol::ipc::CalibrationStatus> {
        let calibration = cfg.calibration.as_ref()?;
        let snap = self.engine.snapshot();
        let playing = snap.state == EngineState::Playing;
        let mut status = crate::control::calibration::status(
            cfg,
            if playing { snap.graph_rate } else { 0 },
            if playing { snap.output_rate } else { 0 },
            &self.outputs_status(cfg),
        )?;
        status.calibration_revision = self
            .engine
            .calibration_status_revision(calibration)
            .map(|epoch| format!("{}-{epoch}", self.instance));
        Some(status)
    }

    /// `bundle_load`: read and check the manifest, then install it as one
    /// config edit. Validation checks the limit after replacement has freed
    /// any old slots. On error nothing changes. The reply includes the
    /// calibration status and any warnings from the load.
    pub(super) fn bundle_load(&self, path: &str) -> Result<Value, RpcError> {
        let _mutation = self.lock_mutation();
        let current = self.config();
        let loaded =
            crate::control::calibration::read(path, &current, crate::engine::DEFAULT_CHANNELS)
                .map_err(|e| invalid_params(format!("bundle_load: {e}")))?;
        let mut cal = loaded.calibration.clone();
        // Snapshot the bundle into the uploads folder first, so the
        // installed calibration never depends on the source staying put.
        // The mutation lock is held throughout, so rollback below (which
        // keeps anything the current config references) cannot delete a
        // file another call committed.
        let mut tracker = self.snapshot_tracker();
        if let Err(e) = crate::control::uploads::snapshot_calibration(&mut tracker, &mut cal) {
            self.rollback_snapshot_locked(tracker);
            return Err(RpcError {
                code: e.code,
                message: format!("bundle_load: {}", e.message),
            });
        }
        let installed = (|| {
            let endpoints = self.bind_manifest_endpoints(&mut cal)?;
            let cards = self.cards_if(
                !cal.followers.is_empty()
                    && current
                        .calibration
                        .as_ref()
                        .is_some_and(|old| !old.followers.is_empty()),
            );
            crate::control::calibration::bind_replacement(&mut cal, &current, &cards)
                .map_err(|e| invalid_params(format!("bundle_load: nothing changed: {e}")))?;
            self.check_manifest_bound(&cal, endpoints.as_deref())?;
            let master_db = self.master_level_db(&current);
            self.edit_locked_kind(
                |cfg| crate::control::calibration::install(cfg, cal, master_db),
                None,
                ApplyKind::CalibrationReload,
                |_| {},
            )
            .map_err(|e| RpcError {
                code: e.code,
                message: format!("bundle_load: nothing changed: {}", e.message),
            })
        })();
        let cfg = match installed {
            Ok(cfg) => cfg,
            Err(e) => {
                self.rollback_snapshot_locked(tracker);
                return Err(e);
            }
        };
        log::info!(
            "calibration: loaded {:?} from {}",
            loaded.calibration.label,
            loaded.calibration.path.display()
        );
        // The reply is the status, with what the load found (the manifest's
        // notes, the convolution guards' warnings) after the rate warnings
        // in `warnings`: `notes` is the manifest's own text.
        let mut status = self.calibration_status(&cfg);
        if let Some(s) = &mut status {
            s.warnings.extend(loaded.notes);
            s.warnings
                .extend(self.engine.conv_warnings().into_iter().map(|w| w.message));
        }
        to_value(&status)
    }

    /// `bundle_unload`: remove exactly what the loaded calibration
    /// installed; what is no longer valid to put back is skipped, in the
    /// returned warnings. Without one, `BAD_STATE`.
    pub(super) fn bundle_unload(&self) -> Result<Vec<String>, RpcError> {
        let _mutation = self.lock_mutation();
        if self.config().calibration.is_none() {
            return Err(RpcError {
                code: RpcError::BAD_STATE,
                message: "no room calibration is loaded".into(),
            });
        }
        let mut warnings = Vec::new();
        self.edit_locked(
            |cfg| {
                warnings = crate::control::calibration::uninstall(cfg).unwrap_or_default();
            },
            None,
        )?;
        for w in &warnings {
            log::warn!("calibration: {w}");
        }
        log::info!("calibration: unloaded");
        Ok(warnings)
    }

    /// The calibration's status as a reply, the guards' warnings appended
    /// to its `warnings` (`notes` stays the manifest's text).
    fn calibration_reply(&self, cfg: &EngineConfig) -> Result<Value, RpcError> {
        let mut status = self.calibration_status(cfg);
        if let Some(status) = &mut status {
            status
                .warnings
                .extend(self.engine.conv_warnings().into_iter().map(|w| w.message));
        }
        to_value(&status)
    }

    /// `bundle_gain`: one calibration part's level (its item's gain; `None`:
    /// the manifest's), as one config edit: the boost cap and the rest of
    /// the guards hold it, and on an error nothing changes. The reply is the
    /// calibration's status, the guards' warnings in `warnings`.
    pub(super) fn bundle_gain(
        &self,
        device: Option<&str>,
        gain_db: Option<f64>,
    ) -> Result<Value, RpcError> {
        let _mutation = self.lock_mutation();
        let mut current = self.config();
        if current.calibration.is_none() {
            return Err(RpcError {
                code: RpcError::BAD_STATE,
                message: "no room calibration is loaded".into(),
            });
        }
        crate::control::calibration::set_gain(&mut current, device, gain_db)
            .map_err(|e| invalid_params(format!("bundle_gain: {e}")))?;
        let cal = current.calibration.clone();
        let cfg = self
            .edit_locked(
                |cfg| {
                    cfg.calibration = cal;
                    crate::control::calibration::normalize(cfg);
                },
                None,
            )
            .map_err(|e| RpcError {
                code: e.code,
                message: format!("bundle_gain: nothing changed: {}", e.message),
            })?;
        self.calibration_reply(&cfg)
    }

    /// `bundle_enable`: the loaded calibration on or off, as one config
    /// edit: off, its items are placed disabled and each calibrated
    /// follower is muted at runtime (its own `enabled` kept); on, they play
    /// again if enabled individually. Parked parts block switching on, and
    /// returning parts stay muted. The reply is the calibration's
    /// status, the guards' warnings in `warnings`.
    pub(super) fn bundle_enable(&self, on: bool) -> Result<Value, RpcError> {
        let _mutation = self.lock_mutation();
        let mut current = self.config();
        if current.calibration.is_none() {
            return Err(RpcError {
                code: RpcError::BAD_STATE,
                message: "bundle_enable: nothing changed: no room calibration is loaded".into(),
            });
        }
        crate::control::calibration::set_enabled(&mut current, on)
            .map_err(|e| invalid_params(format!("bundle_enable: {e}")))?;
        let cal = current.calibration.clone();
        let cfg = self
            .edit_locked(
                |cfg| {
                    cfg.calibration = cal;
                    crate::control::calibration::normalize(cfg);
                },
                None,
            )
            .map_err(|e| RpcError {
                code: e.code,
                message: format!("bundle_enable: nothing changed: {}", e.message),
            })?;
        self.calibration_reply(&cfg)
    }

    /// `bundle_ab`: A/B of calibrations on the master. Side B is chain A
    /// with the bundle at `path` in place of the loaded calibration
    /// (`None`: without one), the followers as they are (they keep the
    /// loaded calibration on both sides).
    pub(super) fn bundle_ab(
        &self,
        path: Option<&str>,
    ) -> Result<(AbStatus, Vec<String>), RpcError> {
        let mut loaded = match path {
            Some(p) => Some(
                crate::control::calibration::read(
                    p,
                    &self.config(),
                    crate::engine::DEFAULT_CHANNELS,
                )
                .map_err(|e| invalid_params(format!("bundle_ab: {e}")))?,
            ),
            None => None,
        };
        // Snapshot the bundle into the uploads folder before `set_ab`
        // builds from it (which snapshots again, a dedupe hit); on its
        // failure the rollback re-checks references under the mutation
        // lock, so a bundle another call committed meanwhile is kept.
        let mut tracker = self.snapshot_tracker();
        if let Some(l) = loaded.as_mut()
            && let Err(e) =
                crate::control::uploads::snapshot_calibration(&mut tracker, &mut l.calibration)
        {
            self.rollback_snapshot(tracker);
            return Err(RpcError {
                code: e.code,
                message: format!("bundle_ab: {}", e.message),
            });
        }
        let side = crate::control::calibration::ab_side(loaded.as_ref());
        let label = match &side.label {
            Some(l) => format!("Calibration: {l}"),
            None => "No calibration".to_string(),
        };
        let mut ab = AbConfig::new(audivane_protocol::ipc::AbB::Patch(Value::Object(
            serde_json::Map::new(),
        )));
        ab.label = Some(label);
        ab.calibration_b = Some(side);
        let (status, mut notes) = match self.set_ab(Some(ab)) {
            Ok(ok) => ok,
            Err(e) => {
                self.rollback_snapshot(tracker);
                return Err(e);
            }
        };
        if let Some(l) = &loaded {
            notes.extend(l.notes.iter().cloned());
            if !l.calibration.followers.is_empty() {
                notes.push(
                    "A/B switches the master only: the followers play the loaded calibration                      on both sides"
                        .into(),
                );
            }
        }
        Ok((status, notes))
    }
}

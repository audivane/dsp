//! A/B side configuration, selection, blind tests and level measurement.

mod profile;

use super::chain_edit::Landing;
use super::helpers::*;
use super::*;

/// Why a measurement that heard the output limiter at work does not lock.
const LIMITED: &str = "not locked: the output limiter was reducing the level while measuring, and an offset cannot match a limited side. Turn the volume down and measure again";

impl Service {
    /// Configure or clear side B. A patch that does not apply to chain A, or
    /// touches a field both sides share, is refused with the field named. A
    /// full chain's upsampler target, limiter and output are realigned with
    /// chain A (the reply says so) rather than rejected: a stored preset
    /// carries its own, and a rejection would make `ab set` fail after any
    /// chain A change.
    pub(super) fn set_ab(
        &self,
        mut ab: Option<AbConfig>,
    ) -> Result<(AbStatus, Vec<String>), RpcError> {
        // Snapshot side B's files (its chain or patch and its own
        // calibration) before the edit builds from them; the tracker
        // spans the whole edit, whose build runs off the mutation lock,
        // and rollback re-checks references under that lock.
        let mut tracker = self.snapshot_tracker();
        let mut selected_profile = false;
        if let Some(ab) = ab.as_mut() {
            let snap = (|| {
                match &mut ab.b {
                    audivane_protocol::ipc::AbB::Patch(patch) => {
                        crate::control::uploads::snapshot_patch(&mut tracker, patch)
                    }
                    audivane_protocol::ipc::AbB::Chain(chain) => {
                        crate::control::uploads::snapshot_chain(&mut tracker, chain)
                    }
                }?;
                if let Some(side) = ab.calibration_b.as_mut() {
                    crate::control::uploads::snapshot_ab_calibration(&mut tracker, side)?;
                }
                selected_profile =
                    profile::resolve(&self.config().chain, &mut ab.b).map_err(invalid_params)?;
                Ok::<(), RpcError>(())
            })();
            if let Err(e) = snap {
                self.rollback_snapshot(tracker);
                return Err(e);
            }
        }
        match self.replace_filters(
            || {
                let old = self.config();
                let mut next = old.clone();
                let mut notes = Vec::new();
                if let Some(ab) = &ab {
                    crate::control::ab_side::materialize(&next.chain, &ab.b)
                        .map_err(invalid_params)?;
                    notes.extend(crate::control::ab_side::set_notes(&ab.b));
                }
                next.ab.clone_from(&ab);
                notes.extend(config::normalize_config(&mut next));
                Ok((old, next, notes))
            },
            |old, next, mut notes, landing| {
                if landing == Landing::Full {
                    config::validate(&next).map_err(invalid_params)?;
                    self.validate_live(old, &next)?;
                    let kind = if selected_profile && old.ab == next.ab {
                        ApplyKind::SpeakerReload
                    } else {
                        ApplyKind::Edit
                    };
                    self.engine_apply(&next, kind)?;
                }
                self.remember_edit(&next, None);
                self.ab_blind.store(false, Ordering::Relaxed);
                self.note_config_change();
                self.persist(&next)?;
                notes.extend(self.engine.conv_warnings().into_iter().map(|w| w.message));
                Ok((self.ab_status(), notes))
            },
        ) {
            Ok(ok) => Ok(ok),
            Err(e) => {
                self.rollback_snapshot(tracker);
                Err(e)
            }
        }
    }

    pub(super) fn ab_select(&self, side: AbSide, crossfade_ms: f64) -> Result<AbStatus, RpcError> {
        if !crossfade_ms.is_finite() || !(0.0..=5000.0).contains(&crossfade_ms) {
            return Err(invalid_params(format!(
                "crossfade_ms must be between 0 and 5000 ms (got {crossfade_ms})"
            )));
        }
        let _mutation = self.lock_mutation();
        if self.lock_config().ab.is_none() {
            return Err(RpcError {
                code: RpcError::INVALID_PARAMS,
                message: "A/B is not configured".into(),
            });
        }
        let status = self
            .engine
            .ab_select(side, crossfade_ms)
            .map_err(engine_error)?;
        if let Some(current) = status.current {
            *self.ab_current.lock().unwrap_or_else(|e| e.into_inner()) = current;
        }
        // The engine's gains once a pair runs, the config estimate before.
        Ok(self.ab_status())
    }

    /// `ab_blind`: set or clear the blind test mask ([`AbStatus::blind`]).
    pub(super) fn set_ab_blind(&self, enabled: bool) -> Result<AbStatus, RpcError> {
        let _mutation = self.lock_mutation();
        if enabled {
            if self.lock_config().ab.is_none() {
                return Err(RpcError {
                    code: RpcError::INVALID_PARAMS,
                    message: "A/B is not configured".into(),
                });
            }
            if self.ab_stage_fault() {
                return Err(invalid_params(
                    "Resolve the failed audio stage before starting a blind test",
                ));
            }
            // The level stays where it is for the whole run.
            if self.lock_ab_measure().is_some() {
                self.ab_measure_end(None);
            }
        }
        self.ab_blind.store(enabled, Ordering::Relaxed);
        // The live view keeps nothing across either edge: no frame, count
        // or history from the blind run (it would tell the sides apart).
        self.engine.harmonics_live_suspend();
        Ok(self.ab_status())
    }

    /// Whether the blind mask is in force: set and A/B configured in `cfg`.
    /// A read only: a commit that turns A/B off by any route (a config
    /// load, `set_config`) clears the flag ([`Service::note_levels`]), so a
    /// status built from an older config never clears a newer test's.
    pub(super) fn ab_blind_active(&self, cfg: &EngineConfig) -> bool {
        cfg.ab.is_some() && self.ab_blind.load(Ordering::Relaxed)
    }

    pub(super) fn lock_ab_measure(&self) -> MutexGuard<'_, Option<MeasureRun>> {
        self.ab_measure.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `ab_measure`: start (or restart) a measurement, lock the running
    /// value now (`accept`), or stop it and keep the level (`cancel`).
    pub(super) fn ab_measure(
        &self,
        max_seconds: Option<f64>,
        cancel: bool,
        accept: bool,
    ) -> Result<AbStatus, RpcError> {
        let _mutation = self.lock_mutation();
        let cfg = self.config();
        if cfg.ab.is_none() {
            return Err(RpcError {
                code: RpcError::INVALID_PARAMS,
                message: "A/B is not configured".into(),
            });
        }
        if cancel && accept {
            return Err(invalid_params(
                "ab_measure: cancel and accept exclude each other",
            ));
        }
        if cancel {
            if self.lock_ab_measure().is_some() {
                self.ab_measure_end(None);
            }
            return Ok(self.ab_status());
        }
        if accept {
            // What the audio thread measured so far, unless it is about
            // another track or rate by now.
            if let Some(reason) = self.ab_measure_take_hops() {
                return Err(RpcError {
                    code: RpcError::BAD_STATE,
                    message: format!("A/B level measurement {reason}"),
                });
            }
            let (offset_db, seconds) = {
                let run = self.lock_ab_measure();
                let Some(run) = run.as_ref() else {
                    return Err(RpcError {
                        code: RpcError::BAD_STATE,
                        message: "no A/B level measurement is running".into(),
                    });
                };
                if !self.measure_pair_audible(run) {
                    return Err(RpcError {
                        code: RpcError::BAD_STATE,
                        message: "waiting for the requested A/B pair to play".into(),
                    });
                }
                let Some(offset_db) = run.measurement.offset_db() else {
                    return Err(RpcError {
                        code: RpcError::BAD_STATE,
                        message: "nothing measured yet: play some music first".into(),
                    });
                };
                if run.measurement.limited() {
                    return Err(RpcError {
                        code: RpcError::BAD_STATE,
                        message: LIMITED.into(),
                    });
                }
                (offset_db, run.measurement.seconds())
            };
            self.ab_measure_lock(offset_db, seconds)?;
            return Ok(self.ab_status());
        }
        if self.ab_blind_active(&cfg) {
            return Err(RpcError {
                code: RpcError::BAD_STATE,
                message: "a blind test is running: the level is locked".into(),
            });
        }
        let max_seconds = max_seconds.unwrap_or(AB_MEASURE_DEFAULT_SECONDS);
        if !max_seconds.is_finite() || !AB_MEASURE_SECONDS.contains(&max_seconds) {
            return Err(invalid_params(format!(
                "max_seconds must be between {} and {} s (got {max_seconds})",
                AB_MEASURE_SECONDS.start(),
                AB_MEASURE_SECONDS.end()
            )));
        }
        let mut epoch = 0;
        while epoch == 0 {
            epoch = self
                .ab_measure_epoch
                .fetch_add(1, Ordering::Relaxed)
                .wrapping_add(1);
        }
        // Stop the old epoch even if this one will wait for a handover.
        self.engine.set_ab_measure(0);
        self.engine.take_ab_hops(&mut Vec::new());
        let pair = measured_pair(&cfg).expect("A/B is configured");
        let (track, rates) = self.ab_measure_context();
        *self.lock_ab_measure() = Some(MeasureRun {
            measurement: Measurement::new(epoch, max_seconds),
            pair,
            swap_seq: None,
            track,
            rates,
        });
        *self.lock_ab_measure_error() = None;
        self.ab_measure_take_hops();
        Ok(self.ab_status())
    }

    pub(super) fn lock_ab_measure_error(&self) -> MutexGuard<'_, Option<String>> {
        self.ab_measure_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// The track playing and the engine's `(graph, output)` rates, when
    /// known.
    pub(super) fn ab_measure_context(&self) -> (Option<TrackId>, Option<(u32, u32)>) {
        let track = self.now_playing().map(TrackId::from);
        let snap = self.engine.snapshot();
        let rates = (snap.graph_rate > 0 && snap.output_rate > 0)
            .then_some((snap.graph_rate, snap.output_rate));
        (track, rates)
    }

    /// Stop metering, drop the queued hops and the run; `error` says why
    /// it ended without a lock (`None`: a cancel).
    pub(super) fn ab_measure_end(&self, error: Option<String>) {
        self.engine.set_ab_measure(0);
        self.engine.take_ab_hops(&mut Vec::new());
        self.lock_ab_measure().take();
        if let Some(e) = &error {
            log::info!("A/B level measurement ended: {e}");
        }
        *self.lock_ab_measure_error() = error;
    }

    /// Feed the running measurement the audio thread's hops, unless the
    /// track or the rate changed since it started: then it ends (its hops
    /// dropped) and the reason is returned.
    pub(super) fn ab_measure_take_hops(&self) -> Option<String> {
        let (track, rates) = self.ab_measure_context();
        let mut run = self.lock_ab_measure();
        let r = run.as_mut()?;
        if let Some(reason) = r
            .changed(track, rates)
            .or_else(|| self.ab_stage_fault().then_some("an audio stage failed"))
        {
            drop(run);
            let reason = format!("cancelled: {reason}");
            self.ab_measure_end(Some(reason.clone()));
            return Some(reason);
        }
        let (requested, audible) = self.engine.ab_measure_pair();
        if r.swap_seq.is_some() && r.swap_seq != requested {
            drop(run);
            let reason = "cancelled: the compared chain was replaced".to_owned();
            self.ab_measure_end(Some(reason.clone()));
            return Some(reason);
        }
        let mut hops = Vec::new();
        self.engine.take_ab_hops(&mut hops);
        if let Some(seq) = requested.filter(|_| requested == audible) {
            if r.swap_seq.is_none() {
                r.swap_seq = Some(seq);
                self.engine.set_ab_measure(r.measurement.epoch());
            } else {
                for (hop_seq, hop) in hops {
                    if hop_seq == seq {
                        r.measurement.push(hop);
                    }
                }
            }
        }
        None
    }

    fn ab_stage_fault(&self) -> bool {
        self.engine.codec_fault().is_some() || self.engine.speaker_fault().is_some()
    }

    fn measure_pair_audible(&self, run: &MeasureRun) -> bool {
        if self.ab_stage_fault() {
            return false;
        }
        let (requested, audible) = self.engine.ab_measure_pair();
        run.swap_seq.is_some() && run.swap_seq == requested && requested == audible
    }

    /// The control-plane tick of a running measurement: take the audio
    /// thread's hops and lock (or give up) when the rule says so. Under the
    /// mutation lock.
    pub(super) fn ab_measure_step(&self) {
        if self.ab_measure_take_hops().is_some() {
            return;
        }
        let outcome = {
            let run = self.lock_ab_measure();
            let Some(r) = run.as_ref() else {
                return;
            };
            if !self.measure_pair_audible(r) {
                return;
            }
            if r.measurement.limited() && matches!(r.measurement.outcome(), Some(Outcome::Lock(_)))
            {
                drop(run);
                self.ab_measure_end(Some(LIMITED.into()));
                return;
            }
            r.measurement
                .outcome()
                .map(|o| (o, r.measurement.seconds()))
        };
        match outcome {
            Some((Outcome::Lock(offset_db), seconds)) => {
                if let Err(e) = self.ab_measure_lock(offset_db, seconds) {
                    log::warn!("A/B level measurement could not lock: {}", e.message);
                }
            }
            Some((Outcome::NoMatch, seconds)) => self.ab_measure_end(Some(format!(
                "no match: B stayed silent over {seconds:.0} s of A"
            ))),
            None => {}
        }
    }

    /// Lock a measured offset: `level: measured` in the config, and the
    /// measurement ends. The engine takes a level-only edit without a
    /// rebuild: the running pair ramps to the new gains over 50 ms. Under
    /// the mutation lock.
    pub(super) fn ab_measure_lock(&self, offset_db: f64, seconds: f64) -> Result<(), RpcError> {
        if !self
            .lock_ab_measure()
            .as_ref()
            .is_some_and(|run| self.measure_pair_audible(run))
        {
            return Err(RpcError {
                code: RpcError::BAD_STATE,
                message: "the measured A/B pair is no longer audible".into(),
            });
        }
        // Rounded as the UI shows it, so the config file stays readable.
        let offset_db = (offset_db.clamp(-60.0, 60.0) * 100.0).round() / 100.0;
        let seconds = (seconds * 10.0).round() / 10.0;
        self.ab_measure_end(None);
        log::info!("A/B level measurement locked: B {offset_db:+.2} dB after {seconds:.1} s");
        self.edit_locked(
            |cfg| {
                if let Some(ab) = &mut cfg.ab {
                    ab.level = LevelMatch::Measured { offset_db, seconds };
                }
            },
            None,
        )
        .map(|_| ())
    }

    /// The level in force and the running measurement, for an A/B status.
    pub(super) fn decorate_ab(&self, mut status: AbStatus, cfg: &EngineConfig) -> AbStatus {
        if let Some(ab) = &cfg.ab {
            status.level = ab.level;
        }
        status.measuring = self
            .lock_ab_measure()
            .as_ref()
            .map(|r| r.measurement.status());
        status.measure_error = self.lock_ab_measure_error().clone();
        status.blind = self.ab_blind_active(cfg);
        if status.blind {
            // Overs differ between the sides, so they would give it away.
            status.current = None;
            status.overs = Default::default();
        }
        status
    }

    /// A/B status. The engine's gains (computed when the pair was built,
    /// with the IR and upsampler terms) win; before the engine has a pair,
    /// they are estimated from the configs and cached by chain pair, level
    /// and rate, so status polling never designs filters. A failed analytic
    /// offset is reported, not hidden as 0 dB.
    pub(super) fn ab_status(&self) -> AbStatus {
        let cfg = self.config();
        let current = *self.ab_current.lock().unwrap_or_else(|e| e.into_inner());
        let snap = self.engine.snapshot();
        let Some(ab) = &cfg.ab else {
            return AbStatus {
                enabled: false,
                current: Some(current),
                ..Default::default()
            };
        };
        if self.lock_overload().plan(&cfg).ab.is_none() {
            let status = AbStatus {
                enabled: false,
                current: Some(current),
                ..Default::default()
            };
            return self.decorate_ab(status, &cfg);
        }
        // A published single-chain fallback explicitly reports A/B off.
        // Only a missing status calls for an estimate.
        if let Some(engine_ab) = snap.ab {
            return self.decorate_ab(engine_ab, &cfg);
        }
        let rate = if snap.graph_rate > 0 {
            snap.graph_rate
        } else {
            cfg.rate.default_rate.max(1)
        };
        let level = AbLevel::from_config(&ab.level, ab.headroom);
        let (gains, error) = match self.estimated_ab_gains(&cfg.chain, &ab.chain_b, rate, level) {
            Ok(gains) => (gains, None),
            Err(e) => (AbGains::default(), Some(e)),
        };
        let status = AbStatus {
            enabled: true,
            current: Some(current),
            offset_db: gains.offset_db,
            gain_a_db: gains.gain_a_db,
            gain_b_db: gains.gain_b_db,
            headroom_db: gains.headroom_db,
            headroom_bound_db: gains.bound_db,
            error,
            ..Default::default()
        };
        self.decorate_ab(status, &cfg)
    }

    /// [`tilt_status`] plus a design failure at `rate` in `error`: a band can
    /// be usable and the design still miss its check. The design runs once
    /// per tilt config and rate (cached), not on every status poll.
    pub(super) fn tilt_status(&self, chain: &ChainConfig, rate: u32) -> Option<TiltStatus> {
        let mut status = tilt_status(chain, rate)?;
        if status.error.is_none() {
            let eq = chain.eq.as_ref()?;
            let key = (eq.tilt, eq.tilt_high, rate);
            let mut cache = self
                .tilt_design_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let hit = cache
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, e)| e.clone());
            status.error = match hit {
                Some(error) => error,
                None => {
                    let error = audivane_dsp_core::eq::tilt::TiltFilter::design_stage(
                        eq.tilt.as_ref(),
                        eq.tilt_high.as_ref(),
                        f64::from(rate),
                    )
                    .err();
                    // Chains A and B, a couple of rates: keep a few entries.
                    if cache.len() >= 4 {
                        cache.remove(0);
                    }
                    cache.push((key, error.clone()));
                    error
                }
            };
        }
        Some(status)
    }

    /// Estimated A/B gains for this chain pair, level and `rate`, memoized
    /// (one entry: the config changes rarely, status is polled often).
    pub(super) fn estimated_ab_gains(
        &self,
        a: &ChainConfig,
        b: &ChainConfig,
        rate: u32,
        level: AbLevel,
    ) -> Result<AbGains, String> {
        // A measured crossfeed's loudness needs its responses; the control
        // plane does not load files, so only a built pair reports these.
        if a.crossfeed.as_ref().is_some_and(|c| c.wants_binaural())
            || b.crossfeed.as_ref().is_some_and(|c| c.wants_binaural())
        {
            return Err(
                "A/B gains with a binaural crossfeed are measured when the pair builds".into(),
            );
        }
        // Config alone cannot distinguish a single driver from a two-way
        // model. Never publish an invented offset before profile validation.
        if matches!(
            level.offset,
            audivane_dsp_core::level::ab_level::AbOffset::Analytic(_)
        ) && [a, b].iter().any(|chain| {
            chain
                .speaker
                .as_ref()
                .is_some_and(|s| s.enabled && s.woofer_db != s.tweeter_db)
        }) {
            return Err("Waiting for the virtual speaker profiles to load".into());
        }
        let mut cache = self
            .ab_offset_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((ca, cb, r, l, result)) = cache.as_ref()
            && ca == a
            && cb == b
            && *r == rate
            && *l == level
        {
            return result.clone();
        }
        let result = audivane_dsp_core::chain::AbChain::estimate_gains(a, b, rate, level);
        *cache = Some((a.clone(), b.clone(), rate, level, result.clone()));
        result
    }
}

/// Rate-specific bounds of an enabled tilt (cheap, no design). Recompute from
/// the live graph rate so a rate change cannot leave clients with a stale
/// clamp note. [`Service::tilt_status`] adds design failures (cached).
/// One status covers the whole tilt stage (`tilt` and `tilt_high`): the
/// outer edges of its enabled sections, each section's clamp note.
pub(super) fn tilt_status(chain: &ChainConfig, rate: u32) -> Option<TiltStatus> {
    let eq = chain.eq.as_ref()?;
    let fs = f64::from(rate);
    let on: Vec<(&str, &TiltConfig)> = [
        ("tilt", eq.tilt.as_ref()),
        ("tilt_high", eq.tilt_high.as_ref()),
    ]
    .into_iter()
    .filter_map(|(name, t)| Some((name, t.filter(|t| t.enabled)?)))
    .collect();
    let (first, last) = (on.first()?.1, on.last()?.1);
    let notes: Vec<String> = on
        .iter()
        .filter(|(_, t)| t.end_hz > 0.45 * fs)
        .map(|(name, t)| {
            format!(
                "{name} end_hz clamped from {:.3} to {:.3} Hz at {rate} Hz (0.45 * fs)",
                t.end_hz,
                0.45 * fs
            )
        })
        .collect();
    let pair_error =
        audivane_protocol::check_tilt_sections(eq.tilt.as_ref(), eq.tilt_high.as_ref()).err();
    let error = pair_error.or_else(|| {
        on.iter().find_map(|(name, t)| {
            audivane_dsp_core::eq::tilt::effective_band(t, fs)
                .err()
                .map(|e| e.replacen("tilt:", &format!("{name}:"), 1))
        })
    });
    Some(TiltStatus {
        sample_rate: rate,
        effective_start_hz: first.start_hz,
        effective_end_hz: last.end_hz.min(0.45 * fs),
        clamp_note: (!notes.is_empty()).then(|| notes.join("; ")),
        error,
    })
}

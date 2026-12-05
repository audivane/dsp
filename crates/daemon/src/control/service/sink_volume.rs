//! Sink volume following: guard state and its ticks.

use super::*;

impl Service {
    // ------------------------------------------------------------ sink volume

    /// Turning `sink_volume: follow` on hands the sink volume to the engine,
    /// and PipeWire stops attenuating: the engine takes the quieter of its
    /// own level and what the sinks were set to, so the switch never gets
    /// louder.
    pub(super) fn adopt_sink_levels(&self, old: &EngineConfig, next: &mut EngineConfig) {
        if old.volume.sink_volume == SinkVolumePolicy::Follow
            || next.volume.sink_volume != SinkVolumePolicy::Follow
        {
            return;
        }
        let facts = self.facts();
        let sinks = listened_sink_level(&facts, self.engine.snapshot().active_sink);
        if let Some(note) = adopt_levels(&mut next.volume, &sinks) {
            log::info!("sink volume follow: {note}");
        }
    }

    pub(super) fn lock_sink_guard(&self) -> MutexGuard<'_, LevelGuard> {
        self.sink_guard.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The log the graph watcher's stream guard records into as well.
    pub fn volume_log(&self) -> Arc<VolumeEventLog> {
        Arc::clone(&self.volume_log)
    }

    /// A volume change made on one of our sinks from outside (desktop, media
    /// keys, `wpctl`) while `sink_volume` is `follow`: through the ceiling
    /// and the guard into the config, which the engine then shows on the
    /// sink again.
    pub fn on_sink_volume(&self, request: SinkVolumeRequest) {
        let Ok(_active) = self.enter_dispatch() else {
            return;
        };
        let _mutation = self.lock_mutation();
        let cfg = self.config();
        if cfg.volume.sink_volume != SinkVolumePolicy::Follow {
            return;
        }
        let now = std::time::Instant::now();
        let mut next = cfg.volume;
        // The sink must show what is in force when that is not the request.
        let mut differs = false;
        if let Some(muted) = request.muted {
            next.muted = muted;
        }
        let source = VolumeSource::Sink { sink: request.sink };
        match request.sink {
            SinkChoice::Direct => {
                if let Some(v) = request.volume_db
                    && v.abs() > EPS_DB
                {
                    // The driver already put it back to unity.
                    self.volume_log
                        .record(source, v, 0.0, BlockReason::DirectBitPerfect);
                }
            }
            _ => {
                let locked = cfg.volume.guard.mode == GuardMode::Lock;
                if let Some(b) = request.balance_db
                    && (b - cfg.volume.balance_db).abs() > EPS_DB
                {
                    if locked {
                        differs = true;
                    } else {
                        next.balance_db = b;
                    }
                }
                if let Some(v) = request.volume_db {
                    let decision = self.lock_sink_guard().decide(
                        &cfg.volume.guard,
                        volume_guard::ceiling_db(&cfg.volume),
                        cfg.volume.volume_db,
                        v,
                        now,
                    );
                    next.volume_db = decision.apply_db;
                    if let Some(reason) = decision.blocked {
                        self.volume_log.record(source, v, decision.apply_db, reason);
                        differs = true;
                    }
                }
            }
        }
        if next != cfg.volume {
            if let Err(err) = self.edit_locked(|c| c.volume = next, None) {
                log::warn!(
                    "sink volume request {request:?} not applied: {}",
                    err.message
                );
                self.engine.refresh_sink_volume();
            }
        } else if differs {
            self.engine.refresh_sink_volume();
        }
    }

    /// One step of a guarded rise. Returns whether one is still pending.
    pub fn volume_tick(&self) -> bool {
        let Ok(_active) = self.enter_dispatch() else {
            return false;
        };
        let _mutation = self.lock_mutation();
        let cfg = self.config();
        let mut guard = self.lock_sink_guard();
        if cfg.volume.sink_volume != SinkVolumePolicy::Follow
            || cfg.volume.guard.mode != GuardMode::Limit
        {
            guard.cancel();
            return false;
        }
        let Some(next_db) = guard.tick(
            &cfg.volume.guard,
            cfg.volume.volume_db,
            volume_guard::SLEW_STEP_DB,
            std::time::Instant::now(),
        ) else {
            return guard.is_slewing();
        };
        let pending = guard.is_slewing();
        drop(guard);
        if let Err(err) = self.edit_locked(|c| c.volume.volume_db = next_db, None) {
            log::warn!("guarded volume step not applied: {}", err.message);
            self.lock_sink_guard().cancel();
            return false;
        }
        pending
    }

    pub fn volume_slewing(&self) -> bool {
        self.lock_sink_guard().is_slewing()
    }
}

/// The level of the sink being listened through (the one feeding the DAC,
/// else the DSP sink), for [`adopt_levels`]: the other sink's slider (a
/// muted Direct sink, say) is not what the user hears.
pub(super) fn listened_sink_level(
    facts: &crate::control::graph::Facts,
    active: Option<SinkChoice>,
) -> Vec<(Option<f64>, bool)> {
    let choice = active.unwrap_or(SinkChoice::Dsp);
    facts
        .sink(choice)
        .map(|s| vec![(s.volume, s.muted)])
        .unwrap_or_default()
}

/// Lower `volume` to the quietest of `sinks` (`(loudest channel linear,
/// muted)`), and mute it when one of them is muted.
pub(super) fn adopt_levels(
    volume: &mut VolumeConfig,
    sinks: &[(Option<f64>, bool)],
) -> Option<String> {
    let mut notes = Vec::new();
    for &(level, muted) in sinks {
        if let Some(v) = level {
            let db = if v > 0.0 {
                ((20.0 * v.log10()) * 1000.0).round() / 1000.0
            } else {
                audivane_protocol::ipc::VOLUME_MIN_DB
            }
            .max(audivane_protocol::ipc::VOLUME_MIN_DB);
            if db < volume.volume_db - EPS_DB {
                notes.push(format!(
                    "volume {:.2} -> {db:.2} dB (the sink's level)",
                    volume.volume_db
                ));
                volume.volume_db = db;
            }
        }
        if muted && !volume.muted {
            notes.push("muted (the sink was muted)".into());
            volume.muted = true;
        }
    }
    (!notes.is_empty()).then(|| notes.join(", "))
}

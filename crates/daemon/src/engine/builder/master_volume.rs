//! The builder's master volume: the knob (software only; the engine never
//! writes a DAC's mixer) and what status reports.
use super::*;

impl BuilderState {
    /// Publish the knob, balance and mute.
    pub(crate) fn sync_volume(&mut self, mirror: &SharedMirror, waker: Option<&DriverWaker>) {
        self.publish_volume(mirror, waker);
    }

    /// On every open, reopen or acquire: read (never write) the master
    /// DAC's playback switch, so status can say when it is off (an older
    /// engine's mute, or the user's), then publish.
    pub(crate) fn opened(&mut self, mirror: &SharedMirror, waker: Option<&DriverWaker>) {
        self.hardware_muted = (self.hardware_switch)(&self.cfg.device) == Some(false);
        if self.hardware_muted {
            log::warn!(
                "volume: {}'s playback switch is off; turn it on in the system mixer",
                self.cfg.device
            );
        }
        self.publish_volume(mirror, waker);
    }

    pub(crate) fn publish_volume(&mut self, mirror: &SharedMirror, waker: Option<&DriverWaker>) {
        // Where the playing amps clip, for the slider's marker (measured in
        // the background when the sides' Harmonics change).
        self.amp_clip.request(&self.cfg);
        let vol = self.cfg.volume;
        let knob = volume::target_db(&vol);
        self.software_db = knob;
        let target = VolumeTarget {
            volume_db: knob,
            balance_db: vol.balance_db,
            muted: vol.muted,
            knob_db: knob,
        };
        self.shared_volume.store(target);
        // The followers follow the knob, its balance and its mute.
        self.tee.shared().master_level.store(target);
        let ceiling = vol
            .max_volume_db
            .unwrap_or(VOLUME_MAX_DB)
            .min(VOLUME_MAX_DB);
        mirror.set_volume(VolumeStatus {
            volume_db: knob,
            min_db: VOLUME_MIN_DB,
            max_db: ceiling,
            hardware_muted: self.hardware_muted,
            software_db: knob,
            ..VolumeStatus::from_config(&vol)
        });
        mirror.dsp_has_effect.store(
            dsp_has_effect(&self.cfg, self.software_db),
            Ordering::Release,
        );
        mirror.digital_gain.store(
            self.software_db != 0.0 || vol.balance_db != 0.0 || vol.muted,
            Ordering::Release,
        );
        if let Some(w) = waker {
            w.wake_rt();
        }
        self.reflect_sink_volume(knob);
    }

    /// Show the effective volume on our sinks, or release them.
    pub(crate) fn reflect_sink_volume(&self, volume_db: f64) {
        if let Some(port) = &self.sink_port {
            port.set(
                self.cfg.volume.sink_volume == SinkVolumePolicy::Follow,
                sink_view(&self.cfg.volume, volume_db),
            );
        }
    }
}

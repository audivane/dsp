//! The master volume (the knob): always software, in `f64`: at the end of a
//! chain without Harmonics, at the Harmonics stage's volume point with it
//! (`dsp-core::harmonics::volume`), and on Direct and bypass. The engine
//! never writes a DAC's hardware mixer or playback switch.

use super::VolumeTarget;
use audivane_protocol::ipc::{VOLUME_MAX_DB, VOLUME_MIN_DB, VolumeConfig};

/// The master volume after the ceiling.
pub fn target_db(cfg: &VolumeConfig) -> f64 {
    let v = cfg.volume_db.clamp(VOLUME_MIN_DB, VOLUME_MAX_DB);
    cfg.max_volume_db.map_or(v, |c| v.min(c))
}

/// The same software gain, balance and mute at startup and on live edits.
pub(super) fn target(cfg: &VolumeConfig) -> VolumeTarget {
    let knob = target_db(cfg);
    VolumeTarget {
        volume_db: knob,
        balance_db: cfg.balance_db,
        muted: cfg.muted,
        knob_db: knob,
    }
}

//! The DAC's mixer, read only: the engine's volume is software and it never
//! writes a mixer or a playback switch.
use super::*;

/// Reads a DAC's playback switch: `Some(false)` off, `None` unknown (no
/// switch, no card, or a failed read).
pub(crate) type HardwareSwitchFn = Arc<dyn Fn(&str) -> Option<bool> + Send + Sync>;

/// The real ALSA read ([`audivane_io_alsa::playback_switch`]).
pub(crate) fn read_alsa_switch(device: &str) -> Option<bool> {
    audivane_io_alsa::mixer::playback_switch(device)
        .ok()
        .flatten()
}

/// The processor's volume before the first negotiation: the knob.
pub(crate) fn initial_volume_target(cfg: &EngineConfig) -> VolumeTarget {
    let knob = volume::target_db(&cfg.volume);
    VolumeTarget {
        volume_db: knob,
        balance_db: cfg.volume.balance_db,
        muted: cfg.volume.muted,
        knob_db: knob,
    }
}

pub(crate) type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

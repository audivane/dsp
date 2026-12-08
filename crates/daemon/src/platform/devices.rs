//! The output hardware the control plane and the engine look at: which
//! cards are there (and which physical device each is), the pins that keep
//! a device name on its device, whether a device is present, and a DAC's
//! playback switch and hardware level.
//!
//! - Linux: ALSA (`/proc/asound`, sysfs and the mixer).
//! - Windows: the active WASAPI render endpoints (the device is the
//!   endpoint id). No card pins (endpoint ids already survive reboots) and
//!   no switch or level is read.
//! - Elsewhere: no devices. Nothing is listed or present, pins are
//!   ignored and no switch is known.

pub use audivane_io_core::identity::{CardFacts, Pin, card_token};

#[cfg(target_os = "linux")]
pub use audivane_io_alsa::device_present;
#[cfg(target_os = "linux")]
pub use audivane_io_alsa::identity::{Roots, scan_cards, set_pins};

/// The DAC's playback switch: `Some(false)` off, `None` unknown (no switch,
/// no card, or a failed read).
#[cfg(target_os = "linux")]
pub fn playback_switch(device: &str) -> Option<bool> {
    audivane_io_alsa::mixer::playback_switch(device)
        .ok()
        .flatten()
}

/// The volume element of a DAC's mixer: its name, level and audible
/// range, dB.
#[derive(Clone, Debug, PartialEq)]
pub struct MixerLevel {
    pub control: String,
    pub level_db: f64,
    pub min_db: f64,
    pub max_db: f64,
}

/// Why a DAC's hardware level could not be read or written.
#[derive(Clone, Debug, PartialEq)]
pub enum MixerError {
    /// The card has no playback volume element in dB that qualifies.
    NoControl,
    /// The device has no mixer to reach (not an ALSA `hw:` device, or not
    /// Linux).
    NotACard,
    /// The card is not there now.
    Absent,
    /// The device asked for is not one of the configured outputs.
    NotAnOutput,
    /// The mixer could not be read or written.
    Failed(String),
}

#[cfg(target_os = "linux")]
fn mixer_error(device: &str, e: audivane_io_alsa::AlsaError) -> MixerError {
    match e {
        audivane_io_alsa::AlsaError::InvalidDeviceName(_) => MixerError::NotACard,
        _ if !audivane_io_alsa::device_present(device) => MixerError::Absent,
        e => MixerError::Failed(e.to_string()),
    }
}

/// What identifies the card of `device` for its mixer (outputs on one card
/// share it): its index, while the card is there.
#[cfg(target_os = "linux")]
pub fn mixer_card(device: &str) -> Option<String> {
    audivane_io_alsa::card_index_from_device(device)
        .ok()
        .map(|i| format!("card:{i}"))
}

/// A DAC's hardware level: the element `apply_playback_volume`
/// sets, its quietest channel. Never on the audio thread.
#[cfg(target_os = "linux")]
pub fn hardware_volume(device: &str) -> Result<MixerLevel, MixerError> {
    match audivane_io_alsa::playback_volume(device) {
        Ok(Some(v)) => Ok(MixerLevel {
            control: v.control,
            level_db: v.level_db,
            min_db: v.min_db,
            max_db: v.max_db,
        }),
        Ok(None) => Err(MixerError::NoControl),
        Err(e) => Err(mixer_error(device, e)),
    }
}

/// Set a DAC's hardware level, rounded down to a card step and never on
/// its mute step; the playback switch is left alone. Never on the audio
/// thread.
#[cfg(target_os = "linux")]
pub fn set_hardware_volume(device: &str, level_db: f64) -> Result<(), MixerError> {
    match audivane_io_alsa::apply_playback_volume(device, level_db, None) {
        Ok(o) if o.hardware_volume => Ok(()),
        Ok(_) => Err(MixerError::NoControl),
        Err(e) => Err(mixer_error(device, e)),
    }
}

#[cfg(not(target_os = "linux"))]
pub use none::*;

#[cfg(not(target_os = "linux"))]
mod none {
    use super::{CardFacts, Pin};

    /// Where cards would be read from (nothing to read here).
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct Roots;

    pub fn scan_cards(_roots: &Roots) -> Vec<CardFacts> {
        Vec::new()
    }

    pub fn set_pins(_pins: impl IntoIterator<Item = (String, Pin)>) {}

    #[cfg(not(windows))]
    pub fn device_present(_device: &str) -> bool {
        false
    }

    pub fn playback_switch(_device: &str) -> Option<bool> {
        None
    }

    pub fn mixer_card(_device: &str) -> Option<String> {
        None
    }

    pub fn hardware_volume(_device: &str) -> Result<super::MixerLevel, super::MixerError> {
        Err(super::MixerError::NotACard)
    }

    pub fn set_hardware_volume(_device: &str, _level_db: f64) -> Result<(), super::MixerError> {
        Err(super::MixerError::NotACard)
    }
}

#[cfg(windows)]
pub use wasapi::*;

#[cfg(windows)]
mod wasapi {
    use audivane_protocol::ipc::DeviceInfo;

    /// Whether the render endpoint `device` (an id, or a unique friendly
    /// name) is active now.
    pub fn device_present(device: &str) -> bool {
        audivane_io_wasapi::resolve_output(device).is_ok()
    }

    /// The active render endpoints, the default one marked active.
    pub fn playback_devices() -> Vec<DeviceInfo> {
        let Ok(all) = audivane_io_wasapi::list_endpoints() else {
            return Vec::new();
        };
        all.into_iter()
            .filter(|e| e.audivane.is_none())
            .map(|e| {
                let lower = e.name.to_ascii_lowercase();
                DeviceInfo {
                    card: e.adapter.clone().unwrap_or_else(|| e.name.clone()),
                    index: None,
                    hdmi: lower.contains("hdmi") || lower.contains("displayport"),
                    loopback: false,
                    active: false,
                    suffix: None,
                    identity: None,
                    channels: Vec::new(),
                    name: e.name,
                    id: e.id,
                }
            })
            .collect()
    }

    /// The default render endpoint, unless it is one of ours or HDMI; else
    /// the first other one.
    pub fn default_device() -> Option<String> {
        let all = playback_devices();
        audivane_io_wasapi::default_endpoint()
            .ok()
            .filter(|d| d.audivane.is_none())
            .map(|d| d.id)
            .or_else(|| {
                all.iter()
                    .find(|d| !d.hdmi)
                    .or_else(|| all.first())
                    .map(|d| d.id.clone())
            })
    }
}

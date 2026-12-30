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
use audivane_protocol::ipc::DeviceIdentity;

/// One active render endpoint as the control plane binds outputs to it
/// (Windows): its exact id, its friendly name, and whether it is one of
/// Audivane's own virtual inputs (never a destination).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderEndpoint {
    pub id: String,
    pub name: String,
    pub ours: bool,
}

/// Every active render endpoint, ours included, from one enumeration.
/// `None` where there are none to enumerate (not Windows) or the
/// enumeration failed. Control threads only, never the audio thread.
#[cfg(not(windows))]
pub fn render_endpoints() -> Option<Vec<RenderEndpoint>> {
    None
}

/// Whether a follower's device is there to open now. On Windows only the
/// exact active endpoint id counts (a follower never opens another
/// endpoint by its friendly name) and never one of our own inputs.
#[cfg(target_os = "linux")]
pub fn follower_present(device: &str) -> bool {
    device_present(device)
}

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
    /// The ALSA name cannot be tied to the configured DAC.
    Unresolved,
    /// The requested DAC is no longer the card assigned to the output.
    CardChanged,
    /// The device asked for is not one of the configured outputs.
    NotAnOutput,
    /// The mixer could not be read or written.
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MixerChange {
    Level(f64),
    Step { up: bool },
}

#[cfg(target_os = "linux")]
fn mixer_error(device: &str, e: audivane_io_alsa::AlsaError) -> MixerError {
    match e {
        audivane_io_alsa::AlsaError::InvalidDeviceName(_) => MixerError::NotACard,
        audivane_io_alsa::AlsaError::MixerIdentityChanged => MixerError::Unresolved,
        _ if !device_present(device) => MixerError::Absent,
        e => MixerError::Failed(e.to_string()),
    }
}

#[cfg(target_os = "linux")]
fn mixer_card_allowed(
    card: &CardFacts,
    identity: Option<&DeviceIdentity>,
    pin: Option<&Pin>,
) -> bool {
    pin.is_none_or(|pin| pin.allows(card))
        && identity.map_or_else(
            || card.usb_id.is_none(),
            |id| {
                card.usb_id.as_ref() == Some(&id.usb_id)
                    && match &id.serial {
                        Some(serial) => card.serial.as_ref() == Some(serial),
                        None => id
                            .port
                            .as_ref()
                            .is_none_or(|port| card.port.as_ref() == Some(port)),
                    }
            },
        )
}

/// Resolve the same card ALSA opens and verify both the configured USB
/// identity and the daemon's current pin, including a pin that holds it.
#[cfg(target_os = "linux")]
pub fn mixer_card(
    device: &str,
    identity: Option<&DeviceIdentity>,
) -> Result<CardFacts, MixerError> {
    use audivane_io_alsa::identity::{card_facts, pin_for};
    let token = card_token(device).ok_or(MixerError::NotACard)?;
    let pin = pin_for(device);
    if pin == Some(Pin::Hold) {
        return Err(MixerError::Unresolved);
    }
    let index =
        audivane_io_alsa::card_index_from_device(device).map_err(|err| mixer_error(device, err))?;
    let roots = Roots::default();
    let card = card_facts(&roots, index).ok_or(MixerError::Absent)?;
    let named = token.parse::<u32>().map_or_else(
        |_| card.id.eq_ignore_ascii_case(&token),
        |n| n == card.index,
    );
    let ambiguous = identity.is_some_and(|id| {
        id.serial.is_none()
            && id.port.is_none()
            && scan_cards(&roots)
                .iter()
                .filter(|c| c.usb_id.as_ref() == Some(&id.usb_id))
                .count()
                > 1
    });
    if !named || ambiguous || !mixer_card_allowed(&card, identity, pin.as_ref()) {
        return Err(MixerError::Unresolved);
    }
    Ok(card)
}

/// Read the DAC's own mixer. Never on the audio thread.
#[cfg(target_os = "linux")]
pub fn hardware_volume(
    device: &str,
    card: &CardFacts,
    allowed: impl Fn() -> bool,
) -> Result<MixerLevel, MixerError> {
    match audivane_io_alsa::mixer::playback_volume_at(card.index, allowed) {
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

/// Set the DAC's own mixer, leaving its playback switch alone.
#[cfg(target_os = "linux")]
pub fn set_hardware_volume(
    device: &str,
    card: &CardFacts,
    change: MixerChange,
    allowed: impl Fn() -> bool,
) -> Result<(), MixerError> {
    use audivane_io_alsa::mixer::{PlaybackVolumeChange, change_playback_volume_at};
    let change = match change {
        MixerChange::Level(db) => PlaybackVolumeChange::Level(db),
        MixerChange::Step { up } => PlaybackVolumeChange::Step { up },
    };
    match change_playback_volume_at(card.index, change, None, allowed) {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(MixerError::NoControl),
        Err(e) => Err(mixer_error(device, e)),
    }
}

#[cfg(all(not(target_os = "linux"), not(target_os = "wasi")))]
pub use none::*;

#[cfg(target_os = "wasi")]
pub use wasi::*;

#[cfg(target_os = "wasi")]
mod wasi {
    pub use super::none::{
        Roots, follower_present, hardware_volume, mixer_card, playback_switch, scan_cards,
        set_hardware_volume, set_pins,
    };
    use audivane_protocol::ipc::DeviceInfo;

    #[derive(serde::Deserialize)]
    struct HostDevice {
        id: String,
        label: String,
        #[serde(default)]
        default: bool,
    }

    fn host_devices() -> Vec<HostDevice> {
        let Some(text) = audivane_platform::host::devices_json() else {
            return Vec::new();
        };
        serde_json::from_str(&text).unwrap_or_default()
    }

    /// The browser audio outputs the host enumerated (`devices_json`):
    /// `{id,label,default}` becomes a `DeviceInfo` with the id as its name.
    pub fn playback_devices() -> Vec<DeviceInfo> {
        host_devices()
            .into_iter()
            .map(|d| DeviceInfo {
                card: String::new(),
                index: None,
                name: d.label,
                hdmi: false,
                loopback: false,
                active: d.default,
                suffix: None,
                identity: None,
                channels: Vec::new(),
                id: d.id,
            })
            .collect()
    }

    /// The host's default output, else the first one it lists.
    pub fn default_device() -> Option<String> {
        let devices = host_devices();
        devices
            .iter()
            .find(|d| d.default)
            .or_else(|| devices.first())
            .map(|d| d.id.clone())
    }

    pub fn device_present(device: &str) -> bool {
        !device.is_empty() && host_devices().iter().any(|d| d.id == device)
    }
}

#[cfg(not(target_os = "linux"))]
mod none {
    use super::{CardFacts, DeviceIdentity, MixerChange, MixerError, MixerLevel, Pin};

    /// Where cards would be read from (nothing to read here).
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct Roots;

    pub fn scan_cards(_roots: &Roots) -> Vec<CardFacts> {
        Vec::new()
    }

    pub fn set_pins(_pins: impl IntoIterator<Item = (String, Pin)>) {}

    #[cfg(all(not(windows), not(target_os = "wasi")))]
    pub fn device_present(_device: &str) -> bool {
        false
    }

    #[cfg(not(windows))]
    pub fn follower_present(_device: &str) -> bool {
        false
    }

    pub fn playback_switch(_device: &str) -> Option<bool> {
        None
    }

    pub fn mixer_card(
        _device: &str,
        _identity: Option<&DeviceIdentity>,
    ) -> Result<CardFacts, MixerError> {
        Err(MixerError::NotACard)
    }

    pub fn hardware_volume(
        _device: &str,
        _card: &CardFacts,
        _allowed: impl Fn() -> bool,
    ) -> Result<MixerLevel, MixerError> {
        Err(MixerError::NotACard)
    }

    pub fn set_hardware_volume(
        _device: &str,
        _card: &CardFacts,
        _change: MixerChange,
        _allowed: impl Fn() -> bool,
    ) -> Result<(), MixerError> {
        Err(MixerError::NotACard)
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

    /// See [`super::RenderEndpoint`]: one enumeration, ours included.
    pub fn render_endpoints() -> Option<Vec<super::RenderEndpoint>> {
        match audivane_io_wasapi::list_endpoints() {
            Ok(all) => Some(
                all.into_iter()
                    .map(|e| super::RenderEndpoint {
                        ours: e.audivane.is_some(),
                        id: e.id,
                        name: e.name,
                    })
                    .collect(),
            ),
            Err(e) => {
                log::warn!("cannot list the output endpoints: {e}");
                None
            }
        }
    }

    /// The exact endpoint id (any case) is active and not one of ours.
    pub fn follower_present(device: &str) -> bool {
        let device = device.trim();
        render_endpoints().is_some_and(|all| {
            all.iter()
                .any(|e| !e.ours && e.id.eq_ignore_ascii_case(device))
        })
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

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn a_mixer_requires_the_configured_physical_card_and_its_pin() {
        let card = CardFacts {
            index: 1,
            id: "USB".into(),
            usb_id: Some("1234:5678".into()),
            serial: None,
            port: Some("port-1".into()),
        };
        let identity = card.identity().unwrap();
        let moved = CardFacts {
            port: Some("port-2".into()),
            ..card.clone()
        };
        let model_pin = Pin::Is {
            usb_id: identity.usb_id.clone(),
            serial: None,
            port: None,
        };
        assert!(mixer_card_allowed(&card, Some(&identity), Some(&model_pin)));
        assert!(!mixer_card_allowed(
            &moved,
            Some(&identity),
            Some(&model_pin)
        ));
        assert!(!mixer_card_allowed(
            &card,
            Some(&identity),
            Some(&Pin::Hold)
        ));
        let wrong_pin = Pin::Is {
            usb_id: identity.usb_id.clone(),
            serial: None,
            port: moved.port,
        };
        assert!(!mixer_card_allowed(
            &card,
            Some(&identity),
            Some(&wrong_pin)
        ));
    }
}

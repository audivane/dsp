//! ALSA device identity and assignment.

use super::*;

// ---------------------------------------------------------------- devices

/// Which physical device an output is, so it is found again when ALSA
/// names the cards in another order (identical DACs get `USB` and `USB_1`
/// in probe order). USB cards only; the daemon records it next to the ALSA
/// name and keeps the name following it.
///
/// A card is matched by `usb_id` alone while it is the only one of its
/// model (as an output and among the cards present); otherwise by `serial`
/// when the device has one, else by `port`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct DeviceIdentity {
    /// The ALSA card id when it was last seen (`USB`, `USB_1`).
    pub card: String,
    /// USB vendor:product, lowercase hex (`/proc/asound/cardN/usbid`).
    pub usb_id: String,
    /// The USB serial number, when the device reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub serial: Option<String>,
    /// The USB port, as `/dev/snd/by-path` names it without the interface:
    /// the controller and the bus-relative port chain
    /// (`pci-0000:00:14.0-usb-0:1.4.3`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub port: Option<String>,
}

impl DeviceIdentity {
    /// The port chain of [`Self::port`] (`1.4.3`).
    pub fn port_chain(&self) -> Option<&str> {
        let port = self.port.as_deref()?;
        Some(port.rsplit_once("-usb-0:").map_or(port, |(_, chain)| chain))
    }
}

impl std::fmt::Display for DeviceIdentity {
    /// `USB (2522:0007, serial ABC)` / `USB (2522:0007, USB port 1.4.3)`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({}", self.card, self.usb_id)?;
        if let Some(serial) = &self.serial {
            write!(f, ", serial {serial}")?;
        } else if let Some(port) = &self.port {
            write!(f, ", {port}")?;
        }
        f.write_str(")")
    }
}

/// One output of [`Call::AssignDevices`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct DeviceAssignment {
    /// `master`, or the follower's device as configured now.
    pub output: String,
    /// The playback device it is (`hw:CARD=USB_1,DEV=0`).
    pub device: String,
}

/// An output the daemon holds closed because identical DACs moved USB
/// ports and it cannot tell which card it is ([`Status::unresolved_devices`]).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct UnresolvedDevice {
    /// `master`, or the follower's device as configured.
    pub output: String,
    /// Its configured device.
    pub device: String,
    /// What it was: the USB port it was on.
    pub identity: DeviceIdentity,
    /// The cards of its model nothing else claims (`list_devices` ids).
    pub candidates: Vec<String>,
}

/// One ALSA playback device, read from `/proc/asound` (never opened).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct DeviceInfo {
    /// `hw:CARD=<card-id>,DEV=<n>`.
    pub id: String,
    /// ALSA card id (e.g. `DAC`, `PCH`, `Loopback`).
    pub card: String,
    /// The card's index now (`/proc/asound`), how `hw:2,0` and `hw:2` name
    /// it. Absent from daemons that predate it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub index: Option<u32>,
    /// PCM device name (e.g. `HDMI 0`), with the card name as a fallback.
    pub name: String,
    pub hdmi: bool,
    pub loopback: bool,
    /// This is the configured device.
    pub active: bool,
    /// What tells it apart from another card of the same model
    /// (`USB port 1.4.3`, `serial ABC123`); `None` when it is the only one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub suffix: Option<String>,
    /// A USB card's identity (`None` for other cards).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub identity: Option<DeviceIdentity>,
    /// The playback channel counts it offers, ascending, where `/proc`
    /// lists them (USB audio); empty when unknown. The open device's own
    /// range is in `status.device_caps`.
    #[serde(default)]
    pub channels: Vec<u32>,
}

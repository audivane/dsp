//! Which physical device an output card is: the facts a platform backend
//! reads about a card, the pin an output's device must match, and the card
//! token of a device name. The backends scan the hardware (`audivane-io-alsa`
//! reads `/proc/asound` and sysfs) and keep the pins; the daemon's
//! reconcile works on these values alone.

use audivane_protocol::ipc::DeviceIdentity;

/// One sound card as `/proc/asound` and sysfs see it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CardFacts {
    pub index: u32,
    /// ALSA card id (`USB_1`).
    pub id: String,
    /// USB vendor:product, lowercase hex; `None` for a card that is not USB.
    pub usb_id: Option<String>,
    pub serial: Option<String>,
    /// `pci-0000:00:14.0-usb-0:1.4.3` (see [`DeviceIdentity::port`]).
    pub port: Option<String>,
}

impl CardFacts {
    /// The identity of a USB card (`None` for other cards).
    pub fn identity(&self) -> Option<DeviceIdentity> {
        Some(DeviceIdentity {
            card: self.id.clone(),
            usb_id: self.usb_id.clone()?,
            serial: self.serial.clone(),
            port: self.port.clone(),
        })
    }
}

/// The card token of an ALSA device name: `hw:CARD=USB,DEV=0` → `usb`,
/// `hw:2,0` → `2` (lowercase; `None` for names that are not `hw:`/`plughw:`).
pub fn card_token(device: &str) -> Option<String> {
    let rest = device
        .trim()
        .strip_prefix("hw:")
        .or_else(|| device.trim().strip_prefix("plughw:"))?;
    let card = rest.split(',').next()?.trim();
    let card = card.strip_prefix("CARD=").unwrap_or(card).trim();
    (!card.is_empty()).then(|| card.to_ascii_lowercase())
}

/// What a card named by an output's device must be before the engine
/// counts it as present.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pin {
    /// Each field that is `Some` must match the card's.
    Is {
        usb_id: String,
        serial: Option<String>,
        port: Option<String>,
    },
    /// Never present: the daemon cannot tell which card this output is.
    Hold,
}

impl Pin {
    pub fn allows(&self, card: &CardFacts) -> bool {
        match self {
            Pin::Hold => false,
            Pin::Is {
                usb_id,
                serial,
                port,
            } => {
                card.usb_id.as_deref() == Some(usb_id.as_str())
                    && serial
                        .as_ref()
                        .is_none_or(|s| card.serial.as_ref() == Some(s))
                    && port.as_ref().is_none_or(|p| card.port.as_ref() == Some(p))
            }
        }
    }
}

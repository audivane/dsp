//! Output device discovery and stable device names: ALSA on Linux, the
//! WASAPI render endpoints on Windows (`crate::platform::devices`).

use super::*;

// ---------------------------------------------------------------- defaults

/// First `hw:` playback device that is not HDMI, named by card id
/// (`hw:CARD=<id>,DEV=<n>`) so it survives card numbers moving between boots.
/// Loopback cards are only chosen when nothing else is available (the test
/// rig uses them heavily).
pub fn default_playback_device() -> Option<String> {
    #[cfg(windows)]
    {
        crate::platform::devices::default_device()
    }
    #[cfg(not(windows))]
    {
        let pcm = fs::read_to_string("/proc/asound/pcm").ok()?;
        let cards = fs::read_to_string("/proc/asound/cards").unwrap_or_default();
        default_device_from_listing(&pcm, &cards)
    }
}

/// Pick a default device from the contents of `/proc/asound/pcm` and
/// `/proc/asound/cards` (see [`devices_from_listing`]).
pub fn default_device_from_listing(pcm: &str, cards: &str) -> Option<String> {
    let devices = devices_from_listing(pcm, cards);
    devices
        .iter()
        .find(|d| !d.hdmi && !d.loopback)
        .or_else(|| devices.iter().find(|d| !d.hdmi))
        .map(|d| d.id.clone())
}

/// `hw:<index>[,<dev>[,<subdev>]]` rewritten with the card's id
/// (`hw:CARD=<id>,DEV=<dev>[,SUBDEV=<subdev>]`) while that card exists, so
/// the name keeps pointing at the same hardware after a reboot reorders the
/// cards. `None` for names that already use an id, are not `hw:`, or whose
/// card is not present.
pub fn stable_device_name(device: &str) -> Option<String> {
    let cards = fs::read_to_string("/proc/asound/cards").ok()?;
    stable_device_name_in(device, &cards)
}

/// [`stable_device_name`] against a given `/proc/asound/cards` listing.
pub fn stable_device_name_in(device: &str, cards: &str) -> Option<String> {
    let args = device.trim().strip_prefix("hw:")?;
    let parts: Vec<&str> = args.split(',').map(str::trim).collect();
    if parts.len() > 3 || parts.iter().any(|p| p.contains('=')) {
        return None;
    }
    let index: u32 = parts.first()?.parse().ok()?;
    let numbers: Vec<u32> = parts[1..]
        .iter()
        .map(|p| p.parse().ok())
        .collect::<Option<_>>()?;
    let (id, _) = parse_cards(cards).remove(&index)?;
    let mut name = format!("hw:CARD={id},DEV={}", numbers.first().copied().unwrap_or(0));
    if let Some(sub) = numbers.get(1) {
        name.push_str(&format!(",SUBDEV={sub}"));
    }
    Some(name)
}

/// Whether `device` names a playback device that exists right now (any
/// spelling [`mark_active`] understands).
///
/// A device whose card name is pinned to another USB device
/// ([`crate::control::device_identity`]) does not count.
pub fn device_present(device: &str) -> bool {
    #[cfg(windows)]
    if !device.is_empty() {
        return crate::platform::devices::device_present(device);
    }
    let mut devices = playback_devices();
    mark_active(&mut devices, device) && crate::platform::devices::device_present(device)
}

// ---------------------------------------------------------------- devices

/// Every ALSA playback device, from `/proc/asound` only.
///
/// Nothing is opened to enumerate: `/proc/asound/pcm` lists the PCM devices
/// and `/proc/asound/cards` maps card indexes to the card ids that `hw:CARD=`
/// names use.
pub fn playback_devices() -> Vec<DeviceInfo> {
    #[cfg(windows)]
    return crate::platform::devices::playback_devices();
    #[allow(unreachable_code)]
    let pcm = fs::read_to_string("/proc/asound/pcm").unwrap_or_default();
    let cards = fs::read_to_string("/proc/asound/cards").unwrap_or_default();
    let mut devices = devices_from_listing(&pcm, &cards);
    let index_of = parse_card_indexes(&cards);
    for d in &mut devices {
        let card = index_of.get(&d.card.to_ascii_lowercase()).copied();
        let dev =
            d.id.rsplit_once("DEV=")
                .and_then(|(_, n)| n.parse::<u32>().ok())
                .unwrap_or(0);
        if let Some(card) = card
            && let Ok(text) = fs::read_to_string(format!("/proc/asound/card{card}/stream{dev}"))
        {
            d.channels = usb_playback_channels(&text);
        }
    }
    devices
}

/// The playback channel counts a USB audio stream file
/// (`/proc/asound/cardN/streamM`) lists, ascending: the `Channels:` lines
/// of its `Playback:` section.
pub fn usb_playback_channels(stream: &str) -> Vec<u32> {
    let mut out: Vec<u32> = Vec::new();
    let mut in_playback = false;
    for line in stream.lines() {
        if !line.starts_with(char::is_whitespace) && !line.is_empty() {
            in_playback = line.trim_end() == "Playback:";
            continue;
        }
        if in_playback
            && let Some(n) = line.trim().strip_prefix("Channels:")
            && let Ok(n) = n.trim().parse::<u32>()
        {
            out.push(n);
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Parse `/proc/asound/pcm` (`00-00: ALC892 Analog : ... : playback 1`) and
/// `/proc/asound/cards` (` 0 [PCH ]: HDA-Intel - HDA Intel PCH`) into
/// playback devices.
pub fn devices_from_listing(pcm: &str, cards: &str) -> Vec<DeviceInfo> {
    let card_names = parse_cards(cards);
    let mut devices = Vec::new();
    for line in pcm.lines() {
        let mut fields = line.split(':');
        let Some(ident) = fields.next() else { continue };
        let rest: Vec<&str> = fields.collect();
        let playback_ok = rest.iter().any(|f| {
            let f = f.trim();
            f.strip_prefix("playback")
                .and_then(|n| n.trim().parse::<u32>().ok())
                .is_some_and(|n| n > 0)
        });
        if !playback_ok {
            continue;
        }
        let Some((card, device)) = ident.trim().split_once('-') else {
            continue;
        };
        let (Ok(card_index), Ok(device_index)) =
            (card.trim().parse::<u32>(), device.trim().parse::<u32>())
        else {
            continue;
        };
        let pcm_name = rest.first().map(|s| s.trim()).unwrap_or("");
        let (card_id, card_name) = card_names
            .get(&card_index)
            .cloned()
            .unwrap_or_else(|| (card_index.to_string(), String::new()));
        let display_name = if pcm_name.is_empty() {
            card_name.clone()
        } else {
            pcm_name.to_string()
        };
        let lower = format!("{display_name} {card_name} {card_id}").to_ascii_lowercase();
        devices.push(DeviceInfo {
            id: format!("hw:CARD={card_id},DEV={device_index}"),
            card: card_id,
            index: Some(card_index),
            name: display_name,
            hdmi: lower.contains("hdmi"),
            loopback: lower.contains("loopback"),
            active: false,
            suffix: None,
            identity: None,
            channels: Vec::new(),
        });
    }
    devices
}

/// Mark the entry matching the configured device (`hw:0,0`, `hw:USB,0`,
/// `hw:CARD=USB,DEV=0`, `hw:CARD=USB`, any of them with a subdevice such as
/// `hw:Loopback,0,0`, …) as active. Returns true when one entry matched.
pub fn mark_active(devices: &mut [DeviceInfo], configured: &str) -> bool {
    #[cfg(windows)]
    {
        let mut found = false;
        for d in devices.iter_mut() {
            d.active = d.id == configured;
            found |= d.active;
        }
        return found;
    }
    #[allow(unreachable_code)]
    let cards = fs::read_to_string("/proc/asound/cards").unwrap_or_default();
    mark_active_in(devices, configured, &cards)
}

/// [`mark_active`] against a given `/proc/asound/cards` listing (testable).
pub fn mark_active_in(devices: &mut [DeviceInfo], configured: &str, cards: &str) -> bool {
    let index_of = parse_card_indexes(cards);
    let needle = without_subdevice(configured.trim());
    let mut found = false;
    for device in devices.iter_mut() {
        let index = index_of
            .get(&device.card.to_ascii_lowercase())
            .copied()
            .or_else(|| device.card.parse::<u32>().ok())
            .unwrap_or(u32::MAX);
        let dev = device
            .id
            .rsplit_once("DEV=")
            .and_then(|(_, n)| n.parse::<u32>().ok())
            .unwrap_or(0);
        let mut spellings = vec![
            device.id.clone(),
            format!("hw:{index},{dev}"),
            format!("hw:{},{dev}", device.card),
            format!("hw:CARD={},DEV={}", device.card, dev),
        ];
        if dev == 0 {
            spellings.push(format!("hw:{index}"));
            spellings.push(format!("hw:{}", device.card));
            spellings.push(format!("hw:CARD={}", device.card));
        }
        let active = spellings
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(&needle));
        device.active = active;
        found |= active;
    }
    found
}

/// `hw:1,0,0` → `hw:1,0`, `hw:CARD=X,DEV=0,SUBDEV=0` → `hw:CARD=X,DEV=0`:
/// a subdevice still names the same playback device.
pub(super) fn without_subdevice(device: &str) -> String {
    let Some(args) = device.strip_prefix("hw:") else {
        return device.to_string();
    };
    let mut parts: Vec<&str> = args
        .split(',')
        .filter(|p| !p.trim().to_ascii_uppercase().starts_with("SUBDEV="))
        .collect();
    if parts.len() == 3 && !parts.iter().any(|p| p.contains('=')) {
        parts.pop();
    }
    format!("hw:{}", parts.join(","))
}

/// Card index → card id, from `/proc/asound/cards`.
pub(super) fn parse_cards(text: &str) -> HashMap<u32, (String, String)> {
    let mut cards = HashMap::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        let Some((index, rest)) = trimmed.split_once(' ') else {
            continue;
        };
        let Ok(index) = index.parse::<u32>() else {
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix('[') else {
            continue;
        };
        let Some((id, rest)) = rest.split_once(']') else {
            continue;
        };
        let id = id.trim().to_string();
        if id.is_empty() {
            continue;
        }
        // `: HDA-Intel - HDA Intel PCH` → the name after the last `-`.
        let name = rest
            .trim_start()
            .strip_prefix(':')
            .unwrap_or(rest)
            .split_once('-')
            .map(|(_, name)| name.trim().to_string())
            .unwrap_or_default();
        cards.insert(index, (id, name));
    }
    cards
}

pub(super) fn parse_card_indexes(text: &str) -> HashMap<String, u32> {
    parse_cards(text)
        .into_iter()
        .map(|(index, (id, _))| (id.to_ascii_lowercase(), index))
        .collect()
}

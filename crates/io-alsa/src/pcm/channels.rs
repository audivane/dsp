//! Device channel placement: how many channels an open asks for, and where
//! each written channel lands.

use alsa::pcm::HwParams;

/// The fewest device channels that hold `channels` written channels placed
/// by `channel_map` (empty: the first ones).
pub fn min_device_channels(channels: u32, channel_map: &[u32]) -> u32 {
    channel_map
        .iter()
        .map(|&c| c.saturating_add(1))
        .max()
        .unwrap_or(0)
        .max(channels)
}

/// Why `channel_map` cannot place `channels` written channels: a length
/// other than `channels`, or a device channel used twice. `None` when it
/// can (an empty map always can).
pub fn channel_map_error(channels: u32, channel_map: &[u32]) -> Option<String> {
    if channel_map.is_empty() {
        return None;
    }
    if channel_map.len() != channels as usize {
        return Some(format!(
            "output channels {} name {} channels; the engine plays {channels}",
            map_text(channel_map),
            channel_map.len()
        ));
    }
    for (i, c) in channel_map.iter().enumerate() {
        if channel_map[..i].contains(c) {
            return Some(format!(
                "output channels {}: device channel {c} is used twice",
                map_text(channel_map)
            ));
        }
    }
    None
}

pub(super) fn map_text(channel_map: &[u32]) -> String {
    let parts: Vec<String> = channel_map.iter().map(u32::to_string).collect();
    format!("[{}]", parts.join(", "))
}
/// The channel counts of at least `min` that `hwp` holds, ascending, up
/// to [`MAX_DEVICE_CHANNELS`] (an output pair names channels below it).
pub(crate) fn channel_counts(hwp: &HwParams<'_>, min: u32) -> Vec<u32> {
    let (Ok(lo), Ok(hi)) = (hwp.get_channels_min(), hwp.get_channels_max()) else {
        return Vec::new();
    };
    (lo.max(min)..=hi.min(MAX_DEVICE_CHANNELS))
        .filter(|&c| hwp.test_channels(c).is_ok())
        .collect()
}

/// The most channels an open considers (`output_channels` name channels
/// `0..64`).
pub const MAX_DEVICE_CHANNELS: u32 = audivane_protocol::ipc::MAX_DEVICE_CHANNELS;
/// Where each of `channels` written channels lands among `device_channels`
/// (`channel_map`, empty: the first ones): `None` when the pack is the
/// plain one (as many device channels, in order).
pub(super) fn output_map(
    channels: u32,
    device_channels: u32,
    channel_map: &[u32],
) -> Option<Vec<usize>> {
    let map: Vec<usize> = if channel_map.is_empty() {
        (0..channels as usize).collect()
    } else {
        channel_map.iter().map(|&c| c as usize).collect()
    };
    let identity = device_channels == channels && map.iter().enumerate().all(|(i, &c)| i == c);
    (!identity).then_some(map)
}

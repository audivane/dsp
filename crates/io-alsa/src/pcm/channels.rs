//! Device channel placement: how many channels an open asks for, and where
//! each written channel lands.

use alsa::pcm::HwParams;

pub use audivane_io_core::output_plan::{
    MAX_DEVICE_CHANNELS, channel_map_error, map_text, min_device_channels,
};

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

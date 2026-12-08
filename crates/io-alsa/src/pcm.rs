//! Safe direct ALSA `hw:` PCM playback wrapper with zero-alloc audio-path writes.
//!
//! The pieces live in sibling modules: `config` (what to open), `channels`
//! (device channel placement), `negotiate` (the hardware-parameter steps of
//! one open), `open` (the [`OpenPcm`] entry points), `sink` (the driver's
//! output trait) and `output` (the opened [`AlsaOutput`]). The audio-path
//! sample packing is `audivane_io_core::pack`.

mod channels;
mod config;
mod negotiate;
mod open;
mod output;
mod sink;
#[cfg(test)]
mod tests;

pub use audivane_io_core::pack::{bytes_per_sample, pack_left_justified_i32, pack_mapped_i32};
pub(crate) use channels::channel_counts;
pub use channels::{MAX_DEVICE_CHANNELS, channel_map_error, min_device_channels};
pub use config::{AlsaConfig, FORMAT_PREFERENCE};
pub use negotiate::{NegotiatedParams, RatioOpen, plan_modes};
pub use open::OpenPcm;
pub use output::AlsaOutput;

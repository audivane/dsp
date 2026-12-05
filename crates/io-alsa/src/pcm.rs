//! Safe direct ALSA `hw:` PCM playback wrapper with zero-alloc audio-path writes.
//!
//! The pieces live in sibling modules: `config` (what to open), `channels`
//! (device channel placement), `negotiate` (the hardware-parameter steps of
//! one open), `open` (the [`OpenPcm`] entry points), `pack` (the
//! audio-path sample packing) and `output` (the opened [`AlsaOutput`]).

mod channels;
mod config;
mod negotiate;
mod open;
mod output;
mod pack;
#[cfg(test)]
mod tests;

pub(crate) use channels::channel_counts;
pub use channels::{MAX_DEVICE_CHANNELS, channel_map_error, min_device_channels};
pub use config::{AlsaConfig, FORMAT_PREFERENCE};
pub use negotiate::{NegotiatedParams, RatioOpen, plan_modes};
pub use open::OpenPcm;
pub use output::AlsaOutput;
pub use pack::{bytes_per_sample, pack_left_justified_i32, pack_mapped_i32};

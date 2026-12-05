//! Opening configuration: the format preference order and [`AlsaConfig`].

use audivane_protocol::SampleFormat;

use super::channels::min_device_channels;

/// Preferred format negotiation order: highest bit depth first.
pub const FORMAT_PREFERENCE: [SampleFormat; 4] = [
    SampleFormat::S32,
    SampleFormat::S24,
    SampleFormat::S24_3,
    SampleFormat::S16,
];

/// Configuration for opening an ALSA `hw:` playback PCM.
#[derive(Clone, Debug)]
pub struct AlsaConfig {
    /// ALSA PCM device string (e.g. `"hw:Loopback,0,0"`).
    pub device: String,
    /// Target output sample rate in Hz (e.g. `192_000`).
    pub rate: u32,
    /// Number of interleaved channels the caller writes (default `2`).
    pub channels: u32,
    /// The device channel each written channel plays on, 0-based (empty:
    /// the first ones, in order). The device opens at the smallest
    /// channel count it supports that holds them; its other channels get
    /// exact zeros ([`crate::pcm::AlsaOutput::write_i32_interleaved`]).
    pub channel_map: Vec<u32>,
    /// Desired period size in output frames.
    pub period_frames: u32,
    /// Desired buffer size as a multiple of `period_frames` (e.g. `3` or `4`).
    pub buffer_periods: u32,
    /// Optional preferred sample format. If `None`, negotiates in order
    /// `S32_LE -> S24_LE -> S24_3LE -> S16_LE`.
    pub preferred_format: Option<SampleFormat>,
    /// When `true` and `preferred_format` is `Some(_)`, fail instead of
    /// falling back to other formats.
    pub strict_format: bool,
    /// Open the PCM in non-blocking mode (`true` recommended for poll/event loops).
    pub nonblock: bool,
}

impl Default for AlsaConfig {
    fn default() -> Self {
        Self {
            device: "hw:Loopback,0,0".to_string(),
            rate: 48_000,
            channels: 2,
            channel_map: Vec::new(),
            period_frames: 1024,
            buffer_periods: 3,
            preferred_format: None,
            strict_format: false,
            nonblock: true,
        }
    }
}

impl AlsaConfig {
    /// The fewest device channels the open needs: [`Self::channels`], or
    /// more for a [`Self::channel_map`] reaching past them.
    pub fn min_device_channels(&self) -> u32 {
        min_device_channels(self.channels, &self.channel_map)
    }
}

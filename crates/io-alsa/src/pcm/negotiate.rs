//! The hardware-parameter steps of one open: format, channel count and rate
//! negotiation, the ladder walks that retry them, and what an open took.

use alsa::ValueOr;
use alsa::pcm::{Access, HwParams, PCM, TstampType};
use audivane_protocol::RateRatio;
use audivane_protocol::SampleFormat;
use audivane_protocol::ipc::DeviceCapabilities;

use crate::caps::{describe_pcm, plan_open, to_alsa_format};
use crate::error::{AlsaError, Result};

use super::channels::{channel_counts, channel_map_error, map_text};
use super::config::AlsaConfig;

/// Hardware/software parameters actually negotiated with the ALSA driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NegotiatedParams {
    pub format: SampleFormat,
    pub rate: u32,
    /// Channels the caller writes per frame ([`AlsaConfig::channels`]).
    pub channels: u32,
    /// Channels the device opened at: [`Self::channels`], or more when it
    /// has no mode with that few or a channel map reaches past them.
    pub device_channels: u32,
    /// The most channels the device takes (0 when unknown).
    pub device_channels_max: u32,
    pub period_frames: u32,
    pub buffer_frames: u32,
}
/// Plan an open from the probe: the narrowest mode of at least
/// `min_channels` channels where [`plan_open`] finds a ratio of `ladder`
/// and one of `formats`, wider ones only when it finds none; `Ok` holds
/// that mode as a view (`channels`, `rates`). `None` when the probe has no
/// usable mode for the pair (the open goes blind); `Err` the narrowest
/// mode's refusal.
pub fn plan_modes(
    caps: &DeviceCapabilities,
    min_channels: u32,
    source_rate: u32,
    ladder: &[RateRatio],
    formats: &[SampleFormat],
) -> Option<Result<(DeviceCapabilities, RateRatio, SampleFormat)>> {
    let mut first = None;
    for m in caps
        .modes_for(min_channels)
        .into_iter()
        .filter(|m| !m.rates.is_empty())
    {
        let view = DeviceCapabilities {
            channels: m.channels,
            rates: m.rates,
            ..caps.clone()
        };
        match plan_open(&view, source_rate, ladder, formats) {
            Ok((ratio, format)) => return Some(Ok((view, ratio, format))),
            Err(e) => {
                first.get_or_insert(e);
            }
        }
    }
    first.map(Err)
}
/// [`walk_ladder`] at each of `counts` in turn: the next (wider) count
/// only when every ladder entry at the narrower one was refused for good
/// (no transient failure). The refused and transient entries are the ones
/// at the count that opened (or the last one tried).
#[allow(clippy::type_complexity)]
pub(super) fn walk_counts_ladder<T>(
    counts: &[u32],
    ladder: &[RateRatio],
    source_rate: u32,
    mut attempt: impl FnMut(u32, RateRatio) -> Result<T>,
) -> (
    std::result::Result<(RateRatio, T), Option<AlsaError>>,
    Vec<RateRatio>,
    Vec<RateRatio>,
) {
    let mut first_err: Option<AlsaError> = None;
    let mut last = (Vec::new(), Vec::new());
    for &c in counts {
        let (taken, refused, transient) = walk_ladder(ladder, source_rate, |r| attempt(c, r));
        match taken {
            Ok(v) => return (Ok(v), refused, transient),
            Err(e) => {
                let stop = !transient.is_empty();
                if first_err.is_none() {
                    first_err = e;
                }
                last = (refused, transient);
                if stop {
                    break;
                }
            }
        }
    }
    (Err(first_err), last.0, last.1)
}
/// Try the `ladder` entries in order with `attempt` until one opens. A
/// failed entry is `refused` only for a confirmed capability rejection
/// ([`AlsaError::is_capability`]); any other failure (busy, gone during a
/// hot-plug, an I/O error) is `transient`. `Err` carries the last error.
#[allow(clippy::type_complexity)]
fn walk_ladder<T>(
    ladder: &[RateRatio],
    source_rate: u32,
    mut attempt: impl FnMut(RateRatio) -> Result<T>,
) -> (
    std::result::Result<(RateRatio, T), Option<AlsaError>>,
    Vec<RateRatio>,
    Vec<RateRatio>,
) {
    let mut last_err = None;
    let (mut refused, mut transient) = (Vec::new(), Vec::new());
    for &ratio in ladder {
        if ratio.output_rate(source_rate).is_none() {
            continue;
        }
        match attempt(ratio) {
            Ok(v) => return (Ok((ratio, v)), refused, transient),
            Err(e) => {
                if e.is_capability() {
                    refused.push(ratio);
                } else {
                    transient.push(ratio);
                }
                last_err = Some(e);
            }
        }
    }
    (Err(last_err), refused, transient)
}
/// What an open with a ratio ladder took, and what a blind open (no probe)
/// saw fail before it: `refused` for a capability error (a parameter the
/// device does not support), `transient` for anything a later attempt may
/// get past ([`AlsaError::is_capability`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RatioOpen {
    pub ratio: RateRatio,
    pub refused: Vec<RateRatio>,
    pub transient: Vec<RateRatio>,
}

impl RatioOpen {
    /// An open at `ratio` that saw nothing fail.
    pub fn at(ratio: RateRatio) -> Self {
        Self {
            ratio,
            ..Self::default()
        }
    }
}
/// The hardware-parameter steps of one open attempt, over a fresh
/// configuration space per format candidate ([`choose_format`]): the real
/// device ([`PcmSpace`]) or, in tests, a scripted one.
pub(super) trait HwSpace {
    fn begin(&mut self) -> std::result::Result<(), alsa::Error>;
    fn set_access(&mut self) -> std::result::Result<(), alsa::Error>;
    fn set_format(&mut self, format: SampleFormat) -> std::result::Result<(), alsa::Error>;
    /// The channel counts of at least `min` the device takes with
    /// interleaved access (any format or rate), ascending.
    fn channel_counts(&mut self, min: u32) -> std::result::Result<Vec<u32>, alsa::Error>;
    fn set_channels(&mut self, channels: u32) -> std::result::Result<(), alsa::Error>;
    /// Sets the rate (nearest) and returns the rate the space holds.
    fn set_rate(&mut self, rate: u32) -> std::result::Result<u32, alsa::Error>;
    fn set_period_and_buffer(
        &mut self,
        period_frames: u32,
        periods: u32,
    ) -> std::result::Result<(), alsa::Error>;
    fn install(&mut self) -> std::result::Result<(), alsa::Error>;
}

struct PcmSpace<'a> {
    pcm: &'a PCM,
    hwp: Option<HwParams<'a>>,
}

impl PcmSpace<'_> {
    fn hwp(&self) -> std::result::Result<&HwParams<'_>, alsa::Error> {
        self.hwp
            .as_ref()
            .ok_or_else(|| alsa::Error::new("snd_pcm_hw_params_any", libc::EBADFD))
    }
}

impl HwSpace for PcmSpace<'_> {
    fn begin(&mut self) -> std::result::Result<(), alsa::Error> {
        let hwp = HwParams::any(self.pcm)?;
        let _ = hwp.set_rate_resample(false);
        self.hwp = Some(hwp);
        Ok(())
    }
    fn set_access(&mut self) -> std::result::Result<(), alsa::Error> {
        self.hwp()?.set_access(Access::RWInterleaved)
    }
    fn set_format(&mut self, format: SampleFormat) -> std::result::Result<(), alsa::Error> {
        self.hwp()?.set_format(to_alsa_format(format))
    }
    fn channel_counts(&mut self, min: u32) -> std::result::Result<Vec<u32>, alsa::Error> {
        self.begin()?;
        self.set_access()?;
        Ok(channel_counts(self.hwp()?, min))
    }
    fn set_channels(&mut self, channels: u32) -> std::result::Result<(), alsa::Error> {
        self.hwp()?.set_channels(channels)
    }
    fn set_rate(&mut self, rate: u32) -> std::result::Result<u32, alsa::Error> {
        let hwp = self.hwp()?;
        hwp.set_rate(rate, ValueOr::Nearest)?;
        hwp.get_rate()
    }
    fn set_period_and_buffer(
        &mut self,
        period_frames: u32,
        periods: u32,
    ) -> std::result::Result<(), alsa::Error> {
        let hwp = self.hwp()?;
        let period = hwp.set_period_size_near(period_frames as _, ValueOr::Nearest)?;
        let desired_buf = (period as u32).saturating_mul(periods.max(2));
        hwp.set_buffer_size_near(desired_buf as _)?;
        Ok(())
    }
    fn install(&mut self) -> std::result::Result<(), alsa::Error> {
        self.pcm.hw_params(self.hwp()?)
    }
}
/// A step's error: `Ok(true)` when the device rejects the value (`EINVAL`,
/// the value is outside its configuration space: a capability), the error
/// itself otherwise (busy, gone during a hot-plug, an I/O error: typed,
/// never reported as unsupported).
pub(super) fn rejected(e: alsa::Error) -> Result<bool> {
    if e.errno().abs() == libc::EINVAL {
        Ok(true)
    } else {
        Err(AlsaError::Alsa(e))
    }
}

/// The first of `candidate_formats` the device takes at `channels`
/// channels with the rest of `config`. Only a confirmed capability
/// rejection of every candidate becomes [`AlsaError::Unsupported`] (naming
/// the parameter); any other error from a setter or the install step is
/// returned as it is, so a ladder never records it as a rate the device
/// cannot play.
pub(super) fn choose_format(
    space: &mut impl HwSpace,
    device: &str,
    config: &AlsaConfig,
    candidate_formats: &[SampleFormat],
    channels: u32,
    supported: impl FnOnce() -> String,
) -> Result<SampleFormat> {
    // Why each candidate failed, so the error names the parameter.
    let mut access_rejected = false;
    let mut format_rejected: Vec<SampleFormat> = Vec::new();
    let mut channels_rejected = false;
    let mut rate_rejected: Vec<SampleFormat> = Vec::new();
    let mut install_err: Option<String> = None;

    for &fmt in candidate_formats {
        space.begin().map_err(AlsaError::Alsa)?;
        if let Err(e) = space.set_access() {
            rejected(e)?;
            access_rejected = true;
            break;
        }
        if let Err(e) = space.set_format(fmt) {
            rejected(e)?;
            format_rejected.push(fmt);
            continue;
        }
        if let Err(e) = space.set_channels(channels) {
            rejected(e)?;
            channels_rejected = true;
            continue;
        }
        match space.set_rate(config.rate) {
            Ok(rate) if rate == config.rate => {}
            Ok(_) => {
                rate_rejected.push(fmt);
                continue;
            }
            Err(e) => {
                rejected(e)?;
                rate_rejected.push(fmt);
                continue;
            }
        }
        if let Err(e) = space.set_period_and_buffer(config.period_frames, config.buffer_periods) {
            rejected(e)?;
            install_err = Some("period or buffer size not supported".into());
            continue;
        }
        match space.install() {
            Ok(()) => return Ok(fmt),
            Err(e) => {
                let text = e.to_string();
                rejected(e)?;
                install_err = Some(text);
            }
        }
    }

    let names = |v: &[SampleFormat]| v.iter().map(|f| f.name()).collect::<Vec<_>>().join(", ");
    let rejected = if access_rejected {
        "interleaved read/write access".to_string()
    } else if !rate_rejected.is_empty() {
        format!(
            "rate {} Hz (with {channels} channels, format {})",
            config.rate,
            names(&rate_rejected)
        )
    } else if channels_rejected {
        format!("{channels} channels")
    } else if format_rejected.len() == candidate_formats.len() {
        format!("sample format {}", names(&format_rejected))
    } else if let Some(e) = install_err {
        format!(
            "{} Hz, {channels} channels with the requested buffer ({e})",
            config.rate
        )
    } else {
        format!("{} Hz, {channels} channels", config.rate)
    };
    Err(AlsaError::Unsupported {
        device: device.to_string(),
        rejected,
        supported: supported(),
    })
}
/// The channel counts an open for `config` tries, narrowest first: every
/// count the device takes that holds the channel map. None (a mono device,
/// a pair past the device's channels) or an invalid map: refused.
pub(super) fn open_counts(pcm: &PCM, device: &str, config: &AlsaConfig) -> Result<Vec<u32>> {
    if let Some(why) = channel_map_error(config.channels, &config.channel_map) {
        return Err(AlsaError::Unsupported {
            device: device.to_string(),
            rejected: why,
            supported: describe_pcm(pcm),
        });
    }
    let min = config.min_device_channels();
    let counts = match (PcmSpace { pcm, hwp: None }).channel_counts(min) {
        Ok(c) => c,
        Err(e) if e.errno().abs() == libc::EINVAL => Vec::new(),
        Err(e) => return Err(AlsaError::Alsa(e)),
    };
    if counts.is_empty() {
        let rejected = if config.channel_map.is_empty() {
            format!("{min} or more channels")
        } else {
            format!(
                "{min} or more channels (output channels {})",
                map_text(&config.channel_map)
            )
        };
        return Err(AlsaError::Unsupported {
            device: device.to_string(),
            rejected,
            supported: describe_pcm(pcm),
        });
    }
    Ok(counts)
}

/// Try `counts` narrowest first: a wider count only once every narrower
/// one was refused for good ([`AlsaError::is_capability`]); any other
/// error ends the walk. `Err` is the narrowest count's refusal (or the
/// error that ended it).
pub(super) fn walk_counts<T>(
    counts: &[u32],
    mut attempt: impl FnMut(u32) -> Result<T>,
) -> Result<T> {
    let mut first: Option<AlsaError> = None;
    for &c in counts {
        match attempt(c) {
            Ok(v) => return Ok(v),
            Err(e) if e.is_capability() => {
                first.get_or_insert(e);
            }
            Err(e) => return Err(e),
        }
    }
    Err(first.unwrap_or(AlsaError::Interrupted))
}
pub(super) fn negotiate_params(
    pcm: &PCM,
    device: &str,
    config: &AlsaConfig,
    candidate_formats: &[SampleFormat],
    channels: u32,
) -> Result<NegotiatedParams> {
    let device_channels_max = HwParams::any(pcm)
        .and_then(|h| h.get_channels_max())
        .unwrap_or(0);
    let format = choose_format(
        &mut PcmSpace { pcm, hwp: None },
        device,
        config,
        candidate_formats,
        channels,
        || describe_pcm(pcm),
    )?;

    let hwp = pcm.hw_params_current()?;
    let rate = hwp.get_rate()?;
    let device_channels = hwp.get_channels()?;
    let period_frames = hwp.get_period_size()? as u32;
    let buffer_frames = hwp.get_buffer_size()? as u32;

    let swp = pcm.sw_params_current()?;
    swp.set_avail_min(period_frames as _)?;
    // Disable auto-start during prefill so we start manually after prefilling the buffer.
    let boundary = swp.get_boundary()?;
    swp.set_start_threshold(boundary)?;
    let _ = swp.set_tstamp_mode(true);
    let _ = swp.set_tstamp_type(TstampType::MonotonicRaw);
    pcm.sw_params(&swp)?;

    Ok(NegotiatedParams {
        format,
        rate,
        channels: config.channels,
        device_channels,
        device_channels_max,
        period_frames,
        buffer_frames,
    })
}

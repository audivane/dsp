//! Device capability probing and the pure decisions built on it.
//!
//! The probe runs on an opened but not yet configured PCM handle (the one the
//! engine is about to configure), so it works while the engine holds the
//! device and never needs a second handle. It only uses `HwParams::any` plus
//! refine/test calls on a private parameter set: nothing is installed with
//! `snd_pcm_hw_params`, so the device is left unconfigured.

use crate::error::{AlsaError, Result};
use alsa::PCM;
use alsa::pcm::{Access, Format, HwParams};
use audivane_protocol::SampleFormat;
use audivane_protocol::ipc::{ChannelMode, DeviceCapabilities, FormatCapability, RateCapability};

pub use audivane_io_core::output_plan::{PROBE_FORMATS, plan_open, probe_rates, ratio_ladder};

/// Probe `pcm` (opened, not configured) for every rate in `rates` with
/// RW-interleaved access, per format, at every channel count of at least
/// `min_channels` (the engine's) the device takes: one
/// [`audivane_protocol::ipc::ChannelMode`] each, in
/// [`DeviceCapabilities::modes`]. `channels` and `rates` are the narrowest
/// mode that plays anything; [`DeviceCapabilities::for_output`] picks the
/// one for an output pair and the configured formats. A device with no
/// such count reports `min_channels` and no rates.
pub fn probe_pcm(
    pcm: &PCM,
    device: &str,
    min_channels: u32,
    rates: &[u32],
) -> Result<DeviceCapabilities> {
    let base = HwParams::any(pcm)?;
    let _ = base.set_rate_resample(false);
    // Unfiltered support, before the channel count and rate list narrow it:
    // error messages say what the device does take.
    let channels_min = base.get_channels_min().unwrap_or(0);
    let channels_max = base.get_channels_max().unwrap_or(0);
    let (rate_min, rate_max) = rate_bounds(&base);
    let native_formats: Vec<SampleFormat> = PROBE_FORMATS
        .into_iter()
        .filter(|f| base.test_format(to_alsa_format(*f)).is_ok())
        .collect();
    if base.set_access(Access::RWInterleaved).is_err() {
        return Err(AlsaError::Unsupported {
            device: device.to_string(),
            rejected: "interleaved read/write access".into(),
            supported: "only mmap or non-interleaved access".into(),
        });
    }
    let codec_bits = crate::reserve::card_index_from_device(device)
        .ok()
        .and_then(hda_codec_bits);
    let modes: Vec<ChannelMode> = crate::pcm::channel_counts(&base, min_channels)
        .into_iter()
        .map(|channels| ChannelMode {
            channels,
            rates: probe_mode(pcm, &base, channels, rates, codec_bits),
        })
        .collect();
    let caps = DeviceCapabilities {
        device: device.to_string(),
        channels: min_channels,
        channels_min,
        channels_max,
        rates: Vec::new(),
        rate_min,
        rate_max,
        formats: native_formats,
        modes,
    };
    Ok(caps.for_output(min_channels, &[]))
}

/// The usable (rate, format) pairs at `channels` channels.
fn probe_mode(
    pcm: &PCM,
    base: &HwParams<'_>,
    channels: u32,
    rates: &[u32],
    codec_bits: Option<u32>,
) -> Vec<RateCapability> {
    let mut per_rate: Vec<RateCapability> = rates
        .iter()
        .map(|&rate| RateCapability {
            rate,
            formats: Vec::new(),
        })
        .collect();
    for fmt in PROBE_FORMATS {
        let afmt = to_alsa_format(fmt);
        if base.test_format(afmt).is_err() {
            continue;
        }
        let with_fmt = base.clone();
        if with_fmt.set_format(afmt).is_err() || with_fmt.set_channels(channels).is_err() {
            continue;
        }
        for cap in &mut per_rate {
            if with_fmt.test_rate(cap.rate).is_err() {
                continue;
            }
            let exact = with_fmt.clone();
            if exact.set_rate(cap.rate, alsa::ValueOr::Nearest).is_err()
                || exact.get_rate().ok() != Some(cap.rate)
            {
                continue;
            }
            cap.formats.push(FormatCapability {
                format: fmt,
                sbits: hw_params_sbits(pcm, &exact),
            });
        }
    }
    per_rate.retain(|r| !r.formats.is_empty());
    if let Some(bits) = codec_bits {
        cap_sbits(&mut per_rate, bits);
    }
    per_rate
}

/// Bits the converter of an HD-Audio card resolves, from the codecs' own
/// report (`/proc/asound/cardN/codec#M`, "Default PCM" bits). Recent kernels
/// report HD-Audio S32 as using all 32 bits (subformat `MSBITS_MAX`) even
/// when the codec lists 16, 20 and 24 only. `None` for other cards.
fn hda_codec_bits(card: u32) -> Option<u32> {
    let dir = std::fs::read_dir(format!("/proc/asound/card{card}")).ok()?;
    dir.filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("codec#"))
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .filter_map(|text| codec_default_pcm_bits(&text))
        .max()
}

/// Highest sample width in the "Default PCM" block of a codec proc file:
/// `bits [0xe]: 16 20 24` gives 24.
fn codec_default_pcm_bits(text: &str) -> Option<u32> {
    let mut lines = text.lines().skip_while(|l| l.trim() != "Default PCM:");
    lines.next()?;
    lines
        .take_while(|l| l.starts_with(char::is_whitespace))
        .find_map(|l| l.trim().strip_prefix("bits ["))
        .and_then(|rest| rest.split_once(':'))
        .and_then(|(_, list)| list.split_whitespace().filter_map(|b| b.parse().ok()).max())
}

/// Cap every format's significant bits at `bits` (what the converter
/// resolves), keeping narrower formats as they are.
fn cap_sbits(per_rate: &mut [RateCapability], bits: u32) {
    for f in per_rate.iter_mut().flat_map(|r| r.formats.iter_mut()) {
        let width = f.sbits.unwrap_or_else(|| f.format.bits());
        f.sbits = Some(width.min(bits));
    }
}

/// Closed rate range of `hwp`. The `alsa` crate drops the open/closed
/// direction ALSA reports, so a fixed 48000 Hz device can read as
/// `48000..48001`: step an end that does not test as supported inwards.
fn rate_bounds(hwp: &HwParams<'_>) -> (u32, u32) {
    let mut min = hwp.get_rate_min().unwrap_or(0);
    let mut max = hwp.get_rate_max().unwrap_or(0);
    if max > min && hwp.test_rate(max).is_err() {
        max -= 1;
    }
    if max > min && hwp.test_rate(min).is_err() {
        min += 1;
    }
    (min, max)
}

/// What the device accepts overall, for an error message when no probe
/// result is at hand: rate range, formats, channel range.
pub(crate) fn describe_pcm(pcm: &PCM) -> String {
    let Ok(hwp) = HwParams::any(pcm) else {
        return "unknown (hw_params query failed)".into();
    };
    let _ = hwp.set_rate_resample(false);
    let (rmin, rmax) = rate_bounds(&hwp);
    let cmin = hwp.get_channels_min().unwrap_or(0);
    let cmax = hwp.get_channels_max().unwrap_or(0);
    let formats: Vec<&str> = PROBE_FORMATS
        .iter()
        .filter(|f| hwp.test_format(to_alsa_format(**f)).is_ok())
        .map(|f| f.name())
        .collect();
    let rates = if rmin == rmax {
        format!("rate {rmin} Hz")
    } else {
        format!("rates {rmin}-{rmax} Hz")
    };
    let formats = if formats.is_empty() {
        "none of S16/S24/S24_3/S32".to_string()
    } else {
        formats.join(", ")
    };
    let channels = if cmin == cmax {
        format!("{cmin}")
    } else {
        format!("{cmin}-{cmax}")
    };
    format!("{rates}; formats {formats}; channels {channels}")
}

pub(crate) fn to_alsa_format(fmt: SampleFormat) -> Format {
    match fmt {
        SampleFormat::S16 => Format::S16LE,
        SampleFormat::S24 => Format::S24LE,
        SampleFormat::S24_3 => Format::S243LE,
        SampleFormat::S32 => Format::S32LE,
    }
}

/// `snd_pcm_hw_params_get_sbits` for a parameter set with a single format.
///
/// The `alsa` crate does not wrap it and keeps the raw pointer private.
/// `HwParams` is two pointer-sized words: the `snd_pcm_hw_params_t *` and the
/// `&PCM` it was made from. We know the second (it is `pcm`'s address), so
/// the other word is the parameter pointer, whatever the field order. If the
/// layout ever stops matching, we report no sbits instead of guessing.
fn hw_params_sbits(pcm: &PCM, hwp: &HwParams<'_>) -> Option<u32> {
    const WORDS: usize = 2;
    if std::mem::size_of::<HwParams<'_>>() != WORDS * std::mem::size_of::<usize>() {
        return None;
    }
    // Safety: copies the bytes of a live value out as plain integers.
    let words: [usize; WORDS] = unsafe { std::mem::transmute_copy(hwp) };
    let pcm_addr = pcm as *const PCM as usize;
    let params = match (words[0] == pcm_addr, words[1] == pcm_addr) {
        (true, false) => words[1],
        (false, true) => words[0],
        _ => return None,
    };
    if params == 0 {
        return None;
    }
    // Safety: `params` is the live `snd_pcm_hw_params_t` owned by `hwp`;
    // get_sbits only reads it.
    let v = unsafe {
        alsa_sys::snd_pcm_hw_params_get_sbits(params as *const alsa_sys::snd_pcm_hw_params_t)
    };
    (v > 0).then_some(v as u32)
}

//! The pure half of an exclusive-mode open: how an engine
//! [`SampleFormat`] looks on the WASAPI wire, the packing into it, the
//! period arithmetic in 100 ns units, the probe built from a support
//! test, the open plan and the ladder walk. No Windows calls, so it is
//! tested on every platform.

use audivane_io_core::output_plan::{MAX_DEVICE_CHANNELS, Unsupported, plan_open};
use audivane_io_core::pack::{pack_left_justified_i32, pack_mapped_i32};
use audivane_protocol::ipc::{ChannelMode, DeviceCapabilities, FormatCapability, RateCapability};
use audivane_protocol::{RateRatio, SampleFormat};

pub use audivane_io_core::output_plan::{FORMAT_PREFERENCE, RatioOpen, ratio_ladder};

/// `WAVEFORMATEX::wFormatTag` of a `WAVEFORMATEXTENSIBLE`.
pub const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
/// `WAVEFORMATEX::wFormatTag` of plain integer PCM.
pub const WAVE_FORMAT_PCM: u16 = 1;
/// `cbSize` of a `WAVEFORMATEXTENSIBLE`: the bytes after `WAVEFORMATEX`.
pub const EXTENSIBLE_EXTRA_BYTES: u16 = 22;
/// `KSDATAFORMAT_SUBTYPE_PCM` as a 128-bit GUID value.
pub const SUBTYPE_PCM: u128 = 0x0000_0001_0000_0010_8000_00aa_0038_9b71;
/// `SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT`.
pub const SPEAKERS_STEREO: u32 = 0x3;
/// `SPEAKER_FRONT_CENTER`.
pub const SPEAKERS_MONO: u32 = 0x4;
/// 100 ns units (`REFERENCE_TIME`) per second.
pub const HNS_PER_SEC: u64 = 10_000_000;

/// Formats the probe tests, in the order it reports them.
pub const PROBE_FORMATS: [SampleFormat; 4] = audivane_io_core::output_plan::PROBE_FORMATS;

/// One sample on the wire: container width and the bits that carry
/// signal. Windows left-justifies the valid bits in the container (the
/// low `container - valid` bits are zero), unlike ALSA `S24_LE`, which
/// right-justifies them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WireFormat {
    pub container_bits: u16,
    pub valid_bits: u16,
}

impl WireFormat {
    pub const fn bytes(self) -> usize {
        self.container_bits as usize / 8
    }
}

/// The wire layout of an engine format: `S32` is 32/32, `S24` a 32-bit
/// container with 24 valid bits, `S24_3` packed 24/24, `S16` 16/16.
pub const fn wire_format(fmt: SampleFormat) -> WireFormat {
    let (container_bits, valid_bits) = match fmt {
        SampleFormat::S32 => (32, 32),
        SampleFormat::S24 => (32, 24),
        SampleFormat::S24_3 => (24, 24),
        SampleFormat::S16 => (16, 16),
    };
    WireFormat {
        container_bits,
        valid_bits,
    }
}

/// The engine format for a wire layout (`None` for one the engine does
/// not write, such as 32 with 20 valid bits).
pub fn sample_format(container_bits: u16, valid_bits: u16) -> Option<SampleFormat> {
    PROBE_FORMATS.into_iter().find(|&f| {
        let w = wire_format(f);
        w.container_bits == container_bits && w.valid_bits == valid_bits
    })
}

/// Bytes per sample on the wire.
pub const fn bytes_per_sample(fmt: SampleFormat) -> usize {
    wire_format(fmt).bytes()
}

/// The fields of a PCM `WAVEFORMATEXTENSIBLE`, without the Windows type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaveFormat {
    pub channels: u16,
    pub rate: u32,
    pub container_bits: u16,
    pub valid_bits: u16,
    pub channel_mask: u32,
}

impl WaveFormat {
    pub fn new(fmt: SampleFormat, rate: u32, channels: u32, channel_mask: u32) -> Self {
        let w = wire_format(fmt);
        Self {
            channels: channels as u16,
            rate,
            container_bits: w.container_bits,
            valid_bits: w.valid_bits,
            channel_mask,
        }
    }

    /// Bytes per frame (`nBlockAlign`).
    pub fn block_align(&self) -> u16 {
        self.channels * self.container_bits / 8
    }

    /// `nAvgBytesPerSec`.
    pub fn avg_bytes_per_sec(&self) -> u32 {
        self.rate * u32::from(self.block_align())
    }

    pub fn sample_format(&self) -> Option<SampleFormat> {
        sample_format(self.container_bits, self.valid_bits)
    }

    /// Whether the format also has a plain `WAVEFORMATEX` (`WAVE_FORMAT_PCM`)
    /// form: mono or stereo, every container bit valid. Some drivers take
    /// these only in that form, so a probe or open whose extensible form
    /// is refused tries it too.
    pub fn has_plain_form(&self) -> bool {
        self.channels <= 2 && self.valid_bits == self.container_bits
    }
}

/// The speaker mask for an open at `channels`: front left and right for
/// stereo, front center for mono, the device's own mask when the count is
/// the device's (`device`: its channel count and mask), else none (0, a
/// direct-out layout, which exclusive-mode drivers accept for raw channel
/// counts).
pub fn channel_mask(channels: u32, device: Option<(u32, u32)>) -> u32 {
    match (channels, device) {
        (1, _) => SPEAKERS_MONO,
        (2, _) => SPEAKERS_STEREO,
        (c, Some((dc, mask))) if c == dc => mask,
        _ => 0,
    }
}

/// Pack interleaved left-justified `samples` (`channels` per frame) into
/// `dst` in the wire layout of `fmt`. `map` places sample `i` of a frame on
/// device channel `map[i]` of `device_channels` (the others get exact
/// zeros); `None` packs the frames as they are. Returns the bytes written.
/// Allocation-free (the render path).
///
/// `S24` keeps the top 24 bits in place and zeros the low byte (Windows
/// 32/24 is left-justified); the other formats use the ALSA packers, whose
/// layouts match Windows for 32/32, packed 24 and 16.
#[inline]
pub fn pack(
    fmt: SampleFormat,
    samples: &[i32],
    map: Option<&[usize]>,
    device_channels: usize,
    dst: &mut [u8],
) -> usize {
    if fmt == SampleFormat::S24 {
        return pack_left_justified_24in32(samples, map, device_channels, dst);
    }
    match map {
        None => pack_left_justified_i32(fmt, samples, dst),
        Some(m) => pack_mapped_i32(fmt, samples, m, device_channels, dst),
    }
}

/// 32-bit containers with 24 valid bits, left-justified.
fn pack_left_justified_24in32(
    samples: &[i32],
    map: Option<&[usize]>,
    device_channels: usize,
    dst: &mut [u8],
) -> usize {
    const MASK: i32 = !0xFF;
    match map {
        None => {
            for (s, out) in samples.iter().zip(dst.as_chunks_mut::<4>().0) {
                *out = (s & MASK).to_le_bytes();
            }
            samples.len() * 4
        }
        Some(m) => {
            let ch = m.len().max(1);
            let frame_bytes = device_channels * 4;
            let n_bytes = samples.len() / ch * frame_bytes;
            dst[..n_bytes].fill(0);
            for (frame, out) in samples
                .chunks_exact(ch)
                .zip(dst[..n_bytes].chunks_exact_mut(frame_bytes))
            {
                for (&s, &slot) in frame.iter().zip(m) {
                    out[slot * 4..slot * 4 + 4].copy_from_slice(&(s & MASK).to_le_bytes());
                }
            }
            n_bytes
        }
    }
}

/// Where each of `channels` written channels lands among
/// `device_channels` (`channel_map`, empty: the first ones). `None` when
/// the pack is the plain one (as many device channels, in order).
pub fn output_map(channels: u32, device_channels: u32, channel_map: &[u32]) -> Option<Vec<usize>> {
    let map: Vec<usize> = if channel_map.is_empty() {
        (0..channels as usize).collect()
    } else {
        channel_map.iter().map(|&c| c as usize).collect()
    };
    let identity = device_channels == channels && map.iter().enumerate().all(|(i, &c)| i == c);
    (!identity).then_some(map)
}

/// `frames` at `rate` in 100 ns units, rounded to nearest (the rounding
/// the WASAPI samples use for the aligned-buffer retry).
pub fn frames_to_hns(frames: u32, rate: u32) -> i64 {
    let rate = u64::from(rate.max(1));
    ((u64::from(frames) * HNS_PER_SEC + rate / 2) / rate) as i64
}

/// `hns` 100 ns units at `rate` in frames, rounded to nearest.
pub fn hns_to_frames(hns: i64, rate: u32) -> u32 {
    let hns = hns.max(0) as u64;
    ((hns * u64::from(rate) + HNS_PER_SEC / 2) / HNS_PER_SEC) as u32
}

/// The periodicity to ask for: `period_frames` at `rate`, no shorter than
/// the device minimum `min_hns` (`GetDevicePeriod`).
pub fn period_hns(period_frames: u32, rate: u32, min_hns: i64) -> i64 {
    frames_to_hns(period_frames.max(1), rate).max(min_hns)
}

/// The period of an open at `ratio` for a graph quantum: `quantum *
/// ratio` output frames, rounded (as the ALSA open does), or `fallback`
/// below a 32-frame quantum.
pub fn scaled_period(quantum: u32, ratio: RateRatio, fallback: u32) -> u32 {
    if quantum < 32 {
        return fallback;
    }
    let num = u64::from(quantum) * u64::from(ratio.up);
    let den = u64::from(ratio.down.max(1));
    ((num + den / 2) / den).max(32) as u32
}

/// The channel counts an open tries, ascending: the fewest that hold the
/// written channels, and the device's own count when it is wider.
pub fn channel_counts(min_channels: u32, device_channels: Option<u32>) -> Vec<u32> {
    let mut counts = vec![min_channels];
    if let Some(dc) = device_channels
        && dc > min_channels
        && dc <= MAX_DEVICE_CHANNELS
    {
        counts.push(dc);
    }
    counts
}

/// Build the probe result for `device` from a support test: one
/// [`ChannelMode`] per count of `counts` (ascending), each with the
/// (rate, format) pairs `supports(channels, rate, format)` accepts. The
/// view is the narrowest mode that plays anything
/// ([`DeviceCapabilities::for_output`]).
pub fn build_caps(
    device: &str,
    counts: &[u32],
    rates: &[u32],
    mut supports: impl FnMut(u32, u32, SampleFormat) -> bool,
) -> DeviceCapabilities {
    let modes: Vec<ChannelMode> = counts
        .iter()
        .map(|&channels| ChannelMode {
            channels,
            rates: rates
                .iter()
                .map(|&rate| RateCapability {
                    rate,
                    formats: PROBE_FORMATS
                        .into_iter()
                        .filter(|&f| supports(channels, rate, f))
                        .map(|format| FormatCapability {
                            format,
                            sbits: Some(u32::from(wire_format(format).valid_bits)),
                        })
                        .collect(),
                })
                .filter(|r| !r.formats.is_empty())
                .collect(),
        })
        .collect();
    let all = || modes.iter().flat_map(|m| m.rates.iter());
    let rate_min = all().map(|r| r.rate).min().unwrap_or(0);
    let rate_max = all().map(|r| r.rate).max().unwrap_or(0);
    let formats = PROBE_FORMATS
        .into_iter()
        .filter(|&f| all().any(|r| r.formats.iter().any(|c| c.format == f)))
        .collect();
    let min = counts.first().copied().unwrap_or(2);
    let caps = DeviceCapabilities {
        device: device.to_string(),
        channels: min,
        channels_min: min,
        channels_max: counts.last().copied().unwrap_or(min),
        rates: Vec::new(),
        rate_min,
        rate_max,
        formats,
        modes,
    };
    caps.for_output(min, &[])
}

/// Plan an open from the probe: the narrowest mode of at least
/// `min_channels` where [`plan_open`] finds a ratio of `ladder` and one of
/// `formats`, wider ones only when it finds none. `None` when the probe
/// has no usable mode (the open goes blind); `Err` the narrowest mode's
/// refusal.
pub fn plan_modes(
    caps: &DeviceCapabilities,
    min_channels: u32,
    source_rate: u32,
    ladder: &[RateRatio],
    formats: &[SampleFormat],
) -> Option<Result<(DeviceCapabilities, RateRatio, SampleFormat), Unsupported>> {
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

/// The formats an open tries: `preferred` first, then (unless `strict`)
/// the rest of [`FORMAT_PREFERENCE`].
pub fn candidate_formats(preferred: Option<SampleFormat>, strict: bool) -> Vec<SampleFormat> {
    match preferred {
        Some(p) if strict => vec![p],
        Some(p) => std::iter::once(p)
            .chain(FORMAT_PREFERENCE.into_iter().filter(|&f| f != p))
            .collect(),
        None => FORMAT_PREFERENCE.to_vec(),
    }
}

/// One blind ladder walk: `attempt(channels, ratio)` for every ratio of
/// `ladder` at the narrowest count first, a wider count only when every
/// ratio at the narrower one was refused for good (no transient failure).
/// `is_refusal` tells a capability refusal from a transient failure.
/// Returns the open (with its ratio), or the last error, and the refused
/// and transient ratios at the count that opened (or the last one tried).
#[allow(clippy::type_complexity)]
pub fn walk_ladder<T, E>(
    counts: &[u32],
    ladder: &[RateRatio],
    source_rate: u32,
    is_refusal: impl Fn(&E) -> bool,
    mut attempt: impl FnMut(u32, RateRatio) -> Result<T, E>,
) -> (
    Result<(RateRatio, T), Option<E>>,
    Vec<RateRatio>,
    Vec<RateRatio>,
) {
    let mut first_err = None;
    let (mut refused, mut transient) = (Vec::new(), Vec::new());
    for &channels in counts {
        refused.clear();
        transient.clear();
        let mut last_err = None;
        for &ratio in ladder {
            if ratio.output_rate(source_rate).is_none() {
                continue;
            }
            match attempt(channels, ratio) {
                Ok(v) => return (Ok((ratio, v)), refused, transient),
                Err(e) => {
                    if is_refusal(&e) {
                        refused.push(ratio);
                    } else {
                        transient.push(ratio);
                    }
                    last_err = Some(e);
                }
            }
        }
        if first_err.is_none() {
            first_err = last_err;
        }
        if !transient.is_empty() {
            break;
        }
    }
    (Err(first_err), refused, transient)
}

#[cfg(test)]
#[path = "wire_tests.rs"]
mod tests;

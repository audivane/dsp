//! The output open plan, without hardware: the ratio ladder, the rates
//! worth probing, the ratio and format picked from a probe, the channel
//! placement checks, and what an open took.

use audivane_protocol::ipc::DeviceCapabilities;
use audivane_protocol::{RateRatio, SampleFormat};

/// Preferred format negotiation order: highest bit depth first.
pub const FORMAT_PREFERENCE: [SampleFormat; 4] = [
    SampleFormat::S32,
    SampleFormat::S24,
    SampleFormat::S24_3,
    SampleFormat::S16,
];

/// Default high priority so Audivane takes precedence over WirePlumber (-20).
pub const DEFAULT_RESERVE_PRIORITY: i32 = 1000;

/// The most channels an open considers (`output_channels` name channels
/// `0..64`).
pub const MAX_DEVICE_CHANNELS: u32 = audivane_protocol::ipc::MAX_DEVICE_CHANNELS;

/// Formats the engine can pack, in the order the probe reports them.
pub const PROBE_FORMATS: [SampleFormat; 4] = [
    SampleFormat::S16,
    SampleFormat::S24,
    SampleFormat::S24_3,
    SampleFormat::S32,
];

/// Ratios tried when the device rejects `source_rate * desired`: integer
/// ratios halve powers of two, otherwise step down by one, ending at 1; a
/// rational ratio (or decimation) falls straight back to 1.
pub fn ratio_ladder(desired: RateRatio) -> Vec<RateRatio> {
    if !desired.is_integer() {
        return vec![desired, RateRatio::ONE];
    }
    let mut ratios = Vec::new();
    let mut r = desired.up.max(1);
    loop {
        ratios.push(RateRatio::integer(r));
        if r == 1 {
            break;
        }
        if r.is_power_of_two() {
            r /= 2;
        } else {
            r -= 1;
        }
    }
    ratios
}

/// Every DAC rate the engine could ask for: each graph rate times every
/// integer ratio up to `max_ratio`, capped at `max_rate`. Sorted, unique.
pub fn probe_rates(graph_rates: &[u32], max_ratio: u32, max_rate: u32) -> Vec<u32> {
    let mut out: Vec<u32> = graph_rates
        .iter()
        .flat_map(|&r| (1..=max_ratio.max(1)).map(move |k| r.saturating_mul(k)))
        .filter(|&r| r <= max_rate)
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Pick the DAC ratio and format for `source_rate`: the first ratio of
/// `ladder` (usually [`ratio_ladder`]) whose rate `source_rate * ratio` is a
/// whole number of Hz the device supports with one of `formats` (in
/// preference order). Never a "nearest" rate: the graph rate times the ratio
/// must be the device rate exactly, or the pitch is off.
pub fn plan_open(
    caps: &DeviceCapabilities,
    source_rate: u32,
    ladder: &[RateRatio],
    formats: &[SampleFormat],
) -> Result<(RateRatio, SampleFormat), Unsupported> {
    for &ratio in ladder {
        let Some(rate) = ratio.output_rate(source_rate) else {
            continue;
        };
        if let Some(&f) = formats.iter().find(|&&f| caps.supports(rate, f)) {
            return Ok((ratio, f));
        }
    }
    let tried: Vec<String> = ladder
        .iter()
        .filter_map(|k| k.output_rate(source_rate))
        .map(|r| format!("{r} Hz"))
        .collect();
    let rejected = if ladder.len() <= 1 {
        format!("rate {source_rate} Hz")
    } else {
        format!(
            "graph rate {source_rate} Hz at any output rate from {} down to x1 ({})",
            ladder[0],
            tried.join(", ")
        )
    };
    Err(Unsupported {
        device: caps.device.clone(),
        rejected,
        supported: caps.summary(),
    })
}

/// Choose the narrowest probed mode that can open a ladder entry.
/// A probe with no usable modes leaves the open to the backend.
pub fn plan_modes(
    caps: &DeviceCapabilities,
    min_channels: u32,
    source_rate: u32,
    ladder: &[RateRatio],
    formats: &[SampleFormat],
) -> Option<Result<(DeviceCapabilities, RateRatio, SampleFormat), Unsupported>> {
    let mut first = None;
    for mode in caps
        .modes_for(min_channels)
        .into_iter()
        .filter(|m| !m.rates.is_empty())
    {
        let view = DeviceCapabilities {
            channels: mode.channels,
            rates: mode.rates,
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

/// [`plan_open`] found no ladder entry the device plays: `rejected`
/// names what was asked for, `supported` what the device accepts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unsupported {
    pub device: String,
    pub rejected: String,
    pub supported: String,
}

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "device '{}' does not support {} (device supports {})",
            self.device, self.rejected, self.supported
        )
    }
}

impl std::error::Error for Unsupported {}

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

#[doc(hidden)]
pub fn map_text(channel_map: &[u32]) -> String {
    let parts: Vec<String> = channel_map.iter().map(u32::to_string).collect();
    format!("[{}]", parts.join(", "))
}

/// What an open with a ratio ladder took, and what a blind open (no probe)
/// saw fail before it: `refused` for a capability error (a parameter the
/// device does not support), `transient` for anything a later attempt may
/// get past (the ALSA backend's `AlsaError::is_capability`).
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

#[cfg(test)]
mod tests {
    use super::*;
    use audivane_protocol::ipc::{FormatCapability, RateCapability};

    const PREF: [SampleFormat; 4] = [
        SampleFormat::S32,
        SampleFormat::S24,
        SampleFormat::S24_3,
        SampleFormat::S16,
    ];

    fn plan(
        caps: &DeviceCapabilities,
        rate: u32,
        desired: u32,
        formats: &[SampleFormat],
    ) -> Result<(u32, SampleFormat), Unsupported> {
        plan_open(
            caps,
            rate,
            &ratio_ladder(RateRatio::integer(desired)),
            formats,
        )
        .map(|(r, f)| (r.up, f))
    }

    /// A DAC that takes S32 up to 3.072 MHz: x64 opens at 2.8224 and
    /// 3.072 MHz; one that stops at 768 kHz falls back to x16.
    #[test]
    fn plan_open_reaches_x64_and_falls_back_below_it() {
        let dac = |top: u32| {
            let rates: Vec<u32> = probe_rates(
                audivane_protocol::ALLOWED_RATES,
                64,
                audivane_protocol::MAX_OUTPUT_RATE,
            )
            .into_iter()
            .filter(|&r| {
                r <= top && (r <= 768_000 || audivane_protocol::HIGH_OUTPUT_RATES.contains(&r))
            })
            .collect();
            DeviceCapabilities {
                device: "hw:CARD=USB,DEV=0".into(),
                channels: 2,
                channels_min: 2,
                channels_max: 2,
                rate_min: rates[0],
                rate_max: *rates.last().unwrap(),
                formats: vec![SampleFormat::S32],
                rates: rates
                    .iter()
                    .map(|&rate| RateCapability {
                        rate,
                        formats: vec![FormatCapability {
                            format: SampleFormat::S32,
                            sbits: Some(32),
                        }],
                    })
                    .collect(),
                modes: Vec::new(),
            }
        };
        let high = dac(3_072_000);
        assert_eq!(plan(&high, 44_100, 64, &PREF).unwrap().0, 64);
        assert_eq!(plan(&high, 48_000, 64, &PREF).unwrap().0, 64);
        assert_eq!(plan(&high, 96_000, 64, &PREF).unwrap().0, 32);
        // x48 (2.1168 MHz) is no DAC rate: the ladder steps down to x32.
        assert_eq!(plan(&high, 44_100, 48, &PREF).unwrap().0, 32);
        let low = dac(768_000);
        assert_eq!(plan(&low, 44_100, 64, &PREF).unwrap().0, 16);
        assert_eq!(plan(&low, 48_000, 32, &PREF).unwrap().0, 16);
    }

    #[test]
    fn plan_open_respects_rate_dependent_formats() {
        // Typical USB: 24-bit only up to 96k, 16-bit up to 192k.
        let mut rates = Vec::new();
        for rate in [44_100, 48_000, 88_200, 96_000, 176_400, 192_000] {
            let mut formats = vec![FormatCapability {
                format: SampleFormat::S16,
                sbits: Some(16),
            }];
            if rate <= 96_000 {
                formats.push(FormatCapability {
                    format: SampleFormat::S32,
                    sbits: Some(24),
                });
            }
            rates.push(RateCapability { rate, formats });
        }
        let caps = DeviceCapabilities {
            device: "hw:X".into(),
            channels: 2,
            channels_min: 2,
            channels_max: 2,
            rate_min: 44_100,
            rate_max: 192_000,
            formats: vec![SampleFormat::S16, SampleFormat::S32],
            rates,
            modes: Vec::new(),
        };
        assert_eq!(
            plan(&caps, 48_000, 4, &PREF).unwrap(),
            (4, SampleFormat::S16)
        );
        assert_eq!(
            plan(&caps, 48_000, 2, &PREF).unwrap(),
            (2, SampleFormat::S32)
        );
        // Strict list without S16 skips 192k and drops to x2.
        assert_eq!(
            plan(&caps, 48_000, 4, &[SampleFormat::S32]).unwrap(),
            (2, SampleFormat::S32)
        );
    }
}

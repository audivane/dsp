//! Opening a PCM and configuring it: the entry points on [`OpenPcm`].

use std::time::Duration;

use alsa::Direction;
use alsa::pcm::PCM;
use audivane_protocol::RateRatio;
use audivane_protocol::SampleFormat;
use audivane_protocol::ipc::DeviceCapabilities;

use crate::caps::{describe_pcm, probe_pcm};
use crate::error::{AlsaError, Result};

use super::channels::channel_map_error;
use super::config::{AlsaConfig, FORMAT_PREFERENCE};
use super::negotiate::{
    RatioOpen, negotiate_params, open_counts, plan_modes, walk_counts, walk_counts_ladder,
};
use super::output::AlsaOutput;

/// An opened playback PCM that is not configured yet. Probe it with
/// [`OpenPcm::probe`] (no second handle needed, so this works while the
/// engine holds the device), then turn it into an [`AlsaOutput`].
pub struct OpenPcm {
    pcm: PCM,
    device: String,
}

impl OpenPcm {
    /// Open `device` for playback, retrying briefly on `EBUSY`.
    pub fn open(device: &str, nonblock: bool) -> Result<Self> {
        Ok(Self {
            pcm: open_pcm_with_ebusy_retry(device, nonblock)?,
            device: device.to_string(),
        })
    }

    pub fn device(&self) -> &str {
        &self.device
    }

    /// Supported (rate, format) pairs for `channels` channels, over `rates`.
    /// Leaves the PCM unconfigured.
    pub fn probe(&self, channels: u32, rates: &[u32]) -> Result<DeviceCapabilities> {
        probe_pcm(&self.pcm, &self.device, channels, rates)
    }

    /// Configure at exactly `config.rate`, trying `formats` in order.
    pub fn configure(self, config: &AlsaConfig, formats: &[SampleFormat]) -> Result<AlsaOutput> {
        let candidate_list = if formats.is_empty() {
            FORMAT_PREFERENCE.to_vec()
        } else {
            formats.to_vec()
        };
        // The narrowest channel count that holds the pair first; a wider
        // one only when it cannot play (a stereo device plays as before).
        let counts = open_counts(&self.pcm, &self.device, config)?;
        let params = walk_counts(&counts, |c| {
            negotiate_params(&self.pcm, &self.device, config, &candidate_list, c)
        })?;
        AlsaOutput::from_pcm(self.pcm, &self.device, params, &config.channel_map)
    }

    /// Configure at `source_rate * ratio` for the first ratio of `ladder`
    /// (usually [`crate::ratio_ladder`] of the wanted ratio) the device takes,
    /// returning the ratio used. With `caps` the ratio and format are
    /// planned from the probe ([`crate::caps::plan_open`], which also says why there is
    /// never a "nearest rate"); without, each rate is tried. Ratios that
    /// give no whole output rate are skipped. If the requested buffer or
    /// period rules out a probed rate, try the remaining probed choices.
    ///
    /// `period_frames` is scaled as `quantum * ratio` (rounded) whenever
    /// `quantum >= 32`.
    pub fn configure_with_ratio_fallback(
        self,
        config: &AlsaConfig,
        source_rate: u32,
        ladder: &[RateRatio],
        quantum: u32,
        formats: &[SampleFormat],
        caps: Option<&DeviceCapabilities>,
    ) -> Result<(AlsaOutput, RateRatio)> {
        // The follower can try another layout on this handle. The master
        // uses configure_with_ratio_plan and owns its own retry policy.
        if let Some(caps) = caps
            && channel_map_error(config.channels, &config.channel_map).is_none()
            && let Some(result) = walk_probed(
                config,
                source_rate,
                ladder,
                quantum,
                formats,
                caps,
                |cfg, order, channels| {
                    negotiate_params(&self.pcm, &self.device, cfg, order, channels)
                },
            )
        {
            let (params, ratio) = result?;
            let out = AlsaOutput::from_pcm(self.pcm, &self.device, params, &config.channel_map)?;
            return Ok((out, ratio));
        }
        // Keep the blind walk and the existing map and no-match errors.
        self.configure_with_ratio_plan(config, source_rate, ladder, quantum, formats, caps)
            .map(|(out, open)| (out, open.ratio))
    }

    /// [`Self::configure_with_ratio_fallback`], also reporting which ladder
    /// entries a blind open saw fail before the one it took, and why
    /// ([`RatioOpen`]).
    pub fn configure_with_ratio_plan(
        self,
        config: &AlsaConfig,
        source_rate: u32,
        ladder: &[RateRatio],
        quantum: u32,
        formats: &[SampleFormat],
        caps: Option<&DeviceCapabilities>,
    ) -> Result<(AlsaOutput, RatioOpen)> {
        let candidate_list = if formats.is_empty() {
            FORMAT_PREFERENCE.to_vec()
        } else {
            formats.to_vec()
        };
        let ladder: Vec<RateRatio> = if ladder.is_empty() {
            vec![RateRatio::ONE]
        } else {
            ladder.to_vec()
        };
        let desired = ladder[0];
        let cfg_for = |ratio: RateRatio| {
            let mut c = config.clone();
            c.rate = ratio.output_rate(source_rate).unwrap_or(source_rate);
            if quantum >= 32 {
                let num = u64::from(quantum) * u64::from(ratio.up);
                let den = u64::from(ratio.down);
                c.period_frames = ((num + den / 2) / den).max(32) as u32;
            }
            c
        };

        // Planned from the probe: the narrowest channel count that holds
        // the pair and plays the source at some ratio of the ladder with a
        // configured format, wider ones only when it cannot.
        let planned = caps.and_then(|c| {
            plan_modes(
                c,
                config.min_device_channels(),
                source_rate,
                &ladder,
                &candidate_list,
            )
        });
        if let Some(plan) = planned {
            let (view, ratio, format) = plan?;
            let try_cfg = cfg_for(ratio);
            // The planned format first, then the other candidates the device
            // takes at this rate (in case the driver disagrees with the probe).
            let mut order = vec![format];
            order.extend(
                candidate_list
                    .iter()
                    .copied()
                    .filter(|&f| f != format && view.supports(try_cfg.rate, f)),
            );
            if ratio != desired {
                log::info!(
                    "ALSA '{}' has no {} Hz; using {ratio} ({} Hz) instead of {desired}",
                    self.device,
                    desired
                        .output_rate(source_rate)
                        .map_or_else(|| "whole".to_string(), |r| r.to_string()),
                    try_cfg.rate
                );
            }
            if channel_map_error(config.channels, &config.channel_map).is_some() {
                // Refused with the reason (`open_counts` names it).
                open_counts(&self.pcm, &self.device, config)?;
            }
            let params =
                negotiate_params(&self.pcm, &self.device, &try_cfg, &order, view.channels)?;
            let out = AlsaOutput::from_pcm(self.pcm, &self.device, params, &config.channel_map)?;
            return Ok((out, RatioOpen::at(ratio)));
        }

        // Blind: the whole ladder at the narrowest channel count first (a
        // stereo device steps down its ratios as before), a wider count
        // only when no ratio opens at the narrower one.
        let counts = open_counts(&self.pcm, &self.device, config)?;
        let (taken, refused, transient) = walk_counts_ladder(
            &counts,
            &ladder,
            source_rate,
            |channels, ratio| {
                let try_cfg = cfg_for(ratio);
                negotiate_params(&self.pcm, &self.device, &try_cfg, &candidate_list, channels)
                    .inspect_err(|e| {
                        log::debug!(
                            "ALSA '{}' rejected {} Hz at {channels} channels: {e}; trying a smaller ratio",
                            self.device,
                            try_cfg.rate
                        );
                    })
            },
        );
        match taken {
            Ok((ratio, params)) => {
                let out =
                    AlsaOutput::from_pcm(self.pcm, &self.device, params, &config.channel_map)?;
                Ok((
                    out,
                    RatioOpen {
                        ratio,
                        refused,
                        transient,
                    },
                ))
            }
            // The ratio-1 attempt is the last one: its error is the most
            // telling.
            Err(last_err) => Err(last_err.unwrap_or_else(|| AlsaError::Unsupported {
                device: self.device.clone(),
                rejected: format!("rate {source_rate} Hz"),
                supported: describe_pcm(&self.pcm),
            })),
        }
    }
}

/// The probe checks rates and formats without installing a period or
/// buffer. Exhaust each channel count in ladder order. None means no
/// probed candidate was attempted.
pub(super) fn walk_probed<T>(
    config: &AlsaConfig,
    source_rate: u32,
    ladder: &[RateRatio],
    quantum: u32,
    formats: &[SampleFormat],
    caps: &DeviceCapabilities,
    mut attempt: impl FnMut(&AlsaConfig, &[SampleFormat], u32) -> Result<T>,
) -> Option<Result<(T, RateRatio)>> {
    let formats = if formats.is_empty() {
        &FORMAT_PREFERENCE[..]
    } else {
        formats
    };
    let ladder = if ladder.is_empty() {
        &[RateRatio::ONE][..]
    } else {
        ladder
    };
    let mut last = None;
    let mut cfg = config.clone();
    for mode in caps.modes_for(config.min_device_channels()) {
        let view = DeviceCapabilities {
            channels: mode.channels,
            rates: mode.rates,
            ..Default::default()
        };
        for &ratio in ladder {
            let Some(rate) = ratio.output_rate(source_rate) else {
                continue;
            };
            let order: Vec<_> = formats
                .iter()
                .copied()
                .filter(|&f| view.supports(rate, f))
                .collect();
            if order.is_empty() {
                continue;
            }
            cfg.rate = rate;
            if quantum >= 32 {
                cfg.period_frames = ratio.scale_to_output(quantum).max(32);
            }
            match attempt(&cfg, &order, view.channels) {
                Ok(params) => return Some(Ok((params, ratio))),
                Err(e) if e.is_capability() => {
                    log::debug!(
                        "ALSA '{}' rejected {rate} Hz at {} channels: {e}",
                        cfg.device,
                        view.channels
                    );
                    last = Some(Err(e));
                }
                Err(e) => return Some(Err(e)),
            }
        }
    }
    last
}

fn open_pcm_with_ebusy_retry(device: &str, nonblock: bool) -> Result<PCM> {
    let mut last_err = None;
    for attempt in 0..25 {
        match PCM::new(device, Direction::Playback, nonblock) {
            Ok(p) => return Ok(p),
            Err(err) if err.errno() == libc::EBUSY && attempt < 24 => {
                last_err = Some(err);
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(err) => return Err(AlsaError::Alsa(err)),
        }
    }
    Err(AlsaError::Alsa(last_err.unwrap()))
}
pub(super) fn candidate_formats_from_config(config: &AlsaConfig) -> Vec<SampleFormat> {
    let mut candidate_formats = Vec::with_capacity(4);
    if let Some(pref) = config.preferred_format {
        candidate_formats.push(pref);
        if !config.strict_format {
            for f in FORMAT_PREFERENCE {
                if f != pref {
                    candidate_formats.push(f);
                }
            }
        }
    } else {
        candidate_formats.extend_from_slice(&FORMAT_PREFERENCE);
    }
    candidate_formats
}

// Research harness only (`classab-research`). At the end of the file so the
// production code's line numbers, and so the default build, do not change.
#[cfg(feature = "classab-research")]
impl OpenPcm {
    /// Open `config.device` for playback in one attempt (a busy device is an
    /// error, with no `EBUSY` retry and no reservation) and configure it as
    /// [`Self::configure`] does, in the engine's format order.
    #[doc(hidden)]
    pub fn open_measurement(config: &AlsaConfig) -> Result<AlsaOutput> {
        let pcm = PCM::new(&config.device, Direction::Playback, config.nonblock)?;
        Self {
            pcm,
            device: config.device.clone(),
        }
        .configure(config, &[])
    }
}

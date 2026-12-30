//! Driver configuration and the engine-facing callback types
//! (negotiation, release hooks, predicted landings).

use crate::lifecycle::{DesiredDspConfig, DeviceRates, NegotiatedKey};
use crate::output_plan::{DEFAULT_RESERVE_PRIORITY, probe_rates};
use crate::rate_caps::{GraphRate, effective_rate_policy};
use crate::sink_volume::SinkVolumeView;
use audivane_protocol::ipc::{
    BypassResampler, DeviceCapabilities, OutputChannels, RatePolicy, SinkChoice,
};
use audivane_protocol::{ALLOWED_RATES, MAX_OUTPUT_RATE, RateRatio, RateTarget, SampleFormat};
use std::sync::Arc;

/// Outcome of the off-RT DSP chain rebuild triggered by a fresh ALSA
/// negotiation (initial open, reopen, or re-acquire).
///
/// The negotiator always tries to hand back a chain that is valid for the
/// newly negotiated ratio so the resume gate can complete. When the requested
/// chain cannot be built it falls back to a reduced chain and reports the
/// failure in `error`; `fatal` is set only when even that fallback failed, in
/// which case playback must stay suspended in `Error` instead of running a
/// stale or silencing chain.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NegotiatedChain {
    /// Swap sequence the resume gate must observe before resuming playback.
    pub required_chain_seq: Option<u64>,
    /// Chain rebuild error, also present when a fallback chain keeps audio flowing.
    pub error: Option<String>,
    /// No chain valid for the negotiated ratio could be built.
    pub fatal: bool,
    /// Config generation this chain was built from. A success for this
    /// generation (or newer) clears a previously recorded fallback warning,
    /// while a stale success can never clear a newer failure.
    pub generation: u64,
    /// A newer output request is queued. The engine declined this open
    /// before writing the mixer or building a chain. The driver closes it
    /// before resuming and lets the queued request reopen.
    pub superseded: bool,
    /// Direct or DSP off opened away from x1 (the engine bypass
    /// resampler), and its chain could not be built: the driver drops the
    /// pair from the bypass mask and reopens into the PipeWire path (the
    /// graph moves to the native rate) before resuming
    /// ([`crate::lifecycle::open_with_bypass_fallback`]).
    pub bypass_unbuildable: bool,
    /// As `bypass_unbuildable`, but the chain's design is still running
    /// (off the negotiation): the pair falls back to PipeWire until the
    /// engine reports the design done (`BypassNotifier::designed` in the platform driver).
    pub bypass_pending: bool,
    /// The engine's design epoch the negotiation ran in, for a bypass miss
    /// ([`crate::lifecycle::BypassMiss::epoch`]).
    pub bypass_epoch: u64,
}

impl NegotiatedChain {
    /// A fractional DSP pair that must be skipped on this open.
    pub fn dsp_miss(&self, input: u32, ratio: RateRatio, sink: SinkChoice) -> Option<(u32, u32)> {
        if self.fatal && !self.superseded && sink == SinkChoice::Dsp && !ratio.is_integer() {
            return ratio.output_rate(input).map(|output| (input, output));
        }
        None
    }

    /// The pair whose engine bypass resampler chain this open misses.
    pub fn bypass_miss(&self, input: u32, output: u32) -> Option<crate::lifecycle::BypassMiss> {
        (self.bypass_unbuildable || self.bypass_pending).then_some(crate::lifecycle::BypassMiss {
            input,
            output,
            pending: !self.bypass_unbuildable,
            epoch: self.bypass_epoch,
        })
    }
}

/// Callback invoked off the RT thread right after ALSA opens/reopens
/// an output at `(graph_rate, actual_ratio, sink, negotiated format, the
/// open's key)` and before `Resume` is sent to the RT thread. The driver's
/// config identifies the device and output request that produced this open
/// (see [`NegotiatedChain::superseded`]). The key is what the RT thread
/// predicts later opens from ([`DesiredDspConfig::open_landing`]).
///
/// Returns the swap sequence the resume gate must wait for (when the engine
/// queued a chain swap) plus any rebuild failure that was recovered from with a
/// fallback chain.
pub type RatioNegotiator = Arc<
    dyn Fn(
            &EngineDriverConfig,
            u32,
            RateRatio,
            SinkChoice,
            SampleFormat,
            &NegotiatedKey,
        ) -> NegotiatedChain
        + Send
        + Sync,
>;

/// Run on the control thread at a device ownership transition, with
/// that card's device. The engine uses it to leave the card's hardware
/// volume at a safe level for the program that gets the DAC next, and to
/// stop writing the mixer; a device it does not hold is no business of it.
pub type ReleaseHook = Arc<dyn Fn(ReleaseKind, &str) + Send + Sync>;

/// A device ownership transition (see [`ReleaseHook`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReleaseKind {
    /// Playback has stopped and the card is still ours (reservation held):
    /// an explicit release, a ReserveDevice1 request, the driver stopping,
    /// or a failed reconnect. The hook may still write the card.
    HandOver,
    /// The card was already let go (a failed open or reopen released the
    /// reservation): the hook must not write it.
    Lost,
    /// The driver is yielding the configured output group on request.
    YieldGroup,
    /// An explicit acquire succeeded and the output group can run again.
    RearmGroup,
}

/// DAC rates worth probing: every engine graph rate times every ratio up to
/// `max_ratio`, capped at [`MAX_OUTPUT_RATE`], kept to the rates a ladder
/// can offer ([`crate::lifecycle::MASK_OUTPUT_RATES`]: every multiple up to
/// 768 kHz, then the x32 and x64 rates 1.4112, 1.536, 2.8224 and
/// 3.072 MHz).
pub fn engine_probe_rates(max_ratio: u32) -> Vec<u32> {
    probe_rates(ALLOWED_RATES, max_ratio.max(1), MAX_OUTPUT_RATE)
        .into_iter()
        .filter(|r| crate::lifecycle::MASK_OUTPUT_RATES.contains(r))
        .collect()
}

/// Where the DSP sink lands for `config` on a device with `caps`: for each
/// graph rate the driver offers PipeWire (the configured rates the device
/// can play, widened to the engine's rates when none can, exactly as the
/// driver computes its policy), the ratio a fresh open picks (the first
/// buildable ladder entry the device plays in a configured format,
/// [`DesiredDspConfig::open_landing`]). Rates where no ladder entry plays
/// are left out. Without `caps` (no probe), the configured rates and each
/// one's first ladder entry. `Err`: the device plays none of the engine's
/// rates. The control plane prices a design at these landings and checks
/// that a fallback can play at all.
pub fn predicted_dsp_landings(
    config: &EngineDriverConfig,
    caps: Option<&DeviceCapabilities>,
) -> std::result::Result<Vec<(u32, RateRatio)>, String> {
    let desired = config.desired_dsp(0);
    let policy = compute_effective_policy(config, desired, caps)?;
    let rates = DeviceRates::playable(caps, &config.formats);
    Ok(policy
        .allowed_rates
        .iter()
        .filter_map(|&rate| {
            desired
                .open_landing(
                    SinkChoice::Dsp,
                    rate,
                    rates,
                    &crate::lifecycle::Rungs::EMPTY,
                )
                .map(|r| (rate, r))
        })
        .collect())
}

/// Where the DSP sink plays a `source_rate` stream ([`predicted_dsp_landing`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DspLanding {
    /// The engine runs the graph at the source rate and opens the device
    /// at this ratio.
    Opens(RateRatio),
    /// The engine does not offer the source rate on this device: the graph
    /// runs at this rate instead, PipeWire converting the stream into it.
    Converted(u32),
}

/// Where the DSP sink plays a `source_rate` stream for `config` on a device
/// with `caps`, as a fresh open decides it: the driver's rate policies move
/// the graph off a rate they do not offer ([`crate::rate_caps::plan_graph_rate`]),
/// else the first ladder entry the device plays
/// ([`DesiredDspConfig::open_landing`]). `Err`: the device plays none of
/// the engine's rates.
pub fn predicted_dsp_landing(
    config: &EngineDriverConfig,
    caps: Option<&DeviceCapabilities>,
    source_rate: u32,
) -> std::result::Result<DspLanding, String> {
    let desired = config.desired_dsp(0);
    let policy = compute_effective_policy(config, desired, caps)?;
    let policies = crate::rate_caps::rate_policies(policy, caps, &config.formats, desired);
    match crate::rate_caps::plan_graph_rate(&policies, source_rate, SinkChoice::Dsp) {
        GraphRate::Move(to) if to != source_rate => return Ok(DspLanding::Converted(to)),
        _ => {}
    }
    let rates = DeviceRates::playable(caps, &config.formats);
    Ok(desired
        .open_landing(
            SinkChoice::Dsp,
            source_rate,
            rates,
            &crate::lifecycle::Rungs::EMPTY,
        )
        .map_or(
            DspLanding::Converted(policies.dsp.default_rate),
            DspLanding::Opens,
        ))
}

/// The rate policy the driver runs with for `caps`: the configured one
/// restricted to rates the device can play. Without a probe result
/// (probe failed) the configured policy is used as is.
#[doc(hidden)]
pub fn compute_effective_policy(
    config: &EngineDriverConfig,
    desired: DesiredDspConfig,
    caps: Option<&DeviceCapabilities>,
) -> std::result::Result<RatePolicy, String> {
    let Some(caps) = caps else {
        return Ok(config.rate_policy.clone());
    };
    effective_rate_policy(
        &config.rate_policy,
        caps,
        desired,
        &config.formats,
        ALLOWED_RATES,
    )
    .map(|eff| {
        if !eff.unsupported.is_empty() || eff.widened {
            log::debug!(
                "Rates for '{}': offering {:?} (default {}); device cannot play {:?}{}",
                caps.device,
                eff.policy.allowed_rates,
                eff.policy.default_rate,
                eff.unsupported,
                if eff.widened {
                    "; none of the configured rates fit, using the device's"
                } else {
                    ""
                }
            );
        }
        eff.policy
    })
}

/// Configuration for the platform driver handle (`EngineDriverHandle` on Linux).
#[derive(Clone, Debug)]
pub struct EngineDriverConfig {
    pub device: String,
    /// The engine's generation for the latest forced output reopen.
    pub output_request: u64,
    pub formats: Vec<SampleFormat>,
    pub channels: u32,
    /// The device channels the engine's channels play on (`None`: the
    /// first ones); the device opens at the fewest channels that hold them.
    pub output_channels: Option<OutputChannels>,
    /// Target buffer duration in frames at 48 kHz.
    pub quantum: u32,
    pub buffer_periods: u32,
    /// Keep writing PCM silence while no graph is playing (Linux).
    pub keep_dac_awake: bool,
    /// Whether DSP processing (including upsampling) is enabled.
    pub dsp_enabled: bool,
    /// Upsampling target resolved against the actual PipeWire graph rate on
    /// every open/reopen.
    pub dsp_rate_target: RateTarget,
    /// Upper clamp for resolved upsampling ratios (`>= 1`).
    pub max_dsp_ratio: u32,
    /// The rate pairs the DSP chain can be built for (ratio ladders skip
    /// the others).
    pub dsp_buildable: crate::lifecycle::RatePairMask,
    /// The rate pairs the resample-only chain of the engine bypass
    /// resampler can be built for (`rate_policy.bypass_resampler: engine`).
    pub bypass_buildable: crate::lifecycle::RatePairMask,
    pub rate_policy: RatePolicy,
    pub reserve_device: bool,
    pub reserve_priority: i32,
    pub rt_priority: u32,
    /// `Some(view)`: own the sink volume from the start (see
    /// [`crate::sink_volume`]); later changes go through
    /// the driver handle's `sink_volume_port`.
    pub sink_volume: Option<SinkVolumeView>,
}

impl EngineDriverConfig {
    /// [`Self::output_channels`] as the ALSA open's channel map.
    pub fn channel_map(&self) -> Vec<u32> {
        self.output_channels
            .map(|p| p.0.to_vec())
            .unwrap_or_default()
    }

    /// The fewest channels the device opens at.
    pub fn min_device_channels(&self) -> u32 {
        crate::output_plan::min_device_channels(self.channels.max(1), &self.channel_map())
    }

    /// The probe's view for this config's output pair and formats
    /// ([`DeviceCapabilities::for_output`]).
    pub fn caps_view(&self, caps: &DeviceCapabilities) -> DeviceCapabilities {
        caps.for_output(self.min_device_channels(), &self.formats)
    }

    pub fn desired_dsp(&self, generation: u64) -> DesiredDspConfig {
        DesiredDspConfig {
            dsp_enabled: self.dsp_enabled,
            rate_target: self.dsp_rate_target,
            max_ratio: self.max_dsp_ratio.max(1),
            generation,
            buildable: self.dsp_buildable,
            bypass: crate::lifecycle::BypassLeg {
                engine: self.rate_policy.bypass_resampler == BypassResampler::Engine,
                buildable: self.bypass_buildable,
                allowed: crate::lifecycle::BypassLeg::allowed_bits(&self.rate_policy.allowed_rates),
            },
        }
    }
}

impl Default for EngineDriverConfig {
    fn default() -> Self {
        Self {
            device: "hw:Loopback,0,0".to_string(),
            output_request: 0,
            formats: vec![
                SampleFormat::S32,
                SampleFormat::S24,
                SampleFormat::S24_3,
                SampleFormat::S16,
            ],
            channels: 2,
            output_channels: None,
            quantum: audivane_protocol::ipc::DEFAULT_QUANTUM,
            buffer_periods: audivane_protocol::ipc::DEFAULT_ALSA_PERIODS,
            keep_dac_awake: false,
            dsp_enabled: true,
            dsp_rate_target: RateTarget::Off,
            max_dsp_ratio: 16,
            dsp_buildable: crate::lifecycle::RatePairMask::ALL,
            bypass_buildable: crate::lifecycle::RatePairMask::NONE,
            rate_policy: RatePolicy::default(),
            reserve_device: true,
            reserve_priority: DEFAULT_RESERVE_PRIORITY,
            rt_priority: 20,
            sink_volume: None,
        }
    }
}

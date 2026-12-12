//! Driver snapshot telemetry and its encoding.

use crate::lifecycle::NegotiatedKey;
use crate::varispeed::rt::VarispeedDriverSnapshot;
use audivane_protocol::ipc::{DeviceCapabilities, EngineState, RatePolicy, SinkChoice};
use audivane_protocol::{RateRatio, SampleFormat};

/// Cumulative audio-gap telemetry (all counters are plain relaxed atomics, so
/// they are safe to bump from the RT thread). They are never reset while the
/// engine runs; consumers diff successive snapshots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct DriverGapCounters {
    /// Steady-state periods on the Direct sink where the ring held fewer
    /// samples than one ALSA period, so zeros were substituted.
    pub direct_zero_periods: u64,
    /// Frames zero-filled on the Direct sink in steady state.
    pub direct_zero_frames: u64,
    /// Same for the DSP sink.
    pub dsp_zero_periods: u64,
    pub dsp_zero_frames: u64,
    /// Steady-state periods where the active sink's ring ran short (alias of
    /// the two counters above, kept for total "gaps" accounting).
    pub ring_underruns: u64,
    /// PipeWire process cycles where the Direct/DSP sink had no buffer (or a
    /// zero-length one) while at least one client was linked to it.
    pub direct_short_buffers: u64,
    pub dsp_short_buffers: u64,
    /// PipeWire process cycles that delivered an all-zero block to a sink with
    /// links (upstream starved and PipeWire filled silence).
    pub direct_zero_buffers: u64,
    pub dsp_zero_buffers: u64,
    /// Frames lost because the ring was full when a PipeWire block arrived.
    pub direct_dropped_frames: u64,
    pub dsp_dropped_frames: u64,
    /// Frames pushed into the ring by PipeWire vs. popped by the RT thread.
    pub direct_pushed_frames: u64,
    pub dsp_pushed_frames: u64,
    pub direct_popped_frames: u64,
    pub dsp_popped_frames: u64,
    /// Frames discarded by `drain_ring` while starting/idle, split by reason.
    pub direct_drained_prime: u64,
    pub dsp_drained_prime: u64,
    pub direct_drained_idle: u64,
    pub dsp_drained_idle: u64,
    pub direct_drained_unused: u64,
    pub dsp_drained_unused: u64,
    /// ALSA reopen/rate-switch/fade bookkeeping.
    pub reopens: u64,
    pub resumes: u64,
    pub rate_switches: u64,
    pub fade_outs: u64,
    pub fade_ins: u64,
    /// Times the engine stopped the DAC mid-stream because PipeWire reported no
    /// active sink (want_active false), plus the silence periods it padded into
    /// ALSA while draining the tail.
    pub idle_stops: u64,
    pub drain_silence_periods: u64,
    /// Silence periods written while priming a fresh ALSA start.
    pub prime_silence_periods: u64,
    /// Frames written from the prefill carry once the device ran (also in
    /// `frames_out`).
    pub carry_frames_out: u64,
    /// PipeWire sink state transitions.
    pub stream_starts_direct: u64,
    pub stream_starts_dsp: u64,
    pub stream_pauses_direct: u64,
    pub stream_pauses_dsp: u64,
    /// Overloads that moved the audio thread from real-time to normal
    /// priority: it ran to the `RLIMIT_RTTIME` soft limit without sleeping
    /// (`SIGXCPU`) and the demotion took. Only these are overloads.
    pub rt_overloads: u64,
    /// `SIGXCPU` signals the audio thread saw (a signal that finds it at
    /// normal priority already moves only this).
    pub rt_signals: u64,
    /// Demotions of the real-time audio thread the kernel refused.
    pub rt_failed_demotions: u64,
    /// The chain generation that ran on the audio thread at the last
    /// `rt_overloads` demotion ([`super::EngineAudioProcessor::running_generation`],
    /// published before the count moves).
    pub rt_overload_generation: u64,
    /// The varispeed hold's sequence the audio thread applied at that
    /// demotion (published with it).
    pub rt_overload_hold_seq: u64,
    /// Probes of the device that answered (its capabilities read), since
    /// the driver started: a failed open is followed by one, so a count
    /// that moved since an attempt began says the device was there for it.
    pub probes: u64,
    /// Short naps the audio thread took because it had not slept for
    /// 50 ms (the chain costs more than real time).
    pub rt_naps: u64,
    /// 1 while the audio thread is demoted after an overload (not
    /// real-time again yet), else 0.
    pub rt_demoted: u64,
    /// 1 while the DSP sink should drive the DAC (a client streams to it:
    /// playback is requested there), else 0.
    pub dsp_wanted: u64,
    /// Underrun recoveries since the driver started, across reopens
    /// (`xruns` is the open handle's own count and restarts at 0).
    pub xrun_events: u64,
    /// Steady-state periods processed and written since the driver
    /// started: with `xrun_events`, the share of failed periods.
    pub processed_periods: u64,
}

/// Point-in-time driver telemetry used by `RealEngine::snapshot()`.
#[derive(Clone, Debug)]
pub struct EngineDriverSnapshot {
    pub state: EngineState,
    pub error: Option<String>,
    pub format: Option<SampleFormat>,
    pub graph_rate: u32,
    pub output_rate: u32,
    pub ratio: RateRatio,
    pub quantum: u32,
    pub alsa_delay_frames: i64,
    pub xruns: u64,
    pub ring_underruns: u64,
    pub dsp_load: f64,
    pub active_sink: Option<SinkChoice>,
    pub dsp_node: Option<u32>,
    pub direct_node: Option<u32>,
    pub frames_out: u64,
    pub dsp_latency_out_frames: usize,
    /// The part of `dsp_latency_out_frames` that is the multi-device
    /// alignment.
    pub dsp_align_out_frames: usize,
    /// The convolution's own delay, graph-rate frames
    /// ([`super::EngineAudioProcessor::conv_latency_frames`]).
    pub dsp_conv_graph_frames: usize,
    pub gaps: DriverGapCounters,
    /// Probed capabilities of the open device.
    pub device_caps: Option<DeviceCapabilities>,
    /// What the last open found ([`NegotiatedKey`]): the reopen decisions
    /// predict a fresh open from it. `None` before the first open.
    pub open_key: Option<NegotiatedKey>,
    /// The playback session now: [`NegotiatedKey::in_session`] with it is
    /// what the RT thread predicts from.
    pub playback_session: u64,
    /// Rate policy actually published to PipeWire (configured policy
    /// restricted to the device). `None` before the first open.
    pub effective_policy: Option<RatePolicy>,
    /// Graph rates the Direct sink plays bit-perfect (native x1 rates among
    /// the effective ones). Empty while no device is open.
    pub direct_rates: Vec<u32>,
    /// Every engine rate the device plays with the current settings,
    /// allowed or not ([`crate::rate_caps::RatePolicies::playable`]).
    /// Empty while no device is open or without a probe.
    pub playable_rates: Vec<u32>,
    /// Varispeed scheduling: cap, hold, underfeed and cycle counters.
    pub varispeed: VarispeedDriverSnapshot,
    /// The largest processing time of one period over the period's length,
    /// over the last one to two seconds (stage, chains, swaps and A/B).
    pub rt_load_max: f64,
    /// The configured device is not there: the sinks stay up and run on
    /// the engine's own clock (audio is discarded) until it comes back.
    pub waiting_for_device: bool,
}

#[doc(hidden)]
pub fn state_to_u8(s: EngineState) -> u8 {
    match s {
        EngineState::Idle => 0,
        EngineState::Ready => 1,
        EngineState::Playing => 2,
        EngineState::Switching => 3,
        EngineState::Error => 4,
    }
}

#[doc(hidden)]
pub fn state_from_u8(v: u8) -> EngineState {
    match v {
        0 => EngineState::Idle,
        1 => EngineState::Ready,
        2 => EngineState::Playing,
        3 => EngineState::Switching,
        _ => EngineState::Error,
    }
}

#[doc(hidden)]
pub fn format_to_u8(f: Option<SampleFormat>) -> u8 {
    match f {
        None => 0,
        Some(SampleFormat::S16) => 1,
        Some(SampleFormat::S24) => 2,
        Some(SampleFormat::S24_3) => 3,
        Some(SampleFormat::S32) => 4,
    }
}

#[doc(hidden)]
pub fn format_from_u8(v: u8) -> Option<SampleFormat> {
    match v {
        1 => Some(SampleFormat::S16),
        2 => Some(SampleFormat::S24),
        3 => Some(SampleFormat::S24_3),
        4 => Some(SampleFormat::S32),
        _ => None,
    }
}

#[doc(hidden)]
pub fn sink_to_u8(s: Option<SinkChoice>) -> u8 {
    match s {
        None => 0,
        Some(SinkChoice::Dsp) => 1,
        Some(SinkChoice::Direct) => 2,
        Some(SinkChoice::Default) => 3,
    }
}

#[doc(hidden)]
pub fn sink_from_u8(v: u8) -> Option<SinkChoice> {
    match v {
        1 => Some(SinkChoice::Dsp),
        2 => Some(SinkChoice::Direct),
        3 => Some(SinkChoice::Default),
        _ => None,
    }
}

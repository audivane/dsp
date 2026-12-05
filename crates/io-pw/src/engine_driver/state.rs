//! Shared driver state, snapshot telemetry and its encoding.

use super::*;
use crate::clock::SynchronizedIo;
use crate::lifecycle::NegotiatedKey;
use crate::sink_volume::SinkVolumeShared;
use crate::varispeed_rt::{VarispeedCommandSlot, VarispeedDriverSnapshot, VarispeedDriverStatus};
use audivane_protocol::ipc::{DeviceCapabilities, EngineState, RatePolicy, SinkChoice};
use audivane_protocol::{RateRatio, SampleFormat};
use pipewire as pw;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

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
    /// `rt_overloads` demotion ([`EngineAudioProcessor::running_generation`],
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
    /// ([`EngineAudioProcessor::conv_latency_frames`]).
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

pub(crate) fn state_to_u8(s: EngineState) -> u8 {
    match s {
        EngineState::Idle => 0,
        EngineState::Ready => 1,
        EngineState::Playing => 2,
        EngineState::Switching => 3,
        EngineState::Error => 4,
    }
}

pub(crate) fn state_from_u8(v: u8) -> EngineState {
    match v {
        0 => EngineState::Idle,
        1 => EngineState::Ready,
        2 => EngineState::Playing,
        3 => EngineState::Switching,
        _ => EngineState::Error,
    }
}

pub(crate) fn format_to_u8(f: Option<SampleFormat>) -> u8 {
    match f {
        None => 0,
        Some(SampleFormat::S16) => 1,
        Some(SampleFormat::S24) => 2,
        Some(SampleFormat::S24_3) => 3,
        Some(SampleFormat::S32) => 4,
    }
}

pub(crate) fn format_from_u8(v: u8) -> Option<SampleFormat> {
    match v {
        1 => Some(SampleFormat::S16),
        2 => Some(SampleFormat::S24),
        3 => Some(SampleFormat::S24_3),
        4 => Some(SampleFormat::S32),
        _ => None,
    }
}

pub(crate) fn sink_to_u8(s: Option<SinkChoice>) -> u8 {
    match s {
        None => 0,
        Some(SinkChoice::Dsp) => 1,
        Some(SinkChoice::Direct) => 2,
        Some(SinkChoice::Default) => 3,
    }
}

pub(crate) fn sink_from_u8(v: u8) -> Option<SinkChoice> {
    match v {
        1 => Some(SinkChoice::Dsp),
        2 => Some(SinkChoice::Direct),
        3 => Some(SinkChoice::Default),
        _ => None,
    }
}

pub use audivane_protocol::scaled_quantum;

#[derive(Clone, Copy)]
pub(crate) struct SendRawStream(pub(crate) NonNull<pw::sys::pw_stream>);

// Safety: `pw_stream_trigger_process` is thread-safe, and `EngineDriverHandle::stop`
// joins the ALSA thread before streams are dropped on the PipeWire thread.
unsafe impl Send for SendRawStream {}
unsafe impl Sync for SendRawStream {}

pub(crate) struct SharedEngineState {
    pub(crate) io: SynchronizedIo,
    pub(crate) state: AtomicU8,
    pub(crate) format: AtomicU8,
    pub(crate) active_sink: AtomicU8,
    pub(crate) dsp_streaming: AtomicBool,
    pub(crate) direct_streaming: AtomicBool,
    pub(crate) driving: AtomicBool,
    /// Set by PipeWire Registry when >= 1 running node is linked to Direct.
    pub(crate) direct_client_running: AtomicBool,
    /// Set by PipeWire Registry when >= 1 node (any state) is linked to Direct.
    pub(crate) direct_has_links: AtomicBool,
    /// Set by PipeWire Registry when >= 1 node is linked to the DSP sink.
    pub(crate) dsp_has_links: AtomicBool,
    /// Set by PipeWire Registry when >= 1 running node is linked to the DSP
    /// sink.
    pub(crate) dsp_client_running: AtomicBool,
    /// Native sample rate tracked for active Direct/DSP clients (0 = none).
    pub(crate) desired_client_rate: AtomicU32,
    pub(crate) stop: AtomicBool,
    pub(crate) release_requested: AtomicBool,
    pub(crate) dsp_node_id: AtomicU32,
    pub(crate) direct_node_id: AtomicU32,
    pub(crate) graph_rate: AtomicU32,
    pub(crate) output_rate: AtomicU32,
    /// [`RateRatio::to_bits`] of the negotiated ratio.
    pub(crate) ratio: AtomicU64,
    /// Configured target, shared by the PipeWire publisher and RT fallbacks.
    pub(crate) quantum_48k: AtomicU32,
    pub(crate) quantum: AtomicU32,
    pub(crate) alsa_delay_frames: AtomicI64,
    pub(crate) xruns: AtomicU64,
    /// Underrun recoveries since the driver started, across reopens (the
    /// RT thread adds them, [`note_xruns`]; the control thread logs them,
    /// [`log_new_xruns`]).
    pub(crate) xrun_events: AtomicU64,
    pub(crate) ring_underruns: AtomicU64,
    pub(crate) direct_zero_periods: AtomicU64,
    pub(crate) direct_zero_frames: AtomicU64,
    pub(crate) dsp_zero_periods: AtomicU64,
    pub(crate) dsp_zero_frames: AtomicU64,
    pub(crate) direct_short_buffers: AtomicU64,
    pub(crate) dsp_short_buffers: AtomicU64,
    pub(crate) direct_zero_buffers: AtomicU64,
    pub(crate) dsp_zero_buffers: AtomicU64,
    pub(crate) direct_dropped_frames: AtomicU64,
    pub(crate) dsp_dropped_frames: AtomicU64,
    pub(crate) direct_cycles_completed: AtomicU64,
    pub(crate) direct_pushed_frames: AtomicU64,
    pub(crate) dsp_pushed_frames: AtomicU64,
    pub(crate) direct_popped_frames: AtomicU64,
    pub(crate) dsp_popped_frames: AtomicU64,
    pub(crate) direct_drained_prime: AtomicU64,
    pub(crate) dsp_drained_prime: AtomicU64,
    pub(crate) direct_drained_idle: AtomicU64,
    pub(crate) dsp_drained_idle: AtomicU64,
    pub(crate) direct_drained_unused: AtomicU64,
    pub(crate) dsp_drained_unused: AtomicU64,
    pub(crate) reopens: AtomicU64,
    /// Device probes that answered ([`DriverGapCounters::probes`]).
    pub(crate) probes: AtomicU64,
    pub(crate) resumes: AtomicU64,
    pub(crate) rate_switches: AtomicU64,
    pub(crate) fade_outs: AtomicU64,
    pub(crate) fade_ins: AtomicU64,
    pub(crate) idle_stops: AtomicU64,
    pub(crate) drain_silence_periods: AtomicU64,
    pub(crate) prime_silence_periods: AtomicU64,
    pub(crate) carry_frames_out: AtomicU64,
    pub(crate) stream_starts_direct: AtomicU64,
    pub(crate) stream_starts_dsp: AtomicU64,
    pub(crate) stream_pauses_direct: AtomicU64,
    pub(crate) stream_pauses_dsp: AtomicU64,
    /// The audio thread's overload guard ([`crate::rt_overload`]).
    pub(crate) rt: crate::rt_overload::RtOverloadState,
    pub(crate) frames_out: AtomicU64,
    pub(crate) dsp_load_bits: AtomicU64,
    pub(crate) dsp_latency_out: AtomicU64,
    pub(crate) dsp_align_out: AtomicU64,
    pub(crate) dsp_conv_graph: AtomicU64,
    pub(crate) cycles_completed: AtomicU64,
    pub(crate) last_error: Mutex<Option<String>>,
    pub(crate) metadata_warning: Mutex<Option<String>>,
    pub(crate) device_caps: Mutex<Option<DeviceCapabilities>>,
    pub(crate) open_key: Mutex<Option<NegotiatedKey>>,
    /// Opens whose graph the RT thread saw at the rate it opened for (once
    /// per open): a pending graph move landed ([`MoveAttempts`]).
    pub(crate) graph_landings: AtomicU64,
    /// The playback session the RT thread is in ([`PlaybackSessions`]).
    pub(crate) playback_session: AtomicU64,
    pub(crate) effective_policy: Mutex<Option<RatePolicy>>,
    /// Each sink's rates and native base on the open device
    /// ([`crate::rate_caps::RatePolicies`]): Direct runs the graph at native
    /// x1 rates and the ones the engine bypass resampler converts, and the
    /// DSP sink's clients map through its own rates. Read by the PipeWire
    /// thread's rate arbiter.
    pub(crate) sink_policies: Mutex<Option<crate::rate_caps::RatePolicies>>,
    /// Recovered chain-rebuild failure plus the config generation that produced
    /// it. Kept with a generation so a success from an older chain build cannot
    /// clear a warning recorded by a newer one.
    pub(crate) chain_warning: Mutex<ChainWarningState>,
    /// Sink volume ownership (PipeWire thread + control threads).
    pub(crate) sink_volume: Arc<SinkVolumeShared>,
    pub(crate) before_release: Mutex<Option<ReleaseHook>>,
    /// The latest varispeed speed command (control side writes, the RT
    /// thread reads at a DAC wakeup).
    pub(crate) varispeed_cmd: VarispeedCommandSlot,
    /// What the RT thread's varispeed scheduling publishes.
    pub(crate) varispeed: VarispeedDriverStatus,
    /// `rt_load_max`: the largest processing time of one period over the
    /// period's length, over the last one to two seconds (f64 bits).
    pub(crate) rt_load_max_bits: AtomicU64,
    /// The configured device is not there (unplugged, or missing at
    /// start-up). With no output open, the RT thread then runs the graph on
    /// its own clock and discards what the sinks receive, so streams
    /// neither stall nor move to another output. Written by the control
    /// thread.
    pub(crate) device_missing: AtomicBool,
    /// Bumped by the control thread to make the RT thread retry the open
    /// while it has no output (the device came back, or a retry is due).
    pub(crate) device_retry: AtomicU64,
    /// The open device is no longer in the system ([`PresenceWatch`]): the
    /// RT thread hands its output back for a reopen, also while nothing
    /// plays (when ALSA reports nothing). Written by the control thread.
    pub(crate) device_gone: AtomicBool,
}

pub(crate) struct ChainWarning {
    pub(crate) message: String,
    pub(crate) generation: u64,
}

/// Fallback warning plus the newest config generation known to have been
/// published successfully. Both live under one mutex so a failure from an
/// older build that is recorded late (after a newer success already cleared
/// the warning) is rejected instead of resurrecting a stale message.
#[derive(Default)]
pub(crate) struct ChainWarningState {
    pub(crate) warning: Option<ChainWarning>,
    pub(crate) cleared_through: Option<u64>,
}

impl SharedEngineState {
    /// The sink that should drive the DAC now, `None` when neither has a
    /// stream: Direct when a running client feeds it
    /// ([`Self::session_streams`]), else the DSP sink while its node streams.
    pub(crate) fn pick_sink(&self) -> Option<SinkChoice> {
        let (_, direct) = self.session_streams();
        if direct {
            Some(SinkChoice::Direct)
        } else if self.dsp_streaming.load(Ordering::Acquire) {
            Some(SinkChoice::Dsp)
        } else {
            None
        }
    }

    /// Whether each sink (DSP, Direct) has a stream for the playback
    /// sessions ([`PlaybackSessions::observe`]): its node streams and a
    /// running client feeds it. The node's flag alone is not enough (the
    /// driver group runs both nodes while either sink's stream drives it),
    /// and neither is a link (a paused client stays linked), so a paused
    /// client never keeps a playing one on the other sink silent.
    pub(crate) fn session_streams(&self) -> (bool, bool) {
        let fed = |streaming: &AtomicBool, running: &AtomicBool| {
            streaming.load(Ordering::Acquire) && running.load(Ordering::Acquire)
        };
        (
            fed(&self.dsp_streaming, &self.dsp_client_running),
            fed(&self.direct_streaming, &self.direct_client_running),
        )
    }

    pub(crate) fn target_quantum_at(&self, rate: u32) -> u32 {
        scaled_quantum(self.quantum_48k.load(Ordering::Relaxed), rate)
    }

    pub(crate) fn new(cfg: &EngineDriverConfig) -> Self {
        let init_rate = cfg.rate_policy.default_rate.max(8_000);
        let init_q = scaled_quantum(cfg.quantum, init_rate);
        let init_ratio = cfg
            .desired_dsp(0)
            .resolve_ratio_for(SinkChoice::Dsp, init_rate);
        Self {
            io: SynchronizedIo::new(),
            state: AtomicU8::new(state_to_u8(EngineState::Ready)),
            format: AtomicU8::new(0),
            active_sink: AtomicU8::new(0),
            dsp_streaming: AtomicBool::new(false),
            direct_streaming: AtomicBool::new(false),
            driving: AtomicBool::new(false),
            direct_client_running: AtomicBool::new(false),
            direct_has_links: AtomicBool::new(false),
            dsp_has_links: AtomicBool::new(false),
            dsp_client_running: AtomicBool::new(false),
            desired_client_rate: AtomicU32::new(0),
            stop: AtomicBool::new(false),
            release_requested: AtomicBool::new(false),
            dsp_node_id: AtomicU32::new(pw::constants::ID_ANY),
            direct_node_id: AtomicU32::new(pw::constants::ID_ANY),
            graph_rate: AtomicU32::new(init_rate),
            output_rate: AtomicU32::new(init_ratio.output_rate(init_rate).unwrap_or(init_rate)),
            ratio: AtomicU64::new(init_ratio.to_bits()),
            quantum_48k: AtomicU32::new(cfg.quantum),
            quantum: AtomicU32::new(init_q),
            alsa_delay_frames: AtomicI64::new(0),
            xruns: AtomicU64::new(0),
            xrun_events: AtomicU64::new(0),
            ring_underruns: AtomicU64::new(0),
            direct_zero_periods: AtomicU64::new(0),
            direct_zero_frames: AtomicU64::new(0),
            dsp_zero_periods: AtomicU64::new(0),
            dsp_zero_frames: AtomicU64::new(0),
            direct_short_buffers: AtomicU64::new(0),
            dsp_short_buffers: AtomicU64::new(0),
            direct_zero_buffers: AtomicU64::new(0),
            dsp_zero_buffers: AtomicU64::new(0),
            direct_dropped_frames: AtomicU64::new(0),
            dsp_dropped_frames: AtomicU64::new(0),
            direct_cycles_completed: AtomicU64::new(0),
            direct_pushed_frames: AtomicU64::new(0),
            dsp_pushed_frames: AtomicU64::new(0),
            direct_popped_frames: AtomicU64::new(0),
            dsp_popped_frames: AtomicU64::new(0),
            direct_drained_prime: AtomicU64::new(0),
            dsp_drained_prime: AtomicU64::new(0),
            direct_drained_idle: AtomicU64::new(0),
            dsp_drained_idle: AtomicU64::new(0),
            direct_drained_unused: AtomicU64::new(0),
            dsp_drained_unused: AtomicU64::new(0),
            reopens: AtomicU64::new(0),
            probes: AtomicU64::new(0),
            resumes: AtomicU64::new(0),
            rate_switches: AtomicU64::new(0),
            fade_outs: AtomicU64::new(0),
            fade_ins: AtomicU64::new(0),
            idle_stops: AtomicU64::new(0),
            drain_silence_periods: AtomicU64::new(0),
            prime_silence_periods: AtomicU64::new(0),
            carry_frames_out: AtomicU64::new(0),
            stream_starts_direct: AtomicU64::new(0),
            stream_starts_dsp: AtomicU64::new(0),
            stream_pauses_direct: AtomicU64::new(0),
            stream_pauses_dsp: AtomicU64::new(0),
            rt: Default::default(),
            frames_out: AtomicU64::new(0),
            dsp_load_bits: AtomicU64::new(0.0_f64.to_bits()),
            dsp_latency_out: AtomicU64::new(0),
            dsp_align_out: AtomicU64::new(0),
            dsp_conv_graph: AtomicU64::new(0),
            cycles_completed: AtomicU64::new(0),
            last_error: Mutex::new(None),
            metadata_warning: Mutex::new(None),
            device_caps: Mutex::new(None),
            open_key: Mutex::new(None),
            graph_landings: AtomicU64::new(0),
            playback_session: AtomicU64::new(0),
            effective_policy: Mutex::new(None),
            sink_policies: Mutex::new(None),
            chain_warning: Mutex::new(ChainWarningState::default()),
            sink_volume: Arc::new(SinkVolumeShared::new(cfg.sink_volume)),
            before_release: Mutex::new(None),
            varispeed_cmd: VarispeedCommandSlot::default(),
            varispeed: VarispeedDriverStatus::default(),
            rt_load_max_bits: AtomicU64::new(0.0_f64.to_bits()),
            device_missing: AtomicBool::new(false),
            device_retry: AtomicU64::new(0),
            device_gone: AtomicBool::new(false),
        }
    }

    pub(crate) fn set_open_key(&self, key: NegotiatedKey) {
        if let Ok(mut g) = self.open_key.lock() {
            *g = Some(key);
        }
    }

    pub(crate) fn set_device_caps(&self, caps: Option<DeviceCapabilities>) {
        if let Ok(mut g) = self.device_caps.lock() {
            *g = caps;
        }
    }

    /// A probe of the device answered (its capabilities were read).
    pub(crate) fn note_probe(&self) {
        self.probes.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn set_effective_policy(&self, policy: Option<RatePolicy>) {
        if let Ok(mut g) = self.effective_policy.lock() {
            *g = policy;
        }
    }

    pub(crate) fn sink_policies(&self) -> Option<crate::rate_caps::RatePolicies> {
        self.sink_policies.lock().ok().and_then(|g| g.clone())
    }

    pub(crate) fn direct_policy(&self) -> Option<RatePolicy> {
        self.sink_policies().map(|p| p.direct)
    }

    /// Drop the rate policies (no device, or an unusable one).
    pub(crate) fn clear_policies(&self) {
        self.set_effective_policy(None);
        if let Ok(mut g) = self.sink_policies.lock() {
            *g = None;
        }
    }

    /// Publish the policies the driver runs with on the open device.
    pub(crate) fn set_policies(&self, policies: &crate::rate_caps::RatePolicies) {
        self.set_effective_policy(Some(policies.published.clone()));
        if let Ok(mut g) = self.sink_policies.lock() {
            *g = Some(policies.clone());
        }
    }

    /// The output is closed (open failed, reopen aborted, released): drop
    /// what was negotiated with it (format, hence dither depth, and the
    /// effective rates) so the status never shows the previous device's
    /// values. Capabilities stay only when they belong to `device` (the
    /// target was probed, possibly unusable).
    pub(crate) fn clear_negotiation(&self, device: &str) {
        self.format.store(0, Ordering::Release);
        self.clear_policies();
        if let Ok(mut g) = self.device_caps.lock()
            && g.as_ref().is_some_and(|c| c.device != device)
        {
            *g = None;
        }
    }

    pub(crate) fn set_state(&self, s: EngineState) {
        self.state.store(state_to_u8(s), Ordering::Release);
    }

    pub(crate) fn state(&self) -> EngineState {
        state_from_u8(self.state.load(Ordering::Acquire))
    }

    pub(crate) fn set_error(&self, msg: impl Into<String>) {
        if let Ok(mut g) = self.last_error.lock() {
            *g = Some(msg.into());
        }
        self.set_state(EngineState::Error);
    }

    pub(crate) fn clear_error(&self) {
        if let Ok(mut g) = self.last_error.lock() {
            *g = None;
        }
    }

    /// Clear the error only when it is `msg` (a later, different error
    /// stays).
    pub(crate) fn clear_error_if(&self, msg: &str) {
        if let Ok(mut g) = self.last_error.lock()
            && g.as_deref() == Some(msg)
        {
            *g = None;
        }
    }

    pub(crate) fn set_metadata_warning(&self, msg: impl Into<String>) {
        if let Ok(mut g) = self.metadata_warning.lock() {
            *g = Some(msg.into());
        }
    }

    pub(crate) fn clear_metadata_warning(&self) {
        if let Ok(mut g) = self.metadata_warning.lock() {
            *g = None;
        }
    }

    /// Record a recovered chain-rebuild failure without flipping the engine
    /// state: audio keeps playing on a fallback chain and the message still
    /// shows up in the snapshot `error` field.
    pub(crate) fn set_chain_warning(&self, msg: impl Into<String>, generation: u64) {
        if let Ok(mut g) = self.chain_warning.lock() {
            // A strictly newer generation already published successfully: the
            // fallback this failure describes is no longer what is playing.
            if g.cleared_through.is_some_and(|ok| ok > generation) {
                return;
            }
            g.warning = Some(ChainWarning {
                message: msg.into(),
                generation,
            });
        }
    }

    /// Clear a fallback warning once a replacement chain built from
    /// `generation` (or newer) has been published. A stale success from an
    /// older generation never clears a newer failure.
    pub(crate) fn clear_chain_warning_through(&self, generation: u64) {
        if let Ok(mut g) = self.chain_warning.lock() {
            g.cleared_through = Some(g.cleared_through.map_or(generation, |c| c.max(generation)));
            if g.warning
                .as_ref()
                .is_some_and(|warning| warning.generation <= generation)
            {
                g.warning = None;
            }
        }
    }

    pub(crate) fn clear_chain_warning(&self) {
        if let Ok(mut g) = self.chain_warning.lock() {
            g.warning = None;
        }
    }

    /// Per-sink counter selection for the process-callback telemetry.
    #[inline]
    pub(crate) fn cycle_counter(&self, is_direct: bool) -> &AtomicU64 {
        if is_direct {
            &self.direct_cycles_completed
        } else {
            &self.cycles_completed
        }
    }

    #[inline]
    pub(crate) fn note_short_buffer(&self, is_direct: bool) {
        if is_direct {
            self.direct_short_buffers.fetch_add(1, Ordering::Relaxed);
        } else {
            self.dsp_short_buffers.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[inline]
    pub(crate) fn note_zero_buffer(&self, is_direct: bool) {
        if is_direct {
            self.direct_zero_buffers.fetch_add(1, Ordering::Relaxed);
        } else {
            self.dsp_zero_buffers.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[inline]
    pub(crate) fn note_pushed_frames(&self, is_direct: bool, frames: u64) {
        if is_direct {
            self.direct_pushed_frames
                .fetch_add(frames, Ordering::Relaxed);
        } else {
            self.dsp_pushed_frames.fetch_add(frames, Ordering::Relaxed);
        }
    }

    #[inline]
    pub(crate) fn note_dropped_frames(&self, is_direct: bool, frames: u64) {
        if is_direct {
            self.direct_dropped_frames
                .fetch_add(frames, Ordering::Relaxed);
        } else {
            self.dsp_dropped_frames.fetch_add(frames, Ordering::Relaxed);
        }
    }

    pub(crate) fn effective_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .or_else(|| self.metadata_warning.lock().ok().and_then(|g| g.clone()))
            .or_else(|| {
                self.chain_warning
                    .lock()
                    .ok()
                    .and_then(|g| g.warning.as_ref().map(|warning| warning.message.clone()))
            })
    }
}

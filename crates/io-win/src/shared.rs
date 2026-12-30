//! State shared by the driver's threads and the handle: atomics the audio
//! thread writes, and the locked values only the control thread and the
//! handle touch.

use audivane_io_core::driver::{
    DriverGapCounters, EngineDriverSnapshot, ReleaseHook, ReleaseKind, format_from_u8,
    format_to_u8, sink_from_u8, state_from_u8, state_to_u8,
};
use audivane_io_core::lifecycle::NegotiatedKey;
use audivane_io_core::rate_caps::RatePolicies;
use audivane_io_core::varispeed::rt::{VarispeedCommandSlot, VarispeedDriverStatus};
use audivane_protocol::RateRatio;
use audivane_protocol::SampleFormat;
use audivane_protocol::ipc::{DeviceCapabilities, EngineState, SinkChoice};
use std::sync::atomic::{
    AtomicBool, AtomicI64, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct ChainWarning {
    warning: Option<(String, u64)>,
    cleared_through: Option<u64>,
}

#[derive(Default)]
pub(crate) struct Shared {
    pub state: AtomicU8,
    pub format: AtomicU8,
    pub active_sink: AtomicU8,
    pub stop: AtomicBool,
    /// Nonzero from release intent through close, or once stop was requested.
    pub reopen_inhibit: Arc<AtomicUsize>,
    pub graph_rate: AtomicU32,
    pub output_rate: AtomicU32,
    pub ratio: AtomicU64,
    pub quantum: AtomicU32,
    pub delay_frames: AtomicI64,
    pub xruns: AtomicU64,
    pub xrun_events: AtomicU64,
    pub ring_underruns: AtomicU64,
    pub dsp_zero_periods: AtomicU64,
    pub dsp_zero_frames: AtomicU64,
    pub direct_zero_periods: AtomicU64,
    pub direct_zero_frames: AtomicU64,
    pub dsp_popped: AtomicU64,
    pub direct_popped: AtomicU64,
    pub dsp_drained_idle: AtomicU64,
    pub direct_drained_idle: AtomicU64,
    pub dsp_drained_unused: AtomicU64,
    pub direct_drained_unused: AtomicU64,
    pub reopens: AtomicU64,
    pub resumes: AtomicU64,
    pub rate_switches: AtomicU64,
    pub fade_ins: AtomicU64,
    pub idle_stops: AtomicU64,
    pub drain_silence_periods: AtomicU64,
    pub stream_starts_dsp: AtomicU64,
    pub stream_starts_direct: AtomicU64,
    pub probes: AtomicU64,
    /// Events the audio thread dropped because the ring and its stash were full.
    pub event_drops: Arc<AtomicU64>,
    pub missed_events: AtomicU64,
    pub periods: AtomicU64,
    pub frames_out: AtomicU64,
    pub dsp_load: AtomicU64,
    pub rt_load_max: AtomicU64,
    /// Longest wakeup-to-release time of one period, ns, in this stream
    /// (the control thread resets it when a stream starts).
    pub max_cycle_ns: AtomicU64,
    pub latency_out: AtomicU64,
    pub align_out: AtomicU64,
    pub conv_graph: AtomicU64,
    pub playback_session: AtomicU64,
    pub dsp_wanted: AtomicBool,
    pub direct_pcm32: AtomicBool,
    /// No device: the audio thread runs on its own clock.
    pub device_missing: AtomicBool,
    /// The latest varispeed speed command and the overload hold (the
    /// handle writes, the audio thread reads at its next period).
    pub varispeed_cmd: VarispeedCommandSlot,
    /// What the audio thread's varispeed schedule publishes.
    pub varispeed: VarispeedDriverStatus,
    last_error: Mutex<Option<String>>,
    chain_warning: Mutex<ChainWarning>,
    pub device_caps: Mutex<Option<DeviceCapabilities>>,
    pub open_key: Mutex<Option<NegotiatedKey>>,
    pub open_endpoint_id: Mutex<Option<Arc<str>>>,
    pub policies: Mutex<Option<RatePolicies>>,
    /// The rates an open accepts per endpoint (DSP, Direct) on the probed
    /// device: what the player outputs offer.
    pub endpoint_rates: Mutex<crate::endpoint::PublishedRates>,
    /// The endpoints' Direct plays only rates the DAC takes natively
    /// ([`crate::endpoint::EndpointBackend::direct_native_only`]).
    pub direct_native_only: std::sync::atomic::AtomicBool,
    /// Which sources are active and heard ([`crate::composite::InputsPort`],
    /// shared with the endpoints through the handle's volume port): an
    /// open's failure says what to do for the route that asked.
    pub inputs: Arc<crate::composite::InputsPort>,
    pub before_release: Mutex<Option<ReleaseHook>>,
}

impl Shared {
    pub fn new(quantum: u32, rate: u32) -> Self {
        let s = Self::default();
        s.quantum.store(quantum, Ordering::Relaxed);
        s.graph_rate.store(rate, Ordering::Relaxed);
        s.ratio.store(RateRatio::ONE.to_bits(), Ordering::Relaxed);
        s.set_state(EngineState::Switching);
        s
    }

    pub fn set_state(&self, s: EngineState) {
        self.state.store(state_to_u8(s), Ordering::Release);
    }

    pub fn state(&self) -> EngineState {
        state_from_u8(self.state.load(Ordering::Acquire))
    }

    pub fn set_format(&self, f: Option<SampleFormat>) {
        self.format.store(format_to_u8(f), Ordering::Release);
    }

    pub fn set_error(&self, msg: impl Into<String>) {
        if let Ok(mut g) = self.last_error.lock() {
            *g = Some(msg.into());
        }
        self.set_state(EngineState::Error);
    }

    pub fn clear_error(&self) {
        if let Ok(mut g) = self.last_error.lock() {
            *g = None;
        }
    }

    pub fn set_chain_warning(&self, msg: String, generation: u64) {
        if let Ok(mut g) = self.chain_warning.lock() {
            if g.cleared_through.is_some_and(|ok| ok > generation) {
                return;
            }
            g.warning = Some((msg, generation));
        }
    }

    pub fn clear_chain_warning_through(&self, generation: u64) {
        if let Ok(mut g) = self.chain_warning.lock() {
            g.cleared_through = Some(g.cleared_through.map_or(generation, |c| c.max(generation)));
            if g.warning
                .as_ref()
                .is_some_and(|(_, gen_)| *gen_ <= generation)
            {
                g.warning = None;
            }
        }
    }

    pub fn effective_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .or_else(|| {
                self.chain_warning
                    .lock()
                    .ok()
                    .and_then(|g| g.warning.as_ref().map(|(m, _)| m.clone()))
            })
    }

    pub fn set_caps(&self, caps: Option<DeviceCapabilities>) {
        if let Ok(mut g) = self.device_caps.lock() {
            *g = caps;
        }
    }

    pub fn set_policies(&self, p: Option<RatePolicies>) {
        if let Ok(mut g) = self.policies.lock() {
            *g = p;
        }
    }

    /// Whether a player output is the source heard on `sink`'s endpoint
    /// (else a Windows input, or nobody).
    pub fn player_heard_on(&self, sink: SinkChoice) -> bool {
        let slot = crate::endpoint::ep_of(sink);
        self.inputs
            .inputs()
            .any(|(s, player, heard)| s == slot && player && heard)
    }

    pub fn set_open_key(&self, key: NegotiatedKey) {
        if let Ok(mut g) = self.open_key.lock() {
            *g = Some(key);
        }
    }

    /// Run the engine's release hook for `device` (control thread).
    pub fn run_release_hook(&self, kind: ReleaseKind, device: &str) {
        let hook = self.before_release.lock().ok().and_then(|g| g.clone());
        if let Some(h) = hook {
            h(kind, device);
        }
    }

    pub fn load(&self) -> f64 {
        f64::from_bits(self.dsp_load.load(Ordering::Relaxed))
    }

    pub fn snapshot(&self) -> EngineDriverSnapshot {
        let r = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let policies = self.policies.lock().ok().and_then(|g| g.clone());
        let missing = self.device_missing.load(Ordering::Acquire);
        EngineDriverSnapshot {
            state: self.state(),
            error: self.effective_error(),
            format: format_from_u8(self.format.load(Ordering::Acquire)),
            graph_rate: self.graph_rate.load(Ordering::Acquire),
            output_rate: self.output_rate.load(Ordering::Acquire),
            ratio: RateRatio::from_bits(self.ratio.load(Ordering::Acquire)),
            quantum: self.quantum.load(Ordering::Acquire),
            alsa_delay_frames: self.delay_frames.load(Ordering::Relaxed),
            xruns: r(&self.xruns),
            ring_underruns: r(&self.ring_underruns),
            dsp_load: self.load(),
            active_sink: sink_from_u8(self.active_sink.load(Ordering::Acquire)),
            dsp_node: None,
            direct_node: None,
            frames_out: r(&self.frames_out),
            dsp_latency_out_frames: r(&self.latency_out) as usize,
            dsp_align_out_frames: r(&self.align_out) as usize,
            dsp_conv_graph_frames: r(&self.conv_graph) as usize,
            gaps: DriverGapCounters {
                direct_zero_periods: r(&self.direct_zero_periods),
                direct_zero_frames: r(&self.direct_zero_frames),
                dsp_zero_periods: r(&self.dsp_zero_periods),
                dsp_zero_frames: r(&self.dsp_zero_frames),
                ring_underruns: r(&self.ring_underruns),
                direct_popped_frames: r(&self.direct_popped),
                dsp_popped_frames: r(&self.dsp_popped),
                direct_drained_idle: r(&self.direct_drained_idle),
                dsp_drained_idle: r(&self.dsp_drained_idle),
                direct_drained_unused: r(&self.direct_drained_unused),
                dsp_drained_unused: r(&self.dsp_drained_unused),
                reopens: r(&self.reopens),
                resumes: r(&self.resumes),
                rate_switches: r(&self.rate_switches),
                fade_ins: r(&self.fade_ins),
                idle_stops: r(&self.idle_stops),
                drain_silence_periods: r(&self.drain_silence_periods),
                stream_starts_direct: r(&self.stream_starts_direct),
                stream_starts_dsp: r(&self.stream_starts_dsp),
                probes: r(&self.probes),
                dsp_wanted: u64::from(self.dsp_wanted.load(Ordering::Relaxed)),
                xrun_events: r(&self.xrun_events),
                processed_periods: r(&self.periods),
                ..DriverGapCounters::default()
            },
            device_caps: self.device_caps.lock().ok().and_then(|g| g.clone()),
            open_key: self.open_key.lock().ok().and_then(|g| *g),
            playback_session: self.playback_session.load(Ordering::Acquire),
            effective_policy: policies.as_ref().map(|p| p.published.clone()),
            direct_rates: policies
                .as_ref()
                .map(|p| p.direct.allowed_rates.clone())
                .unwrap_or_default(),
            playable_rates: policies.map(|p| p.playable).unwrap_or_default(),
            varispeed: self.varispeed.snapshot(),
            rt_load_max: f64::from_bits(r(&self.rt_load_max)),
            waiting_for_device: missing,
        }
    }

    pub fn note_stream_start(&self, sink: SinkChoice) {
        match sink {
            SinkChoice::Direct => &self.stream_starts_direct,
            _ => &self.stream_starts_dsp,
        }
        .fetch_add(1, Ordering::Relaxed);
    }
}

//! The seam between the engine (real-time audio: ALSA + PipeWire driver +
//! DSP) and the control plane (IPC, config, routing, MPRIS).
//!
//! The control plane only talks to the engine through [`Engine`]; tests use a
//! mock. The engine never calls back into the control plane.

/// Reserved supervisor target while a custom hold is pending or active.
pub(crate) const CUSTOM_HELD: u64 = 1;

use audivane_io_core::driver::DriverGapCounters;
use audivane_io_core::sink_volume::SinkVolumeRequest;
pub use audivane_io_core::varispeed::rt::VarispeedHold;
use audivane_protocol::SampleFormat;
use audivane_protocol::ipc::{
    AbSide, AbStatus, BypassResamplerStatus, DeviceCapabilities, EngineConfig, EngineState,
    LeadMode, Meters, OutputsStatus, SelfTestResult, SinkChoice, Spectrum, VarispeedStatus,
    VolumeStatus,
};

#[derive(Clone, Debug, PartialEq)]
pub struct EngineError {
    /// One of `audivane_protocol::ipc::RpcError` codes.
    pub code: i32,
    pub message: String,
}

impl EngineError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (code {})", self.message, self.code)
    }
}

impl std::error::Error for EngineError {}

/// What the engine knows about itself. The control plane combines this with
/// PipeWire registry facts (streams, volumes) into `ipc::Status`.
#[derive(Clone, Debug, PartialEq)]
pub struct EngineSnapshot {
    pub state: EngineState,
    pub device: String,
    pub error: Option<String>,
    pub format: Option<SampleFormat>,
    pub graph_rate: u32,
    pub output_rate: u32,
    /// DAC rate / graph rate.
    pub ratio: audivane_protocol::RateRatio,
    pub quantum: u32,
    pub alsa_buffer: Option<audivane_protocol::ipc::AlsaBuffer>,
    pub latency_ms: f64,
    /// Filter delay part of `latency_ms`.
    pub filter_latency_ms: f64,
    pub fractional_bridges: [Option<audivane_protocol::design::FractionalBridge>; 2],
    /// The convolution's own delay (its IRs' bulk delay plus the
    /// convolver's block) at the graph rate, ms; part of
    /// `filter_latency_ms`. 0 without convolution.
    pub conv_latency_ms: f64,
    pub xruns: u64,
    pub dsp_load: f64,
    /// Something processes the samples: the DSP chain (enabled and not
    /// passthrough), a digital volume part, or the engine bypass
    /// resampler's conversion.
    pub dsp_active: bool,
    pub active_sink: Option<SinkChoice>,
    pub ab: Option<AbStatus>,
    /// Each Harmonics side's load calibration (A, B): the gain, dB, and
    /// whether its measurement is pending.
    pub load_calibration: [Option<(f64, bool)>; 2],
    pub load_calibration_held_generation: Option<u64>,
    pub volume: Option<VolumeStatus>,
    /// PipeWire node ids of our two sinks, when registered.
    pub dsp_node: Option<u32>,
    pub direct_node: Option<u32>,
    /// Frames handed to ALSA since start.
    pub frames_out: u64,
    /// Config generation currently active on the RT DSP chain.
    pub chain_generation: u64,
    /// Swap sequence of the installed chain, including same-format reopens.
    pub chain_swap_seq: u64,
    /// Cumulative gap/glitch telemetry from the driver.
    pub gaps: DriverGapCounters,
    /// Probed capabilities of the open device.
    pub device_caps: Option<DeviceCapabilities>,
    /// Graph rates offered to PipeWire (configured ∩ device).
    pub effective_rates: Vec<u32>,
    /// Effective rates the device plays natively (Direct runs only at these).
    pub direct_rates: Vec<u32>,
    /// Every engine rate the device plays with the current settings.
    pub playable_rates: Vec<u32>,
    pub effective_default_rate: Option<u32>,
    /// `chain.output.bits` capped at the negotiated format's width.
    pub dither_bits: Option<u32>,
    /// `ab.chain_b.output.bits` capped at the negotiated format's width, when
    /// A/B is configured.
    pub dither_bits_b: Option<u32>,
    /// The engine bypass resampler: converting now, or why not.
    pub bypass_resampler: Option<BypassResamplerStatus>,
    /// Peak RT processing load per period over the last one to two seconds.
    pub rt_load_max: f64,
    /// Applied varispeed state from the audio thread.
    pub varispeed: Option<VarispeedStatus>,
    /// The configured device is not there; the sinks run on the engine's
    /// own clock until it is back.
    pub waiting_for_device: bool,
}

/// The browser output lead mode as io-web defines it.
#[cfg(target_os = "wasi")]
pub(crate) fn io_web_lead(mode: LeadMode) -> audivane_io_web::LeadMode {
    match mode {
        LeadMode::Live => audivane_io_web::LeadMode::Live,
        LeadMode::Safe => audivane_io_web::LeadMode::Safe,
        LeadMode::RenderAhead { ms } => audivane_io_web::LeadMode::RenderAhead { ms },
    }
}

/// The protocol form of the browser output's current lead mode.
#[cfg(target_os = "wasi")]
pub fn protocol_lead(mode: audivane_io_web::LeadMode) -> LeadMode {
    match mode {
        audivane_io_web::LeadMode::Live => LeadMode::Live,
        audivane_io_web::LeadMode::Safe => LeadMode::Safe,
        audivane_io_web::LeadMode::RenderAhead { ms } => LeadMode::RenderAhead { ms },
    }
}

/// Measured wall time of each stage as a fraction of a playback period.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StageLoad {
    pub upsampler: f64,
    pub circuit: f64,
    pub class_ab: f64,
}

/// Varispeed as the overload fallback sees it ([`Engine::varispeed_request`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VarispeedRequest {
    /// Varispeed is requested (also while the fallback holds it off).
    pub wanted: bool,
    /// The stage runs on the audio thread now.
    pub running: bool,
    /// The requested speed.
    pub speed: f64,
    /// The processing budget the driver derates the speed cap for, share
    /// of the period (0.5 at most).
    pub budget: f64,
    /// Requests accepted so far: a new one ends a varispeed fallback step.
    pub requests: u64,
    /// The sequence of the overload hold the audio thread applies
    /// ([`Engine::set_varispeed_hold`]); a retirement (`Off`) counts once
    /// the stage is gone.
    pub hold_ack: u64,
}

impl Default for VarispeedRequest {
    fn default() -> Self {
        Self {
            wanted: false,
            running: false,
            speed: 1.0,
            budget: 0.5,
            requests: 0,
            hold_ack: 0,
        }
    }
}

/// Who asks the engine for a config.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyKind {
    /// A user edit, refused when it brings in a floor-bound circuit this
    /// machine timed too slow.
    Edit,
    /// A bundle load creates a new calibration identity even at the same path.
    CalibrationReload,
    /// Explicit reselection can replace a profile at the same path or reset a fault.
    SpeakerReload,
    /// The service rebuilding what it already plays or falls back to (an
    /// overload step, its end, a rate plan, a device rename): never refused
    /// for that timing; a slow circuit keeps or raises the status warning.
    Internal,
}

pub trait StagedChainEdit {
    /// Build privately. False sends an edit that requires the normal apply path
    /// (for example, an output reopen) back to the caller.
    fn build(&mut self, plan: &RatePlan) -> Result<bool, EngineError>;

    /// Check a declined replacement before returning to serialized apply.
    fn check_fallback(&self) -> Result<(), EngineError> {
        Ok(())
    }

    /// Recheck the landing and publish, with the latest master levels.
    /// On refusal the candidate remains owned by the caller.
    fn commit(&mut self, cfg: &EngineConfig, plan: &RatePlan) -> Result<(), EngineError>;
}

/// Implemented by `engine::RealEngine`; all methods are called from
/// non-real-time threads and may block briefly (never for audio-cycle work).
pub trait Engine: Send + Sync + 'static {
    /// Apply a new configuration: rebuild what changed off the RT thread and
    /// swap it in without a gap (EQ/A-B changes) or with a short mute ramp
    /// (device/rate/ratio changes). A user edit ([`ApplyKind::Edit`]).
    fn apply(&self, cfg: &EngineConfig) -> Result<(), EngineError>;
    /// Can this fixed offset use the normal apply path without a build?
    /// Engines with queued swaps check that every pair can receive the ramp.
    fn can_ramp_ab_offset(&self, _cfg: &EngineConfig) -> bool {
        true
    }

    /// Set the browser output ring's lead mode and reopen the ring at the
    /// new depth (wasm output only). Default: unsupported.
    fn set_lead_mode(&self, _mode: LeadMode) -> Result<(), EngineError> {
        Err(EngineError::new(
            audivane_protocol::ipc::RpcError::BAD_STATE,
            "output lead modes need the browser audio output",
        ))
    }

    /// Capture a filter edit for a live DSP landing, if one is available.
    fn stage_chain_edit(
        &self,
        _cfg: &EngineConfig,
    ) -> Result<Option<Box<dyn StagedChainEdit + '_>>, EngineError> {
        Ok(None)
    }

    /// Update only the master volume, balance and mute.
    fn apply_levels(&self, cfg: &EngineConfig) -> Result<(), EngineError> {
        self.apply(cfg)
    }

    /// Take `cfg`, whose chain A differs from the applied one only in
    /// custom circuit values the playing lanes already swap live
    /// (`custom_live`): no rebuild. `Ok(false)`, with nothing taken, when
    /// a chain built from older values may still land (a resample or
    /// follower build, a deferred swap, followers) or a playing stage
    /// missed the swap: the caller rebuilds. By default an ordinary apply.
    fn apply_live_custom(&self, cfg: &EngineConfig) -> Result<bool, EngineError> {
        self.apply(cfg).map(|()| true)
    }

    fn apply_speaker_reload(&self, cfg: &EngineConfig) -> Result<(), EngineError> {
        self.apply(cfg)
    }

    fn apply_calibration_reload(&self, cfg: &EngineConfig) -> Result<(), EngineError> {
        self.apply(cfg)
    }

    /// [`Self::apply`] for an [`ApplyKind::Internal`] rebuild.
    fn apply_internal(&self, cfg: &EngineConfig) -> Result<(), EngineError> {
        self.apply(cfg)
    }
    /// Apply a transient chain edit only at the observed source and DAC
    /// rate: an overload step, so an [`ApplyKind::Internal`] rebuild.
    fn apply_at_dac_rate(
        &self,
        cfg: &EngineConfig,
        _source: u32,
        _output: u32,
    ) -> Result<(), EngineError> {
        self.apply(cfg)
    }
    fn ab_select(&self, side: AbSide, crossfade_ms: f64) -> Result<AbStatus, EngineError>;
    /// The requested and the fully audible A/B path identities, respectively.
    /// Hops are tagged with the latter. Engines that swap paths override this.
    fn ab_measure_pair(&self) -> (Option<u64>, Option<u64>) {
        let snap = self.snapshot();
        (
            Some(
                snap.load_calibration_held_generation
                    .unwrap_or(snap.chain_generation),
            ),
            Some(snap.chain_generation),
        )
    }

    /// Measured A/B level matching: meter both sides of the running pair
    /// for the measurement `epoch` (0 stops). The audio thread picks it up
    /// on its next block; nothing runs without a pair. No-op by default.
    fn set_ab_measure(&self, _epoch: u32) {}
    /// Append the measurement hops the audio thread completed since the
    /// last call to `out`. Nothing by default.
    fn take_ab_hops(&self, _out: &mut Vec<(u64, audivane_dsp_core::level::ab_measure::AbHop)>) {}
    fn snapshot(&self) -> EngineSnapshot;
    fn direct_precision_limited(&self) -> bool {
        false
    }
    fn windows_endpoint_status(&self) -> Option<audivane_protocol::ipc::WindowsEndpointStatus> {
        None
    }
    /// Windows: hear this input instead of the one playing. No-op by
    /// default.
    fn play_windows_input(
        &self,
        _sink: audivane_protocol::ipc::SinkChoice,
        _source: audivane_protocol::ipc::WindowsInputSource,
    ) {
    }
    /// Consume the latest stage timing for this installed chain.
    fn take_stage_load(&self, _chain_swap_seq: u64) -> Option<StageLoad> {
        None
    }
    /// Current main custom circuit's hold target. Zero outside eligible playback.
    fn custom_hold_token(&self) -> u64 {
        0
    }
    /// Request a hold only if this exact target is still playing.
    fn hold_custom_overload(&self, _token: u64) {}
    fn class_ab_cap_feedback(
        &self,
        _landing: crate::control::overload::class_ab::CapLanding,
    ) -> Option<crate::control::overload::class_ab::CapFeedback> {
        None
    }
    fn class_ab_work_cap(
        &self,
        _landing: crate::control::overload::class_ab::CapLanding,
    ) -> Option<audivane_protocol::ipc::ClassAbWorkCap> {
        None
    }
    fn set_class_ab_work_cap(
        &self,
        _landing: crate::control::overload::class_ab::CapLanding,
        _mode: audivane_protocol::ipc::ClassAbWorkCap,
    ) {
    }
    /// Sample and adapt followers at their own playback deadlines.
    fn govern_follower_solver_rates(&self, _graph_rate: u32) {}
    /// The volume as applied (as in [`EngineSnapshot::volume`]) and a counter
    /// that moves whenever it changes, also without a config change (a staged
    /// hardware raise landing, a mixer readback on an open). The control plane's
    /// level revision counts it. Cheap: no driver round trip.
    fn volume_state(&self) -> (Option<VolumeStatus>, u64) {
        (self.snapshot().volume, 0)
    }
    /// The level the playing chain A's output calibration moves `config`
    /// by for the load in use, dB, when `config` is that side's system and
    /// load (edited or not): what a readout of it applies to match what is
    /// heard. None by default.
    fn load_level_db(&self, _config: &audivane_protocol::HarmonicsConfig) -> Option<f64> {
        None
    }
    /// The convolution guards' warnings of the config applied last
    /// ([`audivane_protocol::ipc::Status::conv_warnings`]). None by default.
    fn conv_warnings(&self) -> Vec<audivane_protocol::ipc::ConvWarning> {
        Vec::new()
    }
    /// A floor-bound circuit the last chain landing timed above real time
    /// ([`audivane_protocol::ipc::Status::circuit_floor`]). None by default.
    fn circuit_floor_warning(&self) -> Option<audivane_protocol::ipc::OverloadReport> {
        None
    }
    /// The enabled convolution items of `convs`, loaded at `rate` as a
    /// chain build loads them (through the engine's IR cache, resampled,
    /// shapes checked), for the response plot. Default: a cache of its own.
    fn load_conv(
        &self,
        convs: &[audivane_protocol::ConvolutionConfig],
        rate: u32,
    ) -> Result<Vec<audivane_dsp_core::convolution::matrix::LoadedConv>, EngineError> {
        crate::engine::load_conv_items(convs, &mut crate::engine::ir::IrCache::new(), rate)
    }
    /// Meters since the previous call (peak window resets on read).
    fn meters(&self) -> Meters;
    /// The limiter's held automatic headroom (dB) the audio thread last
    /// reported, 0 when it is not in the path. Does not reset the meters.
    fn limiter_held_db(&self) -> f64 {
        0.0
    }
    /// Latched fault from the codec stage on the audible DSP route.
    fn codec_fault(&self) -> Option<String> {
        None
    }
    /// Latched fault from the speaker stage on the audible DSP route.
    fn speaker_fault(&self) -> Option<String> {
        None
    }
    /// Extra delay applied by stage overlap on the running main route,
    /// in output frames. 0 when that route uses the ordinary path.
    fn stage_overlap_delay_out_frames(&self) -> u32 {
        0
    }
    /// Advisory price for the DSP route that is playing.
    fn cpu_projection(&self, _swap_seq: u64) -> Option<audivane_protocol::ipc::CpuProjection> {
        None
    }
    /// Latest live spectrum frame, if any has been analysed.
    fn spectrum(&self) -> Option<Spectrum> {
        None
    }
    /// Bumped whenever a new spectrum frame is published.
    fn spectrum_generation(&self) -> u64 {
        0
    }
    /// The harmonics stage's live view: the latest frame, and the analysis
    /// kept on for a few seconds ([`audivane_protocol::ipc::Call::HarmonicsLive`]).
    /// `None`: this engine has none.
    fn harmonics_live(&self) -> Option<audivane_protocol::ipc::HarmonicsLive> {
        None
    }
    /// Stop the live view and forget what it holds (a blind test starts
    /// or ends): the next poll starts afresh.
    fn harmonics_live_suspend(&self) {}
    /// Start a tuning scan of the playing source, superseding any; its
    /// id. Default: no engine to listen with.
    fn detect_tuning(&self) -> Result<u64, EngineError> {
        Err(EngineError::new(
            audivane_protocol::ipc::RpcError::BAD_STATE,
            "tuning detection needs the audio engine",
        ))
    }
    /// The latest tuning scan ([`audivane_protocol::ipc::Status::tuning`]).
    fn tuning_status(&self) -> Option<audivane_protocol::ipc::TuningStatus> {
        None
    }
    /// Start/stop copying samples into the spectrum rings. The event pump
    /// calls this from its subscriber set.
    fn set_spectrum_enabled(&self, _enabled: bool) {}
    fn selftest(&self) -> Result<SelfTestResult, EngineError>;
    /// Volume changes made on our sinks from outside (desktop, media keys,
    /// `wpctl`) while `volume.sink_volume` is `follow`. The control plane
    /// takes the receiver once and turns each request into a volume change.
    fn take_sink_volume_requests(&self) -> Option<std::sync::mpsc::Receiver<SinkVolumeRequest>> {
        None
    }
    /// Show the engine's current volume on our sinks again (after a sink
    /// request was refused or reduced).
    fn refresh_sink_volume(&self) {}
    fn release_device(&self) -> Result<(), EngineError>;
    fn acquire_device(&self) -> Result<(), EngineError>;
    /// The output driver is waiting to reconnect to PipeWire.
    fn pipewire_reconnecting(&self) -> bool {
        false
    }

    /// The audio thread ended and the engine needs to start again.
    fn needs_restart(&self) -> bool {
        false
    }
    fn shutdown(&self);
    /// Multi-device: the master's alignment and each configured follower's
    /// state. `None` (the default): the control plane reports the config
    /// with every follower `off`.
    fn follower_device_caps(&self, _device: &str) -> Option<std::sync::Arc<DeviceCapabilities>> {
        None
    }

    fn outputs(&self) -> Option<OutputsStatus> {
        None
    }
    /// This machine's measured kernel rates, for the CPU admission of new
    /// upsampler settings (`control::cpu_budget`). `None` (the default, and an
    /// engine that is not running) admits everything.
    fn cpu_rates(&self) -> Option<&'static audivane_dsp_core::upsampling::cpu_bench::KernelRates> {
        None
    }

    /// Generation of the last config [`Self::apply`] accepted:
    /// [`EngineSnapshot::chain_generation`] reaches it once the audio
    /// thread runs a chain built for it (after a reopen, when one was
    /// needed). The overload fallback confirms its steps with it. 0 (the
    /// default) for an engine whose chain generation does not move.
    fn applied_generation(&self) -> u64 {
        0
    }

    /// The overload fallback's hold on varispeed ([`VarispeedHold`]):
    /// idempotent, never refused. Returns the hold's sequence (a new one
    /// when it changed), which [`VarispeedRequest::hold_ack`] reaches once
    /// the audio thread applies it. No-op by default (no varispeed, 0).
    fn set_varispeed_hold(&self, _hold: VarispeedHold) -> u64 {
        0
    }

    /// The per-rate upsampler plan ([`RatePlan`]): which source rates
    /// build another upsampler than the config's. The engine uses it for
    /// the chains it builds from now on (an edit, a reopen at a new rate);
    /// the chain playing now changes with the next [`Self::apply`]. No-op
    /// by default.
    fn set_rate_plan(&self, _plan: RatePlan) {}

    /// Varispeed's request and whether its stage runs, for the overload
    /// fallback. Default: not requested.
    fn varispeed_request(&self) -> VarispeedRequest {
        VarispeedRequest::default()
    }

    fn open_endpoint_id(&self) -> Option<std::sync::Arc<str>> {
        None
    }

    fn calibration_revision(&self) -> u64 {
        0
    }

    fn calibration_status_revision(
        &self,
        _cfg: &audivane_protocol::ipc::CalibrationConfig,
    ) -> Option<u64> {
        Some(self.calibration_revision())
    }

    fn calibration_change_message(&self, _expected: u64) -> &'static str {
        "the calibration revision changed"
    }

    /// Measurement playback (`measure_play`): hand `job` to the master's
    /// audio thread and to every follower it routes to (by
    /// [`crate::engine::measure::MeasureDevice::follower`]), or take it
    /// back from all of them (`None`). Default: no engine to play it.
    fn measure_post(
        &self,
        _job: Option<std::sync::Arc<crate::engine::measure::MeasureJob>>,
    ) -> Result<(), EngineError> {
        Err(EngineError::new(
            audivane_protocol::ipc::RpcError::BAD_STATE,
            "measurements need the audio engine",
        ))
    }

    /// Free what the audio threads handed back from earlier measurement
    /// posts (their references to old jobs). Default: nothing to free.
    fn measure_reclaim(&self) {}

    /// Keep an old measurement job an audio thread still holds, and drop it
    /// off the audio threads once that thread handed it back. Default: no
    /// audio threads, so it can go now.
    fn measure_retire(&self, job: std::sync::Arc<crate::engine::measure::MeasureJob>) {
        drop(job);
    }

    /// Enable or disable varispeed and set its target speed, ramp and Keep
    /// pitch without rebuilding the DSP chain. A new request bumps
    /// [`VarispeedRequest::requests`] so the overload fallback ends any
    /// active varispeed step.
    fn set_varispeed(
        &self,
        _cfg: audivane_protocol::ipc::VarispeedConfig,
    ) -> Result<(), EngineError> {
        Ok(())
    }

    /// Stem playback: load, swap, edit or retire the shared stage for
    /// `cfg` without rebuilding the DSP chain (loads run in the
    /// background; status reports them). `retry`: load again a model
    /// that failed, that the runtime guard turned off or that the crash
    /// marker held back. No-op by default.
    fn set_stems(
        &self,
        _cfg: audivane_protocol::ipc::StemsConfig,
        _retry: bool,
    ) -> Result<(), EngineError> {
        Ok(())
    }

    /// The stem stage's status (`None`: the engine has no stems).
    fn stems_status(&self) -> Option<audivane_protocol::ipc::StemsStatus> {
        None
    }

    /// Where stem models are found (`None`: no stems here).
    #[cfg(feature = "stems")]
    fn stems_models(&self) -> Option<audivane_stems::catalog::Models> {
        None
    }
}

/// Chain A's upsampler per source rate: at the rates listed, the engine
/// builds the plan's upsampler in place of the requested one, at the same
/// target (so the device lands where the requested one would). Made by the
/// control plane for one requested upsampler and output section
/// ([`crate::control::cpu_budget::plan_rates`]); it applies only while the
/// config the engine runs carries exactly those, with DSP on.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RatePlan {
    /// The requested chain A upsampler and output section it was made for.
    pub made_for: Option<(
        audivane_protocol::UpsamplerConfig,
        audivane_protocol::OutputConfig,
    )>,
    /// Source (graph) rate and the upsampler built there instead.
    pub rates: Vec<(u32, audivane_protocol::UpsamplerConfig)>,
}

impl RatePlan {
    /// The upsampler built at `graph_rate` for `cfg` in place of its own,
    /// if the plan replaces it there.
    pub fn substitute(
        &self,
        cfg: &EngineConfig,
        graph_rate: u32,
    ) -> Option<&audivane_protocol::UpsamplerConfig> {
        let (up, out) = self.made_for.as_ref()?;
        if !cfg.dsp_enabled || cfg.chain.upsampler != *up || cfg.chain.output != *out {
            return None;
        }
        self.rates
            .iter()
            .find(|(r, _)| *r == graph_rate)
            .map(|(_, u)| u)
    }

    /// `cfg` as the engine builds it at `graph_rate`.
    pub fn apply<'a>(
        &self,
        cfg: &'a EngineConfig,
        graph_rate: u32,
    ) -> std::borrow::Cow<'a, EngineConfig> {
        match self.substitute(cfg, graph_rate) {
            Some(up) => {
                let mut c = cfg.clone();
                c.chain.upsampler = up.clone();
                std::borrow::Cow::Owned(c)
            }
            None => std::borrow::Cow::Borrowed(cfg),
        }
    }
}

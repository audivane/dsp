//! The IPC call dispatcher.
//!
//! [`Service`] is the only place where a control-plane request turns into
//! engine and graph actions. It owns the authoritative [`EngineConfig`], keeps
//! it in sync with the persisted file, and combines engine snapshots with
//! PipeWire facts into protocol replies.
//!
//! Every method here runs on a connection thread (never on an audio thread)
//! and may block briefly on the engine.

mod ab;
mod bundle;
mod chain_edit;
mod custom_circuit;
mod custom_live;
mod dispatch;
mod edits;
mod fallback;
mod follower;
mod harmonics_fit;
mod helpers;
mod identity;
mod lead;
mod persist;
mod preset_api;
mod routing;
mod sink_volume;
mod status;
mod stems;
mod uploads;
mod varispeed;
mod volume;

use super::id::fresh as new_instance_id;
use crate::api::{ApplyKind, Engine, EngineError};
use crate::control::ab_measure::{Measurement, Outcome};
use crate::control::config::{self, ConfigStore};
use crate::control::device_identity;
use crate::control::graph::{Facts, GraphWatcher};
use crate::control::mpris::MprisWatcher;
use crate::control::passthrough::{self, SinkView, StreamView};
use crate::control::persist::Persister;
use crate::control::presets::{self, PresetError, PresetStore};
use crate::control::volume_guard::{self, EPS_DB, LevelGuard, VolumeEventLog};
use crate::platform::devices::{CardFacts, Roots};
use audivane_io_core::sink_volume::SinkVolumeRequest;
use audivane_protocol::ipc::{
    AB_MEASURE_DEFAULT_SECONDS, AB_MEASURE_SECONDS, AbConfig, AbSide, AbStatus, BlockReason, Call,
    DeviceAssignment, DeviceInfo, EngineConfig, EngineState, FollowerConfig, GuardMode, LevelMatch,
    Meters, NowPlaying, OutputsStatus, PartPresetState, Passthrough, Preset, PresetInfo,
    PresetPart, PresetState, ResponseWindowRequest, RoutingMode, RpcError, SinkChoice,
    SinkVolumePolicy, Spectrum, Status, StreamInfo, TiltStatus, Topic, UnresolvedDevice,
    VarispeedConfig, VarispeedStatus, VolumeConfig, VolumeSource, VolumeStatus,
};
use audivane_protocol::{
    ChainConfig, HarmonicsConfig, RateRatio, TiltConfig, UpsamplerConfig, resolve_rate_ratio,
};
use fallback::RatePlanState;
use preset_api::PresetCache;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

/// A tilt design cache key: both sections and the rate.
type TiltDesignKey = (Option<TiltConfig>, Option<TiltConfig>, u32);

/// What the IPC layer must do with a dispatched call.
#[derive(Debug)]
pub enum Dispatch {
    /// Reply with this JSON value.
    Value(Value),
    /// Register the connection for these event topics (and reply `null`).
    Subscribe(Vec<Topic>),
    /// Reply `null`, then stop the daemon.
    Shutdown,
}

/// Shared daemon shutdown latch.
#[derive(Debug, Default)]
pub struct ShutdownFlag {
    state: Mutex<bool>,
    cv: Condvar,
}

impl ShutdownFlag {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn request(&self) {
        if let Ok(mut state) = self.state.lock() {
            *state = true;
            self.cv.notify_all();
        }
    }

    pub fn is_requested(&self) -> bool {
        self.state.lock().map(|s| *s).unwrap_or(false)
    }

    /// Block until a shutdown is requested.
    pub fn wait(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !*state {
            state = self.cv.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Wait for shutdown, or return after `timeout`. Returns true when a
    /// shutdown was requested.
    pub fn wait_timeout(&self, timeout: std::time::Duration) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (state, _) = self
            .cv
            .wait_timeout_while(state, timeout, |s| !*s)
            .unwrap_or_else(|e| e.into_inner());
        *state
    }
}

#[derive(Default)]
struct DispatchGate {
    closing: bool,
    active: usize,
}

struct DispatchGuard<'a> {
    service: &'a Service,
}

impl Drop for DispatchGuard<'_> {
    fn drop(&mut self) {
        let mut gate = self.service.gate.lock().unwrap_or_else(|e| e.into_inner());
        gate.active = gate.active.saturating_sub(1);
        if gate.active == 0 {
            self.service.gate_cv.notify_all();
        }
    }
}

pub struct Service {
    engine: Arc<dyn Engine>,
    /// [`VolumeStatus::instance`]: this daemon process.
    instance: String,
    /// The level state and its [`VolumeStatus::revision`]. Only changed
    /// while the config lock is held (lock order: config, then this).
    levels: Mutex<LevelRevision>,
    /// Serializes all config, preset, routing, and A/B mutations so engine
    /// apply, routing updates, persistence queuing, and preset files stay in
    /// commit order.
    mutation: Mutex<()>,
    /// Targeted filter edits enter in series, before taking the mutation lock.
    chain_edit: Mutex<()>,
    reservations: super::uploads::Reservations,
    /// Config commits other than master level changes, under the mutation lock.
    structural_revision: AtomicU64,
    config: Arc<Mutex<EngineConfig>>,
    store: Option<Arc<ConfigStore>>,
    /// Coalesced writer for `config.json` (None when there is no store).
    persister: Option<Arc<Persister>>,
    /// The active presets (global and per part), as last loaded/saved.
    /// `Status.preset.modified` and `Status.part_presets` compare chain A
    /// with them, so `Status` never has to read the preset dir.
    preset_cache: Mutex<PresetCache>,
    graph: Option<Arc<GraphWatcher>>,
    mpris: Option<Arc<MprisWatcher>>,
    shutdown: Arc<ShutdownFlag>,
    gate: Mutex<DispatchGate>,
    gate_cv: Condvar,
    /// Current A/B side, as last commanded. The engine snapshot is preferred
    /// when it reports one.
    ab_current: Mutex<AbSide>,
    /// A blind test runs (`ab_blind`): status hides the side. Not persisted.
    ab_blind: AtomicBool,
    /// Bumped on every config change (any client or file load); the event
    /// pump uses it to push `Event::Config`.
    config_gen: AtomicU64,
    /// Bumped whenever the preset directory changes through the daemon.
    presets_gen: AtomicU64,
    /// Measurement playback (`measure_play`).
    measurer: super::measure::Measurer,
    harmonics_fits: harmonics_fit::FitJobs,
    /// The custom circuit imports running now.
    custom_imports: custom_circuit::CustomImports,
    /// Live custom circuit value edits queued and the latest outcome.
    live_edits: custom_live::LiveEdits,
    /// This service, for the workers it starts on demand.
    me: std::sync::Weak<Service>,
    /// The stem model import running or last finished.
    stems_imports: stems::StemsImports,
    /// Where uploaded files live (`<data>/files`).
    uploads_root: std::path::PathBuf,
    /// Recently measured upsampler responses, keyed by design and source rate.
    /// Reopening the view is instant; measuring a long kernel is expensive.
    /// Each entry keeps the measured impulse, so zoom windows are evaluated
    /// from it without measuring again.
    upsampler_cache: Mutex<Vec<UpsamplerCacheEntry>>,
    /// Recent convolution response curves (`conv_response`), per loaded IRs
    /// and rate.
    conv_response_cache: super::conv_response::ResponseCache,
    /// Last analytic A/B offset computed from the config: chain A, chain B,
    /// rate and the result.
    ab_offset_cache: Mutex<Option<AbOffsetCacheEntry>>,
    /// Recent tilt design results for status: config, rate, design error.
    tilt_design_cache: Mutex<Vec<(TiltDesignKey, Option<String>)>>,
    /// Volume changes the guard or the ceiling blocked or reduced.
    volume_log: Arc<VolumeEventLog>,
    /// Guard state of the sink volume (`sink_volume: follow`).
    sink_guard: Mutex<LevelGuard>,
    /// DSP overload fallback: maps the requested config to the one the
    /// engine runs ([`super::overload`]).
    overload: Mutex<super::overload::Supervisor>,
    /// Bumped on every fallback step, for `Event::Overload`.
    overload_gen: AtomicU64,
    /// The per-rate upsampler plan the engine holds, what it was made from,
    /// and its status rows ([`super::cpu_budget::plan_rates`]).
    rate_plan: Mutex<RatePlanState>,
    /// The source rate last seen playing on the DSP chain (0: none yet):
    /// admission prices that landing while nothing plays.
    last_source_rate: AtomicU32,
    /// The running measured level match (`ab_measure`), if any.
    ab_measure: Mutex<Option<MeasureRun>>,
    /// The last measurement epoch handed to the engine.
    ab_measure_epoch: AtomicU32,
    /// Why the last measurement ended without a lock ([`AbStatus::measure_error`]).
    ab_measure_error: Mutex<Option<String>>,
    /// The cards as last looked at, and the outputs held closed then
    /// ([`super::device_identity`]).
    identity: Mutex<IdentityState>,
    /// The master DAC's hardware level (`get_hardware_volume`,
    /// `set_hardware_volume`).
    hw_volume: crate::control::hardware_volume::HardwareVolumeControl,
}

/// What [`Service::identity_tick`] saw last.
#[derive(Default)]
struct IdentityState {
    roots: Roots,
    /// The cards at the last look (`None`: look again).
    cards: Option<Vec<CardFacts>>,
    unresolved: Vec<UnresolvedDevice>,
}

/// A running `ab_measure`: the gating state and the pair it measures
/// (chain A and the A/B config, its level left out).
struct MeasureRun {
    measurement: Measurement,
    pair: (ChainConfig, AbConfig),
    /// Swap sequence metered for this run, once the requested pair is audible.
    swap_seq: Option<u64>,
    /// The track playing when it started (or when one was first known).
    track: Option<TrackId>,
    /// The `(graph, output)` rates it measures at, once the engine runs.
    rates: Option<(u32, u32)>,
}

/// A now-playing identity: the player and its `mpris:trackid` when it
/// gives one, else the player and the title, artist and album.
#[derive(Clone, Debug, PartialEq)]
enum TrackId {
    Id(String, String),
    Tags(String, Option<String>, Option<String>, Option<String>),
}

impl From<NowPlaying> for TrackId {
    fn from(n: NowPlaying) -> Self {
        match n.track_id {
            Some(id) => Self::Id(n.player, id),
            None => Self::Tags(n.player, n.title, n.artist, n.album),
        }
    }
}

impl MeasureRun {
    /// Why the run is no longer about what plays: another track or another
    /// rate. An unknown track or a stopped engine is not a change; the
    /// first known value becomes the reference.
    fn changed(
        &mut self,
        track: Option<TrackId>,
        rates: Option<(u32, u32)>,
    ) -> Option<&'static str> {
        match (&self.track, track) {
            (Some(was), Some(now)) if *was != now => return Some("the track changed"),
            (None, now @ Some(_)) => self.track = now,
            _ => {}
        }
        match (self.rates, rates) {
            (Some(was), Some(now)) if was != now => return Some("the sample rate changed"),
            (None, now @ Some(_)) => self.rates = now,
            _ => {}
        }
        None
    }
}

/// The pair a measurement is valid for: chain A and the A/B config apart
/// from its level (the measurement taps both sides before the gains) and
/// its label.
fn measured_pair(cfg: &EngineConfig) -> Option<(ChainConfig, AbConfig)> {
    cfg.ab.as_ref().map(|ab| {
        (
            cfg.chain.clone(),
            AbConfig {
                level: LevelMatch::Off,
                label: None,
                ..ab.clone()
            },
        )
    })
}

type AbOffsetCacheEntry = (
    ChainConfig,
    ChainConfig,
    u32,
    AbLevel,
    Result<AbGains, String>,
);

use audivane_dsp_core::level::ab_level::{AbGains, AbLevel};
use audivane_dsp_core::upsampling::resample::MeasuredUpsampler;

/// Keyed by design, source rate and the engine's largest input block there
/// (the latency it reports counts that block).
/// Config, source rate, block, pipelines, bridge, and the tunable
/// cascade stage measured alone.
type UpsamplerCacheKey = (
    UpsamplerConfig,
    u32,
    usize,
    usize,
    Option<audivane_dsp_core::upsampling::design::fractional::Bridge>,
    Option<u32>,
);
type UpsamplerCacheEntry = (UpsamplerCacheKey, Arc<MeasuredUpsampler>);

/// How many measured responses to keep. Reopening a view usually replays one
/// of a handful of source rates.
const UPSAMPLER_CACHE_LEN: usize = 4;
/// Impulse samples kept across the cache beyond the most recent entry
/// (16 Mi f64 = 128 MiB). A 4M-tap kernel is about 4 Mi samples.
const UPSAMPLER_CACHE_SAMPLES: usize = 16 << 20;

/// The level state a [`VolumeStatus::revision`] counts changes of: the
/// effective volume (after the range and the ceiling), balance and mute.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Levels {
    volume_db: f64,
    balance_db: f64,
    muted: bool,
}

struct LevelRevision {
    levels: Levels,
    /// [`Engine::volume_state`]'s generation the revision last counted.
    applied_generation: u64,
    revision: u64,
}

fn levels_of(cfg: &EngineConfig) -> Levels {
    Levels {
        volume_db: crate::engine::volume::target_db(&cfg.volume),
        balance_db: cfg.volume.balance_db,
        muted: cfg.volume.muted,
    }
}

impl Service {
    pub fn new(
        engine: Arc<dyn Engine>,
        config: EngineConfig,
        store: Option<Arc<ConfigStore>>,
        graph: Option<Arc<GraphWatcher>>,
        mpris: Option<Arc<MprisWatcher>>,
        shutdown: Arc<ShutdownFlag>,
    ) -> Arc<Self> {
        Self::new_with_uploads(
            engine,
            config,
            store,
            graph,
            mpris,
            shutdown,
            super::uploads::default_root(),
        )
    }

    /// [`Self::new`] with an explicit uploads folder (tests, or a daemon
    /// whose data folder was chosen elsewhere).
    pub fn new_with_uploads(
        engine: Arc<dyn Engine>,
        mut config: EngineConfig,
        store: Option<Arc<ConfigStore>>,
        graph: Option<Arc<GraphWatcher>>,
        mpris: Option<Arc<MprisWatcher>>,
        shutdown: Arc<ShutdownFlag>,
        uploads_root: std::path::PathBuf,
    ) -> Arc<Self> {
        config.outputs.park_excess();
        super::id::ensure_outputs(&mut config.outputs.followers);
        let persister = store
            .as_ref()
            .map(|store| Persister::new(Arc::clone(store)));
        let preset_cache = PresetCache::default().refreshed(store.as_ref(), &config);
        // The engine runs the startup config already: judged like an
        // accepted edit, so it can count as the last one that ran fine.
        let mut overload = super::overload::Supervisor::default();
        overload.seed(&config, engine.applied_generation());
        let seed_upsampler = config.dsp_enabled
            && !matches!(
                config.chain.upsampler.target,
                audivane_protocol::RateTarget::Off
            );
        let startup_cfg = seed_upsampler.then(|| config.clone());
        let instance = new_instance_id();
        let config_slot = Arc::new(Mutex::new(config.clone()));
        let service = Arc::new_cyclic(|me| Self {
            me: me.clone(),
            live_edits: custom_live::LiveEdits::default(),
            engine,
            instance: instance.clone(),
            levels: Mutex::new(LevelRevision {
                levels: levels_of(&config),
                applied_generation: 0,
                revision: 1,
            }),
            mutation: Mutex::new(()),
            chain_edit: Mutex::new(()),
            reservations: Default::default(),
            structural_revision: AtomicU64::new(0),
            config: Arc::clone(&config_slot),
            store,
            persister,
            preset_cache: Mutex::new(preset_cache),
            graph,
            mpris,
            shutdown,
            gate: Mutex::new(DispatchGate::default()),
            gate_cv: Condvar::new(),
            ab_current: Mutex::new(AbSide::A),
            ab_blind: AtomicBool::new(false),
            config_gen: AtomicU64::new(0),
            presets_gen: AtomicU64::new(0),
            measurer: super::measure::Measurer::new(instance),
            harmonics_fits: harmonics_fit::FitJobs::default(),
            custom_imports: custom_circuit::CustomImports::default(),
            stems_imports: stems::StemsImports::default(),
            uploads_root: uploads_root.clone(),
            upsampler_cache: Mutex::new(Vec::new()),
            conv_response_cache: Default::default(),
            ab_offset_cache: Mutex::new(None),
            tilt_design_cache: Mutex::new(Vec::new()),
            volume_log: Arc::new(VolumeEventLog::default()),
            sink_guard: Mutex::new(LevelGuard::default()),
            overload: Mutex::new(overload),
            overload_gen: AtomicU64::new(0),
            rate_plan: Mutex::new(RatePlanState::default()),
            last_source_rate: AtomicU32::new(0),
            ab_measure: Mutex::new(None),
            ab_measure_epoch: AtomicU32::new(0),
            ab_measure_error: Mutex::new(None),
            identity: Mutex::new(IdentityState::default()),
            hw_volume: crate::control::hardware_volume::HardwareVolumeControl::new(Arc::new(
                crate::control::hardware_volume::AlsaMixer(config_slot),
            )),
        });
        if let Some(cfg) = startup_cfg {
            service.sync_rate_plan(&cfg);
        }
        super::uploads::clean_removing(&uploads_root);
        service
    }

    /// The uploads folder (`<data>/files`).
    pub fn uploads_root(&self) -> &std::path::Path {
        &self.uploads_root
    }

    pub fn engine(&self) -> &Arc<dyn Engine> {
        &self.engine
    }

    pub fn shutdown_flag(&self) -> Arc<ShutdownFlag> {
        Arc::clone(&self.shutdown)
    }

    fn lock_mutation(&self) -> MutexGuard<'_, ()> {
        self.mutation.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_config(&self) -> MutexGuard<'_, EngineConfig> {
        self.config.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Look up a measured response and move it to the front (most recent).
    fn cached_upsampler_response(&self, key: &UpsamplerCacheKey) -> Option<Arc<MeasuredUpsampler>> {
        let mut cache = self
            .upsampler_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let position = cache.iter().position(|(cached, _)| cached == key)?;
        let entry = cache.remove(position);
        let measured = Arc::clone(&entry.1);
        cache.insert(0, entry);
        Some(measured)
    }

    fn store_upsampler_response(&self, key: UpsamplerCacheKey, measured: Arc<MeasuredUpsampler>) {
        let mut cache = self
            .upsampler_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if cache.iter().any(|(cached, _)| cached == &key) {
            return;
        }
        cache.insert(0, (key, measured));
        // The newest entry always stays; older ones only while the kept
        // impulses fit the sample budget.
        let mut samples = 0usize;
        let mut keep = 0usize;
        for (index, (_, entry)) in cache.iter().enumerate() {
            samples = samples.saturating_add(entry.impulse_len());
            if index > 0 && (index >= UPSAMPLER_CACHE_LEN || samples > UPSAMPLER_CACHE_SAMPLES) {
                break;
            }
            keep = index + 1;
        }
        cache.truncate(keep);
    }

    /// Chain A's output section with the dither bits capped at the
    /// negotiated format: what `match_output` resolves against. A/B configs
    /// share chain A's upsampler and output, so it is the only one.
    fn effective_output(&self, cfg: &EngineConfig) -> audivane_protocol::OutputConfig {
        let mut output = cfg.chain.output;
        output.bits =
            audivane_protocol::effective_dither_bits(output.bits, self.engine.snapshot().format);
        output
    }

    pub fn config(&self) -> EngineConfig {
        self.lock_config().clone()
    }

    pub fn graph(&self) -> Option<&Arc<GraphWatcher>> {
        self.graph.as_ref()
    }

    fn facts(&self) -> Facts {
        #[cfg(target_os = "wasi")]
        {
            let mut facts = self.graph.as_ref().map(|g| g.facts()).unwrap_or_default();
            crate::control::player_source::extend_facts(&mut facts);
            facts
        }
        #[cfg(not(target_os = "wasi"))]
        {
            self.graph.as_ref().map(|g| g.facts()).unwrap_or_default()
        }
    }

    /// Apply the routing half of `cfg` to the graph watcher.
    ///
    /// Callers must hold `self.mutation` so routing updates are serialized in
    /// commit order.
    fn apply_routing_locked(&self, cfg: &EngineConfig) {
        let Some(graph) = &self.graph else { return };
        #[cfg(windows)]
        graph.set_shared_rate(cfg.rate.default_rate);
        graph.set_volume_guard(cfg.volume.guard, Arc::clone(&self.volume_log));
        match &cfg.routing {
            RoutingMode::System => {
                graph.set_rules(Vec::new());
                // While the device is released our sinks do not exist: a
                // default pointing at them would leave the session silent.
                // `acquire_device` re-applies this.
                let released = self.engine.snapshot().state == EngineState::Idle;
                graph.set_system_default(!released);
            }
            RoutingMode::Apps { rules } => {
                if let Some(reason) = graph.app_routing_unavailable() {
                    // No per-app routing here: route everything instead,
                    // as system mode does (`routing_note` says why).
                    log::warn!("per-app routing is not available ({reason}); routing system-wide");
                    graph.set_rules(Vec::new());
                    let released = self.engine.snapshot().state == EngineState::Idle;
                    graph.set_system_default(!released);
                } else {
                    graph.set_system_default(false);
                    graph.set_rules(rules.clone());
                }
            }
        }
    }

    /// Why routing does not work as configured, for `Status.routing_note`.
    pub(super) fn routing_note(&self, cfg: &EngineConfig) -> Option<String> {
        let graph = self.graph.as_ref()?;
        if let Some(reason) = graph.default_routing_unavailable() {
            return Some(format!(
                "Audivane DSP cannot be made the default output here: {reason}"
            ));
        }
        match &cfg.routing {
            RoutingMode::Apps { .. } => graph.app_routing_unavailable().map(|reason| {
                format!(
                    "Per-app routing is not available here ({reason}). Audivane DSP is the \
                     default output instead."
                )
            }),
            RoutingMode::System => None,
        }
    }

    fn enter_dispatch(&self) -> Result<DispatchGuard<'_>, RpcError> {
        let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        if gate.closing {
            return Err(RpcError {
                code: RpcError::BAD_STATE,
                message: "daemon is shutting down".into(),
            });
        }
        gate.active += 1;
        Ok(DispatchGuard { service: self })
    }

    /// Stop admitting new dispatches/mutations.
    pub fn begin_shutdown(&self) {
        let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        gate.closing = true;
        self.gate_cv.notify_all();
        drop(gate);
        self.custom_imports.cancel_all();
        self.measurer.begin_shutdown();
    }

    pub(super) fn measurement_engine_closed(&self) {
        self.measurer.engine_closed();
    }

    /// Stop admitting new dispatches and wait until every active dispatch has
    /// finished.
    pub fn drain_dispatches(&self) {
        let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        gate.closing = true;
        drop(gate);
        self.custom_imports.cancel_all();
        let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        while gate.active > 0 {
            gate = self.gate_cv.wait(gate).unwrap_or_else(|e| e.into_inner());
        }
    }
}

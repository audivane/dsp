//! The control side: one thread per follower, its chains, and the host that
//! keeps them in step with the master's config.

use super::align::{
    LagControl, comp_need_of, expected_need_ms, floor_lag_ms, lead_needed_ms, need_of, unplaced,
};
use super::controls::{FollowerControls, MAX_TRIM_MS};
use super::device::{
    FollowerPcmOpen, PlatformFollowerPcm, RunExit, fault_text, playable_engine_rates, run_device,
};
use super::governor::{SolverGovernor, State as SolverState};
use super::rt::{FollowerParams, FollowerRt};
use super::status::{FollowerSnapshot, FollowerState, FollowerStatus};
use super::swaps::{ChainSwapHost, ChainSwaps, PlaybackIdentity, chain_swaps};
use crate::engine::ir::{ConvolutionSources, IrCache};
use crate::engine::measure::MeasureJob;
use crate::engine::processor::ActiveChain;
use crate::engine::tee::{MAX_FOLLOWERS, TeeHost, TeeReader, TeeShared};
use crate::engine::workers::{self, FollowerWorker};
use crate::platform::rt as thread_rt;
use audivane_dsp_core::cpu_bench::KernelRates;
use audivane_io_core::lifecycle::Rungs;
use audivane_protocol::ipc::{self, DeviceCapabilities, EngineConfig, FollowerConfig};
use audivane_protocol::{CircuitSolverRate, RateRatio, SampleFormat};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The follower thread's real-time priority: one below the master's (20).
pub const FOLLOWER_RT_PRIORITY: u32 = 19;

/// Builds a follower's chain from its config slot for its device: the
/// graph rate, the ratio it opened at and its sample format (off the audio
/// path).
pub(crate) type ChainBuilder = Arc<
    dyn Fn(
            &EngineConfig,
            u32,
            RateRatio,
            SampleFormat,
            Option<&FollowerWorker>,
            Option<&KernelRates>,
        ) -> Result<BuiltFollowerChain, ChainBuildError>
        + Send
        + Sync,
>;

pub(crate) struct BuiltFollowerChain {
    pub chain: ActiveChain,
    pub convolution: ConvolutionSources,
}

#[derive(Debug)]
pub enum ChainBuildError {
    Landing(String),
    Other(String),
}

impl std::fmt::Display for ChainBuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Landing(s) | Self::Other(s) => f.write_str(s),
        }
    }
}

const PCM_REPROBE_DELAY: Duration = Duration::from_secs(2);

struct LandingRefusals {
    key: (u32, u32, Option<Arc<DeviceCapabilities>>),
    measured_price: bool,
    ratios: Rungs,
    last_error: Option<String>,
    next_probe: Option<Instant>,
}

impl Default for LandingRefusals {
    fn default() -> Self {
        Self {
            key: (0, 0, None),
            measured_price: false,
            ratios: Rungs::EMPTY,
            last_error: None,
            next_probe: None,
        }
    }
}

impl LandingRefusals {
    fn refresh(&mut self, rate: u32, generation: u32, caps: Option<Arc<DeviceCapabilities>>) {
        let key = (rate, generation, caps);
        if self.key != key {
            self.key = key;
            self.clear_refusals();
        }
    }

    fn refresh_price(&mut self, measured: bool) {
        if self.pricing_changed(measured) {
            self.measured_price = measured;
            self.clear_refusals();
        }
    }

    fn pricing_changed(&self, measured: bool) -> bool {
        self.measured_price != measured
    }

    fn clear_refusals(&mut self) {
        self.ratios = Rungs::EMPTY;
        self.last_error = None;
    }

    fn schedule_reprobe(&mut self, now: Instant) {
        self.next_probe.get_or_insert(now + PCM_REPROBE_DELAY);
    }

    fn reprobe_if_due(
        &mut self,
        now: Instant,
        requested: bool,
        probe: impl FnOnce() -> Option<Arc<DeviceCapabilities>>,
    ) -> Option<Arc<DeviceCapabilities>> {
        if !requested && self.next_probe.is_none_or(|at| now < at) {
            return None;
        }
        self.next_probe = None;
        let caps = probe()?;
        // A failed probe or a repeat of the old capabilities leaves the
        // old refusals intact. Only a different successful probe clears them.
        self.refresh(self.key.0, self.key.1, Some(caps.clone()));
        Some(caps)
    }

    fn open_chain<T, C>(
        &mut self,
        mut open: impl FnMut(
            &Rungs,
        ) -> Result<
            (T, RateRatio, SampleFormat, Option<Arc<DeviceCapabilities>>),
            OpenFailure,
        >,
        mut build: impl FnMut(RateRatio, SampleFormat) -> Result<C, ChainBuildError>,
    ) -> Result<(T, C), OpenFailure> {
        loop {
            let (pcm, ratio, format, caps) = match open(&self.ratios) {
                Err(e @ (OpenFailure::Device(_) | OpenFailure::Exhausted)) => {
                    // A replug can leave a stale plan or a blind ladder
                    // with no PCM the device will open.
                    self.schedule_reprobe(Instant::now());
                    return Err(e);
                }
                result => result?,
            };
            self.refresh(self.key.0, self.key.1, caps);
            match build(ratio, format) {
                Ok(chain) => {
                    self.next_probe = None;
                    return Ok((pcm, chain));
                }
                Err(ChainBuildError::Landing(e))
                    if !self.ratios.contains(ratio)
                        && self.ratios.as_slice().len()
                            < audivane_io_core::lifecycle::MAX_RUNGS =>
                {
                    self.ratios.push(ratio);
                    self.last_error = Some(e);
                    drop(pcm);
                }
                Err(e) => return Err(OpenFailure::Chain(e.to_string())),
            }
        }
    }
}

enum OpenFailure {
    Superseded,
    Exhausted,
    Device(String),
    Chain(String),
}

/// A follower's period in graph frames for `period_ms` at `graph_rate` and
/// the ratio it asks for: the power of two of device frames nearest
/// `period_ms` at that device rate (5 ms: 4096 frames at 768 kHz, 256 at
/// 48 kHz), in graph frames (the device's open scales it back by the ratio
/// it lands at), within 32..=8192.
pub fn period_graph_for(period_ms: f64, graph_rate: u32, desired: RateRatio) -> u32 {
    let ms = if period_ms.is_finite() && period_ms > 0.0 {
        period_ms
    } else {
        ipc::FOLLOWER_DEFAULT_PERIOD_MS
    };
    let out_rate = f64::from(desired.output_rate(graph_rate).unwrap_or(graph_rate));
    let frames = (ms * 1e-3 * out_rate).max(1.0);
    let pow2 = frames.log2().round().exp2();
    let graph = (pow2 * f64::from(desired.down.max(1)) / f64::from(desired.up.max(1))).round();
    graph.clamp(32.0, 8192.0) as u32
}

/// The rate ratio the engine would pick for a device at a graph rate.
pub type RatioFn = Arc<dyn Fn(&EngineConfig, u32) -> RateRatio + Send + Sync>;

pub type LadderFn =
    Arc<dyn Fn(&EngineConfig, u32, Option<&DeviceCapabilities>) -> Vec<RateRatio> + Send + Sync>;

/// Follower `f`'s offset to the master's level while it follows: its
/// `volume_db` minus the master's volume it was set at (`follow_ref_db`;
/// without one, the master's configured level now, as the config's
/// normalization sets it).
pub fn follow_offset_db(f: &FollowerConfig, master: &EngineConfig) -> Option<f64> {
    f.follow_volume.then(|| {
        let r = f
            .follow_ref_db
            .filter(|r| r.is_finite())
            .unwrap_or_else(|| crate::engine::volume::target_db(&master.volume));
        f.volume_db - r
    })
}

/// The follower's part of a loaded room calibration that is switched off
/// (`bundle_enable`): it is muted however its own `enabled` is set (that
/// field is kept: turning the calibration back on restores it).
pub fn muted_by_calibration(master: &EngineConfig, device: &str) -> bool {
    master
        .calibration
        .as_ref()
        .is_some_and(|c| !c.enabled && c.followers.iter().any(|p| p.device == device))
}

/// The level follower `f` plays at while the master's level is
/// `master_db` (the master's effective, played volume, as the follower
/// tracks it): its `volume_db`, moved by the master's change since
/// `follow_ref_db` when it follows, within `-120..=0` dB (what its
/// `volume_db` can hold, so unticking or unloading keeps it).
pub fn followed_level_db(f: &FollowerConfig, master_db: f64) -> f64 {
    let level = match (f.follow_volume, f.follow_ref_db) {
        (true, Some(r)) if r.is_finite() && master_db.is_finite() => f.volume_db + master_db - r,
        _ => f.volume_db,
    };
    level.clamp(ipc::VOLUME_MIN_DB, 0.0)
}

/// How a follower is opened (internal: no protocol yet).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FollowerOptions {
    /// Its delay behind the master, ms (±[`MAX_TRIM_MS`]).
    pub trim_ms: f64,
    /// Its digital volume, dB.
    pub volume_db: f64,
    /// Its offset to the master's level, while it follows
    /// ([`follow_offset_db`]).
    pub follow_offset_db: Option<f64>,
    /// Its period in graph frames, fixed (tests; `None`: from its
    /// `period_ms`, [`period_graph_for`]).
    pub period_graph: Option<u32>,
    /// Its device period, ms ([`FollowerConfig::period_ms`]; `None`: the
    /// default).
    pub period_ms: Option<f64>,
    pub buffer_periods: u32,
}

impl Default for FollowerOptions {
    fn default() -> Self {
        Self {
            trim_ms: 0.0,
            volume_db: 0.0,
            follow_offset_db: None,
            period_graph: None,
            period_ms: None,
            buffer_periods: 3,
        }
    }
}

/// One running follower.
struct FollowerHandle {
    controls: Arc<FollowerControls>,
    status: Arc<FollowerStatus>,
    config: Arc<Mutex<ChainRequest>>,
    /// What its device opened at (graph rate, ratio, format), while open:
    /// a config edit builds its new chain for it.
    opened: Arc<Mutex<Option<OpenedAt>>>,
    swaps: ChainSwapHost,
    thread: Option<JoinHandle<()>>,
    lag: LagControl,
    solver: SolverGovernor,
    reported_rejection: Option<PlaybackIdentity>,
    /// It plays its own chain (a patch), as of the last config.
    patched: bool,
}

struct ChainRequest {
    config: EngineConfig,
    /// The inputs of the latest accepted chain for this configuration.
    convolution: Option<ConvolutionSources>,
    worker: Option<Arc<FollowerWorker>>,
}

impl ChainRequest {
    fn new(config: EngineConfig) -> Self {
        Self {
            config,
            convolution: None,
            worker: None,
        }
    }
}

/// A follower's graph rate, ratio, sample format, open generation and
/// whether a rejected build displaced its preferred landing.
type OpenedAt = (u32, RateRatio, SampleFormat, u32, bool);

/// Whether an edit from `a` to `b` changes what a chain is built from.
fn chain_inputs_differ(a: &EngineConfig, b: &EngineConfig) -> bool {
    a.dsp_enabled != b.dsp_enabled || a.quantum != b.quantum || a.chain != b.chain
}

impl FollowerHandle {
    fn reap(&mut self) {
        self.swaps.reap();
        let playing = self.status.playing();
        if playing.open == 0 {
            return;
        }
        let requested = self.status.requested(playing.open);
        if self.status.rejected(requested) && self.reported_rejection != Some(requested) {
            self.reported_rejection = Some(requested);
            self.status.set_error(Some(
                "chain swap failed during playback. The previous chain is still playing".into(),
            ));
            if playing == requested {
                *self.solver.state(playing) = SolverState::Refused;
            }
        } else if self
            .reported_rejection
            .is_some_and(|rejected| rejected != requested)
            && playing == requested
        {
            self.reported_rejection = None;
            self.status.set_error(None);
        }
    }

    fn build_worker(&self) -> Option<Arc<FollowerWorker>> {
        if self.status.worker_pending.load(Ordering::Acquire) {
            return None;
        }
        self.config.lock().unwrap().worker.clone()
    }

    fn stop(&mut self) {
        self.controls.stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// What a follower thread needs.
struct ThreadArgs {
    device: String,
    reader: TeeReader,
    shared: TeeShared,
    config: Arc<Mutex<ChainRequest>>,
    build: ChainBuilder,
    opts: FollowerOptions,
    status: Arc<FollowerStatus>,
    controls: Arc<FollowerControls>,
    ladder: LadderFn,
    opened: Arc<Mutex<Option<OpenedAt>>>,
    swaps: ChainSwaps,
}

/// Register before promoting, and clear the TID even if the playback loop
/// unwinds. Both ends of a pair can be demoted by SIGXCPU.
struct PlaybackPriority<'a> {
    tid: Option<i32>,
    worker: Option<&'a FollowerWorker>,
}

impl<'a> PlaybackPriority<'a> {
    fn enter(device: &str, worker: Option<&'a FollowerWorker>) -> Self {
        let tid = thread_rt::register_helper_thread();
        let guard = Self { tid, worker };
        if let Some(worker) = worker {
            worker.set_owner(tid);
        }
        if tid.is_none() || thread_rt::try_promote_current_thread_rt(FOLLOWER_RT_PRIORITY).is_none()
        {
            log::warn!("follower {device}: no real-time priority");
        }
        guard
    }
}

impl Drop for PlaybackPriority<'_> {
    fn drop(&mut self) {
        let _ = thread_rt::demote_current_thread();
        if let Some(worker) = self.worker {
            worker.set_owner(None);
        }
        if let Some(tid) = self.tid {
            thread_rt::unregister_helper_thread(tid);
        }
    }
}

/// Sleep `total` in short steps, returning early on a stop.
fn nap(controls: &FollowerControls, total: Duration) {
    nap_until(controls, total, || false);
}

fn nap_until(controls: &FollowerControls, total: Duration, ready: impl Fn() -> bool) -> bool {
    let step = Duration::from_millis(20);
    let mut left = total;
    while !controls.stopping() {
        if ready() {
            return true;
        }
        if left.is_zero() {
            break;
        }
        let d = left.min(step);
        std::thread::sleep(d);
        left -= d;
    }
    false
}

/// Publish what a follower's probe says it plays with its chain now: the
/// engine rates whose ladder lands on a (rate, format) of its device. A
/// chain edit changes the ladder, so it is called on an open and on every
/// config change, not only on an open. No probe: rates stay unknown.
pub(super) fn publish_playable(
    status: &FollowerStatus,
    caps: Option<&DeviceCapabilities>,
    cfg: &EngineConfig,
    ladder: &LadderFn,
) {
    if let Some(c) = caps {
        status.set_playable_rates(playable_engine_rates(c, cfg, ladder));
    }
}

/// The follower thread: open, build, play; on a loss or a rate change,
/// close and do it again.
fn follower_thread(a: ThreadArgs) {
    #[cfg(target_os = "linux")]
    audivane_io_alsa::silence_alsa_lib_on_this_thread();
    let ThreadArgs {
        device,
        reader,
        shared,
        config,
        build,
        opts,
        status,
        controls,
        ladder,
        opened,
        swaps,
    } = a;
    let mut reader = Some(reader);
    let mut swaps = Some(swaps);
    let set_opened = |o: Option<OpenedAt>| {
        if let Ok(mut g) = opened.lock() {
            *g = o;
        }
    };
    let mut first = true;
    // The device's probe, kept across reopens (it holds the same device).
    let mut caps: Option<Arc<DeviceCapabilities>> = None;
    let mut refusals = LandingRefusals::default();
    let mut probe_on_reopen = false;
    while !controls.stopping() {
        let graph_rate = shared.graph_rate.load(Ordering::Relaxed);
        if graph_rate == 0 {
            nap(&controls, Duration::from_millis(50));
            continue;
        }
        if !first {
            status.reopens.fetch_add(1, Ordering::Relaxed);
        }
        first = false;
        status.clear_auto_solver_rate();
        status.set_state(FollowerState::Opening);
        let open = (status.reopens.load(Ordering::Relaxed) as u32).wrapping_add(1);
        let (cfg, worker, identity) = match config.lock() {
            Ok(c) => (
                c.config.clone(),
                c.worker.clone(),
                PlaybackIdentity {
                    open,
                    config: status.config_generation.load(Ordering::Acquire),
                },
            ),
            Err(_) => break,
        };
        let worker_open = worker.as_deref().map(FollowerWorker::prepare_for_open);
        let measured = crate::control::cpu_budget::measured();
        refusals.refresh_price(measured.is_some());
        refusals.refresh(graph_rate, identity.config, caps.clone());
        // The run loop already consumes requests it sees while playing.
        // A reopen requested while off can also refresh a closed device.
        let requested = controls.take_reopen() | std::mem::take(&mut probe_on_reopen);
        if let Some(new_caps) = refusals.reprobe_if_due(Instant::now(), requested, || {
            PlatformFollowerPcm::probe(&device)
        }) {
            caps = Some(new_caps);
        }
        let mut worker_deferred = false;
        let result = refusals.open_chain(
            |refused| {
                if controls.stopping()
                    || shared.graph_rate.load(Ordering::Relaxed) != graph_rate
                    || status.config_generation.load(Ordering::Acquire) != identity.config
                {
                    return Err(OpenFailure::Superseded);
                }
                let raw_caps = caps.as_deref();
                let had_caps = raw_caps.is_some();
                let view = raw_caps
                    .map(|c| crate::control::follower_chain::output_view(c, cfg.output_channels));
                let ladder_at = |view: Option<&DeviceCapabilities>| {
                    let mut choices = ladder(&cfg, graph_rate, view);
                    if had_caps || view.is_none() {
                        choices.retain(|&ratio| !refused.contains(ratio));
                    }
                    choices
                };
                let choices = ladder_at(view.as_ref());
                let desired = choices.first().copied().ok_or(OpenFailure::Exhausted)?;
                if raw_caps
                    .and_then(|c| {
                        crate::control::follower_chain::probed_landing(
                            c, &cfg, graph_rate, &choices,
                        )
                    })
                    .is_some_and(|plan| plan.is_err())
                {
                    return Err(OpenFailure::Exhausted);
                }
                // The device period is independent of the master's chain quantum.
                let period_graph = opts
                    .period_graph
                    .unwrap_or_else(|| period_graph_for(controls.period_ms(), graph_rate, desired));
                let open = PlatformFollowerPcm::open(
                    &device,
                    graph_rate,
                    &ladder_at,
                    period_graph,
                    opts.buffer_periods,
                    cfg.output_channels,
                    &mut caps,
                )
                .map_err(OpenFailure::Device)?;
                let (ratio, format) = (open.ratio, open.format);
                Ok((open, ratio, format, caps.clone()))
            },
            |ratio, format| {
                // Skip layout preparation while the worker is unavailable.
                // Pickup can reopen after the first audible writes.
                let ready = worker.as_deref().filter(|worker| worker.ready());
                worker_deferred = worker.is_some() && ready.is_none();
                build(&cfg, graph_rate, ratio, format, ready, measured)
            },
        );
        if let Some(c) = caps.as_ref() {
            status.set_caps(Arc::clone(c));
        }
        publish_playable(&status, caps.as_deref(), &cfg, &ladder);
        let (
            FollowerPcmOpen {
                mut pcm,
                ratio,
                format,
                period,
                buffer,
                device_channels,
                device_channels_max,
            },
            BuiltFollowerChain { chain, convolution },
        ) = match result {
            Ok(result) => result,
            Err(OpenFailure::Superseded) => continue,
            Err(OpenFailure::Device(e)) => {
                status.set_error(Some(e));
                status.set_state(FollowerState::Lost);
                nap(&controls, PCM_REPROBE_DELAY);
                while !controls.stopping() && !crate::platform::devices::device_present(&device) {
                    probe_on_reopen = true;
                    nap(&controls, Duration::from_secs(1));
                }
                continue;
            }
            Err(OpenFailure::Exhausted) => {
                let reason = refusals.last_error.as_ref().map_or_else(
                    || "no remaining playback ratio".to_string(),
                    |e| format!("chain: {e}"),
                );
                status.set_error(Some(reason));
                status.set_state(FollowerState::Off);
                // A published price can make a floor refusal viable.
                nap_until(&controls, PCM_REPROBE_DELAY, || {
                    refusals.pricing_changed(crate::control::cpu_budget::measured().is_some())
                });
                continue;
            }
            Err(OpenFailure::Chain(e)) => {
                log::warn!("follower {device}: chain not built: {e}");
                status.set_error(Some(format!("chain: {e}")));
                status.set_state(FollowerState::Off);
                if !crate::platform::devices::device_present(&device) {
                    probe_on_reopen = true;
                }
                nap(&controls, Duration::from_secs(2));
                continue;
            }
        };
        status
            .device_channels
            .store(u64::from(device_channels), Ordering::Relaxed);
        status
            .device_channels_max
            .store(u64::from(device_channels_max), Ordering::Relaxed);
        let params = FollowerParams {
            graph_rate,
            channels: 2,
            device_rate: ratio.output_rate(graph_rate).unwrap_or(graph_rate),
            period: period as usize,
            buffer: buffer as usize,
            ratio,
        };
        // A config edit during open could see no live landing to update.
        // Publish the open while holding the request slot or try its newer generation.
        let Ok(mut publish) = config.lock() else {
            break;
        };
        if status.config_generation.load(Ordering::Acquire) != identity.config {
            continue;
        }
        let Some(rd) = reader.take() else { break };
        let mut rt = match FollowerRt::new(
            params,
            rd,
            shared.clone(),
            chain,
            Arc::clone(&status),
            Arc::clone(&controls),
        ) {
            Ok(rt) => rt,
            Err(e) => {
                status.set_error(Some(e));
                status.set_state(FollowerState::Lost);
                // The reader went with the failed build: nothing to play
                // from any more.
                break;
            }
        };
        // Chains built for an earlier open: this one is built from the
        // latest config already.
        if let Some(s) = swaps.as_mut() {
            while let Ok(c) = s.incoming.pop() {
                drop(c);
            }
        }
        rt.set_swaps(swaps.take());
        rt.set_playback_identity(identity);
        rt.set_pcm_bits(format.bits());
        publish.convolution = Some(convolution);
        set_opened(Some((
            graph_rate,
            ratio,
            format,
            open,
            !refusals.ratios.as_slice().is_empty(),
        )));
        status.worker_can_reopen.store(false, Ordering::Relaxed);
        let worker_pending = publish.worker.as_ref().is_some_and(|assigned| {
            worker
                .as_ref()
                .is_none_or(|snapshot| !Arc::ptr_eq(assigned, snapshot))
                || worker_deferred
        });
        if worker_pending && let Some(worker) = &publish.worker {
            worker.set_pending_pickup(true);
        }
        status
            .worker_pending
            .store(worker_pending, Ordering::Release);
        drop(publish);
        if !worker_pending {
            rt.set_worker(worker.clone());
        }
        status.set_error(None);
        let priority = PlaybackPriority::enter(&device, worker.as_deref());
        if let Some(open) = &worker_open {
            open.playing();
        }
        let exit = run_device(&mut pcm, &mut rt, &controls);
        drop(priority);
        status.clear_auto_solver_rate();
        // Use the assignment's lock order so a racing assignment cannot
        // reserve a worker for a closed PCM.
        {
            let request = config.lock().unwrap();
            set_opened(None);
            status.worker_can_reopen.store(false, Ordering::Relaxed);
            if status.worker_pending.swap(false, Ordering::AcqRel)
                && let Some(worker) = &request.worker
            {
                worker.set_pending_pickup(false);
            }
        }
        drop(worker_open);
        status.publish_playing(PlaybackIdentity::default());
        drop(pcm);
        rt.measurement_device_closed();
        let (rd, sw) = rt.into_parts();
        reader = Some(rd);
        swaps = sw;
        match exit {
            RunExit::Stopped => break,
            RunExit::Rebuild => {}
            RunExit::Lost(errno) => {
                probe_on_reopen = true;
                // Off the audio loop and demoted: format it, and a
                // suspended device recovers by the reopen.
                let e = fault_text(errno);
                log::warn!("follower {device}: lost ({e})");
                status.set_error(Some(e));
                status.set_state(FollowerState::Lost);
                nap(&controls, Duration::from_millis(500));
                while !controls.stopping() && !crate::platform::devices::device_present(&device) {
                    nap(&controls, Duration::from_secs(1));
                }
            }
        }
    }
    status.audible.store(false, Ordering::Relaxed);
    if controls.stopping() {
        status.set_state(FollowerState::Off);
    }
}

fn own_config(master: &EngineConfig, device: &str) -> EngineConfig {
    match master.outputs.followers.iter().find(|f| f.device == device) {
        Some(f) => crate::control::follower_chain::config(master, f),
        None => {
            let mut cfg = master.clone();
            cfg.ab = None;
            cfg.output_channels = None;
            cfg
        }
    }
}

fn has_patch(master: &EngineConfig, device: &str) -> bool {
    master
        .outputs
        .followers
        .iter()
        .any(|f| f.device == device && f.chain_patch.is_some())
}

/// Every follower's thread, keyed by device (the control side; the tee's
/// slots stay in [`TeeHost`]).
pub struct FollowerHost {
    by_device: BTreeMap<String, FollowerHandle>,
    /// Configured followers that could not start, with why.
    failed: BTreeMap<String, String>,
    build: ChainBuilder,
    desired_ratio: RatioFn,
    ladder: LadderFn,
    /// What the loops learnt per master and follower pair
    /// ([`crate::engine::clocks`]), and the master they play with now.
    clocks: crate::engine::clocks::ClockStore,
    master_device: String,
    worker_order: Vec<String>,
    parked_workers: Vec<Arc<FollowerWorker>>,
    retired_in_flight: Vec<ActiveChain>,
    master_workers: usize,
    worker_retry_at: Option<Instant>,
}

impl FollowerHost {
    #[cfg(test)]
    pub(crate) fn new(build: ChainBuilder, desired_ratio: RatioFn) -> Self {
        let ratio = Arc::clone(&desired_ratio);
        let ladder = Arc::new(
            move |cfg: &EngineConfig, rate, _: Option<&DeviceCapabilities>| {
                audivane_io_core::output_plan::ratio_ladder(ratio(cfg, rate))
            },
        );
        Self::with_ladder(build, desired_ratio, ladder)
    }

    pub(crate) fn with_ladder(
        build: ChainBuilder,
        desired_ratio: RatioFn,
        ladder: LadderFn,
    ) -> Self {
        Self {
            by_device: BTreeMap::new(),
            failed: BTreeMap::new(),
            build,
            desired_ratio,
            ladder,
            clocks: crate::engine::clocks::ClockStore::in_memory(),
            master_device: String::new(),
            worker_order: Vec::new(),
            parked_workers: Vec::new(),
            retired_in_flight: Vec::new(),
            master_workers: 0,
            worker_retry_at: None,
        }
    }

    pub(crate) fn device_caps(&self, device: &str) -> Option<Arc<DeviceCapabilities>> {
        self.by_device.get(device)?.status.caps()
    }

    /// Keep the pairs' clocks in `store` (on disk).
    pub fn with_clock_store(mut self, store: crate::engine::clocks::ClockStore) -> Self {
        self.clocks = store;
        self
    }

    /// What follower `device`'s loop knows of its pair now, into the store.
    fn harvest(&mut self, device: &str) {
        if let Some(h) = self.by_device.get(device) {
            let mem = [h.controls.memory_at(0), h.controls.memory_at(1)];
            self.clocks.note(&self.master_device, device, mem);
        }
    }

    /// The master's alignment with its followers last time (ms), if known.
    pub fn remembered_alignment(&self) -> Option<f64> {
        self.clocks.alignment(&self.master_device)
    }

    /// The master's alignment now (ms), for the next start.
    pub fn note_alignment(&mut self, ms: f64) {
        let m = self.master_device.clone();
        self.clocks.note_alignment(&m, ms);
    }

    /// The followers' loops into the store, written when it moved (at most
    /// every [`crate::engine::clocks::SAVE_EVERY_S`]).
    pub fn tick_clocks(&mut self) {
        let devices: Vec<String> = self.by_device.keys().cloned().collect();
        for d in &devices {
            self.harvest(d);
        }
        self.clocks.save(false);
    }

    /// The master plays `master_device` now: each follower's loop starts
    /// from what is known of its new pair (a clock ratio is a pair's).
    fn set_master(&mut self, master_device: &str) {
        if master_device == self.master_device {
            return;
        }
        let devices: Vec<String> = self.by_device.keys().cloned().collect();
        for d in &devices {
            self.harvest(d);
        }
        self.clocks.save(true);
        self.master_device = master_device.to_string();
        for (d, h) in &self.by_device {
            h.controls
                .install_memory(self.clocks.get(&self.master_device, d));
        }
    }

    pub fn len(&self) -> usize {
        self.by_device.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_device.is_empty()
    }

    /// Add a follower on `device` (not `master_device`, at most
    /// [`MAX_FOLLOWERS`]): its tee slot, filled from `master`, and its
    /// thread.
    pub fn add(
        &mut self,
        tee: &mut TeeHost,
        device: &str,
        master_device: &str,
        master: &EngineConfig,
        opts: FollowerOptions,
    ) -> Result<(), String> {
        if device.is_empty() || device == master_device {
            return Err(format!("{device}: not a follower (the master plays it)"));
        }
        if !opts.trim_ms.is_finite() || opts.trim_ms.abs() > MAX_TRIM_MS {
            return Err(format!("trim {} ms outside ±{MAX_TRIM_MS}", opts.trim_ms));
        }
        if self.by_device.len() >= MAX_FOLLOWERS {
            return Err(format!("at most {MAX_FOLLOWERS} followers"));
        }
        self.set_master(master_device);
        tee.add_follower(device, master)?;
        let reader = tee
            .slots_mut()
            .get_mut(device)
            .and_then(|s| s.reader.take())
            .ok_or_else(|| format!("{device}: no tee ring"))?;
        // Its own chain (chain A without a patch); A/B stays on the master.
        let mut request = ChainRequest::new(own_config(master, device));
        if self.worker_order.iter().any(|d| d == device) {
            request.worker = self.take_worker(device);
        }
        let config = Arc::new(Mutex::new(request));
        let opened = Arc::new(Mutex::new(None));
        let (swap_host, swaps) = chain_swaps();
        let status = Arc::new(FollowerStatus::default());
        let controls = Arc::new(FollowerControls::new(opts.trim_ms, opts.volume_db));
        controls.set_level(opts.volume_db, opts.follow_offset_db);
        controls.set_compensate(true);
        controls.install_memory(self.clocks.get(master_device, device));
        controls.set_period_ms(opts.period_ms);
        let args = ThreadArgs {
            device: device.to_string(),
            reader,
            shared: tee.shared().clone(),
            config: Arc::clone(&config),
            build: Arc::clone(&self.build),
            opts,
            status: Arc::clone(&status),
            controls: Arc::clone(&controls),
            ladder: Arc::clone(&self.ladder),
            opened: Arc::clone(&opened),
            swaps,
        };
        let thread = std::thread::Builder::new()
            .name(format!("audivane-follower-{}", self.by_device.len()))
            .spawn(move || follower_thread(args));
        let thread = match thread {
            Ok(t) => t,
            Err(e) => {
                if let Some(worker) = config.lock().unwrap().worker.take() {
                    self.parked_workers.push(worker);
                }
                let _ = tee.remove_follower(device);
                return Err(format!("follower thread: {e}"));
            }
        };
        self.by_device.insert(
            device.to_string(),
            FollowerHandle {
                controls,
                status,
                config,
                opened,
                swaps: swap_host,
                thread: Some(thread),
                lag: LagControl::default(),
                solver: SolverGovernor::default(),
                reported_rejection: None,
                patched: has_patch(master, device),
            },
        );
        Ok(())
    }

    /// The devices followers play, in order.
    pub fn devices(&self) -> Vec<String> {
        self.by_device.keys().cloned().collect()
    }

    /// A follower plays `device`.
    pub fn contains(&self, device: &str) -> bool {
        self.by_device.contains_key(device)
    }

    /// Stop and remove the follower on `device` (waits for its thread).
    pub fn remove(&mut self, tee: &mut TeeHost, device: &str) -> Result<(), String> {
        self.harvest(device);
        self.clocks.save(true);
        let Some(mut h) = self.by_device.remove(device) else {
            return Ok(());
        };
        h.stop();
        h.swaps.keep_in_flight(&mut self.retired_in_flight);
        if let Some(worker) = h.config.lock().unwrap().worker.take() {
            worker.set_assigned(false);
            self.parked_workers.push(worker);
        }
        tee.remove_follower(device)
    }

    /// Stop every follower (the engine stops).
    pub fn stop_all(&mut self, tee: &mut TeeHost) {
        let devices: Vec<String> = self.by_device.keys().cloned().collect();
        for d in devices {
            let _ = self.remove(tee, &d);
        }
    }

    /// Make the running followers what `master.outputs` lists: stop
    /// the ones it no longer lists, start the new ones, and set the
    /// controls of the others (a trim that moves a late follower earlier
    /// goes into its lateness, [`FollowerControls::retrim`]).
    pub(crate) fn sync(
        &mut self,
        tee: &mut TeeHost,
        master_device: &str,
        master: &EngineConfig,
        master_workers: usize,
    ) {
        self.set_master(master_device);
        self.update_worker_order(master, master_workers);
        let want = &master.outputs.followers;
        let listed = |d: &str| want.iter().any(|f| f.device == d);
        let gone: Vec<String> = self
            .by_device
            .keys()
            .filter(|d| !listed(d))
            .cloned()
            .collect();
        for d in gone {
            log::info!("followers: {d} removed");
            if let Err(e) = self.remove(tee, &d) {
                log::warn!("followers: {d} not removed: {e}");
            }
        }
        self.failed.retain(|d, _| listed(d));
        self.assign_workers();
        for f in want {
            if let Some(c) = self.controls(&f.device) {
                if c.trim_ms() != f.trim_ms {
                    c.retrim(f.trim_ms);
                }
                c.set_level(f.volume_db, follow_offset_db(f, master));
                c.set_enabled(f.enabled && !muted_by_calibration(master, &f.device));
                if c.set_period_ms(f.period_ms) {
                    log::info!("follower {}: its period changed, it reopens", f.device);
                    c.request_reopen();
                }
                continue;
            }
            let opts = FollowerOptions {
                trim_ms: f.trim_ms,
                volume_db: f.volume_db,
                follow_offset_db: follow_offset_db(f, master),
                period_ms: f.period_ms,
                ..FollowerOptions::default()
            };
            match self.add(tee, &f.device, master_device, master, opts) {
                Ok(()) => {
                    log::info!("followers: {} added", f.device);
                    self.failed.remove(&f.device);
                    if let Some(c) = self.controls(&f.device) {
                        c.set_enabled(f.enabled && !muted_by_calibration(master, &f.device));
                    }
                }
                Err(e) => {
                    log::warn!("followers: {} not started: {e}", f.device);
                    self.failed.insert(f.device.clone(), e);
                }
            }
        }
    }

    /// Why a configured follower is not running, if it could not start.
    pub fn failure(&self, device: &str) -> Option<&str> {
        self.failed.get(device).map(String::as_str)
    }

    /// The master's alignment is at its cap (`at_cap`): each follower that
    /// still runs out of source plays later by what it lacks, paced as
    /// [`AlignControl`](crate::engine::follower::align::AlignControl): once a second, not for 3 s
    /// after a change. A follower that plays late and has more source than
    /// it needs steps back, to aligned once nothing needs the delay.
    pub fn tick_lag(&mut self, now_s: f64, at_cap: bool) {
        for (device, h) in &mut self.by_device {
            let before = h.controls.lag_ms();
            match h.lag.tick(now_s, &h.status.snapshot(), &h.controls, at_cap) {
                Some(lag) if lag > before => log::info!(
                    "followers: {device} needs more than the master's alignment, plays {lag} ms late"
                ),
                Some(0.0) => log::info!("followers: {device} plays aligned again"),
                Some(lag) => log::info!("followers: {device} needs less, plays {lag} ms late"),
                None => {}
            }
        }
    }

    pub fn controls(&self, device: &str) -> Option<&FollowerControls> {
        self.by_device.get(device).map(|h| &*h.controls)
    }

    /// Free what every follower's thread handed back from measurement
    /// posts.
    pub fn reclaim_measure(&self) {
        for h in self.by_device.values() {
            h.controls.measure_slot().reclaim();
        }
    }

    /// Check the full Harmonics graph before the master config and the
    /// followers' config slots are committed. An open device with an
    /// unchanged landing will use its exact negotiated rate.
    pub(crate) fn validate_fixed_circuits(&self, master: &EngineConfig) -> Result<(), String> {
        for (device, h) in &self.by_device {
            if !master.outputs.followers.iter().any(|f| f.device == *device) {
                continue;
            }
            let Some((rate, ratio, _, _, displaced)) = h.opened.lock().ok().and_then(|g| *g) else {
                continue;
            };
            let cfg = own_config(master, device);
            if !cfg.dsp_enabled || cfg.chain.harmonics.is_none() {
                continue;
            }
            let Ok(old) = h.config.lock().map(|c| c.config.clone()) else {
                continue;
            };
            let caps = h.status.caps();
            let ladder = |cfg: &EngineConfig| {
                let view = caps
                    .as_deref()
                    .map(|c| crate::control::follower_chain::output_view(c, cfg.output_channels));
                (self.ladder)(cfg, rate, view.as_ref())
            };
            let choices = ladder(&cfg);
            let inputs_changed = chain_inputs_differ(&old, &cfg);
            let reopening = old.output_channels != cfg.output_channels
                || (displaced && inputs_changed)
                || ((h.patched || has_patch(master, device)) && ladder(&old) != choices);
            if !reopening && !inputs_changed {
                continue;
            }
            let ratio = if reopening {
                match caps.as_deref().and_then(|c| {
                    crate::control::follower_chain::probed_landing(c, &cfg, rate, &choices)
                }) {
                    Some(Ok((landing, _))) => landing,
                    Some(Err(_)) => ratio,
                    None => choices.first().copied().unwrap_or(ratio),
                }
            } else {
                ratio
            };
            crate::engine::validation::validate_fixed_circuit_at(&cfg.chain, rate, ratio)
                .map_err(|e| format!("follower {device}: {e}"))?;
        }
        Ok(())
    }

    pub(crate) fn post_measurement(&self, job: &Arc<MeasureJob>) -> Result<(), String> {
        // Hold each landing open until all routes are validated and posted.
        // A closer either clears its landing first, or sees the job when it
        // takes its measurement slot after dropping the PCM.
        let mut routes = Vec::new();
        for (index, device) in job.devices.iter().enumerate() {
            let Some(name) = &device.follower else {
                continue;
            };
            let not_open = || format!("{name} is not a running follower");
            let follower = self.by_device.get(name).ok_or_else(not_open)?;
            let open = follower.opened.lock().map_err(|_| not_open())?;
            let Some((_, _, _, generation, _)) = *open else {
                return Err(not_open());
            };
            let requested = follower.status.requested(generation);
            if job.arm_guard.get().is_some_and(|guard| guard.calibration)
                && follower.status.playing() != requested
                && follower.status.rejected(requested)
            {
                return Err(format!(
                    "the requested follower chain for {name} was rejected"
                ));
            }
            routes.push((index, &follower.controls, open));
        }
        for (index, controls, _open) in routes {
            controls.measure_slot().post(Some((Arc::clone(job), index)));
        }
        Ok(())
    }

    /// The master's config changed: every follower's slot follows, with
    /// its own chain patch; an open follower whose chain changed gets one
    /// built for its device (swapped in on its thread), or reopens when its
    /// own chain asks for another ratio. Returns whether a reload
    /// invalidated a follower's IR inputs.
    pub fn config_changed(&mut self, master: &EngineConfig, reload_calibration: bool) -> bool {
        let mut fresh_irs = IrCache::new();
        let mut irs_changed = false;
        for (device, h) in &mut self.by_device {
            let cfg = own_config(master, device);
            h.reap();
            let Ok(mut request) = h.config.lock() else {
                continue;
            };
            let opened = h.opened.lock().ok().and_then(|g| *g);
            let old = std::mem::replace(&mut request.config, cfg.clone());
            let worker = if h.status.worker_pending.load(Ordering::Acquire) {
                None
            } else {
                request.worker.clone()
            };
            let inputs_changed = chain_inputs_differ(&old, &cfg);
            // An in-progress open has no accepted build to compare. Its
            // config generation must change before it can publish stale IRs.
            let reload = reload_calibration
                && !inputs_changed
                && cfg.dsp_enabled
                && cfg.chain.convolution.iter().any(|item| item.enabled)
                && (opened.is_none()
                    || request
                        .convolution
                        .as_ref()
                        .is_none_or(|built| !built.matches(&mut fresh_irs)));
            let channels_changed = old.output_channels != cfg.output_channels;
            let generation = if reload || channels_changed || inputs_changed {
                request.convolution = None;
                h.status
                    .config_generation
                    .fetch_add(1, Ordering::AcqRel)
                    .wrapping_add(1)
            } else {
                h.status.config_generation.load(Ordering::Acquire)
            };
            drop(request);
            irs_changed |= reload;
            // Its chain's ladder decides which engine rates its device
            // plays: recomputed from the probe it keeps (a pure call).
            publish_playable(&h.status, h.status.caps().as_deref(), &cfg, &self.ladder);
            // Another output pair: its device opens again, at the channel
            // count the pair needs.
            let configured = master.outputs.followers.iter().any(|f| f.device == *device);
            if configured && channels_changed {
                log::info!("follower {device}: its output channels changed, it reopens");
                h.patched = has_patch(master, device);
                h.controls.request_reopen();
                continue;
            }
            if !reload && !inputs_changed {
                h.patched = has_patch(master, device);
                continue;
            }
            h.solver = SolverGovernor::default();
            h.status.clear_auto_solver_rate();
            let patched = std::mem::replace(&mut h.patched, has_patch(master, device));
            let Some((rate, ratio, format, open, displaced)) = opened else {
                continue;
            };
            // A patch that sets (or set, until this edit) its own upsampler
            // target: its device opens at its own ratio, when the ratio it
            // asks for changes. (What it asks for and what its device gave
            // may differ: the device stepped down, and keeps that.) Without
            // a patch, a follower keeps the ratio it opened at.
            if displaced
                || (patched || h.patched)
                    && (self.ladder)(&old, rate, h.status.caps().as_deref())
                        != (self.ladder)(&cfg, rate, h.status.caps().as_deref())
            {
                // A prior build refusal is specific to the old chain generation.
                log::info!("follower {device}: rechecking its landing after a chain edit");
                h.controls.request_reopen();
                continue;
            }
            // Built here, off its audio thread; it swaps in there. A
            // follower that reopens meanwhile builds from the slot anyway.
            match (self.build)(
                &cfg,
                rate,
                ratio,
                format,
                worker.as_deref(),
                crate::control::cpu_budget::measured(),
            ) {
                Ok(BuiltFollowerChain {
                    chain, convolution, ..
                }) => {
                    if let Ok(mut request) = h.config.lock()
                        && h.opened
                            .lock()
                            .is_ok_and(|at| at.is_some_and(|at| at.3 == open))
                    {
                        request.convolution = Some(convolution);
                        h.swaps.offer(
                            chain,
                            PlaybackIdentity {
                                open,
                                config: generation,
                            },
                        );
                    }
                }
                Err(e) => {
                    log::warn!("follower {device}: chain not rebuilt: {e}");
                    if matches!(e, ChainBuildError::Landing(_)) {
                        h.controls.request_reopen();
                    }
                }
            }
        }
        irs_changed
    }

    /// Rebuild any open follower whose opened rate's upsampler substitute
    /// changed in the per-rate plan.
    pub fn rebuild_for_rate_plan(
        &mut self,
        master: &EngineConfig,
        old: &crate::api::RatePlan,
        new: &crate::api::RatePlan,
    ) {
        for (device, h) in &mut self.by_device {
            let cfg = own_config(master, device);
            h.reap();
            let Some((rate, ratio, format, open, displaced)) =
                h.opened.lock().ok().and_then(|g| *g)
            else {
                continue;
            };
            if old.substitute(&cfg, rate) == new.substitute(&cfg, rate) {
                continue;
            }
            if displaced {
                if let Ok(mut request) = h.config.lock()
                    && h.opened
                        .lock()
                        .is_ok_and(|at| at.is_some_and(|at| at.3 == open))
                {
                    request.convolution = None;
                    h.status.config_generation.fetch_add(1, Ordering::AcqRel);
                    h.controls.request_reopen();
                }
                continue;
            }
            let worker = h.build_worker();
            match (self.build)(
                &cfg,
                rate,
                ratio,
                format,
                worker.as_deref(),
                crate::control::cpu_budget::measured(),
            ) {
                Ok(BuiltFollowerChain {
                    chain, convolution, ..
                }) => {
                    h.solver = SolverGovernor::default();
                    h.status.clear_auto_solver_rate();
                    // The request slot serializes this generation with a new open.
                    if let Ok(mut request) = h.config.lock() {
                        let current_open = h.opened.lock().ok().and_then(|g| *g).map(|at| at.3);
                        if current_open == Some(open) {
                            request.convolution = Some(convolution);
                            let config = h
                                .status
                                .config_generation
                                .fetch_add(1, Ordering::AcqRel)
                                .wrapping_add(1);
                            h.swaps.offer(chain, PlaybackIdentity { open, config });
                        }
                    }
                }
                Err(e) => {
                    log::warn!("follower {device}: chain not rebuilt for rate plan: {e}");
                    if matches!(e, ChainBuildError::Landing(_)) {
                        h.controls.request_reopen();
                    }
                }
            }
        }
    }

    /// Judge each follower from its own deadline and build at its current
    /// ALSA landing. Its requested slot stays available to reopens and edits.
    pub(crate) fn govern_solver_rates(&mut self, graph_rate: u32) {
        use crate::control::overload::{auto_requested, reduced_rate};

        for (device, h) in &mut self.by_device {
            let Some((source, ratio, format, open, _)) = h.opened.lock().ok().and_then(|g| *g)
            else {
                continue;
            };
            if source != graph_rate
                || !matches!(
                    h.status.state(),
                    FollowerState::Locked | FollowerState::Acquiring
                )
            {
                continue;
            }
            let Some(output) = ratio.output_rate(source) else {
                continue;
            };
            let identity = h.status.playing();
            if identity.open != open {
                continue;
            }
            let timing = h.status.take_period_timing(identity);
            let missed = h.status.take_pcm_miss(identity);
            h.solver.state(identity);
            if h.solver.class_ab_step(identity, &h.status, timing, missed) {
                continue;
            }
            match *h.solver.state(identity) {
                SolverState::Pending(solver) if h.status.reduced_written(identity) => {
                    *h.solver.state(identity) = SolverState::Applied;
                    h.status.confirm_auto_solver_rate(open, solver);
                    log::info!(
                        "follower {device}: Auto {solver} Hz solver is playing at {output} Hz DAC rate"
                    );
                    continue;
                }
                SolverState::Requested => {}
                _ => continue,
            }
            if !h.solver.pressured(timing, missed) || identity != h.status.requested(open) {
                // A rebuild uses the requested config, which may differ
                // from the surviving chain after a rejected offer.
                continue;
            }
            let worker = h.build_worker();
            let Ok(mut cfg) = h.config.lock().map(|slot| slot.config.clone()) else {
                continue;
            };
            if !auto_requested(&cfg) {
                continue;
            }
            let Some(solver) = reduced_rate(&cfg, source, output) else {
                continue;
            };
            let Some(circuit) = cfg
                .chain
                .harmonics
                .as_mut()
                .and_then(|h| h.active_circuits_mut().next())
            else {
                continue;
            };
            circuit.solver_rate = CircuitSolverRate::Reduced;
            cfg.auto_solver_landing = Some((source, output));
            match (self.build)(
                &cfg,
                source,
                ratio,
                format,
                worker.as_deref(),
                crate::control::cpu_budget::measured(),
            ) {
                Ok(BuiltFollowerChain {
                    chain, convolution, ..
                }) => {
                    let Ok(mut request) = h.config.lock() else {
                        continue;
                    };
                    if !h
                        .opened
                        .lock()
                        .is_ok_and(|at| at.is_some_and(|at| at.3 == open))
                    {
                        continue;
                    }
                    request.convolution = Some(convolution);
                    h.swaps.offer(chain, identity);
                    *h.solver.state(identity) = SolverState::Pending(solver);
                    log::warn!(
                        "follower {device}: under sustained circuit pressure, trying a {solver} Hz solver at {output} Hz DAC rate"
                    );
                }
                Err(e) => {
                    *h.solver.state(identity) = SolverState::Refused;
                    log::warn!("follower {device}: Auto solver fallback refused: {e}");
                }
            }
        }
    }

    pub(in crate::engine) fn reconcile_master_workers(
        &mut self,
        cfg: &EngineConfig,
        master_workers: usize,
    ) {
        if master_workers != self.master_workers {
            self.update_worker_order(cfg, master_workers);
        }
    }

    fn update_worker_order(&mut self, cfg: &EngineConfig, master_workers: usize) {
        self.master_workers = master_workers;
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        self.worker_order = workers::follower_worker_devices(cfg, cores, master_workers)
            .map(str::to_owned)
            .collect();
        for (device, h) in &mut self.by_device {
            if !self.worker_order.contains(device) {
                let mut request = h.config.lock().unwrap();
                if let Some(worker) = request.worker.take() {
                    worker.set_assigned(false);
                    self.parked_workers.push(worker);
                    h.status.config_generation.fetch_add(1, Ordering::AcqRel);
                    h.controls.request_reopen();
                }
            }
        }
    }

    fn take_worker(&mut self, device: &str) -> Option<Arc<FollowerWorker>> {
        if let Some(i) = self
            .parked_workers
            .iter()
            .position(|worker| Arc::strong_count(worker) == 1 && worker.idle())
        {
            let worker = self.parked_workers.swap_remove(i);
            worker.set_assigned(true);
            return Some(worker);
        }
        // Move retired slots only once their old playback loop and lane
        // have let go. A new slot must fit alongside those still retiring.
        let assigned = self
            .by_device
            .values()
            .filter(|h| h.config.lock().unwrap().worker.is_some())
            .count();
        if assigned + self.parked_workers.len() >= self.worker_order.len()
            || self.worker_retry_at.is_some_and(|at| Instant::now() < at)
        {
            return None;
        }
        match FollowerWorker::spawn() {
            Ok(worker) => Some(worker),
            Err(e) => {
                self.worker_retry_at = Some(Instant::now() + PCM_REPROBE_DELAY);
                log::warn!("follower {device}: cannot start channel worker: {e}");
                None
            }
        }
    }

    fn assign_workers(&mut self) {
        for i in 0..self.worker_order.len() {
            let device = &self.worker_order[i];
            let vacant = self
                .by_device
                .get(device)
                .and_then(|h| h.config.try_lock().ok())
                .is_some_and(|request| request.worker.is_none());
            if vacant {
                let device = device.clone();
                if let Some(worker) = self.take_worker(&device) {
                    let h = &self.by_device[&device];
                    let mut request = h.config.lock().unwrap();
                    if h.opened.lock().unwrap().is_some() {
                        // A lock reading can precede the first audible
                        // write. Let the write barrier authorize the reopen.
                        worker.set_pending_pickup(true);
                        h.status.worker_pending.store(true, Ordering::Release);
                    }
                    request.worker = Some(worker);
                }
            }
        }
    }

    /// Drop chains off the audio loops, then reconcile worker reservations.
    pub fn reap(&mut self) {
        self.retired_in_flight
            .retain(ActiveChain::follower_worker_pending);
        for h in self.by_device.values_mut() {
            h.reap();
            if h.status.worker_pending.load(Ordering::Acquire)
                && h.status.worker_can_reopen.load(Ordering::Acquire)
                && let Ok(request) = h.config.try_lock()
                && request.worker.as_ref().is_some_and(|worker| worker.ready())
                && h.status.worker_can_reopen.swap(false, Ordering::AcqRel)
            {
                // Keep edits inline until the scheduled reopen actually
                // takes the worker.
                h.status.config_generation.fetch_add(1, Ordering::AcqRel);
                h.controls.request_reopen();
            }
        }
        self.assign_workers();
    }

    pub fn status(&self) -> Vec<(String, FollowerSnapshot)> {
        self.by_device
            .iter()
            .map(|(d, h)| (d.clone(), h.status.snapshot()))
            .collect()
    }

    /// The master's command lead (ms) for the followers that play: the
    /// largest they measured plus [`LEAD_MARGIN_MS`](crate::engine::follower::align::LEAD_MARGIN_MS), or [`DEFAULT_LEAD_MS`](crate::engine::follower::align::DEFAULT_LEAD_MS)
    /// while one has not measured yet; 0 without followers.
    pub fn command_lead_ms(&self) -> f64 {
        self.by_device
            .values()
            .filter_map(|h| lead_needed_ms(&h.status.snapshot()))
            .fold(0.0, f64::max)
    }

    /// How much longer the longest playing follower's chain is than the
    /// master's (`master_chain_graph`), graph frames: [`comp_need_of`].
    pub fn comp_need(&self, master_chain_graph: f64) -> Option<f64> {
        comp_need_of(
            self.by_device.values().map(|h| {
                let s = h.status.snapshot();
                (s.state, s.chain_graph)
            }),
            master_chain_graph,
        )
    }

    /// The first follower opening or locking (its device and state text),
    /// whatever its `enabled`: its slack and chain still move the master's
    /// alignment and compensation.
    pub fn first_unsettled(&self) -> Option<(String, &'static str)> {
        self.by_device
            .iter()
            .find_map(|(d, h)| match h.status.snapshot().state {
                FollowerState::Opening => Some((d.clone(), "opening")),
                FollowerState::Acquiring => Some((d.clone(), "locking")),
                _ => None,
            })
    }

    /// What the followers need of the master's alignment `align_ms` now
    /// (ms, the most of them, [`need_of`]); `None` unless every follower
    /// that plays has measured its worst slack, and none is opening.
    pub fn alignment_need_ms(&self, align_ms: f64) -> Option<f64> {
        need_of(
            self.by_device.values().map(|h| h.status.snapshot()),
            align_ms,
        )
    }

    /// A follower plays later than aligned (its lateness, at the
    /// alignment's cap).
    pub fn any_late(&self) -> bool {
        self.by_device.values().any(|h| h.controls.lag_ms() > 0.0)
    }

    /// What the enabled followers are expected to need of the alignment
    /// (ms, the most of them, [`expected_need_ms`]; `None`: none), with the
    /// master's queue `master_lead_ms` ahead: from the period its device
    /// opened at, else the one it asks for at `graph_rate`.
    pub fn expected_need_ms(
        &self,
        master: &EngineConfig,
        graph_rate: u32,
        master_lead_ms: f64,
    ) -> Option<f64> {
        self.by_device
            .values()
            .filter(|h| h.controls.enabled())
            .filter_map(|h| self.expected_of(h, master, graph_rate, master_lead_ms))
            .reduce(f64::max)
    }

    fn expected_of(
        &self,
        h: &FollowerHandle,
        master: &EngineConfig,
        graph_rate: u32,
        master_lead_ms: f64,
    ) -> Option<f64> {
        let s = h.status.snapshot();
        let ms = if s.period > 0 && s.device_rate > 0 {
            f64::from(s.period) * 1e3 / f64::from(s.device_rate)
        } else if graph_rate > 0 {
            let ratio = (self.desired_ratio)(master, graph_rate);
            let graph = period_graph_for(h.controls.period_ms(), graph_rate, ratio);
            f64::from(graph) * 1e3 / f64::from(graph_rate)
        } else {
            return None;
        };
        let periods = FollowerOptions::default().buffer_periods;
        Some(expected_need_ms(ms, periods, master_lead_ms))
    }

    /// Each enabled follower not placed yet (a new stream starts it
    /// aligned: an open, a reopen, a rate change) and expected to need more
    /// than the alignment's cap plays late by the rest from the start
    /// ([`floor_lag_ms`]), so it is placed there, not grown into it while
    /// heard. Only up, and not once heard (a step back in play stays).
    pub fn floor_lag(&self, master: &EngineConfig, graph_rate: u32, master_lead_ms: f64) {
        for (device, h) in &self.by_device {
            let s = h.status.snapshot();
            if !h.controls.enabled() || !unplaced(&s) {
                continue;
            }
            let Some(lag) = self
                .expected_of(h, master, graph_rate, master_lead_ms)
                .and_then(floor_lag_ms)
            else {
                continue;
            };
            if lag > h.controls.lag_ms() {
                h.controls.set_lag_ms(lag);
                log::info!(
                    "followers: {device} is expected to need more than the master's alignment, plays {lag} ms late"
                );
            }
        }
    }

    /// The least source slack over the followers that play (ms, `NaN`
    /// without one), for [`AlignControl::tick`](crate::engine::follower::align::AlignControl::tick).
    pub fn least_slack_ms(&self) -> f64 {
        self.by_device
            .values()
            .map(|h| h.status.snapshot())
            .filter(|s| matches!(s.state, FollowerState::Acquiring | FollowerState::Locked))
            .map(|s| s.slack_ms)
            .filter(|s| s.is_finite())
            .fold(f64::NAN, f64::min)
    }
}

#[cfg(test)]
impl FollowerHost {
    /// A follower with no thread: its status and config slot only, for the
    /// control side's edits in tests.
    pub(in crate::engine) fn insert_idle(
        &mut self,
        device: &str,
        master: &EngineConfig,
        caps: Option<Arc<DeviceCapabilities>>,
    ) {
        let status = Arc::new(FollowerStatus::default());
        if let Some(c) = caps {
            status.set_caps(c);
        }
        let (swaps, _rt) = chain_swaps();
        self.by_device.insert(
            device.to_string(),
            FollowerHandle {
                controls: Arc::new(FollowerControls::new(0.0, 0.0)),
                status,
                config: Arc::new(Mutex::new(ChainRequest::new(own_config(master, device)))),
                opened: Arc::new(Mutex::new(None)),
                swaps,
                thread: None,
                lag: LagControl::default(),
                solver: SolverGovernor::default(),
                reported_rejection: None,
                patched: has_patch(master, device),
            },
        );
    }
}

impl Drop for FollowerHost {
    fn drop(&mut self) {
        let devices: Vec<String> = self.by_device.keys().cloned().collect();
        for d in &devices {
            self.harvest(d);
        }
        self.clocks.save(true);
        for h in self.by_device.values_mut() {
            h.stop();
        }
    }
}

#[cfg(test)]
#[test]
fn fixed_circuit_preflight_uses_the_open_followers_own_chain() {
    use audivane_protocol::{CircuitSolverRate, harmonics_system};

    let mut host = FollowerHost::new(
        Arc::new(|_, _, _, _, _, _| panic!("preflight should only build the circuit")),
        Arc::new(|_, _| RateRatio::ONE),
    );
    let device = "hw:follower";
    let mut cfg = EngineConfig {
        dsp_enabled: true,
        ..EngineConfig::default()
    };
    let mut harmonics = harmonics_system("tube_preamps_class_a")
        .unwrap()
        .to_config();
    harmonics.enabled = true;
    crate::harmonics_test_wiring::set_circuit(&mut harmonics, true);
    let mut f: FollowerConfig =
        serde_json::from_value(serde_json::json!({ "device": device })).unwrap();
    f.chain_patch = Some(serde_json::json!({ "harmonics": harmonics }));
    cfg.outputs.followers.push(f);
    host.insert_idle(device, &cfg, None);
    let handle = &host.by_device[device];
    *handle.opened.lock().unwrap() =
        Some((48_000, RateRatio::integer(3), SampleFormat::S32, 1, false));

    harmonics.active_circuits_mut().next().unwrap().solver_rate = CircuitSolverRate::High;
    cfg.outputs.followers[0].chain_patch = Some(serde_json::json!({ "harmonics": harmonics }));
    let error = host.validate_fixed_circuits(&cfg).unwrap_err();
    assert!(error.contains("follower hw:follower"), "{error}");
    assert!(error.contains("384000 Hz solver"), "{error}");
    let old = handle.config.lock().unwrap();
    assert_eq!(
        old.config
            .chain
            .harmonics
            .as_ref()
            .unwrap()
            .active_circuit()
            .unwrap()
            .solver_rate,
        CircuitSolverRate::Standard,
    );
}

#[cfg(test)]
#[test]
fn follower_auto_uses_its_own_deadline_and_keeps_other_dacs_and_settings() {
    use super::status::PeriodTiming;
    use crate::api::StageLoad;
    use audivane_protocol::harmonics_system;

    for source in [44_100, 48_000] {
        let mut cfg = EngineConfig {
            device: "hw:main".into(),
            ..EngineConfig::default()
        };
        let mut h = harmonics_system("tube_output_stage").unwrap().to_config();
        h.enabled = true;
        let circuit = h.active_circuits_mut().next().unwrap();
        circuit.solver_rate = CircuitSolverRate::Auto;
        // A follower has no Harmonics path unless its patch gives it one.
        let patch = serde_json::json!({ "harmonics": h });
        cfg.chain.harmonics = Some(h);
        cfg.outputs.followers = ["hw:hot", "hw:calm", "hw:upsampler"]
            .map(|d| FollowerConfig {
                chain_patch: Some(patch.clone()),
                ..FollowerConfig::new(d)
            })
            .into();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut host = FollowerHost::new(
            Arc::new({
                let calls = calls.clone();
                move |cfg, source, ratio, format, _, _| {
                    let tier = cfg
                        .chain
                        .harmonics
                        .as_ref()
                        .unwrap()
                        .active_circuit()
                        .unwrap()
                        .solver_rate;
                    calls.lock().unwrap().push((source, ratio, format, tier));
                    // The policy is exercised with fake timings. The
                    // follower serial swap is tested with real chains.
                    Ok(BuiltFollowerChain {
                        chain: ActiveChain::Bypass,
                        convolution: ConvolutionSources::default(),
                    })
                }
            }),
            Arc::new(|_, _| RateRatio::ONE),
        );
        for (i, f) in cfg.outputs.followers.iter().enumerate() {
            host.insert_idle(&f.device, &cfg, None);
            let h = &host.by_device[&f.device];
            *h.opened.lock().unwrap() = Some((
                source,
                RateRatio::integer(if i == 0 { 4 } else { 1 }),
                SampleFormat::S32,
                1,
                false,
            ));
            h.status.set_state(FollowerState::Locked);
        }

        let hot = PeriodTiming {
            load: 1.08,
            stages: StageLoad {
                upsampler: 0.04,
                circuit: 0.8,
                class_ab: 0.0,
            },
            reduced: false,
        };
        let identity = PlaybackIdentity { open: 1, config: 0 };
        for h in host.by_device.values() {
            h.status.publish_playing(identity);
        }
        for i in 0..12 {
            host.by_device["hw:hot"]
                .status
                .record_period_timing(identity, hot);
            host.by_device["hw:calm"]
                .status
                .record_period_timing(identity, PeriodTiming { load: 0.77, ..hot });
            host.by_device["hw:upsampler"].status.record_period_timing(
                identity,
                PeriodTiming {
                    stages: StageLoad {
                        upsampler: 0.8,
                        circuit: 0.12,
                        class_ab: 0.0,
                    },
                    ..hot
                },
            );
            host.govern_solver_rates(source);
            assert_eq!(calls.lock().unwrap().len(), usize::from(i >= 7));
        }
        assert_eq!(
            *calls.lock().unwrap(),
            [(
                source,
                RateRatio::integer(4),
                SampleFormat::S32,
                CircuitSolverRate::Reduced
            )]
        );

        let handle = &host.by_device["hw:hot"];
        assert_eq!(handle.status.snapshot().auto_solver_rate_hz, None);
        handle.status.record_period_timing(
            identity,
            PeriodTiming {
                reduced: true,
                ..hot
            },
        );
        host.govern_solver_rates(source);
        assert_eq!(
            host.by_device["hw:hot"]
                .status
                .snapshot()
                .auto_solver_rate_hz,
            None
        );
        host.by_device["hw:hot"].status.note_reduced_write(identity);
        host.govern_solver_rates(source);
        assert_eq!(
            host.by_device["hw:hot"]
                .status
                .snapshot()
                .auto_solver_rate_hz,
            Some(source * 2)
        );
        for f in &cfg.outputs.followers {
            let handle = &host.by_device[&f.device];
            assert_eq!(handle.config.lock().unwrap().config.chain, cfg.chain);
        }
    }
}

#[cfg(test)]
#[test]
fn follower_closed_after_readiness_refuses_the_entire_post() {
    use crate::engine::measure::MeasureDevice;
    use audivane_protocol::ipc::MeasureChain;

    let mut host = FollowerHost::new(
        Arc::new(|_, _, _, _, _, _| {
            Ok(BuiltFollowerChain {
                chain: ActiveChain::Bypass,
                convolution: ConvolutionSources::default(),
            })
        }),
        Arc::new(|_, _| RateRatio::ONE),
    );
    let cfg = EngineConfig::default();
    let devices = ["hw:CARD=USB,DEV=0", "hw:CARD=USB,DEV=1"];
    for device in devices {
        host.insert_idle(device, &cfg, None);
        let follower = &host.by_device[device];
        follower.status.set_state(FollowerState::Locked);
        *follower.opened.lock().unwrap() =
            Some((48_000, RateRatio::ONE, SampleFormat::S32, 1, false));
    }
    // The close clears the live handle before the status switches to Lost.
    *host.by_device[devices[1]].opened.lock().unwrap() = None;
    let job = Arc::new(
        MeasureJob::new(
            MeasureChain::Active,
            true,
            0.0,
            2400,
            48_000,
            devices
                .into_iter()
                .map(|name| {
                    MeasureDevice::new(
                        Some(name.into()),
                        48_000,
                        48_000,
                        vec![(0, vec![0.1])],
                        2400,
                    )
                })
                .collect(),
        )
        .with_ceiling_dbfs(-12.0),
    );
    assert!(
        host.post_measurement(&job)
            .unwrap_err()
            .contains(devices[1])
    );
    assert_eq!(
        Arc::strong_count(&job),
        1,
        "no follower received a partial job"
    );
}

#[cfg(test)]
#[test]
fn same_path_reload_replaces_a_follower_chain_only_if_its_ir_changed() {
    use crate::engine::builder_tests::{temp_ir_path, write_reload_test_ir};

    let ir = temp_ir_path("reload-follower-ir");
    write_reload_test_ir(&ir, 0.5);
    let calibrated = "hw:CARD=USB,DEV=0";
    let other = "hw:CARD=USB,DEV=1";
    let mut cfg = EngineConfig {
        dsp_enabled: true,
        ..EngineConfig::default()
    };
    let mut follower = FollowerConfig::new(calibrated);
    follower.chain_patch = Some(serde_json::json!({
        "convolution": [{"ir_path": ir, "calibration": true}]
    }));
    cfg.outputs.followers = vec![follower, FollowerConfig::new(other)];
    let mut host = FollowerHost::new(
        Arc::new(|cfg, rate, ratio, _, _, _| {
            IrCache::new()
                .capture_convolution(|cache| {
                    crate::engine::build_active_chain(cfg, cache, rate, ratio, ipc::AbSide::A)
                })
                .map(|((chain, _, _), convolution)| BuiltFollowerChain { chain, convolution })
                .map_err(|e| ChainBuildError::Other(e.message))
        }),
        Arc::new(|_, _| RateRatio::ONE),
    );
    let mut receivers = Vec::new();
    for device in [calibrated, other] {
        host.insert_idle(device, &cfg, None);
        let h = host.by_device.get_mut(device).unwrap();
        *h.opened.lock().unwrap() = Some((48_000, RateRatio::ONE, SampleFormat::S32, 1, false));
        let mut slot = h.config.lock().unwrap();
        let built = (host.build)(
            &slot.config,
            48_000,
            RateRatio::ONE,
            SampleFormat::S32,
            None,
            None,
        )
        .unwrap();
        slot.convolution = Some(built.convolution);
        let (tx, rx) = chain_swaps();
        h.swaps = tx;
        receivers.push(rx);
    }
    host.config_changed(&cfg, false);
    assert!(receivers[0].incoming.is_empty());
    assert!(!host.config_changed(&cfg, true));
    assert!(receivers[0].incoming.is_empty());
    write_reload_test_ir(&ir, 0.25);
    assert!(host.config_changed(&cfg, true));
    let offer = receivers[0].incoming.pop().unwrap();
    assert_eq!(offer.identity, PlaybackIdentity { open: 1, config: 1 });
    assert_eq!(
        host.by_device[calibrated]
            .status
            .config_generation
            .load(Ordering::Acquire),
        1
    );
    assert!(receivers[1].incoming.is_empty());
    assert!(!host.config_changed(&cfg, true));
    assert!(receivers[0].incoming.is_empty());
    std::fs::remove_file(&ir).unwrap();
    std::fs::remove_dir(ir.parent().unwrap()).unwrap();
}

#[cfg(test)]
#[test]
fn rejected_follower_landing_steps_down_and_is_kept_until_inputs_change() {
    use std::cell::{Cell, RefCell};

    let high = RateRatio::from_rates(44_100, 3_072_000);
    let low = RateRatio::from_rates(44_100, 1_536_000);
    let caps = Arc::new(DeviceCapabilities {
        device: "hw:CARD=USB,DEV=0".into(),
        ..Default::default()
    });
    let builds = RefCell::new(Vec::new());
    let high_open = Cell::new(false);
    struct Pcm<'a>(&'a Cell<bool>);
    impl Drop for Pcm<'_> {
        fn drop(&mut self) {
            self.0.set(false);
        }
    }
    let open = |refused: &Rungs| {
        let ratio = [high, low]
            .into_iter()
            .find(|&r| !refused.contains(r))
            .ok_or(OpenFailure::Exhausted)?;
        assert!(!high_open.replace(true));
        Ok((
            Pcm(&high_open),
            ratio,
            SampleFormat::S32,
            Some(caps.clone()),
        ))
    };
    let build = |ratio, _| {
        builds.borrow_mut().push(ratio);
        if ratio == high {
            return Err(ChainBuildError::Landing("callback too heavy".into()));
        }
        Ok(ratio)
    };
    let mut retry = LandingRefusals::default();
    retry.refresh(44_100, 1, Some(caps.clone()));
    let (pcm, ratio) = retry.open_chain(open, build).ok().unwrap();
    assert_eq!(ratio, low);
    drop(pcm);
    assert_eq!(*builds.borrow(), [high, low]);

    retry.refresh(44_100, 1, Some(caps.clone()));
    drop(retry.open_chain(open, build).ok().unwrap());
    assert_eq!(*builds.borrow(), [high, low, low]);
    retry.refresh(44_100, 2, Some(caps.clone()));
    assert!(!retry.ratios.contains(high));
    retry.ratios.push(high);
    retry.refresh(48_000, 2, Some(caps));
    assert!(!retry.ratios.contains(high));
    retry.ratios.push(high);
    retry.refresh(48_000, 2, Some(Arc::new(DeviceCapabilities::default())));
    assert!(!retry.ratios.contains(high));
}

#[cfg(test)]
fn mock_follower_caps(rates: &[u32]) -> Arc<DeviceCapabilities> {
    use audivane_protocol::ipc::{FormatCapability, RateCapability};
    Arc::new(DeviceCapabilities {
        device: "hw:CARD=USB,DEV=0".into(),
        channels: 2,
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
        ..Default::default()
    })
}

#[cfg(test)]
#[test]
fn an_exhausted_follower_reprobes_while_present_and_reuses_identical_refusals() {
    use std::cell::{Cell, RefCell};

    let high = RateRatio::from_rates(44_100, 3_072_000);
    let low = RateRatio::from_rates(44_100, 1_536_000);
    let initial = mock_follower_caps(&[3_072_000]);
    let actual_caps = RefCell::new(initial.clone());
    let cached_caps = RefCell::new(initial.clone());
    let opens = RefCell::new(Vec::new());
    let probes = Cell::new(0);
    let cfg = EngineConfig::default();
    let open = |refused: &Rungs| {
        let cached = cached_caps.borrow().clone();
        let ladder: Vec<_> = [high, low]
            .into_iter()
            .filter(|&r| !refused.contains(r))
            .collect();
        let (ratio, format) =
            crate::control::follower_chain::probed_landing(&cached, &cfg, 44_100, &ladder)
                .ok_or(OpenFailure::Exhausted)?
                .map_err(|_| OpenFailure::Exhausted)?;
        opens.borrow_mut().push(ratio);
        Ok(((), ratio, format, Some(cached)))
    };
    let build = |ratio, _| {
        if ratio == high {
            Err(ChainBuildError::Landing("callback too heavy".into()))
        } else {
            Ok(ratio)
        }
    };
    let probe = || {
        probes.set(probes.get() + 1);
        let fresh = actual_caps.borrow().clone();
        *cached_caps.borrow_mut() = fresh.clone();
        Some(fresh)
    };

    let mut state = LandingRefusals::default();
    state.refresh(44_100, 1, Some(initial.clone()));
    let now = Instant::now();
    assert!(matches!(
        state.open_chain(open, build),
        Err(OpenFailure::Exhausted)
    ));
    assert!(state.reprobe_if_due(now, false, probe).is_none());
    assert_eq!(probes.get(), 0);

    let next = state.next_probe.expect("exhaustion schedules a probe");
    assert_eq!(state.reprobe_if_due(next, false, probe), Some(initial));
    assert!(matches!(
        state.open_chain(open, build),
        Err(OpenFailure::Exhausted)
    ));
    assert_eq!(*opens.borrow(), [high]);

    *actual_caps.borrow_mut() = mock_follower_caps(&[3_072_000, 1_536_000]);
    let next = state
        .next_probe
        .expect("exhaustion schedules another probe");
    assert!(state.reprobe_if_due(next, false, probe).is_some());
    assert_eq!(state.open_chain(open, build).ok(), Some(((), low)));
    assert_eq!(*opens.borrow(), [high, high, low]);
    assert_eq!(probes.get(), 2);
}

#[cfg(test)]
#[test]
fn reediting_a_follower_retries_the_displaced_landing() {
    let device = "hw:CARD=USB,DEV=0";
    let mut cfg = EngineConfig::default();
    cfg.outputs.followers.push(FollowerConfig::new(device));
    let mut host = FollowerHost::new(
        Arc::new(|_, _, _, _, _, _| panic!("reopening builds the new chain")),
        Arc::new(|_, _| RateRatio::integer(4)),
    );
    host.insert_idle(device, &cfg, None);
    *host.by_device[device].opened.lock().unwrap() =
        Some((48_000, RateRatio::integer(2), SampleFormat::S32, 1, true));
    cfg.chain.upsampler.target = audivane_protocol::RateTarget::Ratio(4);
    host.config_changed(&cfg, false);
    assert!(host.by_device[device].controls.take_reopen());
}

#[cfg(test)]
#[test]
fn failed_follower_pcm_open_reprobes_stale_planned_and_blind_ladders() {
    use std::cell::{Cell, RefCell};

    let high = RateRatio::from_rates(44_100, 3_072_000);
    let stale = RateRatio::from_rates(44_100, 48_000);
    let recovered = RateRatio::from_rates(44_100, 96_000);
    let cfg = EngineConfig::default();

    for blind in [false, true] {
        let initial = if blind {
            mock_follower_caps(&[])
        } else {
            mock_follower_caps(&[3_072_000, 48_000])
        };
        let fresh = mock_follower_caps(&[96_000]);
        let cached = RefCell::new(initial.clone());
        let replugged = Cell::new(false);
        let attempts = RefCell::new(Vec::new());
        let open = |refused: &Rungs| {
            let caps = cached.borrow().clone();
            let ladder = [high, stale, recovered];
            let candidates = if caps.rates.is_empty() {
                &ladder[..2]
            } else {
                &ladder[..]
            };
            let candidates: Vec<_> = candidates
                .iter()
                .copied()
                .filter(|&ratio| !refused.contains(ratio))
                .collect();
            let ratio = match crate::control::follower_chain::probed_landing(
                &caps,
                &cfg,
                44_100,
                &candidates,
            ) {
                Some(plan) => plan.map_err(|_| OpenFailure::Exhausted)?.0,
                None => candidates.first().copied().ok_or(OpenFailure::Exhausted)?,
            };
            attempts.borrow_mut().push(ratio);
            if replugged.get() && ratio != recovered {
                return Err(OpenFailure::Device("PCM rejected the old rate".into()));
            }
            Ok(((), ratio, SampleFormat::S32, Some(caps)))
        };
        let build = |ratio, _| {
            if ratio == high {
                replugged.set(true);
                Err(ChainBuildError::Landing("callback too heavy".into()))
            } else {
                Ok(ratio)
            }
        };
        let mut state = LandingRefusals::default();
        state.refresh(44_100, 1, Some(initial.clone()));

        for probe in [None, Some(initial.clone())] {
            assert!(matches!(
                state.open_chain(open, build),
                Err(OpenFailure::Device(_))
            ));
            let due = state
                .next_probe
                .expect("a PCM open failure schedules a probe");
            assert!(
                state
                    .reprobe_if_due(due - Duration::from_millis(1), false, || {
                        panic!("the probe must respect the backoff")
                    })
                    .is_none()
            );
            assert_eq!(state.reprobe_if_due(due, false, || probe.clone()), probe);
            assert!(state.ratios.contains(high));
        }

        assert!(matches!(
            state.open_chain(open, build),
            Err(OpenFailure::Device(_))
        ));
        let due = state.next_probe.unwrap();
        *cached.borrow_mut() = state
            .reprobe_if_due(due, false, || Some(fresh.clone()))
            .unwrap();
        assert!(!state.ratios.contains(high));
        assert_eq!(state.open_chain(open, build).ok(), Some(((), recovered)));
        assert_eq!(*attempts.borrow(), [high, stale, stale, stale, recovered]);
    }
}

#[cfg(test)]
#[test]
fn assigned_follower_worker_waits_for_the_pcm_write_barrier() {
    let device = "hw:CARD=USB,DEV=0";
    let mut host = FollowerHost::new(
        Arc::new(|_, _, _, _, _, _| panic!("the PCM loop builds after a reopen")),
        Arc::new(|_, _| RateRatio::ONE),
    );
    host.insert_idle(device, &EngineConfig::default(), None);
    let h = &host.by_device[device];
    *h.opened.lock().unwrap() = Some((48_000, RateRatio::ONE, SampleFormat::S32, 1, false));
    h.status.set_state(FollowerState::Locked);
    h.status.audible.store(true, Ordering::Relaxed);

    let pool = audivane_dsp_core::workers::LanePool::spawn(1, |_| ()).unwrap();
    assert!(pool.wait_started(Duration::from_secs(2)));
    let worker = Arc::new(FollowerWorker::with_test_pool(pool));
    worker.set_test_realtime(false);
    host.parked_workers.push(worker);
    host.worker_order.push(device.to_string());
    host.reap();
    host.reap();
    let h = &host.by_device[device];
    let worker = h.config.lock().unwrap().worker.clone().unwrap();
    assert!(worker.pending_pickup());
    assert!(h.status.worker_pending.load(Ordering::Acquire));
    assert_eq!(h.status.config_generation.load(Ordering::Acquire), 0);
    assert!(!h.controls.take_reopen());

    // The PCM thread has written a buffer of successful audible periods.
    h.status.worker_can_reopen.store(true, Ordering::Release);
    host.reap();
    assert!(!host.by_device[device].controls.take_reopen());
    worker.set_test_realtime(true);
    host.reap();
    host.reap();
    let h = &host.by_device[device];
    assert!(h.controls.take_reopen());
    assert_eq!(h.status.config_generation.load(Ordering::Acquire), 1);
}

#[cfg(test)]
#[test]
fn measured_follower_price_retries_an_exhausted_floor_landing() {
    use std::cell::Cell;

    let ratio = RateRatio::integer(64);
    let caps = mock_follower_caps(&[2_822_400]);
    let open = |refused: &Rungs| {
        if refused.contains(ratio) {
            Err(OpenFailure::Exhausted)
        } else {
            Ok(((), ratio, SampleFormat::S32, Some(caps.clone())))
        }
    };
    let mut refusals = LandingRefusals::default();
    refusals.refresh(44_100, 1, Some(caps.clone()));
    let measured = Cell::new(false);
    let build = |ratio, _| {
        if measured.get() {
            Ok(ratio)
        } else {
            Err(ChainBuildError::Landing(
                "floor-priced shared stage exceeds budget".into(),
            ))
        }
    };
    assert!(matches!(
        refusals.open_chain(open, build),
        Err(OpenFailure::Exhausted)
    ));

    // The measurement arrives in the existing off-state retry sleep.
    let polls = Cell::new(0);
    assert!(nap_until(
        &FollowerControls::new(0.0, 0.0),
        PCM_REPROBE_DELAY,
        || {
            polls.set(polls.get() + 1);
            measured.set(polls.get() == 2);
            refusals.pricing_changed(measured.get())
        }
    ));
    assert_eq!(polls.get(), 2);
    refusals.refresh_price(measured.get());
    refusals.refresh(44_100, 1, Some(caps.clone()));
    assert_eq!(refusals.open_chain(open, build).ok(), Some(((), ratio)));
}

#[cfg(test)]
#[test]
fn governor_and_calibration_use_the_surviving_follower_identity_after_rollback() {
    use super::status::PeriodTiming;
    use crate::api::StageLoad;
    use crate::control::overload::class_ab::CapLanding;
    use crate::engine::measure::{ArmGuard, MeasureDevice, Revision};
    use audivane_protocol::ipc::{ClassAbWorkCap, MeasureChain};

    let device = "hw:CARD=USB,DEV=0";
    let mut host = FollowerHost::new(
        Arc::new(|_, _, _, _, _, _| panic!("the governor must not rebuild the rejected request")),
        Arc::new(|_, _| RateRatio::ONE),
    );
    host.insert_idle(device, &EngineConfig::default(), None);
    let status = host.by_device[device].status.clone();
    *host.by_device[device].opened.lock().unwrap() =
        Some((48_000, RateRatio::ONE, SampleFormat::S32, 1, false));
    status.set_state(FollowerState::Locked);
    let playing = PlaybackIdentity { open: 1, config: 1 };
    let failed = PlaybackIdentity {
        config: 2,
        ..playing
    };
    status
        .config_generation
        .store(failed.config, Ordering::Release);
    status.publish_playing(playing);
    status.reject(failed);
    host.reap();
    assert!(status.snapshot().error.unwrap().contains("previous chain"));

    let landing = CapLanding::follower(playing.bits());
    for _ in 0..10 {
        status
            .class_ab_cap
            .rendered(landing, ClassAbWorkCap::Extended, true);
        status.record_period_timing(
            playing,
            PeriodTiming {
                load: 1.1,
                stages: StageLoad {
                    upsampler: 0.05,
                    circuit: 0.9,
                    class_ab: 0.82,
                },
                reduced: false,
            },
        );
        host.govern_solver_rates(48_000);
    }
    assert_eq!(
        status.class_ab_cap.desired(landing),
        ClassAbWorkCap::Reduced
    );
    status
        .class_ab_cap
        .rendered(landing, ClassAbWorkCap::Reduced, false);
    status
        .class_ab_cap
        .acknowledge(landing, ClassAbWorkCap::Reduced);
    assert_eq!(
        status.snapshot().class_ab_work_cap,
        Some(ClassAbWorkCap::Reduced)
    );

    let revision = Arc::new(Revision::default());
    let job = Arc::new(MeasureJob::new(
        MeasureChain::Active,
        true,
        0.0,
        0,
        48_000,
        vec![MeasureDevice::new(
            Some(device.into()),
            48_000,
            48_000,
            vec![(0, vec![0.1])],
            0,
        )],
    ));
    job.arm_guard
        .set(ArmGuard {
            epoch: revision.epoch(),
            revision,
            pending_main_swap: Arc::default(),
            calibration: true,
        })
        .unwrap();
    assert!(
        host.post_measurement(&job)
            .unwrap_err()
            .contains("rejected")
    );
    let repaired = PlaybackIdentity {
        config: 3,
        ..playing
    };
    status
        .config_generation
        .store(repaired.config, Ordering::Release);
    status.publish_playing(repaired);
    host.reap();
    assert!(host.post_measurement(&job).is_ok());
    assert!(status.snapshot().error.is_none());
}

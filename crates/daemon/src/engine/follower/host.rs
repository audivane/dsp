//! Manage the follower group and keep its chains in step with the master's config.

use super::align::{
    LagControl, comp_need_of, expected_need_ms, floor_lag_ms, lead_needed_ms, need_of, unplaced,
};
use super::controls::{FollowerControls, MAX_TRIM_MS};
use super::device::LadderFn;
use super::governor::{SolverGovernor, State as SolverState};
use super::opening::{
    BuiltFollowerChain, ChainBuildError, ChainBuilder, ChainRequest, OpenedAt, ThreadArgs,
    follower_thread, period_graph_for,
};
use super::status::{FollowerSnapshot, FollowerState, FollowerStatus};
use super::swaps::{ChainSwapHost, PlaybackIdentity, chain_swaps};
use crate::engine::measure::MeasureJob;
use crate::engine::processor::ActiveChain;
use crate::engine::tee::TeeHost;
use crate::engine::workers::{self, FollowerWorker};
use audivane_protocol::ipc::{self, DeviceCapabilities, EngineConfig, FollowerConfig};
use audivane_protocol::{CircuitSolverRate, RateRatio};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub(in crate::engine) mod build;

const WORKER_RETRY_DELAY: Duration = Duration::from_secs(2);

/// The rate ratio the engine would pick for a device at a graph rate.
pub type RatioFn = Arc<dyn Fn(&EngineConfig, u32) -> RateRatio + Send + Sync>;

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
    master.calibration.as_ref().is_some_and(|c| {
        !c.enabled
            && c.followers
                .iter()
                .any(|p| p.removed.is_none() && p.device == device)
    })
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

/// Worker panic state of one follower for automatic chain recovery.
#[derive(Default)]
struct FollowerPanicRecovery {
    /// The worker pool whose panic counter `seen` reads; a reassigned
    /// worker starts a fresh baseline and retry budget.
    worker: Option<Arc<FollowerWorker>>,
    /// Successful open whose fresh chain last reset the retry budget.
    open_generation: u32,
    seen: u64,
    retry: workers::PanicRetry,
}

impl FollowerPanicRecovery {
    fn new(worker: Option<&Arc<FollowerWorker>>) -> Self {
        Self {
            worker: worker.cloned(),
            open_generation: 0,
            seen: worker.map_or(0, |w| w.panics()),
            retry: workers::PanicRetry::default(),
        }
    }
}

/// Marks the error reported when worker panic rebuilds stop.
const WORKER_PANIC_STOPPED: &str = "channel worker panicked repeatedly";

fn worker_panic_stopped_message() -> String {
    format!(
        "{WORKER_PANIC_STOPPED}; stopped rebuilding after {} attempts (needs {} s of playback \
         without a panic)",
        workers::PANIC_REBUILD_LIMIT,
        workers::PANIC_REBUILD_WINDOW.as_secs()
    )
}

/// One running follower.
struct FollowerHandle {
    controls: Arc<FollowerControls>,
    status: Arc<FollowerStatus>,
    config: Arc<Mutex<ChainRequest>>,
    /// A config edit builds its new chain for the current PCM landing.
    opened: Arc<Mutex<Option<OpenedAt>>>,
    swaps: ChainSwapHost,
    thread: Option<JoinHandle<()>>,
    lag: LagControl,
    solver: SolverGovernor,
    reported_rejection: Option<PlaybackIdentity>,
    /// It plays its own chain (a patch), as of the last config.
    patched: bool,
    panic_recovery: FollowerPanicRecovery,
}

/// Whether an edit from `a` to `b` changes what a chain is built from.
fn chain_inputs_differ(a: &EngineConfig, b: &EngineConfig) -> bool {
    a.dsp_enabled != b.dsp_enabled || a.quantum != b.quantum || a.chain != b.chain
}

/// A follower with its own ratio can need a reopen after an edit.
fn follower_reopens(
    ladder: &LadderFn,
    at: &OpenedAt,
    old: &EngineConfig,
    next: &EngineConfig,
    patched: bool,
    caps: Option<&DeviceCapabilities>,
) -> bool {
    at.landing_displaced
        || patched && ladder(old, at.graph_rate, caps) != ladder(next, at.graph_rate, caps)
}

impl FollowerHandle {
    /// A fresh chain from an edit, reopen or other non-panic build resets
    /// the automatic panic-rebuild budget.
    fn reset_panic_recovery(&mut self, worker: Option<&Arc<FollowerWorker>>) {
        self.panic_recovery = FollowerPanicRecovery::new(worker);
        self.status.clear_worker_panic_stopped(WORKER_PANIC_STOPPED);
    }

    /// A successful reopen builds a fresh chain: reset the retry budget but
    /// keep the panic baseline so a panic on the new chain is still seen.
    fn reset_panic_budget_on_reopen(&mut self) {
        let Some(open) = self
            .opened
            .lock()
            .ok()
            .and_then(|opened| opened.map(|at| at.open_generation))
        else {
            return;
        };
        if self.panic_recovery.open_generation == open {
            return;
        }
        self.panic_recovery.open_generation = open;
        self.panic_recovery.retry.reset();
        self.status.clear_worker_panic_stopped(WORKER_PANIC_STOPPED);
    }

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

fn own_config(master: &EngineConfig, device: &str) -> EngineConfig {
    match master.outputs.playing().iter().find(|f| f.device == device) {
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
        .playing()
        .iter()
        .any(|f| f.device == device && f.chain_patch.is_some())
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum YieldKey {
    Device(String),
    UsbSerial(String, String),
    UsbPort(String, String),
}

impl YieldKey {
    fn new(device: &str, identity: Option<&ipc::DeviceIdentity>) -> Self {
        if let Some(identity) = identity {
            if let Some(serial) = &identity.serial {
                return Self::UsbSerial(identity.usb_id.clone(), serial.clone());
            }
            if let Some(port) = &identity.port {
                return Self::UsbPort(identity.usb_id.clone(), port.clone());
            }
        }
        Self::Device(device.to_owned())
    }
}

/// Every follower's thread, keyed by device (the control side; the tee's
/// slots stay in [`TeeHost`]).
pub struct FollowerHost {
    by_device: BTreeMap<String, FollowerHandle>,
    group_yielded: bool,
    /// Latches survive config removal, and use a USB identity when one exists.
    yielded: BTreeMap<YieldKey, Arc<AtomicBool>>,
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
    pub(crate) fn with_ladder(
        build: ChainBuilder,
        desired_ratio: RatioFn,
        ladder: LadderFn,
    ) -> Self {
        Self {
            by_device: BTreeMap::new(),
            group_yielded: false,
            yielded: BTreeMap::new(),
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

    /// Harvest the follower clock readings for the next snapshot.
    pub fn tick_clocks(&mut self) {
        let devices: Vec<String> = self.by_device.keys().cloned().collect();
        for d in &devices {
            self.harvest(d);
        }
    }

    pub fn take_clock_save(&mut self, force: bool) -> Option<crate::engine::clocks::ClockSave> {
        self.clocks.take_save(force)
    }

    pub fn retry_clock_save(&mut self) {
        self.clocks.retry_save();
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
        self.clocks.request_save();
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

    /// Attach a device within the master's follower limit. A manual
    /// attachment without saved controls starts muted.
    pub fn add(
        &mut self,
        tee: &mut TeeHost,
        device: &str,
        master_device: &str,
        master: &EngineConfig,
        opts: FollowerOptions,
    ) -> Result<(), String> {
        if device.is_empty() || crate::control::device_identity::same_output(device, master_device)
        {
            return Err(format!("{device}: not a follower (the master plays it)"));
        }
        let playing = master.outputs.playing();
        let configured = playing.iter().find(|f| f.device == device);
        let limit = master.outputs.max_followers as usize;
        // A failed or absent configured device still occupies its place.
        let reserved = if configured.is_none() {
            playing.iter().filter(|f| !self.contains(&f.device)).count()
        } else {
            0
        };
        if self.by_device.len() + reserved >= limit {
            return Err(format!("at most {limit} followers"));
        }
        let opts = match configured {
            Some(f) => FollowerOptions {
                trim_ms: f.trim_ms,
                volume_db: f.volume_db,
                follow_offset_db: follow_offset_db(f, master),
                period_ms: f.period_ms,
                ..opts
            },
            None => opts,
        };
        if !opts.trim_ms.is_finite() || opts.trim_ms.abs() > MAX_TRIM_MS {
            return Err(format!("trim {} ms outside ±{MAX_TRIM_MS}", opts.trim_ms));
        }
        self.set_master(master_device);
        tee.add_follower(device, master)?;
        let Some(reader) = tee
            .slots_mut()
            .get_mut(device)
            .and_then(|s| s.reader.take())
        else {
            let _ = tee.remove_follower(device);
            return Err(format!("{device}: no tee ring"));
        };
        // Its own chain (chain A without a patch); A/B stays on the master.
        let mut request = ChainRequest::new(own_config(master, device));
        if self.worker_order.iter().any(|d| d == device) {
            request.worker = self.take_worker(device);
        }
        let config = Arc::new(Mutex::new(request));
        let opened = Arc::new(Mutex::new(None));
        let (swap_host, swaps) = chain_swaps();
        let status = Arc::new(FollowerStatus::default());
        let identity = configured.and_then(|f| f.identity.as_ref());
        let latch_key = YieldKey::new(device, identity);
        let latch = Arc::clone(self.yielded.entry(latch_key).or_default());
        let controls =
            Arc::new(FollowerControls::new(opts.trim_ms, opts.volume_db).with_yield_latch(latch));
        controls.set_keep_dac_awake(cfg!(target_os = "linux") && master.outputs.keep_dac_awake);
        controls.set_level(opts.volume_db, opts.follow_offset_db);
        // The PCM loop can run as soon as spawn starts, even before it returns.
        controls.set_enabled(
            configured.is_some_and(|f| f.enabled) && !muted_by_calibration(master, device),
        );
        controls.set_compensate(true);
        controls.install_memory(self.clocks.get(master_device, device));
        controls.set_period_ms(opts.period_ms);
        let args = ThreadArgs {
            device: device.to_string(),
            reader,
            shared: tee.shared().clone(),
            config: Arc::clone(&config),
            build: Arc::clone(&self.build),
            period_graph: opts.period_graph,
            buffer_periods: opts.buffer_periods,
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
        let panic_recovery = FollowerPanicRecovery::new(config.lock().unwrap().worker.as_ref());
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
                panic_recovery,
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
        self.clocks.request_save();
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

    /// Publish one empty group on release or shutdown.
    pub fn stop_all(&mut self, tee: &mut TeeHost) {
        let devices = self.devices();
        tee.begin_batch();
        for d in devices {
            let _ = self.remove(tee, &d);
        }
        tee.end_batch();
    }

    pub(crate) fn yield_group(&mut self, tee: &mut TeeHost) {
        self.group_yielded = true;
        for follower in self.by_device.values() {
            follower.controls.stop();
        }
        self.stop_all(tee);
    }

    pub(crate) fn output_yielded(
        &self,
        device: &str,
        identity: Option<&ipc::DeviceIdentity>,
    ) -> bool {
        self.yielded
            .get(&YieldKey::new(device, identity))
            .is_some_and(|latch| latch.load(Ordering::Acquire))
            || self.controls(device).is_some_and(FollowerControls::yielded)
    }

    pub(crate) fn rearm(&mut self) -> bool {
        let mut changed = std::mem::take(&mut self.group_yielded);
        for latch in self.yielded.values() {
            changed |= latch.swap(false, Ordering::AcqRel);
        }
        changed
    }

    /// Run the configured prefix in order. Stop removed or parked
    /// devices, start the new ones, and set the
    /// controls of the others (a trim that moves a late follower earlier
    /// goes into its lateness, [`FollowerControls::retrim`]).
    pub(crate) fn sync(
        &mut self,
        tee: &mut TeeHost,
        master_device: &str,
        master: &EngineConfig,
        master_workers: usize,
    ) {
        if self.group_yielded {
            return;
        }
        self.set_master(master_device);
        let want = master.outputs.playing();
        // A name that could not be bound at startup can later resolve
        // to a follower. Keep the slots saved but release their streams
        // until the main endpoint is identified unambiguously.
        let bound = !cfg!(windows)
            || crate::control::device_identity::endpoints::is_endpoint_id(master_device);
        let listed = |d: &str| bound && want.iter().any(|f| f.device == d);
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
        if !bound {
            for f in want {
                self.failed.insert(
                    f.device.clone(),
                    "Select the main output by endpoint ID to resume extra outputs.".into(),
                );
            }
            return;
        }
        // Remove outgoing devices before changing worker reservations so
        // losing a worker cannot trigger a reopen on the way out.
        self.update_worker_order(master, master_workers);
        self.assign_workers();
        for f in want {
            if let Some(c) = self.controls(&f.device) {
                if c.trim_ms() != f.trim_ms {
                    c.retrim(f.trim_ms);
                }
                c.set_level(f.volume_db, follow_offset_db(f, master));
                c.set_keep_dac_awake(cfg!(target_os = "linux") && master.outputs.keep_dac_awake);
                c.set_enabled(f.enabled && !muted_by_calibration(master, &f.device));
                if c.set_period_ms(f.period_ms) {
                    log::info!("follower {}: its period changed, it reopens", f.device);
                    c.request_reopen();
                }
                continue;
            }
            match self.add(
                tee,
                &f.device,
                master_device,
                master,
                FollowerOptions::default(),
            ) {
                Ok(()) => {
                    log::info!("followers: {} added", f.device);
                    self.failed.remove(&f.device);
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

    /// Rebuild each playing follower chain whose worker pool caught a new
    /// lane panic. Runs on the control side with the builder lock held.
    pub(in crate::engine) fn recover_panicked_workers(&mut self, master: &EngineConfig) {
        let listed = |device: &str| master.outputs.playing().iter().any(|f| f.device == device);
        for (device, h) in &mut self.by_device {
            if !listed(device) {
                continue;
            }
            h.reset_panic_budget_on_reopen();
            let worker = match h.config.lock() {
                Ok(request) => request.worker.clone(),
                Err(_) => continue,
            };
            let Some(worker) = worker else {
                h.panic_recovery = FollowerPanicRecovery::default();
                continue;
            };
            if h.panic_recovery
                .worker
                .as_ref()
                .is_none_or(|known| !Arc::ptr_eq(known, &worker))
            {
                h.panic_recovery = FollowerPanicRecovery::new(Some(&worker));
                continue;
            }
            let panics = worker.panics();
            let new = panics.wrapping_sub(h.panic_recovery.seen);
            if new == 0 {
                continue;
            }
            h.panic_recovery.seen = panics;
            if h.panic_recovery.retry.stopped() {
                let msg = worker_panic_stopped_message();
                log::error!("follower {device}: {msg}");
                h.status.set_error(Some(msg));
                continue;
            }
            log::warn!("follower {device}: {new} lane run(s) panicked; rebuilding its chain");
            let Some(at) = h.opened.lock().ok().and_then(|opened| *opened) else {
                log::warn!(
                    "follower {device}: worker panicked while closed; its next open builds a \
                     fresh chain"
                );
                continue;
            };
            if !h.panic_recovery.retry.allow(Instant::now()) {
                let msg = worker_panic_stopped_message();
                log::error!("follower {device}: {msg}");
                h.status.set_error(Some(msg));
                continue;
            }
            let Ok(cfg) = h.config.lock().map(|request| {
                request
                    .playing_config
                    .clone()
                    .unwrap_or_else(|| request.config.clone())
            }) else {
                continue;
            };
            let built = (self.build)(
                &cfg,
                at.graph_rate,
                at.ratio,
                at.format,
                at.pcm_period_frames,
                Some(&worker),
                crate::control::cpu_budget::measured(),
            );
            match built {
                Ok(BuiltFollowerChain {
                    chain, convolution, ..
                }) => {
                    if let Ok(mut request) = h.config.lock()
                        && h.opened.lock().is_ok_and(|opened| {
                            opened.is_some_and(|current| {
                                current.open_generation == at.open_generation
                            })
                        })
                    {
                        request.convolution = Some(convolution);
                        request.playing_config = Some(cfg.clone());
                        let config = h.status.config_generation.load(Ordering::Acquire);
                        h.swaps.offer(
                            chain,
                            PlaybackIdentity {
                                open: at.open_generation,
                                config,
                            },
                        );
                        log::info!("follower {device}: chain rebuilt after a worker panic");
                    }
                }
                Err(e) => {
                    log::error!("follower {device}: chain rebuild after worker panic failed: {e}");
                    if matches!(e, ChainBuildError::Landing(_)) {
                        h.controls.request_reopen();
                    }
                }
            }
        }
    }

    /// Free what every follower's thread handed back from measurement
    /// posts.
    pub fn reclaim_measure(&self) {
        for h in self.by_device.values() {
            h.controls.measure_slot().reclaim();
        }
    }

    pub(crate) fn validate_fixed_circuits(&self, master: &EngineConfig) -> Result<(), String> {
        self.capture_builds(master).validate_fixed_circuits()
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
            let Some(at) = *open else {
                return Err(not_open());
            };
            let requested = follower.status.requested(at.open_generation);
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

    /// Judge each follower from its own deadline and build at its current
    /// ALSA landing. Its requested slot stays available to reopens and edits.
    pub(crate) fn govern_solver_rates(&mut self, graph_rate: u32) {
        use crate::control::overload::{auto_requested, reduced_rate};

        for (device, h) in &mut self.by_device {
            let Some(OpenedAt {
                graph_rate: source,
                ratio,
                format,
                open_generation: open,
                pcm_period_frames,
                ..
            }) = h.opened.lock().ok().and_then(|g| *g)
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
                pcm_period_frames,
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
                        .is_ok_and(|at| at.is_some_and(|at| at.open_generation == open))
                    {
                        continue;
                    }
                    request.convolution = Some(convolution);
                    request.playing_config = Some(cfg.clone());
                    let reset_worker = request.worker.clone();
                    h.swaps.offer(chain, identity);
                    *h.solver.state(identity) = SolverState::Pending(solver);
                    drop(request);
                    h.reset_panic_recovery(reset_worker.as_ref());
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

    /// Followers that get a worker (or will once their slot is free).
    pub(in crate::engine) fn worker_slots(&self) -> usize {
        self.worker_order.len()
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
        let cores = crate::platform::cpus();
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
                self.worker_retry_at = Some(Instant::now() + WORKER_RETRY_DELAY);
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
                    let h = self.by_device.get_mut(&device).unwrap();
                    h.panic_recovery = FollowerPanicRecovery::new(Some(&worker));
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
        // Reuse workers during a handoff, then release spare threads and
        // their overload guard registrations once the old lanes retire.
        self.parked_workers
            .retain(|worker| Arc::strong_count(worker) > 1 || !worker.idle());
    }

    pub(in crate::engine) fn snapshot(&self, device: &str) -> Option<FollowerSnapshot> {
        self.by_device.get(device).map(|h| h.status.snapshot())
    }

    pub fn status(&self) -> Vec<(String, FollowerSnapshot)> {
        self.by_device
            .iter()
            .map(|(d, h)| (d.clone(), h.status.snapshot()))
            .collect()
    }

    /// Consume successful opens after a device loss, independently of the
    /// status state the reaper happens to observe between ticks.
    pub fn take_device_rejoins(&self) -> bool {
        let mut rejoined = false;
        for handle in self.by_device.values() {
            rejoined |= handle.status.device_rejoined.swap(false, Ordering::AcqRel);
        }
        rejoined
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

    /// A missing or opening device has no current slack to shrink against.
    pub fn any_opening_or_lost(&self) -> bool {
        self.by_device.values().any(|h| {
            matches!(
                h.status.state(),
                FollowerState::Opening | FollowerState::Lost
            )
        })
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
    pub(in crate::engine) fn set_test_state(&self, device: &str, state: FollowerState) {
        self.by_device[device].status.set_state(state);
    }

    pub(in crate::engine) fn report_test_slack(&self, device: &str, slack_ms: f64) {
        let status = &self.by_device[device].status;
        status.slack_ms.store(slack_ms.to_bits(), Ordering::Relaxed);
        status
            .slack_low_ms
            .store(slack_ms.to_bits(), Ordering::Relaxed);
        status
            .slack_speed
            .store(1.0f64.to_bits(), Ordering::Relaxed);
        status.set_state(FollowerState::Locked);
    }

    pub(in crate::engine) fn report_device_rejoin(&self, device: &str) {
        self.by_device[device]
            .status
            .device_rejoined
            .store(true, Ordering::Release);
    }

    /// A follower with no thread: its status and config slot only, for the
    /// control side's edits in tests.
    pub(in crate::engine) fn insert_idle(&mut self, device: &str, master: &EngineConfig) {
        let status = Arc::new(FollowerStatus::default());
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
                panic_recovery: FollowerPanicRecovery::default(),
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
        if let Some(save) = self.clocks.take_save(true) {
            save.write();
        }
        for h in self.by_device.values_mut() {
            h.stop();
        }
    }
}

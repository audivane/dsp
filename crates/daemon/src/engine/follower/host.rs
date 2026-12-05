//! The control side: one thread per follower, its chains, and the host that
//! keeps them in step with the master's config.

use super::align::{
    LagControl, comp_need_of, expected_need_ms, floor_lag_ms, lead_needed_ms, need_of, unplaced,
};
use super::controls::{FollowerControls, MAX_TRIM_MS};
use super::device::{
    AlsaFollowerPcm, FollowerPcmOpen, RunExit, fault_text, playable_engine_rates, run_device,
};
use super::governor::{SolverGovernor, State as SolverState};
use super::rt::{FollowerParams, FollowerRt};
use super::status::{FollowerSnapshot, FollowerState, FollowerStatus};
use super::swaps::{ChainSwapHost, ChainSwaps, PlaybackIdentity, chain_swaps};
use crate::engine::processor::ActiveChain;
use crate::engine::tee::{MAX_FOLLOWERS, TeeHost, TeeReader, TeeShared};
use audivane_protocol::ipc::{self, DeviceCapabilities, EngineConfig, FollowerConfig};
use audivane_protocol::{CircuitSolverRate, RateRatio, SampleFormat};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// The follower thread's real-time priority: one below the master's (20).
pub const FOLLOWER_RT_PRIORITY: u32 = 19;

/// Builds a follower's chain from its config slot for its device: the
/// graph rate, the ratio it opened at and its sample format (off the audio
/// path).
pub type ChainBuilder = Arc<
    dyn Fn(&EngineConfig, u32, RateRatio, SampleFormat) -> Result<ActiveChain, String>
        + Send
        + Sync,
>;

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
    config: Arc<Mutex<EngineConfig>>,
    /// What its device opened at (graph rate, ratio, format), while open:
    /// a config edit builds its new chain for it.
    opened: Arc<Mutex<Option<OpenedAt>>>,
    swaps: ChainSwapHost,
    thread: Option<JoinHandle<()>>,
    lag: LagControl,
    solver: SolverGovernor,
    /// It plays its own chain (a patch), as of the last config.
    patched: bool,
}

/// A follower's open device, as its chain is built for it.
type OpenedAt = (u32, RateRatio, SampleFormat, u32);

/// Whether an edit from `a` to `b` changes what a chain is built from.
fn chain_inputs_differ(a: &EngineConfig, b: &EngineConfig) -> bool {
    a.dsp_enabled != b.dsp_enabled || a.quantum != b.quantum || a.chain != b.chain
}

impl FollowerHandle {
    fn reap(&mut self) {
        self.swaps.reap();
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
    config: Arc<Mutex<EngineConfig>>,
    build: ChainBuilder,
    opts: FollowerOptions,
    status: Arc<FollowerStatus>,
    controls: Arc<FollowerControls>,
    desired_ratio: RatioFn,
    opened: Arc<Mutex<Option<OpenedAt>>>,
    swaps: ChainSwaps,
}

/// Sleep `total` in short steps, returning early on a stop.
fn nap(controls: &FollowerControls, total: Duration) {
    let step = Duration::from_millis(20);
    let mut left = total;
    while !left.is_zero() && !controls.stopping() {
        let d = left.min(step);
        std::thread::sleep(d);
        left -= d;
    }
}

/// Publish what a follower's probe says it plays with its chain now: the
/// engine rates whose ladder lands on a (rate, format) of its device. A
/// chain edit changes the ladder, so it is called on an open and on every
/// config change, not only on an open. No probe: rates stay unknown.
pub(super) fn publish_playable(
    status: &FollowerStatus,
    caps: Option<&DeviceCapabilities>,
    cfg: &EngineConfig,
    desired_ratio: &RatioFn,
) {
    if let Some(c) = caps {
        status.set_playable_rates(playable_engine_rates(c, cfg, desired_ratio));
    }
}

/// The follower thread: open, build, play; on a loss or a rate change,
/// close and do it again.
fn follower_thread(a: ThreadArgs) {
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
        desired_ratio,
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
        let (cfg, identity) = match config.lock() {
            Ok(c) => (
                c.clone(),
                PlaybackIdentity {
                    open,
                    config: status.config_generation.load(Ordering::Acquire),
                },
            ),
            Err(_) => break,
        };
        let desired = desired_ratio(&cfg, graph_rate);
        // Its own period (about 5 ms by default), not the master's
        // quantum: a short period needs little source ahead of the
        // master's, so the master's alignment stays small. Its chain keeps
        // the master's quantum (the same convolver blocks and latency).
        let period_graph = opts
            .period_graph
            .unwrap_or_else(|| period_graph_for(controls.period_ms(), graph_rate, desired));
        let opened = AlsaFollowerPcm::open(
            &device,
            graph_rate,
            desired,
            period_graph,
            opts.buffer_periods,
            cfg.output_channels,
            &mut caps,
        );
        // The probe is the device's whatever the open did with it: a rate
        // it cannot play is one reason the open failed, and it still greys
        // the master's (the case the probe is there for).
        if let Some(c) = caps.as_ref() {
            status.set_caps(Arc::clone(c));
        }
        publish_playable(&status, caps.as_deref(), &cfg, &desired_ratio);
        let FollowerPcmOpen {
            mut pcm,
            ratio,
            format,
            period,
            buffer,
        } = match opened {
            Ok(x) => {
                let p = x.pcm.out.params();
                let r = Ordering::Relaxed;
                status
                    .device_channels
                    .store(u64::from(p.device_channels), r);
                status
                    .device_channels_max
                    .store(u64::from(p.device_channels_max), r);
                x
            }
            Err(e) => {
                status.set_error(Some(e));
                status.set_state(FollowerState::Lost);
                // Back when the device is (the device monitor's view of a
                // replug), at most once a second.
                nap(&controls, Duration::from_secs(1));
                while !controls.stopping() && !audivane_io_alsa::device_present(&device) {
                    nap(&controls, Duration::from_secs(1));
                }
                continue;
            }
        };
        let chain = match build(&cfg, graph_rate, ratio, format) {
            Ok(c) => c,
            Err(e) => {
                // Not played (a convolution over the boost cap, an IR gone):
                // shut, with why, and tried again.
                log::warn!("follower {device}: chain not built: {e}");
                status.set_error(Some(format!("chain: {e}")));
                status.set_state(FollowerState::Off);
                drop(pcm);
                nap(&controls, Duration::from_secs(2));
                continue;
            }
        };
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
        let Ok(publish) = config.lock() else { break };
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
        set_opened(Some((graph_rate, ratio, format, open)));
        drop(publish);
        status.set_error(None);
        let promoted = audivane_io_alsa::try_promote_current_thread_rt(FOLLOWER_RT_PRIORITY);
        if promoted.is_none() {
            log::warn!("follower {device}: no real-time priority");
        }
        let exit = run_device(&mut pcm, &mut rt, &controls);
        status.clear_auto_solver_rate();
        let _ = audivane_io_alsa::demote_current_thread();
        set_opened(None);
        drop(pcm);
        let (rd, sw) = rt.into_parts();
        reader = Some(rd);
        swaps = sw;
        match exit {
            RunExit::Stopped => break,
            RunExit::Rebuild => {}
            RunExit::Lost(errno) => {
                // Off the audio loop and demoted: format it, and a
                // suspended device recovers by the reopen.
                let e = fault_text(errno);
                log::warn!("follower {device}: lost ({e})");
                status.set_error(Some(e));
                status.set_state(FollowerState::Lost);
                nap(&controls, Duration::from_millis(500));
                while !controls.stopping() && !audivane_io_alsa::device_present(&device) {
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
    /// What the loops learnt per master and follower pair
    /// ([`crate::engine::clocks`]), and the master they play with now.
    clocks: crate::engine::clocks::ClockStore,
    master_device: String,
}

impl FollowerHost {
    pub fn new(build: ChainBuilder, desired_ratio: RatioFn) -> Self {
        Self {
            by_device: BTreeMap::new(),
            failed: BTreeMap::new(),
            build,
            desired_ratio,
            clocks: crate::engine::clocks::ClockStore::in_memory(),
            master_device: String::new(),
        }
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
        let config = Arc::new(Mutex::new(own_config(master, device)));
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
            desired_ratio: Arc::clone(&self.desired_ratio),
            opened: Arc::clone(&opened),
            swaps,
        };
        let thread = std::thread::Builder::new()
            .name(format!("audivane-follower-{}", self.by_device.len()))
            .spawn(move || follower_thread(args));
        let thread = match thread {
            Ok(t) => t,
            Err(e) => {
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
    pub fn sync(&mut self, tee: &mut TeeHost, master_device: &str, master: &EngineConfig) {
        self.set_master(master_device);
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
            let Some((rate, ratio, _, _)) = h.opened.lock().ok().and_then(|g| *g) else {
                continue;
            };
            let cfg = own_config(master, device);
            if !cfg.dsp_enabled || cfg.chain.harmonics.is_none() {
                continue;
            }
            let Ok(old) = h.config.lock().map(|c| c.clone()) else {
                continue;
            };
            let desired = (self.desired_ratio)(&cfg, rate);
            let reopening = old.output_channels != cfg.output_channels
                || ((h.patched || has_patch(master, device))
                    && (self.desired_ratio)(&old, rate) != desired);
            if !reopening && !chain_inputs_differ(&old, &cfg) {
                continue;
            }
            let ratio = if reopening {
                let landed = h.status.caps().and_then(|caps| {
                    let map = cfg
                        .output_channels
                        .map(|p| p.0.to_vec())
                        .unwrap_or_default();
                    let formats = &audivane_io_alsa::FORMAT_PREFERENCE;
                    let view =
                        caps.for_output(audivane_io_alsa::min_device_channels(2, &map), formats);
                    let ladder = audivane_io_alsa::ratio_ladder(desired);
                    audivane_io_alsa::plan_open(&view, rate, &ladder, formats)
                        .ok()
                        .map(|(ratio, _)| ratio)
                });
                landed.unwrap_or(desired)
            } else {
                ratio
            };
            crate::engine::validation::validate_fixed_circuit_at(&cfg.chain, rate, ratio)
                .map_err(|e| format!("follower {device}: {e}"))?;
        }
        Ok(())
    }

    /// The master's config changed: every follower's slot follows, with
    /// its own chain patch; an open follower whose chain changed gets one
    /// built for its device (swapped in on its thread), or reopens when its
    /// own chain asks for another ratio.
    pub fn config_changed(&mut self, master: &EngineConfig) {
        for (device, h) in &mut self.by_device {
            let cfg = own_config(master, device);
            h.reap();
            let (old, generation) = match h.config.lock() {
                Ok(mut c) => {
                    let generation = if c.output_channels != cfg.output_channels
                        || chain_inputs_differ(&c, &cfg)
                    {
                        h.status
                            .config_generation
                            .fetch_add(1, Ordering::AcqRel)
                            .wrapping_add(1)
                    } else {
                        h.status.config_generation.load(Ordering::Acquire)
                    };
                    (Some(std::mem::replace(&mut *c, cfg.clone())), generation)
                }
                Err(_) => (None, 0),
            };
            // Its chain's ladder decides which engine rates its device
            // plays: recomputed from the probe it keeps (a pure call).
            publish_playable(
                &h.status,
                h.status.caps().as_deref(),
                &cfg,
                &self.desired_ratio,
            );
            // Another output pair: its device opens again, at the channel
            // count the pair needs.
            let configured = master.outputs.followers.iter().any(|f| f.device == *device);
            if configured
                && old
                    .as_ref()
                    .is_some_and(|o| o.output_channels != cfg.output_channels)
            {
                log::info!("follower {device}: its output channels changed, it reopens");
                h.patched = has_patch(master, device);
                h.controls.request_reopen();
                continue;
            }
            let Some(old) = old.filter(|c| chain_inputs_differ(c, &cfg)) else {
                h.patched = has_patch(master, device);
                continue;
            };
            h.solver = SolverGovernor::default();
            h.status.clear_auto_solver_rate();
            let opened = h.opened.lock().ok().and_then(|g| *g);
            let patched = std::mem::replace(&mut h.patched, has_patch(master, device));
            let Some((rate, ratio, format, open)) = opened else {
                continue;
            };
            // A patch that sets (or set, until this edit) its own upsampler
            // target: its device opens at its own ratio, when the ratio it
            // asks for changes. (What it asks for and what its device gave
            // may differ: the device stepped down, and keeps that.) Without
            // a patch, a follower keeps the ratio it opened at.
            if (patched || h.patched)
                && (self.desired_ratio)(&old, rate) != (self.desired_ratio)(&cfg, rate)
            {
                // Its own upsampler target: a device open at another rate.
                log::info!("follower {device}: its chain asks for another ratio, it reopens");
                h.controls.request_reopen();
                continue;
            }
            // Built here, off its audio thread; it swaps in there. A
            // follower that reopens meanwhile builds from the slot anyway.
            match (self.build)(&cfg, rate, ratio, format) {
                Ok(chain) => h.swaps.offer(
                    chain,
                    PlaybackIdentity {
                        open,
                        config: generation,
                    },
                ),
                Err(e) => log::warn!("follower {device}: chain not rebuilt: {e}"),
            }
        }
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
            let Some((rate, ratio, format, open)) = h.opened.lock().ok().and_then(|g| *g) else {
                continue;
            };
            if old.substitute(&cfg, rate) == new.substitute(&cfg, rate) {
                continue;
            }
            match (self.build)(&cfg, rate, ratio, format) {
                Ok(chain) => {
                    h.solver = SolverGovernor::default();
                    h.status.clear_auto_solver_rate();
                    // The request slot serializes this generation with a new open.
                    if let Ok(_slot) = h.config.lock() {
                        let current_open = h.opened.lock().ok().and_then(|g| *g).map(|at| at.3);
                        if current_open == Some(open) {
                            let config = h
                                .status
                                .config_generation
                                .fetch_add(1, Ordering::AcqRel)
                                .wrapping_add(1);
                            h.swaps.offer(chain, PlaybackIdentity { open, config });
                        }
                    }
                }
                Err(e) => log::warn!("follower {device}: chain not rebuilt for rate plan: {e}"),
            }
        }
    }

    /// Judge each follower from its own deadline and build at its current
    /// ALSA landing. Its requested slot stays available to reopens and edits.
    pub(crate) fn govern_solver_rates(&mut self, graph_rate: u32) {
        use crate::control::overload::{auto_requested, reduced_rate};

        for (device, h) in &mut self.by_device {
            let Some((source, ratio, format, open)) = h.opened.lock().ok().and_then(|g| *g) else {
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
            let identity = PlaybackIdentity {
                open,
                config: h.status.config_generation.load(Ordering::Acquire),
            };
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
            if !h.solver.pressured(timing, missed) {
                continue;
            }
            let Ok(mut cfg) = h.config.lock().map(|cfg| cfg.clone()) else {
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
            match (self.build)(&cfg, source, ratio, format) {
                Ok(chain) => {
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

    /// Drop the chains the followers handed back.
    pub fn reap(&mut self) {
        for h in self.by_device.values_mut() {
            h.reap();
        }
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
    pub(super) fn insert_idle(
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
                config: Arc::new(Mutex::new(own_config(master, device))),
                opened: Arc::new(Mutex::new(None)),
                swaps,
                thread: None,
                lag: LagControl::default(),
                solver: SolverGovernor::default(),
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
        Arc::new(|_, _, _, _| panic!("preflight should only build the circuit")),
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
    *handle.opened.lock().unwrap() = Some((48_000, RateRatio::integer(3), SampleFormat::S32, 1));

    harmonics.active_circuits_mut().next().unwrap().solver_rate = CircuitSolverRate::High;
    cfg.outputs.followers[0].chain_patch = Some(serde_json::json!({ "harmonics": harmonics }));
    let error = host.validate_fixed_circuits(&cfg).unwrap_err();
    assert!(error.contains("follower hw:follower"), "{error}");
    assert!(error.contains("384000 Hz solver"), "{error}");
    let old = handle.config.lock().unwrap();
    assert_eq!(
        old.chain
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
                move |cfg, source, ratio, format| {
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
                    Ok(ActiveChain::Bypass)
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
            assert_eq!(handle.config.lock().unwrap().chain, cfg.chain);
        }
    }
}

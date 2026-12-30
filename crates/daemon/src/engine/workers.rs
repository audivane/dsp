//! The channel workers of the main output's chains
//! ([`audivane_dsp_core::chain::workers`]): one process-wide pool, spawned on the
//! first chain that wants it, its threads made real-time at the audio
//! thread's priority through rtkit, as the driver makes the audio thread.
//!
//! Overload: a worker is under the same guard as the audio loop. It
//! registers as a helper of the audio thread, so the `SIGXCPU` handler
//! demotes it by id whichever thread takes the signal, and it runs a
//! [`RunGuard`] between jobs (a 100 µs nap after 50 ms without a sleep).
//! Its priority follows the audio thread's ([`tick`], from the overload
//! thread): demoted while the audio thread is demoted, promoted again once
//! the audio thread is.
//!
//! Only the main output's DSP chains (single and A/B) use it, built on the
//! control thread and run on the one audio thread. Direct, DSP off and the
//! engine's resample-only chain stay single-threaded. Each eligible follower
//! uses its own stereo pool.

use super::processor::ActiveChain;
use crate::platform::rt::{self as thread_rt, RunGuard};
use audivane_dsp_core::chain::workers::{LanePool, WorkerHook};
use audivane_protocol::ipc::EngineConfig;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

/// Threads a block of the engine's chains runs on (the audio thread
/// included) when workers are on: one per channel, as far as the machine
/// has cores.
pub(crate) fn planned_lanes() -> usize {
    let cores = crate::platform::cpus();
    super::DEFAULT_CHANNELS.min(cores).max(1)
}

/// Threads a block runs on as things stand: [`planned_lanes`] until the
/// pool is tried, then the pool's workers and the audio thread (one when
/// it could not start).
pub(crate) fn available_lanes() -> usize {
    match POOL.get() {
        None => planned_lanes(),
        Some(None) => 1,
        Some(Some(pool)) => pool.workers() + 1,
    }
}

/// Admission needs a started worker, not a projected core count.
pub(crate) fn expert_ready() -> bool {
    pool().is_some_and(|p| p.workers() > 0 && p.wait_started(Duration::from_secs(1)))
}

static POOL: OnceLock<Option<Arc<LanePool>>> = OnceLock::new();
static UPSAMPLER_POOL: OnceLock<Option<Arc<LanePool>>> = OnceLock::new();

/// Automatic chain rebuilds allowed for one chain before retrying stops.
/// The count starts over after [`PANIC_REBUILD_WINDOW`] of playback without
/// another panic; a panic that keeps recurring sooner stops retrying and is
/// reported instead.
pub(crate) const PANIC_REBUILD_LIMIT: usize = 3;
/// Playback time without a worker panic that clears the rebuild count.
pub(crate) const PANIC_REBUILD_WINDOW: Duration = Duration::from_secs(60);

/// Bounds automatic chain rebuilds after worker panics for one chain.
#[derive(Debug, Default)]
pub(crate) struct PanicRetry {
    attempts: Vec<Instant>,
    stopped: bool,
}

impl PanicRetry {
    /// Record one rebuild attempt at `now`. False once
    /// [`PANIC_REBUILD_LIMIT`] rebuilds happened without at least
    /// [`PANIC_REBUILD_WINDOW`] of playback after the previous panic: retries
    /// stop until [`Self::reset`] (a fresh chain from an edit or a new device
    /// open).
    pub(crate) fn allow(&mut self, now: Instant) -> bool {
        if self.stopped {
            return false;
        }
        if let Some(&last) = self.attempts.last()
            && now.saturating_duration_since(last) >= PANIC_REBUILD_WINDOW
        {
            self.attempts.clear();
        }
        if self.attempts.len() >= PANIC_REBUILD_LIMIT {
            self.stopped = true;
            return false;
        }
        self.attempts.push(now);
        true
    }

    pub(crate) fn stopped(&self) -> bool {
        self.stopped
    }

    pub(crate) fn reset(&mut self) {
        self.attempts.clear();
        self.stopped = false;
    }
}

/// Lane panics counted by the master's channel-worker pool and the
/// stage-overlap upsampling pool (monotonic counters).
pub(crate) fn master_worker_panics() -> u64 {
    let mut total = 0u64;
    for pool in [&POOL, &UPSAMPLER_POOL]
        .into_iter()
        .filter_map(|pool| pool.get().and_then(Option::as_ref))
    {
        total = total.wrapping_add(pool.stats().panics.load(Ordering::Relaxed));
    }
    total
}

/// The master's worker pool (tests).
#[cfg(test)]
pub(crate) fn master_pool() -> Option<&'static Arc<LanePool>> {
    pool()
}

/// Most workers whose priority [`tick`] follows, including the two
/// optional upsampling workers.
const TRACKED: usize = 4;
/// Registered workers only. Serialize retry with teardown so a retry
/// cannot outlive registration. Never locked in the worker's job loop.
static WORKER_TIDS: [Mutex<Option<i32>>; TRACKED] = [const { Mutex::new(None) }; TRACKED];

/// The pool (`None` on a single core, or when the threads cannot start).
fn pool() -> Option<&'static Arc<LanePool>> {
    POOL.get_or_init(|| {
        let workers = planned_lanes() - 1;
        if workers == 0 {
            log::info!("channel workers: one core, the chain runs on the audio thread alone");
            return None;
        }
        match LanePool::spawn(workers, start) {
            Ok(pool) => {
                log::info!("channel workers: {workers} worker thread(s) started");
                // Unit tests run on a loaded machine without real-time
                // priority: a starved worker would miss the two-block
                // deadline and silence the chain, so a test of the output
                // would depend on the load.
                if cfg!(test) {
                    pool.set_min_wait(Duration::from_secs(60));
                }
                Some(pool)
            }
            Err(e) => {
                log::warn!("channel workers: cannot start them ({e}); single-threaded");
                None
            }
        }
    })
    .as_ref()
}

fn upsampler_pool() -> Option<&'static Arc<LanePool>> {
    UPSAMPLER_POOL
        .get_or_init(|| {
            if crate::platform::cpus() < 4 {
                log::info!("stage overlap needs four available CPU threads");
                return None;
            }
            // Index 0 is the right-channel stage worker.
            match LanePool::spawn(2, |index| start(index + 1)) {
                Ok(pool) => {
                    if cfg!(test) {
                        pool.set_min_wait(Duration::from_secs(60));
                    }
                    Some(pool)
                }
                Err(e) => {
                    log::warn!("stage overlap: cannot start upsampling workers ({e})");
                    None
                }
            }
        })
        .as_ref()
}

/// A worker's overload guard ([`WorkerHook`]): a nap between jobs after
/// 50 ms without a sleep; registered with the `SIGXCPU` handler.
struct Guard {
    run: RunGuard,
    index: usize,
    tid: Option<i32>,
}

impl WorkerHook for Guard {
    fn between_jobs(&mut self) {
        self.run.check();
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(tid) = self.tid {
            if let Some(slot) = WORKER_TIDS.get(self.index) {
                *slot.lock().unwrap() = None;
            }
            let _ = thread_rt::demote_current_thread();
            thread_rt::unregister_helper_thread(tid);
        }
    }
}

/// A worker's start: real-time at the audio thread's priority, best effort
/// (as the audio thread: without rtkit it runs at normal priority), and
/// its overload guard.
fn start(index: usize) -> Guard {
    start_worker(index, thread_rt::register_helper_thread(), promote)
}

fn start_worker(index: usize, tid: Option<i32>, promote: impl FnOnce(usize)) -> Guard {
    let guard = Guard {
        run: RunGuard::default(),
        index,
        tid,
    };
    if let Some(tid) = tid {
        debug_assert_eq!(tid, thread_rt::current_tid());
        promote(index);
        if let Some(slot) = WORKER_TIDS.get(index) {
            *slot.lock().unwrap() = Some(tid);
        }
    } else {
        log::warn!(
            "channel worker {}: overload guard registry full, continuing at normal priority",
            index + 1
        );
    }
    guard
}

fn promote(index: usize) {
    if cfg!(test) {
        return;
    }
    match thread_rt::promote_current_thread_rt(super::DEFAULT_RT_PRIORITY) {
        Ok(prio) => log::info!(
            "channel worker {} at {} priority {prio}",
            index + 1,
            thread_rt::thread_policy_name(0)
        ),
        Err(e) => log::warn!(
            "channel worker {}: no real-time priority (continuing without): {e}",
            index + 1
        ),
    }
}

/// Run `chain`'s per-channel stages on the workers when the config wants
/// them. Off the audio thread, right after the chain is built. Returns
/// whether it uses them.
pub(crate) fn attach(chain: &mut ActiveChain, cfg: &EngineConfig) -> bool {
    if !cfg.channel_workers {
        return false;
    }
    let expert = chain.expert_active();
    let attached = match chain {
        ActiveChain::Single(c) if c.channels() >= 2 && !c.is_bit_transparent() => {
            let attached = pool().is_some_and(|p| c.attach_workers(p));
            if expert {
                c.require_custom_worker();
                return attached && c.custom_worker_attached();
            }
            if attached
                && c.channels() == 2
                && c.has_harmonics()
                && c.ratio().up > c.ratio().down
                && cfg.stage_overlap_frames > 0
                && let Some(upsamplers) = upsampler_pool()
                && c.enable_stage_overlap(upsamplers, cfg.stage_overlap_frames as usize)
            {
                log::debug!("stage overlap enabled, {} input frames", c.max_block());
            }
            attached
        }
        ActiveChain::Ab(ab) if ab.channels() >= 2 => pool().is_some_and(|p| {
            if ab.channels() == 2
                && parallel_ab(cfg, crate::platform::cpus())
                && let Some(aux) = upsampler_pool()
            {
                ab.attach_parallel_workers(p, aux)
            } else {
                ab.attach_workers(p)
            }
        }),
        _ => false,
    };
    if attached {
        log::debug!("chain built with channel workers");
    }
    attached
}

/// How long [`tick`] waits before it asks rtkit again for a worker it
/// could not promote.
const PROMOTE_RETRY: Duration = Duration::from_secs(30);

/// Every overload tick (100 ms, the overload thread): the workers' priority
/// follows the audio thread's, and the pool's counters are logged
/// ([`log_changes`]). A few system calls; an rtkit call only when the two
/// differ.
pub(crate) fn tick() {
    tick_master_workers();
    let workers = {
        let mut workers = FOLLOWER_WORKERS.lock().unwrap();
        workers.retain(|worker| worker.strong_count() > 0);
        workers.iter().filter_map(Weak::upgrade).collect::<Vec<_>>()
    };
    for worker in workers {
        worker.tick();
    }
}

fn tick_master_workers() {
    log_changes();
    if cfg!(test) || POOL.get().and_then(Option::as_ref).is_none() {
        return;
    }
    let audio = thread_rt::audio_thread_tid();
    if audio <= 0 {
        // No stream: the workers are idle, asleep; leave them as they are.
        return;
    }
    let audio_rt = thread_rt::thread_is_realtime(audio);
    static RETRY_AT: [AtomicU64; TRACKED] = [const { AtomicU64::new(0) }; TRACKED];
    for (i, slot) in WORKER_TIDS.iter().enumerate() {
        let registered = slot.lock().unwrap();
        let Some(tid) = *registered else {
            continue;
        };
        let rt = thread_rt::thread_is_realtime(tid);
        if !audio_rt && rt {
            match thread_rt::demote_thread(tid) {
                thread_rt::Demotion::Failed => {
                    log::warn!(
                        "channel worker {}: cannot demote it with the audio thread",
                        i + 1
                    )
                }
                _ => log::info!("channel worker {}: demoted with the audio thread", i + 1),
            }
        } else if audio_rt && !rt {
            let now = elapsed_ms();
            if now < RETRY_AT[i].load(Ordering::Relaxed) {
                continue;
            }
            match thread_rt::promote_thread_rt(tid, super::DEFAULT_RT_PRIORITY) {
                Ok(prio) => log::info!(
                    "channel worker {}: real-time again at priority {prio}, with the audio thread",
                    i + 1
                ),
                Err(e) => {
                    RETRY_AT[i].store(now + PROMOTE_RETRY.as_millis() as u64, Ordering::Relaxed);
                    log::warn!(
                        "channel worker {}: cannot make it real-time again (retrying in {} s): {e}",
                        i + 1,
                        PROMOTE_RETRY.as_secs()
                    );
                }
            }
        }
    }
}

/// Milliseconds since the first call (a monotonic clock for [`tick`]).
fn elapsed_ms() -> u64 {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64
}

/// Log pool counter deltas for late blocks, inline lanes, worker panics
/// and split-chassis lanes not yet handed back.
fn log_changes() {
    use std::sync::atomic::Ordering::Relaxed;
    static SEEN: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
    let mut now = [0u64; 4];
    for pool in [&POOL, &UPSAMPLER_POOL]
        .into_iter()
        .filter_map(|pool| pool.get().and_then(Option::as_ref))
    {
        let s = pool.stats();
        now[0] = now[0].wrapping_add(s.late_blocks.load(Relaxed));
        now[1] = now[1].wrapping_add(s.inline_runs.load(Relaxed));
        now[2] = now[2].wrapping_add(s.panics.load(Relaxed));
        now[3] = now[3].wrapping_add(s.pending_handbacks.load(Relaxed));
    }
    let new: [u64; 4] = std::array::from_fn(|i| now[i].wrapping_sub(SEEN[i].swap(now[i], Relaxed)));
    if new[0] > 0 {
        log::warn!(
            "channel workers: a deadline or inline fallback budget was missed in {} block(s)",
            new[0]
        );
    }
    if new[1] > 0 {
        log::info!(
            "channel workers: {} lane(s) ran on the audio thread (worker still busy)",
            new[1]
        );
    }
    if new[3] > 0 {
        log::info!(
            "channel workers: {} stereo amp callback(s) ran inline while the worker returned \
             the previous one",
            new[3]
        );
    }
    if new[2] > 0 {
        log::error!(
            "channel workers: {} lane run(s) panicked; rebuilding the affected chain",
            new[2]
        );
    }
}

/// Follower and stem edits can leave the master running unchanged. Keep
/// reserving its potential helpers across such edits, even when a fresh
/// build would decline them.
fn circuit_pair(cfg: &EngineConfig, cores: usize) -> bool {
    let Some(ab) = &cfg.ab else { return false };
    cfg.dsp_enabled
        && cfg.channel_workers
        && cores >= 4
        && [&cfg.chain, &ab.chain_b].iter().all(|chain| {
            chain
                .harmonics
                .as_ref()
                .is_some_and(|h| h.active_circuit().is_some())
        })
}

fn parallel_ab(cfg: &EngineConfig, cores: usize) -> bool {
    circuit_pair(cfg, cores) && !cfg.stems.enabled && cores >= 4 + cfg.outputs.playing().len()
}

/// The master may use these threads at a compatible landing even when
/// its current chain cannot split or engage stage overlap.
pub(crate) fn master_worker_reservation(cfg: &EngineConfig, cores: usize) -> usize {
    if !cfg.dsp_enabled || !cfg.channel_workers || cores < 2 {
        return 0;
    }
    1 + if (cfg.stage_overlap_frames > 0 && cfg.ab.is_none() && cores >= 4)
        || circuit_pair(cfg, cores)
    {
        2
    } else {
        0
    }
}

/// Cores the stem stage may use without taking a follower's worker: what
/// the audio thread, `reserved` helpers (the master's workers and the stem
/// threads the followers already make room for), the followers' loops and
/// the `follower_workers` they hold leave free, plus the stems' own
/// share. A stage built while playing (a live `set_stems`) stays inside
/// it, so followers never lose a worker (which would reopen them): a split
/// model runs on one thread (Balanced only) when fewer than three cores
/// are free. Followers make room for the stage's threads at their next
/// sync (engine start, a config apply).
pub(super) fn stems_thread_budget(
    cfg: &EngineConfig,
    cores: usize,
    master_workers: usize,
    follower_workers: usize,
) -> usize {
    cores.saturating_sub(1 + master_workers + cfg.outputs.playing().len() + follower_workers)
}

/// The followers that get a worker. `reserved`: helper threads beside the
/// master's audio thread (its workers and the stem stage's threads).
pub(super) fn follower_worker_devices(
    cfg: &EngineConfig,
    cores: usize,
    reserved: usize,
) -> impl Iterator<Item = &str> {
    let playing = cfg.outputs.playing();
    let reserved = 1 + reserved + playing.len();
    let spare = if cfg.dsp_enabled && cfg.channel_workers {
        cores.saturating_sub(reserved)
    } else {
        0
    };
    playing
        .iter()
        .filter(|f| f.enabled && f.device != cfg.device)
        .take(spare)
        .map(|f| f.device.as_str())
}

static FOLLOWER_WORKERS: Mutex<Vec<Weak<FollowerWorker>>> = Mutex::new(Vec::new());

const OPENING: u8 = 1;
const PLAYING: u8 = 2;
const PICKUP: u8 = 4;
const DEMOTING: u8 = 8;

/// One follower's worker, with its priority following that follower's PCM
/// loop. Only control threads touch the priority state.
pub(crate) struct FollowerWorker {
    pool: Arc<LanePool>,
    worker_tid: Arc<AtomicI32>,
    assigned: Arc<AtomicBool>,
    reservation: AtomicU8,
    prepare_requested: AtomicBool,
    owner: AtomicI32,
    #[cfg(test)]
    test_realtime: AtomicBool,
    priority: Arc<Mutex<FollowerPriority>>,
}

#[derive(Default)]
struct FollowerPriority {
    retry_at: Option<Instant>,
    seen: [u64; 3],
}

struct FollowerGuard {
    run: RunGuard,
    tid: Option<i32>,
    worker_tid: Arc<AtomicI32>,
    priority: Arc<Mutex<FollowerPriority>>,
}

/// Reserve a worker from PCM open through playback. A demotion already in
/// flight can finish, but dispatch stays inline until it does.
pub(super) struct FollowerWorkerOpen<'a>(&'a FollowerWorker);

impl Drop for FollowerWorkerOpen<'_> {
    fn drop(&mut self) {
        self.0
            .reservation
            .fetch_and(!(OPENING | PLAYING), Ordering::AcqRel);
    }
}

impl FollowerWorkerOpen<'_> {
    pub(super) fn playing(&self) {
        // Only the PCM thread changes these two bits. Switch in one
        // operation so the reservation never looks idle during handoff.
        self.0
            .reservation
            .fetch_xor(OPENING | PLAYING, Ordering::AcqRel);
    }
}

impl WorkerHook for FollowerGuard {
    fn between_jobs(&mut self) {
        self.run.check();
    }
}

impl Drop for FollowerGuard {
    fn drop(&mut self) {
        let _state = self.priority.lock().unwrap();
        let _ = thread_rt::demote_current_thread();
        self.worker_tid.store(0, Ordering::Release);
        if let Some(tid) = self.tid {
            thread_rt::unregister_helper_thread(tid);
        }
    }
}

impl FollowerWorker {
    pub(super) fn spawn() -> std::io::Result<Arc<Self>> {
        let priority = Arc::new(Mutex::new(FollowerPriority::default()));
        let worker_priority = Arc::clone(&priority);
        let worker_tid = Arc::new(AtomicI32::new(0));
        let started_tid = Arc::clone(&worker_tid);
        let pool = LanePool::spawn(1, move |_| {
            let tid = thread_rt::register_helper_thread();
            if let Some(tid) = tid {
                started_tid.store(tid, Ordering::Release);
                if !cfg!(test)
                    && let Err(e) =
                        thread_rt::promote_current_thread_rt(super::follower::FOLLOWER_RT_PRIORITY)
                {
                    log::warn!("follower channel worker: no real-time priority: {e}");
                }
            } else {
                log::warn!(
                    "follower channel worker: overload guard registry full, continuing at normal priority"
                );
            }
            FollowerGuard {
                run: RunGuard::default(),
                tid,
                worker_tid: Arc::clone(&started_tid),
                priority: Arc::clone(&worker_priority),
            }
        })?;
        if cfg!(test) {
            pool.set_min_wait(Duration::from_secs(60));
        }
        let worker = Arc::new(Self {
            pool,
            worker_tid,
            assigned: Arc::new(AtomicBool::new(true)),
            reservation: AtomicU8::new(0),
            prepare_requested: AtomicBool::new(false),
            owner: AtomicI32::new(0),
            #[cfg(test)]
            test_realtime: AtomicBool::new(true),
            priority,
        });
        FOLLOWER_WORKERS
            .lock()
            .unwrap()
            .push(Arc::downgrade(&worker));
        Ok(worker)
    }

    #[cfg(test)]
    pub(in crate::engine) fn with_test_pool(pool: Arc<LanePool>) -> Self {
        Self {
            pool,
            worker_tid: Arc::new(AtomicI32::new(0)),
            assigned: Arc::new(AtomicBool::new(true)),
            reservation: AtomicU8::new(0),
            prepare_requested: AtomicBool::new(false),
            owner: AtomicI32::new(0),
            test_realtime: AtomicBool::new(true),
            priority: Arc::default(),
        }
    }

    #[cfg(test)]
    pub(in crate::engine) fn set_test_realtime(&self, ready: bool) {
        self.test_realtime.store(ready, Ordering::Release);
    }

    pub(super) fn prepare_for_open(&self) -> FollowerWorkerOpen<'_> {
        self.reservation.fetch_or(OPENING, Ordering::AcqRel);
        self.reservation.fetch_and(!PICKUP, Ordering::AcqRel);
        self.prepare_requested.store(true, Ordering::Release);
        FollowerWorkerOpen(self)
    }

    pub(super) fn set_assigned(&self, assigned: bool) {
        self.assigned.store(assigned, Ordering::Release);
        if !assigned {
            self.set_pending_pickup(false);
        }
    }

    pub(super) fn set_pending_pickup(&self, pending: bool) {
        if pending {
            self.reservation.fetch_or(PICKUP, Ordering::AcqRel);
            self.prepare_requested.store(true, Ordering::Release);
        } else {
            self.reservation.fetch_and(!PICKUP, Ordering::AcqRel);
        }
    }

    pub(super) fn attach(&self, chain: &mut audivane_dsp_core::chain::Chain) -> bool {
        self.assigned.load(Ordering::Acquire)
            && chain.attach_follower_workers(&self.pool, &self.assigned)
    }

    /// Sample once per PCM period. The playback reservation keeps the tick
    /// from deciding to demote a ready worker between this check and dispatch.
    pub(super) fn ready(&self) -> bool {
        self.assigned.load(Ordering::Acquire)
            && self.pool.is_started()
            && self.reservation.load(Ordering::Acquire) & DEMOTING == 0
            && self.is_realtime()
    }

    fn claim_idle_demotion(&self) -> bool {
        self.reservation
            .compare_exchange(0, DEMOTING, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    fn finish_idle_demotion(&self) {
        self.reservation.fetch_and(!DEMOTING, Ordering::Release);
    }

    fn is_realtime(&self) -> bool {
        #[cfg(test)]
        return self.test_realtime.load(Ordering::Acquire);
        #[cfg(not(test))]
        {
            let tid = self.worker_tid.load(Ordering::Acquire);
            tid > 0 && thread_rt::thread_is_realtime(tid)
        }
    }

    /// Publish before promotion and clear after demotion, before the PCM
    /// thread can exit. The tick uses this TID only to read its policy.
    pub(super) fn set_owner(&self, owner: Option<i32>) {
        self.owner.store(owner.unwrap_or(0), Ordering::Release);
    }

    /// The detached worker can change owners once every build and lane
    /// using it has retired.
    pub(super) fn idle(&self) -> bool {
        Arc::strong_count(&self.pool) == 1 && self.pool.is_idle(0)
    }

    /// Lane panics this follower's pool has caught (monotonic).
    pub(super) fn panics(&self) -> u64 {
        self.pool.stats().panics.load(Ordering::Relaxed)
    }

    fn tick(&self) {
        let mut state = self.priority.lock().unwrap();
        let now = Instant::now();
        let stats = self.pool.stats();
        let counts = [
            stats.late_blocks.load(Ordering::Relaxed),
            stats.inline_runs.load(Ordering::Relaxed),
            stats.panics.load(Ordering::Relaxed),
        ];
        let [late, inline, panics] = std::array::from_fn(|i| counts[i].wrapping_sub(state.seen[i]));
        if late > 0 || inline > 0 {
            log::info!("follower channel worker: {late} late block(s), {inline} inline lane(s)");
        }
        if panics > 0 {
            log::error!(
                "follower channel worker: {panics} lane panic(s); rebuilding the affected chain"
            );
        }
        state.seen = counts;
        if cfg!(test) || !self.pool.is_started() {
            return;
        }
        let tid = self.worker_tid.load(Ordering::Acquire);
        if tid <= 0 {
            return;
        }
        let reservation = self.reservation.load(Ordering::Acquire);
        let owner = self.owner.load(Ordering::Acquire);
        let owner_rt = owner > 0
            && thread_rt::thread_is_realtime(owner)
            && self.owner.load(Ordering::Acquire) == owner;
        if self.prepare_requested.swap(false, Ordering::AcqRel) {
            state.retry_at = None;
        }
        let wants_rt = owner_rt
            || (self.assigned.load(Ordering::Acquire) && reservation & (OPENING | PICKUP) != 0);
        let worker_rt = thread_rt::thread_is_realtime(tid);
        if !wants_rt && worker_rt && self.claim_idle_demotion() {
            if matches!(thread_rt::demote_thread(tid), thread_rt::Demotion::Failed) {
                log::warn!("follower channel worker: could not demote while idle");
            }
            self.finish_idle_demotion();
        } else if wants_rt
            && !worker_rt
            && state.retry_at.is_none_or(|at| now >= at)
            && let Err(e) = thread_rt::promote_thread_rt(tid, super::follower::FOLLOWER_RT_PRIORITY)
        {
            state.retry_at = Some(now + PROMOTE_RETRY);
            log::warn!("follower channel worker: could not promote with the playback thread: {e}");
        }
    }
}

/// A channel worker's start as the engine's (real-time through rtkit, the
/// `SIGXCPU` registration and the run guard between jobs), for the Class AB
/// research harness's own pool. At the end of the file so the production
/// code's line numbers, and so the default binary, do not change.
#[cfg(feature = "classab-research")]
pub(crate) fn research_worker_start(index: usize) -> impl WorkerHook {
    start(index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use audivane_protocol::ipc::{EngineConfig, FollowerConfig};

    fn follower_has_worker(cfg: &EngineConfig, device: &str, cores: usize) -> bool {
        follower_worker_devices(cfg, cores, master_worker_reservation(cfg, cores))
            .any(|d| d == device)
    }

    #[test]
    fn full_helper_registry_keeps_even_the_first_worker_at_normal_priority() {
        let guard = start_worker(0, None, |_| panic!("unregistered worker promoted"));
        assert!(guard.tid.is_none());
    }

    #[test]
    fn follower_open_reservation_excludes_idle_demotion_through_playback() {
        let pool = LanePool::spawn(1, |_| ()).unwrap();
        assert!(pool.wait_started(Duration::from_secs(2)));
        let worker = FollowerWorker::with_test_pool(pool);

        assert!(worker.claim_idle_demotion());
        let open = worker.prepare_for_open();
        assert!(!worker.ready());
        open.playing();
        assert!(!worker.ready());
        worker.finish_idle_demotion();
        assert!(worker.ready());
        assert!(!worker.claim_idle_demotion());
        drop(open);
        assert!(worker.claim_idle_demotion());
        worker.finish_idle_demotion();

        let open = worker.prepare_for_open();
        assert!(!worker.claim_idle_demotion());
        drop(open);
    }

    #[test]
    fn follower_workers_use_only_spare_cores_in_config_order() {
        let a = "hw:CARD=USB,DEV=1";
        let b = "hw:CARD=USB,DEV=0";
        let c = "hw:CARD=USB,DEV=2";
        let mut cfg = EngineConfig {
            dsp_enabled: true,
            channel_workers: true,
            ..Default::default()
        };
        cfg.outputs.followers = vec![FollowerConfig::new(a)];
        assert!(!follower_has_worker(&cfg, a, 2));
        assert!(follower_has_worker(&cfg, a, 4));
        cfg.outputs.followers.push(FollowerConfig::new(b));
        assert!(!follower_has_worker(&cfg, a, 4));
        assert!(follower_has_worker(&cfg, a, 5));
        assert!(!follower_has_worker(&cfg, b, 5));
        cfg.outputs.followers[0].enabled = false;
        assert!(follower_has_worker(&cfg, b, 5));
        cfg.outputs.followers[0].enabled = true;
        cfg.outputs.followers.push(FollowerConfig::new(c));
        cfg.stage_overlap_frames = 256;
        assert!(!follower_has_worker(&cfg, a, 7));
        assert!(follower_has_worker(&cfg, a, 8));
        assert!(!follower_has_worker(&cfg, b, 8));
        assert!(
            [a, b, c]
                .into_iter()
                .all(|d| follower_has_worker(&cfg, d, 10))
        );
        cfg.stage_overlap_frames = 0;
        assert!(follower_worker_devices(&cfg, 7, 3).next().is_none());
        cfg.outputs.max_followers = 1;
        assert!(follower_has_worker(&cfg, a, 4));
        assert!(!follower_has_worker(&cfg, b, 10));
        cfg.outputs.max_followers = 0;
        assert!(follower_worker_devices(&cfg, 10, 1).next().is_none());
        cfg.outputs.max_followers = u32::MAX;
        // Stem threads the followers make room for.
        assert!(follower_has_worker(&cfg, a, 7) && follower_has_worker(&cfg, a, 6));
        let stems = |cfg: &EngineConfig, d: &str, cores: usize| {
            follower_worker_devices(cfg, cores, master_worker_reservation(cfg, cores) + 3)
                .any(|x| x == d)
        };
        // 1 + master 1 + 3 followers + 3 stems: one spare at 9 cores.
        assert!(stems(&cfg, a, 9));
        assert!(!stems(&cfg, a, 8));
        // A stage built while they play takes only what they leave.
        assert_eq!(stems_thread_budget(&cfg, 9, 1, 1), 3);
        assert_eq!(stems_thread_budget(&cfg, 8, 1, 2), 1);
        assert_eq!(stems_thread_budget(&cfg, 4, 1, 0), 0);
        cfg.channel_workers = false;
        assert!(!follower_has_worker(&cfg, a, 10));
    }

    #[test]
    fn circuit_pair_reserves_helpers_before_follower_and_stem_workers() {
        use audivane_protocol::ipc::{AbB, AbConfig};
        let mut cfg = EngineConfig {
            dsp_enabled: true,
            channel_workers: true,
            ..Default::default()
        };
        cfg.chain.harmonics = Some(
            audivane_protocol::harmonics_system("tube_output_stage")
                .unwrap()
                .to_config(),
        );
        let mut ab = AbConfig::new(AbB::Chain(Box::new(cfg.chain.clone())));
        ab.chain_b = cfg.chain.clone();
        cfg.ab = Some(ab);
        assert_eq!(master_worker_reservation(&cfg, 3), 1);
        assert_eq!(master_worker_reservation(&cfg, 4), 3);
        let device = "hw:CARD=USB,DEV=1";
        cfg.outputs.followers.push(FollowerConfig::new(device));
        assert!(!parallel_ab(&cfg, 4));
        assert!(parallel_ab(&cfg, 5));
        assert_eq!(master_worker_reservation(&cfg, 4), 3);
        assert!(!follower_has_worker(&cfg, device, 5));
        assert!(follower_has_worker(&cfg, device, 6));
        assert_eq!(
            stems_thread_budget(&cfg, 6, master_worker_reservation(&cfg, 6), 1),
            0
        );
        cfg.stems.enabled = true;
        assert!(!parallel_ab(&cfg, 6));
        assert_eq!(master_worker_reservation(&cfg, 6), 3);
        cfg.stems.enabled = false;
        cfg.chain.harmonics = None;
        assert_eq!(master_worker_reservation(&cfg, 6), 1);
    }

    #[test]
    fn panic_retry_stops_a_panic_every_four_seconds_until_a_quiet_minute() {
        let t0 = Instant::now();
        let mut retry = PanicRetry::default();
        for attempt in 0..PANIC_REBUILD_LIMIT {
            assert!(
                retry.allow(t0 + Duration::from_secs(4 * attempt as u64)),
                "rebuild {attempt}"
            );
        }
        assert!(
            !retry.allow(t0 + Duration::from_secs(4 * PANIC_REBUILD_LIMIT as u64)),
            "a panic every 4 s must stop after the limit"
        );
        assert!(retry.stopped());
        assert!(!retry.allow(t0 + Duration::from_secs(4 * PANIC_REBUILD_LIMIT as u64 + 3600)));
        retry.reset();
        assert!(retry.allow(t0));

        let mut quiet = PanicRetry::default();
        assert!(quiet.allow(t0));
        assert!(quiet.allow(t0 + Duration::from_secs(4)));
        // A full quiet window after the last panic starts the count over.
        let after_quiet = t0 + Duration::from_secs(4) + PANIC_REBUILD_WINDOW;
        assert!(quiet.allow(after_quiet));
        assert!(!quiet.stopped());
        for attempt in 1..PANIC_REBUILD_LIMIT {
            assert!(quiet.allow(after_quiet + Duration::from_secs(attempt as u64)));
        }
        assert!(!quiet.allow(after_quiet + Duration::from_secs(4)));
        assert!(quiet.stopped());
    }
}

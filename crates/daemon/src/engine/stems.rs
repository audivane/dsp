//! Stem playback in the daemon: the stage's slot in the RT processor
//! ([`StemsSlot`]) and the control side that builds, updates and retires
//! stages ([`StemsHost`]).
//!
//! One shared stage runs on the DSP sink's interleaved source, before the
//! measurement mute, the followers' tee, the alignment delay and varispeed
//! (`processor/traits.rs`), so every output and both A/B sides hear one
//! remix. During a measurement it plays neutral with its delay held, and
//! the mute after it silences the other streams without waiting for it.
//! Disabled means no stage: the slot passes the block through untouched.
//! The stage's delay counts in the latency and the clock delay as source
//! delay ahead of the chains ([`StemsSlot::delay_frames`]). Stages, links
//! and workers are built and dropped here, never on the audio thread
//! (`audivane_stems::rt`).
//!
//! A model plays as soon as it loads (`audivane_stems::host`). The host's
//! runtime guard ([`StemsHost::tick`]) turns the stage off when its worker
//! stops (an error, a panic, non-finite or runaway output) and steps it up
//! on sustained misses: split threads, then one more quantum of delay,
//! then off as too slow. A crash marker ([`marker`]) holds back a model
//! that was in use when the engine last stopped unexpectedly.

use audivane_dsp_core::stems::MixTarget;
use audivane_protocol::ipc::{
    StemControl, StemName, StemsConfig, StemsEngineInfo, StemsLayout, StemsPrecision, StemsState,
    StemsStatus,
};
pub use audivane_stems::catalog::Models;
use audivane_stems::host::{self, StageParts, Steps, Want};
use audivane_stems::model::{EngineInfo, Plan};
use audivane_stems::rt::{RtMsg, RtState, RtStatus, StemsRt};
use audivane_stems::worker::{RtEnds, Worker};
use std::sync::Arc;
use std::sync::atomic::Ordering;

mod marker;
use marker::Marker;

/// The largest source block the stage takes in one call: the tee's limit
/// (longer blocks pass through unchanged and count as a miss, which the
/// engine's quanta never reach).
pub const STEMS_MAX_BLOCK: usize = crate::engine::tee::MAX_BLOCK_FRAMES;

/// The stage's control queue.
const CTL_CAPACITY: usize = 32;
/// Control slots kept free of mix and delay edits, for a swap and the
/// retirement.
const CTL_RESERVED: usize = 4;
/// The retired-links queue. A swap goes out only while every link but the
/// playing one fits in it, so the audio thread never has to drop one.
const LINKS_BACK: usize = 8;

/// The stage's place in the RT processor.
pub struct StemsSlot {
    install: Option<rtrb::Consumer<Box<StemsRt>>>,
    back: Option<rtrb::Producer<Box<StemsRt>>>,
    stage: Option<Box<StemsRt>>,
}

impl StemsSlot {
    /// No stage, ever (tests and engines without stems).
    pub fn inert() -> StemsSlot {
        StemsSlot {
            install: None,
            back: None,
            stage: None,
        }
    }

    /// Install queue in, retired stages out.
    pub fn new(install: rtrb::Consumer<Box<StemsRt>>, back: rtrb::Producer<Box<StemsRt>>) -> Self {
        StemsSlot {
            install: Some(install),
            back: Some(back),
            stage: None,
        }
    }

    /// Before blocks: new stages, control messages, retirement.
    pub fn poll(&mut self, streaming: bool) {
        if self.stage.is_none()
            && let Some(rx) = &mut self.install
            && let Ok(s) = rx.pop()
        {
            self.stage = Some(s);
        }
        if let Some(s) = &mut self.stage {
            s.poll(streaming);
            if s.retired()
                && let Some(tx) = &mut self.back
                && let Some(s) = self.stage.take()
                && let Err(rtrb::PushError::Full(s)) = tx.push(s)
            {
                // Keep it until the queue has room.
                self.stage = Some(s);
            }
        }
    }

    /// Take the stage out for a block (put it back with [`Self::put`]).
    pub fn take(&mut self) -> Option<Box<StemsRt>> {
        self.stage.take()
    }

    pub fn put(&mut self, s: Option<Box<StemsRt>>) {
        if s.is_some() {
            self.stage = s;
        }
    }

    pub fn is_active(&self) -> bool {
        self.stage.is_some()
    }

    /// The delay playing now, source frames (0 without a stage).
    pub fn delay_frames(&self) -> usize {
        self.stage.as_ref().map_or(0, |s| s.delay_frames())
    }

    pub fn max_delay_frames(&self) -> usize {
        self.stage.as_ref().map_or(0, |s| s.max_delay_frames())
    }

    /// A new stream replaces whatever played (the driver's fade covers it).
    pub fn reset(&mut self) {
        if let Some(s) = &mut self.stage {
            s.reset();
        }
    }
}

/// Run `input` through `stage` when the block reaches it: the DSP sink in
/// full mode, a stereo source. Otherwise the stage notes the gap and the
/// block passes untouched. `measuring`: the stage plays neutral with its
/// delay held (`StemsRt::set_neutral`).
pub fn run_stage<'a>(
    stage: &'a mut Option<Box<StemsRt>>,
    input: &'a [f32],
    channels: usize,
    rate: u32,
    full: bool,
    measuring: bool,
) -> &'a [f32] {
    let Some(s) = stage.as_deref_mut() else {
        return input;
    };
    if !(full && channels == 2) {
        s.note_gap();
        return input;
    }
    s.set_neutral(measuring);
    s.process(input, rate)
}

/// What the running (or incoming) stage was built from.
#[derive(Clone, Debug, PartialEq)]
struct Built {
    key: Key,
    stems: Vec<StemName>,
    model_frames: usize,
    hop: usize,
    /// What runs the first stage.
    engine: EngineInfo,
    plan: Plan,
    /// Why it runs on tract, if it does.
    reason: Option<String>,
    /// Threads the model runs on split (`host::split_threads`).
    split_threads: usize,
}

/// A selection: what a load is for. Another key means another load.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Key {
    model: String,
    layout: StemsLayout,
    precision: StemsPrecision,
    /// The guard's split step (the wait step is a delay, not a load).
    split: bool,
}

/// A finished load: the stage and the threads its model runs on split.
type Loaded = Result<(StageParts, usize), String>;

struct Pending {
    key: Key,
    /// The most threads the load may end up using (reserved meanwhile).
    threads: usize,
    rx: std::sync::mpsc::Receiver<Loaded>,
}

/// Why the guard turned the stage off (until a retry or another
/// selection).
#[derive(Clone, Debug, PartialEq)]
struct Halt {
    reason: String,
    /// Too slow at every step (else a fault).
    slow: bool,
}

/// Control messages owed to the stage, coalesced: each goes out (built
/// from the latest state) once the queue has room, so a full queue delays
/// an edit but never loses it.
#[derive(Clone, Copy, Debug, Default)]
struct Outbox {
    delays: bool,
    mix: bool,
    retire: bool,
}

/// The control side: one per engine.
pub struct StemsHost {
    models: Models,
    install: rtrb::Producer<Box<StemsRt>>,
    back: rtrb::Consumer<Box<StemsRt>>,
    /// The installed stage's control queue and retired links.
    ctl: Option<rtrb::Producer<RtMsg>>,
    links_back: Option<rtrb::Consumer<Box<RtEnds>>>,
    status: Arc<RtStatus>,
    /// Workers whose links are out (installed or queued).
    workers: Vec<Worker>,
    built: Option<Built>,
    pending: Option<Pending>,
    /// A loaded model waiting for room to swap in.
    ready: Option<(Key, StageParts, usize)>,
    out: Outbox,
    /// The stage's mix requests answered so far (`RtStatus::mix_requests`).
    mix_requests: u32,
    cfg: StemsConfig,
    /// The configured quantum (at 48 kHz): `D` starts from it until the
    /// stage sees a stream's blocks.
    quantum: u32,
    /// Cores a stage built now may use (`workers::stems_thread_budget`).
    thread_budget: usize,
    /// Stem threads the followers made room for at their last sync.
    follower_reserved: usize,
    rate: u32,
    error: Option<String>,
    /// The runtime guard's steps for this selection.
    steps: Steps,
    /// Overload windows the guard has seen (`RtStatus::overloads`).
    overloads_seen: u64,
    /// The guard turned the stage off.
    halted: Option<Halt>,
    /// The model the crash marker held back at start-up (not loaded until
    /// a retry or another selection).
    held: Option<String>,
    /// A load that failed (not tried again until a retry or another
    /// selection).
    failed: Option<Key>,
    marker: Marker,
    retiring: bool,
    /// Model loads started.
    builds: u64,
}

const HELD: &str = "Audivane stopped unexpectedly while this model was loading or playing, \
     so it was not loaded again";
const TOO_SLOW: &str = "too slow for this computer: the separation kept falling behind \
     even with one more quantum of delay";

impl StemsHost {
    /// A host and the slot for the processor. `models`: where models live
    /// (none: enabling reports an error).
    pub fn pair(models: Models, rate: u32) -> (StemsHost, StemsSlot) {
        let (install, install_rx) = rtrb::RingBuffer::new(2);
        let (back_tx, back) = rtrb::RingBuffer::new(4);
        let (marker, held) = Marker::open(models.user.as_deref());
        (
            StemsHost {
                models,
                install,
                back,
                ctl: None,
                links_back: None,
                status: Arc::new(RtStatus::default()),
                workers: Vec::new(),
                built: None,
                pending: None,
                ready: None,
                out: Outbox::default(),
                mix_requests: 0,
                cfg: StemsConfig::default(),
                quantum: audivane_protocol::ipc::DEFAULT_QUANTUM,
                thread_budget: usize::MAX,
                follower_reserved: 0,
                rate,
                error: None,
                steps: Steps::default(),
                overloads_seen: 0,
                halted: None,
                failed: None,
                held,
                marker,
                retiring: false,
                builds: 0,
            },
            StemsSlot::new(install_rx, back_tx),
        )
    }

    pub fn models(&self) -> &Models {
        &self.models
    }

    /// The engine stops cleanly: the crash marker goes.
    pub fn shutdown(&mut self) {
        self.marker.release();
    }

    /// Cores a stage built from now on may use: a split plan needs
    /// [`host::split_threads`], otherwise it runs on one thread.
    pub fn set_thread_budget(&mut self, cores: usize) {
        self.thread_budget = cores;
    }

    /// The threads the running or loading stage uses (`0`: none).
    pub fn threads(&self) -> usize {
        if !self.cfg.enabled || self.cfg.model.is_none() {
            return 0;
        }
        match (&self.pending, &self.built) {
            (Some(p), _) => p.threads,
            (None, Some(b)) => b.engine.threads,
            (None, None) => 0,
        }
    }

    /// At a follower sync: the stage's threads keep their cores from now
    /// on (the followers make room for them).
    pub fn reserve_for_followers(&mut self) -> usize {
        self.follower_reserved = self.threads();
        self.follower_reserved
    }

    /// What the followers made room for at their last sync.
    pub fn reserved_for_followers(&self) -> usize {
        self.follower_reserved
    }

    /// The selection the settings ask for now (`None`: off).
    fn key(&self) -> Option<Key> {
        let model = self.cfg.enabled.then(|| self.cfg.model.clone()).flatten()?;
        Some(Key {
            model,
            layout: self.cfg.layout,
            precision: self.cfg.precision,
            split: self.steps.split,
        })
    }

    /// The key being loaded or waiting to swap in.
    fn building(&self) -> Option<&Key> {
        self.pending
            .as_ref()
            .map(|p| &p.key)
            .or(self.ready.as_ref().map(|r| &r.0))
    }

    /// Apply `cfg` (the engine quantum `quantum`): build, swap, update or
    /// retire as needed. Builds run in the background ([`Self::tick`]
    /// installs them). `retry`: the user's Retry, which loads again a model
    /// that failed, that the guard turned off or that the crash marker held
    /// back (mix edits do not). Returns whether the RT thread should be
    /// woken.
    pub fn apply(&mut self, cfg: &StemsConfig, quantum: u32, retry: bool) -> bool {
        let old = std::mem::replace(&mut self.cfg, cfg.clone());
        if self.quantum != quantum.max(64) {
            self.quantum = quantum.max(64);
            self.out.delays = true;
        }
        let Some(mut key) = self.key() else {
            self.pending = None;
            self.ready = None;
            self.error = None;
            self.halted = None;
            self.held = None;
            self.failed = None;
            self.steps = Steps::default();
            self.marker.clear();
            self.retire();
            return self.flush();
        };
        let selection = |c: &StemsConfig| (c.model.clone(), c.layout, c.precision);
        if selection(&old) != selection(cfg) || !old.enabled {
            // Another selection, or turned on: the guard starts over, and
            // a model held back, turned off or failed is the user's to
            // choose again. (Turning on after off already cleared all of
            // that; the first apply at start-up keeps the crash marker's
            // hold on the same model.)
            self.steps = Steps::default();
            self.halted = None;
            self.failed = None;
            if old.enabled || self.held.as_deref() != Some(key.model.as_str()) {
                self.held = None;
            }
            key.split = false;
        }
        if retry {
            if self.halted.take().is_some() {
                // A retry after the guard turned it off starts over.
                self.steps = Steps::default();
                key.split = false;
            }
            self.held = None;
            self.failed = None;
            self.error = None;
        }
        // Mix edits never retry: a model held back, turned off or failed
        // stays so until a retry or another selection.
        if self.held.as_deref() == Some(key.model.as_str()) {
            self.error = Some(HELD.into());
            return self.flush();
        }
        if self.halted.is_some() || self.retiring {
            // Off until a retry; a stage on its way out comes back first
            // (the reaper's tick builds the new one then).
            self.pending = None;
            self.ready = None;
            return self.flush();
        }
        if self.failed.as_ref() == Some(&key) {
            self.out.mix = true;
            return self.flush();
        }
        let have = self.built.as_ref().map(|b| &b.key);
        if have != Some(&key) && self.building() != Some(&key) {
            self.start_build(key);
        }
        // Same selection: quantum and mix are live edits.
        self.out.mix = true;
        self.flush()
    }

    /// The playing worker stopped (an error, a panic or invalid output).
    fn worker_failed(&self) -> bool {
        self.workers
            .last()
            .is_some_and(|w| w.shared().failed.load(Ordering::Acquire))
    }

    fn start_build(&mut self, key: Key) {
        self.error = None;
        let manifest = match self.models.find(&key.model) {
            Ok(f) => f.manifest,
            Err(e) => {
                self.error = Some(e);
                self.pending = None;
                return;
            }
        };
        if !manifest.layouts().contains(&key.layout) {
            let name = match key.layout {
                StemsLayout::Four => "four",
                StemsLayout::Six => "six",
            };
            self.error = Some(format!("this model has no {name}-stem layout"));
            self.pending = None;
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let rate = self.rate;
        let want = Want {
            precision: key.precision,
            layout: key.layout,
            steps: Steps {
                split: key.split,
                wait: false,
            },
            budget: self.thread_budget,
        };
        let threads = host::max_threads(&manifest, want.budget);
        let models = self.models.clone();
        let id = key.model.clone();
        // Loading counts as in use: a crash while it loads holds it back
        // at the next start too.
        self.marker.set(&key.model, key.layout);
        let spawned = std::thread::Builder::new()
            .name("stems-load".into())
            .spawn(move || {
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let found = models.find(&id)?;
                    let parts = host::load_stage(&found.dir, &found.manifest, rate, &want)?;
                    Ok((parts, host::split_threads(&found.manifest)))
                }))
                .unwrap_or_else(|_| Err("the model failed to load".into()));
                let _ = tx.send(r);
            });
        match spawned {
            Ok(_) => {
                self.builds += 1;
                self.pending = Some(Pending { key, threads, rx });
            }
            Err(e) => {
                self.error = Some(format!("cannot load the model ({e})"));
                self.mark_playing();
            }
        }
    }

    /// The marker names what plays now (a failed load of another model
    /// leaves the playing one), or nothing.
    fn mark_playing(&mut self) {
        match &self.built {
            Some(b) if self.ctl.is_some() && !self.retiring => {
                let (model, layout) = (b.key.model.clone(), b.key.layout);
                self.marker.set(&model, layout);
            }
            _ => self.marker.clear(),
        }
    }

    fn table(&self, b: &Built) -> audivane_stems::rt::DelayTable {
        host::delay_table(self.quantum, self.steps.wait, b.model_frames)
    }

    /// The control queue has more than `keep` free slots.
    fn room(&self, keep: usize) -> bool {
        self.ctl.as_ref().is_some_and(|tx| tx.slots() > keep)
    }

    fn send(&mut self, msg: RtMsg) -> bool {
        match &mut self.ctl {
            Some(tx) => tx.push(msg).is_ok(),
            None => false,
        }
    }

    /// Send what is owed and fits (see [`Outbox`]): the delays and the mix
    /// (keeping [`CTL_RESERVED`] slots free), then the retirement. The rest
    /// waits for the next tick. Returns whether anything went out.
    fn flush(&mut self) -> bool {
        if self.ctl.is_none() {
            self.out = Outbox::default();
            return false;
        }
        let mut sent = false;
        if self.retiring {
            self.out.delays = false;
            self.out.mix = false;
        }
        if self.out.delays && self.room(CTL_RESERVED) {
            if let Some(b) = &self.built {
                let t = self.table(b);
                sent |= self.send(RtMsg::Delays(t));
            }
            self.out.delays = false;
        }
        if self.out.mix && self.room(CTL_RESERVED) {
            if let Some(b) = &self.built {
                let wanted = self.status.mix_wanted.load(Ordering::Acquire);
                let rate = if wanted != 0 {
                    wanted
                } else {
                    self.status.rate.load(Ordering::Relaxed).max(8000)
                };
                let target = design_mix(&self.cfg, &b.stems, rate);
                sent |= self.send(RtMsg::Mix { target, rate });
            }
            self.out.mix = false;
        }
        if self.out.retire && self.room(0) {
            sent |= self.send(RtMsg::Retire);
            self.out.retire = false;
        }
        sent
    }

    /// Take the stage out (the retirement goes out once the queue has
    /// room).
    fn retire(&mut self) {
        if self.ctl.is_some() && !self.retiring {
            self.retiring = true;
            self.out.retire = true;
        }
    }

    /// Turn the stage off for `halt` (until a retry or another selection):
    /// it fades to the source and retires, and nothing loads meanwhile.
    fn halt(&mut self, halt: Halt) {
        log::warn!("stems: turned off: {}", halt.reason);
        self.halted = Some(halt);
        self.pending = None;
        self.ready = None;
        self.retire();
        self.marker.clear();
    }

    /// The reaper's tick: finished builds, retired stages and links, the
    /// runtime guard, a mix for a new rate. Returns whether the RT thread
    /// should be woken.
    pub fn tick(&mut self) -> bool {
        let rate = self.status.rate.load(Ordering::Relaxed);
        if rate >= 8000 {
            self.rate = rate;
        }
        let mut wake = false;
        // Retired links (model swaps) and whole stages.
        if let Some(rx) = &mut self.links_back {
            while let Ok(link) = rx.pop() {
                drop_worker(&mut self.workers, &link);
            }
        }
        while let Ok(mut s) = self.back.pop() {
            if let Some(link) = s.take_link() {
                drop_worker(&mut self.workers, &link);
            }
            // Links the stage still had queued for hand-back.
            if let Some(rx) = &mut self.links_back {
                while let Ok(link) = rx.pop() {
                    drop_worker(&mut self.workers, &link);
                }
            }
            drop(s);
            // No stage holds a link now: workers left over (a swap the
            // stage had not started yet) stop here too.
            self.workers.clear();
            self.ctl = None;
            self.links_back = None;
            self.built = None;
            self.retiring = false;
            self.out = Outbox::default();
            self.mix_requests = 0;
            self.status = Arc::new(RtStatus::default());
            self.overloads_seen = 0;
            if self.pending.is_none()
                && self.halted.is_none()
                && let Some(key) = self.key()
                && self.held.as_deref() != Some(key.model.as_str())
            {
                // Re-enabled while it was leaving.
                self.start_build(key);
            }
        }
        if let Some((key, parts, split_threads)) = self.ready.take()
            && self.key().as_ref() == Some(&key)
        {
            wake |= self.install(key, parts, split_threads);
        }
        if let Some(p) = &self.pending {
            match p.rx.try_recv() {
                Ok(res) => {
                    let p = self.pending.take().expect("pending");
                    let current = self.key().as_ref() == Some(&p.key);
                    let model = p.key.model.clone();
                    match res {
                        Ok((parts, split_threads)) if current => {
                            wake |= self.install(p.key, parts, split_threads);
                        }
                        Ok(_) => {}
                        Err(e) => {
                            log::warn!("stems: {model} not loaded: {e}");
                            if current {
                                self.error = Some(e);
                                self.failed = Some(p.key.clone());
                            }
                            self.mark_playing();
                        }
                    }
                    if !current
                        && self.halted.is_none()
                        && let Some(key) = self.key()
                        && self.built.as_ref().map(|b| &b.key) != Some(&key)
                        && self.held.as_deref() != Some(key.model.as_str())
                        && !self.retiring
                    {
                        // The settings changed while it loaded.
                        log::info!("stems: the settings changed while {model} loaded");
                        self.start_build(key);
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    if let Some(p) = self.pending.take() {
                        self.failed = Some(p.key);
                    }
                    self.error = Some("the model failed to load".into());
                    self.mark_playing();
                }
            }
        }
        self.guard();
        // A new mixer on the audio thread (a swap, a rate) asks for a mix.
        let asked = self.status.mix_requests.load(Ordering::Acquire);
        if asked != self.mix_requests {
            self.mix_requests = asked;
            self.out.mix = true;
        }
        wake |= self.flush();
        wake
    }

    /// The runtime guard. A stopped worker (an error, a panic, non-finite
    /// or runaway output) turns the stage off. An overload window (more
    /// than 5% of 10 s without stems) steps up once: one thread to split
    /// threads where they fit (a load and a swap), then one more quantum of
    /// worker time (a delay switch); after that the stage turns off as too
    /// slow. A step waits for the previous one to land.
    fn guard(&mut self) {
        if self.retiring || self.ctl.is_none() {
            return;
        }
        let Some(can_split) = self
            .built
            .as_ref()
            .map(|b| host::can_step_split(b.split_threads, &b.plan, self.thread_budget))
        else {
            return;
        };
        if self.worker_failed() {
            let err = self
                .workers
                .last()
                .and_then(|w| w.shared().error())
                .unwrap_or_else(|| "the separation stopped".into());
            self.halt(Halt {
                reason: err,
                slow: false,
            });
            return;
        }
        let n = self.status.overloads.load(Ordering::Acquire);
        if n == self.overloads_seen {
            return;
        }
        self.overloads_seen = n;
        if self.pending.is_some() || self.ready.is_some() || self.out.delays {
            return;
        }
        if !self.steps.split && can_split {
            log::info!("stems: the separation keeps falling behind; moving to split threads");
            self.steps.split = true;
            if let Some(key) = self.key() {
                self.start_build(key);
            }
        } else if !self.steps.wait {
            log::info!("stems: the separation keeps falling behind; one more quantum of delay");
            self.steps.wait = true;
            self.out.delays = true;
        } else {
            self.halt(Halt {
                reason: TOO_SLOW.into(),
                slow: true,
            });
        }
    }

    fn install(&mut self, key: Key, parts: StageParts, split_threads: usize) -> bool {
        if self.retiring {
            // Still retiring the previous stage: build again once it is
            // back.
            return false;
        }
        if self.ctl.is_some() && (self.workers.len() > LINKS_BACK || !self.room(0)) {
            // Too many links out, or the audio thread is behind on
            // messages: swap on a later tick.
            self.ready = Some((key, parts, split_threads));
            return false;
        }
        let StageParts {
            worker,
            ends,
            stems,
            model_frames,
            engine,
            plan,
            reason,
            hop,
        } = parts;
        let built = Built {
            key,
            stems,
            model_frames,
            hop,
            engine,
            plan,
            reason,
            split_threads,
        };
        self.workers.push(worker);
        if self.ctl.is_some() {
            // A model, layout, precision or thread change at a running
            // stage: swap the worker (room checked above).
            let _ = self.send(RtMsg::Swap(ends));
            self.built = Some(built);
            self.out.delays = true;
            self.flush();
        } else {
            let (ctl, ctl_rx) = rtrb::RingBuffer::new(CTL_CAPACITY);
            let (links_tx, links_rx) = rtrb::RingBuffer::new(LINKS_BACK);
            self.status = Arc::new(RtStatus::default());
            self.overloads_seen = 0;
            let table = self.table(&built);
            self.built = Some(built);
            let rt = StemsRt::new(
                ends,
                table,
                ctl_rx,
                links_tx,
                Arc::clone(&self.status),
                STEMS_MAX_BLOCK,
                self.rate,
            );
            if self.install.push(Box::new(rt)).is_err() {
                self.built = None;
                self.error = Some("the audio thread did not take the stage".into());
                self.workers.pop();
                self.marker.clear();
                return false;
            }
            self.ctl = Some(ctl);
            self.links_back = Some(links_rx);
            self.mix_requests = 0;
            self.out = Outbox {
                mix: true,
                ..Outbox::default()
            };
            self.status.mix_wanted.store(self.rate, Ordering::Release);
            self.flush();
        }
        self.mark_playing();
        true
    }

    /// The quantum `D` is built on at `rate` now: the stage's (it follows
    /// the blocks) at its rate, else the configured one scaled.
    fn quantum_at(&self, rate: u32) -> u32 {
        let q = self.status.quantum.load(Ordering::Relaxed);
        if q > 0 && self.status.rate.load(Ordering::Relaxed) == rate {
            q
        } else {
            host::scaled_quantum(self.quantum, rate)
        }
    }

    /// The delay the stage plays (or heads for) at `rate` with what it has
    /// seen of the blocks, source frames.
    pub fn planned_delay(&self, rate: u32) -> usize {
        self.built
            .as_ref()
            .map_or(0, |b| self.table(b).get(rate, self.quantum_at(rate)))
    }

    /// Count an overload window as the stage would (tests of the guard).
    #[cfg(test)]
    pub(crate) fn overload_for_test(&self) {
        self.status.overloads.fetch_add(1, Ordering::AcqRel);
    }

    /// What the guard changed, for status.
    fn adjusted(&self) -> Option<String> {
        let what = match (self.steps.split, self.steps.wait) {
            (false, false) => return None,
            (true, false) => "it now runs on split threads",
            (false, true) => "it now has one more quantum of delay",
            (true, true) => "it now runs on split threads with one more quantum of delay",
        };
        Some(format!("The separation kept falling behind, so {what}."))
    }

    pub fn status(&self) -> StemsStatus {
        let cfg = &self.cfg;
        let rt_state = RtState::from_u8(self.status.state.load(Ordering::Relaxed));
        let delay = self.status.delay.load(Ordering::Relaxed) as usize;
        let rate = self.status.rate.load(Ordering::Relaxed).max(8000);
        let running = self.ctl.is_some() && !self.retiring;
        let worker_error = self.workers.last().and_then(|w| w.shared().error());
        let held = cfg.enabled && self.held.is_some() && self.held == cfg.model;
        let state = if !cfg.enabled {
            StemsState::Off
        } else if let Some(h) = &self.halted {
            if h.slow {
                StemsState::Overloaded
            } else {
                StemsState::Error
            }
        } else if held || (self.error.is_some() && !running && self.pending.is_none()) {
            StemsState::Error
        } else if !running {
            StemsState::Loading
        } else {
            match rt_state {
                RtState::Idle => StemsState::Idle,
                RtState::Warming => StemsState::Warming,
                RtState::Active => StemsState::Active,
                RtState::Fallback => StemsState::Fallback,
                RtState::Error => StemsState::Error,
            }
        };
        let (p99, max, busy) = self.workers.last().map_or((0.0, 0.0, 0.0), |w| {
            let s = w.shared();
            (
                f64::from(s.hop_us_p99.load(Ordering::Relaxed)) / 1000.0,
                f64::from(s.hop_us_max.load(Ordering::Relaxed)) / 1000.0,
                f64::from(s.busy_permille.load(Ordering::Relaxed)) / 1000.0,
            )
        });
        let peak = self.status.take_peak();
        let deadline = self.built.as_ref().map_or(0.0, |_| {
            host::deadline_ms(rate, self.quantum_at(rate), self.steps.wait)
        });
        let mut gain_reduction_db = std::collections::BTreeMap::new();
        if let Some(b) = &self.built {
            for (stem, gr) in b.stems.iter().zip(self.status.take_gain_reduction()) {
                if let Some(gr) = gr {
                    gain_reduction_db.insert(*stem, f64::from(gr));
                }
            }
        }
        let silent = cfg.enabled && cfg.silent_fallback();
        let error = match state {
            _ if !cfg.enabled => None,
            _ if self.halted.is_some() => self.halted.as_ref().map(|h| h.reason.clone()),
            _ if held => Some(HELD.into()),
            StemsState::Error => worker_error.or_else(|| self.error.clone()),
            _ => self.error.clone(),
        };
        StemsStatus {
            enabled: cfg.enabled,
            state,
            model: cfg.model.clone(),
            layout: cfg.layout,
            latency_ms: delay as f64 * 1000.0 / f64::from(rate),
            deadline_ms: deadline,
            adjusted: if cfg.enabled { self.adjusted() } else { None },
            engine: self
                .built
                .as_ref()
                .filter(|_| running)
                .map(|b| StemsEngineInfo {
                    kind: b.engine.kind,
                    precision: b.engine.precision,
                    threads: b.engine.threads as u32,
                    reason: b.reason.clone(),
                }),
            misses: self.status.misses.load(Ordering::Relaxed),
            fallback_ms: self.status.fallback_frames.load(Ordering::Relaxed) as f64 * 1000.0
                / f64::from(rate),
            resets: self.status.resets.load(Ordering::Relaxed),
            hop_ms_p99: p99,
            hop_ms_max: max,
            cpu_share: busy,
            peak_db: if peak > 0.0 {
                20.0 * f64::from(peak).log10()
            } else {
                -200.0
            },
            silent_fallback: silent,
            gain_reduction_db,
            error,
            import: None,
        }
    }
}

fn drop_worker(workers: &mut Vec<Worker>, link: &RtEnds) {
    if let Some(i) = workers
        .iter()
        .position(|w| Arc::ptr_eq(w.shared(), &link.shared))
    {
        // Joins the worker's threads (off the audio thread).
        drop(workers.remove(i));
    }
}

/// The mix for `stems` (the stage's order) from the layout's bank, the
/// residual and the fallback.
pub fn design_mix(cfg: &StemsConfig, stems: &[StemName], rate: u32) -> MixTarget {
    let bank = cfg.bank(cfg.layout);
    let controls: Vec<Option<&StemControl>> = stems.iter().map(|s| bank.get(s)).collect();
    MixTarget::design(&controls, f64::from(rate))
        .with_residual(cfg.residual.as_ref(), cfg.silent_fallback())
}

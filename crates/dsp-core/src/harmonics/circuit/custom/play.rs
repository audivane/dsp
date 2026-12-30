//! Custom circuit playback: an admitted deck plays as a device's circuit in
//! Circuit mode.
//!
//! **Admission before play.** Nothing plays a deck the gate has not
//! admitted at the solver rate and terminal load it plays at. [`verdict`]
//! runs [`super::admit`] once per deck content, load and rate and keeps
//! the verdict, a refusal too ([`VERDICTS`] of them, least recently used
//! out, a hit counting as a use), behind an in-flight gate so a preflight
//! and a build asking for the same deck share one run. The daemon calls
//! [`preflight`] before it takes the mutation or engine locks (as the
//! tunable cascade preflight does), so the config check and the build
//! that follow read kept verdicts. A refusal carries the gate's own
//! diagnostic ([`super::import`]'s wording).
//!
//! **Ceiling.** Admission is a screen, not a proof. Each admitted deck
//! gets a fixed output ceiling, independent of the music: the largest
//! deviation from rest admission played ([`super::Admitted::output_peak`],
//! the render set's 4x overload included) plus the rest output, times
//! the stock [`crate::harmonics::circuit::BOUND_MARGIN`]. A ceiling beyond
//! [`HEADROOM_OVER_PEAK`] times the declared output peak (the +18 dB the
//! stock input guards take above their nominal) refuses the deck. The
//! circuit stage clamps every output sample to the ceiling after the rate
//! conversion (mandatory), and the [`Player`] holds its own output inside
//! it at the solver rate, fades included.
//!
//! **Faults.** A failed or skipped tick changes nothing and holds the last safe output. A fault is
//! a [`TickKind::Runaway`] tick or a run of [`WINDOW_TICKS`] ticks with
//! no output. On a fault the output fades from the last safe value to rest
//! over 1 ms, the lane restores its settled deck and re-enters through
//! [`Recovery`] (drive ramped back in, output faded up). A runaway, or a
//! second fault within [`FAULT_WINDOW_S`] of the last, latches both lanes
//! of the stage muted ([`UNSTABLE`]): the output fades to zero over 1 ms
//! and stays there, the lanes no longer solve, until the reset call, or
//! until the device plays other values (a live edit or a rebuild; the
//! latch mutes by revision).
//!
//! **The fault record.** A latch also marks the device's [`Fault`] for
//! the circuit that faulted: one per device and [`Ready::identity`] (deck,
//! load and solver rate), shared by every registered stage that plays
//! that circuit, in any chain, however and whenever it is installed. A
//! lane whose record is marked latches at its next tick, with the reason
//! its channel latched for. So a rebuild that leaves the circuit as it was
//! (another stage's edit, a moved volume control, a rate or channel count
//! change, a chain installed at once while idle) comes up latched, as does
//! a live edit back to values that latched (a refused edit's restore),
//! while other values play. A record stays marked until the reset call,
//! which clears every one. A chain's follower or an A/B side playing the
//! same circuit shares its record: a fault on one mutes all of them.
//!
//! **Live edits** ([`live`]). A value edit of a playing deck swaps
//! in at a block boundary from its own rest, crossfaded or serial, without
//! a rebuild.
//!
//! Real-time safe: [`Player::sample`] and [`Player::reset`] neither
//! allocate, lock, log nor drop anything. A player is dropped with its
//! stage, which the engine retires off the audio thread with its chain.

use super::compile::TerminalLoad;
use super::deck::Deck;
use super::gate::{Admitted, Reject, admit};
use super::lane::{Lane, TickKind, WINDOW_TICKS};
use crate::harmonics::circuit::BOUND_MARGIN;
use crate::harmonics::circuit::channel::CircuitCounts;
use crate::harmonics::circuit::se_triode::Stats;
use crate::harmonics::circuit::solver::recovery::Recovery;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

/// What a latched stage reports.
pub const UNSTABLE: &str = "Circuit unstable. Muted until edited or reset.";
/// A custom circuit below the Standard solver tier.
pub const STANDARD_OR_HIGHER: &str = "Custom circuits require Standard or higher.";
/// What a custom circuit's readout says for the stock circuits' internal
/// meters (rails, bias, plate currents).
pub const STOCK_METERS_UNAVAILABLE: &str = "Stock internal meters unavailable.";
/// Amp protection asked of a path whose custom circuit has no measured
/// clip point.
pub const NO_CLIP_POINT: &str =
    "Clip measurement failed. Check the circuit drive and volume position.";

/// Largest output ceiling over the declared output peak: +18 dB, where
/// the stock input guards stop taking more.
pub const HEADROOM_OVER_PEAK: f64 = 7.943_282_347_242_815;
/// A second fault within this long of the last latches the stage, s.
pub const FAULT_WINDOW_S: f64 = 0.1;
/// Fewest verdicts kept: a few decks at each landing rate, for A/B,
/// followers and the drafts an editing session tries. A larger preflight
/// raises the bound to its job count ([`preflight`]).
pub const VERDICTS: usize = 32;

/// Most verdicts kept now: [`VERDICTS`], or the largest preflight's job
/// count, so a build after its preflight finds every verdict kept.
static CAPACITY: AtomicUsize = AtomicUsize::new(VERDICTS);

/// An admitted deck ready to play at one rate into one load.
#[derive(Debug)]
pub struct Ready {
    pub admitted: Admitted,
    /// The output ceiling, V (module docs).
    pub ceiling: f64,
    /// A digest of the deck, load and solver rate it was admitted for
    /// ([`identity`]): a rebuild's lanes keep a latch only across the same
    /// circuit ([`Player::carry_latch`]).
    pub identity: u64,
}

/// A deck's verdict at one rate and load: ready, or the gate's diagnostic.
pub type Verdict = Result<Arc<Ready>, String>;

/// The verdict cache's key: the deck's content (every part, value and
/// node), the load and the solver rate.
fn key(deck: &Deck, load: &TerminalLoad, rate: f64) -> String {
    format!("{deck:?}|{load:?}|{rate}")
}

/// A digest of a verdict's key: the same deck (every part, value and
/// node), load and solver rate digest the same (off the audio thread).
pub fn identity(deck: &Deck, load: &TerminalLoad, rate: f64) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    key(deck, load, rate).hash(&mut h);
    h.finish()
}

/// Most recently used last.
fn verdicts() -> &'static Mutex<Vec<(String, Verdict)>> {
    static CACHE: Mutex<Vec<(String, Verdict)>> = Mutex::new(Vec::new());
    &CACHE
}

/// An admission running now, by key.
type Running = (String, Weak<Mutex<()>>);

/// The admissions running now, by key: a second asker waits for the
/// first's verdict instead of admitting again.
fn running() -> &'static Mutex<Vec<Running>> {
    static RUNNING: Mutex<Vec<Running>> = Mutex::new(Vec::new());
    &RUNNING
}

fn gate(key: &str) -> Arc<Mutex<()>> {
    let mut running = running().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(active) = running
        .iter()
        .find(|(k, _)| k == key)
        .and_then(|(_, g)| g.upgrade())
    {
        return active;
    }
    running.retain(|(_, g)| g.strong_count() > 0);
    let g = Arc::new(Mutex::new(()));
    running.push((key.to_owned(), Arc::downgrade(&g)));
    g
}

/// The kept verdict under `key`, touched (moved to the recent end).
fn lookup(key: &str) -> Option<Verdict> {
    let mut c = verdicts().lock().unwrap_or_else(|e| e.into_inner());
    let i = c.iter().position(|(k, _)| k == key)?;
    let hit = c.remove(i);
    let v = hit.1.clone();
    c.push(hit);
    Some(v)
}

/// The verdict for `deck` into `load` at solver rate `rate`, kept or run
/// now (off the audio thread: about a second on a miss).
pub fn verdict(deck: &Deck, load: &TerminalLoad, rate: f64) -> Verdict {
    verdict_until(deck, load, rate, None)
}

pub(in crate::harmonics::circuit) fn verdict_until(
    deck: &Deck,
    load: &TerminalLoad,
    rate: f64,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Verdict {
    let key = key(deck, load, rate);
    if let Some(v) = lookup(&key) {
        return v;
    }
    let g = gate(&key);
    let _held = g.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(v) = lookup(&key) {
        return v;
    }
    let (v, keep) = ready(deck, load, rate, cancel);
    if keep {
        remember(key, &v);
    }
    v
}

// Imports and activation share exactly the same immutable electrical result.
// Keep typed rejection information for bounded retry, never cache cancellation.
pub(super) fn checked_import(
    deck: &Deck,
    load: &TerminalLoad,
    rate: f64,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<Verdict, Reject> {
    let key = key(deck, load, rate);
    if let Some(Ok(hit)) = lookup(&key) {
        return Ok(Ok(hit));
    }
    let lock = gate(&key);
    // Never block a superseded request on another connection's long sweep.
    // A contending import may qualify independently under its own cancel flag.
    let _guard = lock.try_lock().ok();
    if let Some(Ok(hit)) = lookup(&key) {
        return Ok(Ok(hit));
    }
    let admitted = super::admit_cancellable(deck, load, rate, cancel)?;
    let result = ceiled(deck, admitted, identity(deck, load, rate));
    remember(key, &result);
    Ok(result)
}

/// A numerical failure in the private playback probe invalidates only this
/// exact result. Missed periods and missing timing never call this path.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn reject_probe(candidate: &Ready, reason: &str) {
    let mut cache = verdicts().lock().unwrap_or_else(|e| e.into_inner());
    for (_, result) in cache.iter_mut() {
        if matches!(result, Ok(ready) if std::ptr::eq(ready.as_ref(), candidate)) {
            *result = Err(reason.to_owned());
        }
    }
}

fn remember(key: String, v: &Verdict) {
    let mut c = verdicts().lock().unwrap_or_else(|e| e.into_inner());
    c.retain(|(k, _)| *k != key);
    c.push((key, v.clone()));
    let capacity = CAPACITY.load(Ordering::Relaxed).max(VERDICTS);
    while c.len() > capacity {
        // The oldest goes out; its deck drops here, off the audio thread.
        drop(c.remove(0));
    }
}

/// The verdict for `deck` if one is kept, without admitting.
pub fn kept(deck: &Deck, load: &TerminalLoad, rate: f64) -> Option<Verdict> {
    lookup(&key(deck, load, rate))
}

/// Drop every kept verdict (tests).
pub fn clear_verdicts() {
    verdicts().lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// One admission a preflight runs: a deck into a load at a solver rate.
#[derive(Clone, Debug)]
pub struct Job {
    pub deck: Deck,
    pub load: TerminalLoad,
    pub rate: f64,
}

/// Admit every job whose verdict is not kept, a few at a time, before the
/// caller takes a lock the control path shares. Each admission spreads
/// its own renders over the design threads.
pub fn preflight(jobs: &[Job]) {
    // Every job's verdict stays kept until the build reads it: the
    // lookups below touch the kept ones, and the cold ones go in last.
    CAPACITY.fetch_max(jobs.len(), Ordering::Relaxed);
    let cold: Vec<&Job> = jobs
        .iter()
        .filter(|j| kept(&j.deck, &j.load, j.rate).is_none())
        .collect();
    if cold.is_empty() {
        return;
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..cold.len().min(4) {
            s.spawn(|| {
                while let Some(job) = cold.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let _ = verdict(&job.deck, &job.load, job.rate);
                }
            });
        }
    });
}

/// Admit and size the ceiling (module docs).
/// The verdict, and whether to keep it: a timed-out or cancelled
/// admission says nothing about the deck and runs again next time.
fn ready(
    deck: &Deck,
    load: &TerminalLoad,
    rate: f64,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> (Verdict, bool) {
    let result = match cancel {
        Some(flag) => super::admit_cancellable(deck, load, rate, flag),
        None => admit(deck, load, rate),
    };
    match result {
        Ok(admitted) => (ceiled(deck, admitted, identity(deck, load, rate)), true),
        Err(e) => (
            Err(super::import::worded(&e)),
            !matches!(e, Reject::Timeout | Reject::Cancelled),
        ),
    }
}

/// An admitted deck with its ceiling, or refused when the ceiling passes
/// the headroom.
fn ceiled(deck: &Deck, admitted: Admitted, identity: u64) -> Verdict {
    let out_peak = deck.output().peak_v;
    let ceiling = ceiling(&admitted);
    if !(ceiling.is_finite() && ceiling <= HEADROOM_OVER_PEAK * out_peak) {
        return Err(format!(
            "The output can reach {ceiling:.1} V, beyond the +18 dB headroom over its \
             {out_peak} V peak."
        ));
    }
    Ok(Arc::new(Ready {
        admitted,
        ceiling,
        identity,
    }))
}

/// The output ceiling of an admitted deck, V.
fn ceiling(a: &Admitted) -> f64 {
    let rest = a.compiled.rest_out.abs().max(a.double.rest_out.abs());
    (rest + a.output_peak()) * BOUND_MARGIN
}

/// An advisory price of one solver tick on one channel, us: the DK
/// kernel's multiply-adds for `ports` nonlinear ports, `reactives`
/// capacitors and inductors and `sources` sources, at a typical few
/// evaluations a tick (fitted to laptop sizing: 0.54 us at 6 ports and 6
/// reactives, 0.79 us at 8 and 8). Advisory only, never a reason to refuse
/// or step down.
pub fn advisory_tick_micros(ports: usize, reactives: usize, sources: usize) -> f64 {
    let (k, s, u) = (ports as f64, reactives as f64, sources as f64);
    0.14 + 0.0019 * (k + s + 1.0) * (s + u + k)
}

/// Why a lane is latched muted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Latched {
    /// A runaway tick.
    Runaway = 1,
    /// A second fault within [`FAULT_WINDOW_S`].
    RepeatedFault = 2,
    /// Muted with another channel of its device, which latched.
    OtherChannel = 3,
    /// Local callback pressure, never recorded in Fault.
    Overload = 4,
}

impl Latched {
    fn of(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Runaway),
            2 => Some(Self::RepeatedFault),
            3 => Some(Self::OtherChannel),
            _ => None,
        }
    }
}

/// Lanes a [`Fault`] keeps a reason for; a channel beyond reports
/// [`Latched::OtherChannel`].
const FAULT_LANES: usize = 8;

/// The fault record of one circuit on one device (module docs, "The fault
/// record"): set on the audio thread with atomics alone, cleared by the
/// reset call. Keyed by [`Ready::identity`], a 64-bit digest: a collision
/// shares the record between two circuits and mutes the other one
/// needlessly, which fails safe.
#[derive(Debug, Default)]
pub struct Fault {
    muted: std::sync::atomic::AtomicBool,
    /// Each channel's [`Latched`] reason (0: none).
    lanes: [AtomicU8; FAULT_LANES],
}

impl Fault {
    /// Marked: the lanes playing this circuit latch. Real-time safe.
    #[inline]
    fn muted(&self) -> bool {
        self.muted.load(Ordering::Acquire)
    }

    /// `channel`'s reason, when marked.
    fn reason(&self, channel: usize) -> Option<Latched> {
        if !self.muted() {
            return None;
        }
        let why = self
            .lanes
            .get(channel)
            .map_or(0, |l| l.load(Ordering::Relaxed));
        Some(Latched::of(why).unwrap_or(Latched::OtherChannel))
    }

    /// Mark `channel` latched for `why`, keeping a reason it has.
    /// Real-time safe.
    fn mark(&self, channel: usize, why: Latched) {
        if let Some(lane) = self.lanes.get(channel) {
            let _ = lane.compare_exchange(0, why as u8, Ordering::Relaxed, Ordering::Relaxed);
        }
        self.muted.store(true, Ordering::Release);
    }

    /// Unmark (the reset call). The reasons go first, so a lane that sees
    /// the record unmarked never reads a stale reason.
    fn clear(&self) {
        for lane in &self.lanes {
            lane.store(0, Ordering::Relaxed);
        }
        self.muted.store(false, Ordering::Release);
    }
}

/// A device's circuit by [`Ready::identity`].
type FaultKey = (String, u64);

/// The fault records the registered stages share. A marked record stays
/// until the reset call even when nothing plays it (a refused edit's
/// restore, or a later rebuild, brings the faulted values back latched);
/// an unmarked one goes once no lane holds it.
fn faults() -> &'static Mutex<Vec<(FaultKey, Arc<Fault>)>> {
    static FAULTS: Mutex<Vec<(FaultKey, Arc<Fault>)>> = Mutex::new(Vec::new());
    &FAULTS
}

/// The fault record of `device` playing the circuit `identity` (off the
/// audio thread).
pub(crate) fn fault_of(device: &str, identity: u64) -> Arc<Fault> {
    let mut f = faults().lock().unwrap_or_else(|e| e.into_inner());
    f.retain(|(_, r)| r.muted() || Arc::strong_count(r) > 1);
    if let Some((_, r)) = f.iter().find(|(k, _)| k.0 == device && k.1 == identity) {
        return Arc::clone(r);
    }
    let r = Arc::new(Fault::default());
    f.push(((device.to_owned(), identity), Arc::clone(&r)));
    r
}

/// The reason `device`'s `channel` is latched for by the record of the
/// circuit `identity`, if it is marked (off the audio thread).
fn fault_reason(device: &str, identity: u64, channel: usize) -> Option<Latched> {
    let f = faults().lock().unwrap_or_else(|e| e.into_inner());
    f.iter()
        .find(|(k, _)| k.0 == device && k.1 == identity)
        .and_then(|(_, r)| r.reason(channel))
}

/// The latch a custom stage's lanes share, by device (module docs,
/// "Faults"), and their live edit mailboxes ([`live`]). The lanes set it
/// on the audio thread with atomics alone; status reads it and
/// [`reset_latches`] clears it from the control side.
///
/// A latch mutes by live revision: a lane that latches mutes every player
/// of its revision or older on the stage's lanes, so a live edit's newer
/// revision plays (an edit clears the latch) while the outgoing one stays
/// muted.
#[derive(Debug)]
pub struct Latch {
    device: String,
    /// Each channel's [`Latched`] reason (0: playing).
    lanes: Box<[AtomicU8]>,
    /// Bumped by [`reset_latches`] after it clears the flags: each lane
    /// restarts from rest when it sees a new value.
    resets: AtomicU32,
    /// What a live edit is checked against: `None` for a latch outside a
    /// playing stage (tests, benches).
    pub(super) live: Option<live::Target>,
    /// The counts of the chain playing the stage (set when it registers):
    /// whether that chain is heard.
    chain: OnceLock<Arc<CircuitCounts>>,
    pub(crate) state: Arc<HoldState>,
}

/// Counts borrow these atomics without upgrading the weak stage reference.
/// Mailboxes only retain detached players, never the owning latch.
#[derive(Debug)]
pub(crate) struct HoldState {
    muted: AtomicU64,
    pub(super) mail: Box<[live::Mail]>,
    hold: AtomicU64,
}

// Change the generation on every live install and reset. Claim it with
// one CAS so a delayed callback cannot reapply a hold across a reset.
const HELD: u64 = 1 << 63;
fn next_token() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed) & !HELD
}

impl HoldState {
    pub(crate) fn overloaded(&self) -> bool {
        self.hold.load(Ordering::Acquire) & HELD != 0
    }

    fn holds_revision(&self, revision: u64) -> bool {
        self.hold.load(Ordering::Acquire) == (HELD | revision)
    }

    // A worker can take the new values a block later. Keep the original
    // revision held until every lane has left it, without holding new audio.
    fn installed_revision(&self) {
        // Order simultaneous lane installs through one modification order.
        // The last worker must see every earlier worker's revision store.
        let state = self.hold.fetch_or(0, Ordering::AcqRel);
        if state & HELD != 0 && self.mail.iter().any(|m| m.revision() == (state & !HELD)) {
            return;
        }
        let _ =
            self.hold
                .compare_exchange(state, next_token(), Ordering::AcqRel, Ordering::Acquire);
    }

    pub(crate) fn hold_token(&self) -> u64 {
        let token = self.hold.load(Ordering::Acquire);
        let Some(first) = self.mail.first() else {
            return 0;
        };
        let revision = first.revision();
        if (token | revision) & HELD != 0
            || self.muted.load(Ordering::Acquire) > revision
            || self
                .mail
                .iter()
                .any(|m| m.revision() != revision || m.swap().is_some() || m.waiting())
        {
            return 0;
        }
        token
    }

    pub(crate) fn hold_overload(&self, token: u64) -> bool {
        token != 0
            && self.hold_token() == token
            && self
                .hold
                .compare_exchange(
                    token,
                    self.mail[0].revision() | HELD,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
    }
}

impl Latch {
    /// A latch for `device`'s `channels` lanes (off the audio thread).
    pub fn new(device: &str, channels: usize) -> Arc<Self> {
        Self::with_target(device, channels, None)
    }

    /// The latch of a stage playing `deck` into `load` at solver rate
    /// `rate`, planned with output bound `bound` (output units): what a
    /// live edit is checked against (off the audio thread).
    pub(crate) fn playing(
        device: &str,
        channels: usize,
        deck: &Deck,
        load: TerminalLoad,
        rate: f64,
        bound: f64,
    ) -> Arc<Self> {
        let target = live::Target::new(deck, load, rate, bound);
        Self::with_target(device, channels, Some(target))
    }

    pub(super) fn with_target(
        device: &str,
        channels: usize,
        live: Option<live::Target>,
    ) -> Arc<Self> {
        let channels = channels.max(1);
        Arc::new(Self {
            device: device.to_owned(),

            lanes: (0..channels).map(|_| AtomicU8::new(0)).collect(),
            resets: AtomicU32::new(0),

            live,
            chain: OnceLock::new(),
            state: Arc::new(HoldState {
                muted: AtomicU64::new(0),
                mail: (0..channels).map(|_| live::Mail::default()).collect(),
                hold: AtomicU64::new(next_token()),
            }),
        })
    }

    /// The device whose lanes share this latch.
    pub fn device(&self) -> &str {
        &self.device
    }

    /// Some lane's playing revision is muted.
    pub fn muted(&self) -> bool {
        (0..self.lanes.len()).any(|c| self.lane_muted(c))
    }

    /// `channel`'s playing revision is muted.
    fn lane_muted(&self, channel: usize) -> bool {
        let revision = self.state.mail.get(channel).map_or(0, live::Mail::revision);
        self.mutes(revision) || self.state.holds_revision(revision)
    }

    /// The players of `revision` are muted. Real-time safe.
    #[inline]
    fn mutes(&self, revision: u64) -> bool {
        self.state.muted.load(Ordering::Acquire) > revision
    }

    /// Mark `channel` latched for `why` (keeping a reason it has) and
    /// mute every lane's players of `revision` or older. Real-time safe.
    fn mute(&self, channel: usize, revision: u64, why: Latched) {
        if let Some(lane) = self.lanes.get(channel) {
            let _ = lane.compare_exchange(0, why as u8, Ordering::Relaxed, Ordering::Relaxed);
        }
        self.state
            .muted
            .fetch_max(revision.saturating_add(1), Ordering::AcqRel);
    }

    /// Clear the flags (a lane's own reset or a reset call).
    fn clear(&self) {
        for lane in self.lanes.iter() {
            lane.store(0, Ordering::Relaxed);
        }
        self.state.muted.store(0, Ordering::Release);
        self.state.hold.store(next_token(), Ordering::Release);
    }
}

/// One lane of a playing custom circuit, as status reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaneLatch {
    pub device: String,
    pub channel: usize,
    /// `None`: playing.
    pub latched: Option<Latched>,
    /// The live revision the lane plays (0: as built; [`live`]).
    pub revision: u64,
    /// A live edit's swap in progress on the lane.
    pub swap: Option<live::Swap>,
}

/// The latches of the custom stages chains play (registered when a chain
/// shares its counts, [`crate::harmonics::circuit::CircuitStage`]); a
/// dropped stage's entry goes at the next read.
pub(super) fn latches() -> &'static Mutex<Vec<Weak<Latch>>> {
    static LATCHES: Mutex<Vec<Weak<Latch>>> = Mutex::new(Vec::new());
    &LATCHES
}

/// Report `latch` in status from now on, while the chain sharing
/// `counts` is heard (off the audio thread).
pub(crate) fn register(latch: &Arc<Latch>, counts: &Arc<CircuitCounts>) {
    if latch.chain.set(Arc::clone(counts)).is_ok() {
        counts.register_custom(latch);
    }
    let mut l = latches().lock().unwrap_or_else(|e| e.into_inner());
    l.retain(|w| w.strong_count() > 0);
    if !l.iter().any(|w| w.as_ptr() == Arc::as_ptr(latch)) {
        l.push(Arc::downgrade(latch));
    }
}

/// The latches of the stages chains play now, with the players their
/// lanes retired since the last look freed here, off the audio thread.
pub(super) fn playing() -> Vec<Arc<Latch>> {
    let live: Vec<Arc<Latch>> = {
        let mut l = latches().lock().unwrap_or_else(|e| e.into_inner());
        l.retain(|w| w.strong_count() > 0);
        l.iter().filter_map(Weak::upgrade).collect()
    };
    for latch in &live {
        for mail in latch.state.mail.iter() {
            mail.collect();
        }
    }
    live
}

/// Every lane of every custom circuit a heard chain plays (chain A, the
/// A/B side selected, followers), once per device and channel: latched
/// if any chain playing that device latched it, at the oldest revision
/// any of them plays (a lane behind shows).
pub fn lanes() -> Vec<LaneLatch> {
    let live = playing();
    let mut out: Vec<LaneLatch> = Vec::new();
    for latch in &live {
        if !latch.chain.get().is_some_and(|c| c.heard()) {
            continue;
        }
        for (channel, lane) in latch.lanes.iter().enumerate() {
            let muted = latch.lane_muted(channel);
            let mail = &latch.state.mail[channel];
            // A lane not yet ticked since its circuit's record was marked
            // (a chain installed while idle) latches at its first tick.
            // A muted lane without a reason of its own yet (another
            // channel latched the stage first) reads its record's.
            let latched = Latched::of(lane.load(Ordering::Relaxed))
                .filter(|_| latch.mutes(mail.revision()))
                .or_else(|| fault_reason(&latch.device, mail.identity(), channel))
                .or_else(|| {
                    latch
                        .mutes(mail.revision())
                        .then_some(Latched::OtherChannel)
                })
                .or_else(|| muted.then_some(Latched::Overload));
            let (revision, swap) = (mail.revision(), mail.swap());
            match out
                .iter_mut()
                .find(|l| l.device == latch.device && l.channel == channel)
            {
                Some(row) => {
                    if row.latched.is_none()
                        || row.latched == Some(Latched::Overload) && latched.is_some()
                    {
                        row.latched = latched;
                    }
                    row.revision = row.revision.min(revision);
                    row.swap = row.swap.or(swap);
                }
                None => out.push(LaneLatch {
                    device: latch.device.clone(),
                    channel,
                    latched,
                    revision,
                    swap,
                }),
            }
        }
    }
    // The strong references drop here, off the audio thread; a stage the
    // engine retired meanwhile is freed by whichever side drops last, and
    // neither is the audio thread's callback.
    drop(live);
    out
}

/// Any playing custom circuit is latched muted.
pub fn any_latched() -> bool {
    lanes().iter().any(|l| l.latched.is_some())
}

/// Clear every playing custom circuit's latch and every fault record,
/// whether or not its config changed: each lane restarts from its settled
/// rest on its next tick, and a stage built but not yet installed comes
/// up playing. The number of devices that were latched.
pub fn reset_latches() -> usize {
    let mut devices: Vec<String> = lanes()
        .into_iter()
        .filter(|l| l.latched.is_some())
        .map(|l| l.device)
        .collect();
    devices.sort();
    devices.dedup();
    {
        let mut f = faults().lock().unwrap_or_else(|e| e.into_inner());
        for (_, r) in f.iter() {
            r.clear();
        }
        f.retain(|(_, r)| Arc::strong_count(r) > 1);
    }
    for latch in &playing() {
        latch.clear();
        latch.resets.fetch_add(1, Ordering::Release);
    }
    devices.len()
}

/// How a played sample ended, for the stage's counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Played {
    /// A validated tick.
    Solved,
    /// No output this tick (failed or skipped): the last safe output held.
    Failed,
    Skipped,
    /// A fault: the lane restored, recovery begun.
    Fault,
    /// Latched muted.
    Muted,
}

/// One channel of a custom circuit on the audio thread (module docs).
#[derive(Clone, Debug)]
pub struct Player {
    lane: Lane,
    /// The declared input and output peaks, V: the native jack
    /// references (0 dBFS in, the output reference out).
    in_peak: f64,
    out_peak: f64,
    /// Circuit-local mandatory protection, independent of the user limiter.
    bounded: bool,
    bounded_ticks: u64,
    min_drive_ratio: f64,
    /// The output at rest, V.
    rest: f64,
    /// The output ceiling, V.
    ceiling: f64,
    fade_len: usize,
    /// Solver ticks in [`FAULT_WINDOW_S`].
    fault_window: usize,
    recovery: Option<Recovery>,
    /// The last safe output, V.
    rendered: f64,
    /// Ticks in a row without output.
    dark: usize,
    /// Ticks since the last fault (saturating; none yet: the maximum).
    since_fault: usize,
    /// Latched: the output it faded from, V, and the ticks since.
    mute: Option<(f64, usize)>,
    /// Set during a local hold and counted down on resumed output.
    resume_ticks: usize,
    /// Shared by the stage's lanes: set by either one's latch.
    latch: Arc<Latch>,
    /// This lane's channel in the latch.
    channel: usize,
    /// The latch's reset count this lane last restarted at.
    seen_reset: u32,
    /// The live revision this player plays (0: as built; [`live`]).
    revision: u64,
    /// The circuit this player plays ([`Ready::identity`]).
    identity: u64,
    /// Its fault record on the device (module docs, "The fault record"):
    /// `None` outside a registered stage (offline renders, tests).
    fault: Option<Arc<Fault>>,
    /// A live edit taken from the mailbox: the swap to its player, then
    /// the outgoing player waiting to retire ([`live`]).
    incoming: Option<Box<live::Incoming>>,
    pub(crate) stats: Stats,
    /// Faults since the build (recovered and latched).
    pub faults: u64,
    /// Tests and benches: every tick ends this way, without a solve.
    forced: Option<TickKind>,
}

impl Player {
    /// A player at the deck's rest (off the audio thread).
    pub fn new(ready: &Ready) -> Self {
        let c = &ready.admitted.compiled;
        let lane = Lane::new(c);
        let rate = c.rate();
        let rest = lane.rest_output();
        let output = ready.admitted.compiled.plan.out_peak;
        Self {
            in_peak: c.plan.input.peak_v,
            bounded: ready.admitted.bounded,
            bounded_ticks: 0,
            min_drive_ratio: 1.0,
            out_peak: output,
            rest,
            ceiling: ready.ceiling,
            fade_len: Recovery::fade_len(rate),
            fault_window: (FAULT_WINDOW_S * rate).ceil() as usize,
            recovery: None,
            rendered: rest,
            dark: 0,
            since_fault: usize::MAX,
            mute: None,
            resume_ticks: 0,
            latch: Latch::new("", 1),
            channel: 0,
            seen_reset: 0,
            revision: 0,
            identity: ready.identity,
            fault: None,
            incoming: None,
            stats: Stats::default(),
            faults: 0,
            forced: None,
            lane,
        }
    }

    /// Tests and benches: end every tick as `kind` (a failed, skipped or
    /// runaway tick changes nothing; a solved one replays the last output)
    /// until called with `None`.
    #[doc(hidden)]
    pub fn force_ticks(&mut self, kind: Option<TickKind>) {
        self.forced = kind;
    }

    /// Share `latch` with the stage's other lanes as `channel` (off the
    /// audio thread).
    pub(crate) fn share_latch(&mut self, latch: &Arc<Latch>, channel: usize) {
        self.latch = Arc::clone(latch);
        self.channel = channel;
        self.seen_reset = latch.resets.load(Ordering::Acquire);
        // A record is shared only once a chain plays the stage.
        self.fault = None;
    }

    /// A chain plays this lane's stage (off the audio thread): take the
    /// device's fault record for this circuit, so the lane latches when
    /// any lane playing it latched, and show the circuit in status.
    pub(crate) fn enlist(&mut self) {
        let fault = fault_of(&self.latch.device, self.identity);
        if fault.muted() {
            // Silent from the first tick, which latches the stage. The
            // stage is registered already, so a reset call from here on
            // bumps its reset count and the lane restarts unmuted.
            self.mute = Some((0.0, 0));
        }
        self.fault = Some(fault);
        if let Some(mail) = self.latch.state.mail.get(self.channel) {
            mail.identity.store(self.identity, Ordering::Release);
        }
    }

    /// Latch this lane's stage for `why` and mark its circuit's fault
    /// record. Real-time safe.
    #[inline]
    fn latch_for(&self, why: Latched) {
        self.latch.mute(self.channel, self.revision, why);
        if let Some(fault) = &self.fault {
            fault.mark(self.channel, why);
        }
    }

    /// Latch this lane when its circuit's fault record is marked, with the
    /// record's reason for its own channel: when the stage's latch does
    /// not mute it yet, and also when another channel's lane latched the
    /// stage first and this channel holds no reason yet (whichever channel
    /// renders first, each ends with its own). One acquire load a tick
    /// while the record is clear. Real-time safe.
    #[inline]
    fn follow_fault(&self) {
        let Some(fault) = &self.fault else {
            return;
        };
        if !fault.muted() {
            return;
        }
        let Some(why) = fault.reason(self.channel) else {
            return;
        };
        let held = self
            .latch
            .lanes
            .get(self.channel)
            .map(|l| l.load(Ordering::Relaxed));
        // An outgoing revision muted by another channel's latch may have
        // left `OtherChannel` in this channel's slot: the record names
        // this channel's own fault, which replaces it (once, and only the
        // placeholder: a slot a reset call just cleared stays clear).
        if held == Some(Latched::OtherChannel as u8)
            && why != Latched::OtherChannel
            && let Some(lane) = self.latch.lanes.get(self.channel)
        {
            let _ = lane.compare_exchange(
                Latched::OtherChannel as u8,
                why as u8,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
        }
        if held == Some(0) || !self.latch.mutes(self.revision) {
            self.latch.mute(self.channel, self.revision, why);
        }
    }

    /// `old` plays the same circuit on the same device: the same fault
    /// record (the same device and [`Ready::identity`]), or, for lanes
    /// outside a registered stage, the same device and identity. A
    /// handover never carries state or a latch across devices.
    /// Real-time safe (a pointer compare, or a short string compare for
    /// unregistered lanes).
    fn same_circuit(&self, old: &Self) -> bool {
        match (&self.fault, &old.fault) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => self.identity == old.identity && self.latch.device == old.latch.device,
            _ => false,
        }
    }

    /// This player's circuit is marked faulted on its device.
    pub(super) fn fault_marked(&self) -> bool {
        self.fault.as_ref().is_some_and(|f| f.muted())
    }

    /// The native (input, output) peak voltages for 0 dBFS.
    pub fn jack_calibration(&self) -> (f64, f64) {
        (self.in_peak, self.out_peak)
    }

    /// The ceiling in output units (1: the declared output peak).
    pub fn bound(&self) -> f64 {
        self.ceiling / self.out_peak
    }

    /// The stage this lane plays in is latched muted.
    pub fn latched(&self) -> bool {
        self.latch.mutes(self.revision) || self.latch.state.holds_revision(self.revision)
    }

    /// The latch this lane shares.
    pub(crate) fn latch(&self) -> &Arc<Latch> {
        &self.latch
    }

    /// The live revision this player plays (0: as built).
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The last output, in output units.
    #[inline]
    pub fn held(&self) -> f64 {
        self.rendered / self.out_peak
    }

    /// Back to the settled rest with a fresh credit window, recovery
    /// and latch cleared; the stage's other lanes restart on their next
    /// tick, so none stays muted on a cleared latch. A live swap in
    /// progress completes at once (the incoming revision at its rest).
    /// Real-time safe.
    pub fn reset(&mut self) {
        self.finish_swap();
        self.restart();
        if let Some(fault) = &self.fault {
            fault.clear();
        }
        self.latch.clear();
        self.seen_reset = self
            .latch
            .resets
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
    }

    /// Back to the settled rest, keeping the shared latch: a stream
    /// reset (stop, idle, resume) restarts a latched lane still muted. A
    /// live swap in progress completes at once. Real-time safe.
    pub(crate) fn restart_stream(&mut self) {
        self.finish_swap();
        self.restart();
    }

    /// [`Self::restart_stream`] without the swap: this revision alone.
    fn restart(&mut self) {
        self.lane.reset();
        self.recovery = None;
        self.rendered = self.rest;
        self.dark = 0;
        self.since_fault = usize::MAX;
        self.mute = None;
    }

    /// Take over `old`'s running state: a line worker's job taking or
    /// handing back the lane (the same latch: [`Self::copy_state_from`]),
    /// or a rebuild of the same deck (another latch). A rebuild keeps a
    /// latched lane latched for the same reason on the new latch, and the
    /// new latch's reset count. Both must play the same revision with no
    /// swap in progress, else nothing is taken. Real-time safe on the
    /// line worker's path.
    pub(crate) fn inherit_from(&mut self, old: &Self) -> bool {
        if Arc::ptr_eq(&self.latch, &old.latch) {
            return self.copy_state_from(old);
        }
        let seen_reset = self.seen_reset;
        if !self.same_circuit(old) || !self.copy_state_from(old) {
            return false;
        }
        self.seen_reset = seen_reset;
        self.resume_ticks = 0;
        if old.latch.mutes(old.revision) {
            let why = old
                .latch
                .lanes
                .get(old.channel)
                .and_then(|l| Latched::of(l.load(Ordering::Relaxed)))
                .unwrap_or(Latched::OtherChannel);
            self.latch.mute(self.channel, self.revision, why);
        } else {
            // A lane fading after its own latch was cleared plays on.
            self.mute = None;
        }
        true
    }

    /// A handover from `old` on the same device and circuit
    /// ([`Self::same_circuit`]) while `old` is latched: this lane latches
    /// for the same reason and continues `old`'s fade to silence. The
    /// fault record latches the lane on every path anyway, from silence
    /// ([`Self::enlist`]); this keeps a fade in progress continuous across
    /// a handover. Another device or circuit is left alone. Real-time safe.
    pub(crate) fn carry_latch(&mut self, old: &Self) {
        if Arc::ptr_eq(&self.latch, &old.latch)
            || !self.same_circuit(old)
            || !old.latch.mutes(old.revision)
        {
            return;
        }
        let why = old
            .latch
            .lanes
            .get(old.channel)
            .and_then(|l| Latched::of(l.load(Ordering::Relaxed)))
            .unwrap_or(Latched::OtherChannel);
        self.latch.mute(self.channel, self.revision, why);
        // The same circuit, so the same volts: fade on from where `old` is.
        self.rendered = old.rendered;
        self.mute = Some(old.mute.unwrap_or((old.rendered, 0)));
    }

    /// Copy `other`'s running state into this player: a line worker's job
    /// taking or handing back the lane ([`crate::harmonics::circuit`]'s
    /// line worker). Both must play the same revision with no swap in
    /// progress, else nothing is copied and the callback renders inline.
    /// The latch, channel and live state stay. Real-time safe.
    pub(crate) fn copy_state_from(&mut self, other: &Self) -> bool {
        if self.identity != other.identity
            || self.revision != other.revision
            || self.swapping()
            || other.swapping()
        {
            return false;
        }
        self.lane.copy_state_from(&other.lane);
        self.recovery = other.recovery;
        self.rendered = other.rendered;
        self.dark = other.dark;
        self.since_fault = other.since_fault;
        self.mute = other.mute;
        self.resume_ticks = other.resume_ticks;
        self.seen_reset = other.seen_reset;
        self.bounded_ticks = other.bounded_ticks;
        self.min_drive_ratio = other.min_drive_ratio;
        self.stats = other.stats;
        self.faults = other.faults;
        self.forced = other.forced;
        true
    }

    pub(in crate::harmonics::circuit) fn clear_drive_stats(&mut self) {
        self.bounded_ticks = 0;
        self.min_drive_ratio = 1.0;
    }

    /// Ticks on the protected shoulder since this revision was built.
    pub fn bounded_ticks(&self) -> u64 {
        self.bounded_ticks
    }

    /// Largest input reduction in dB. Read on the control thread.
    pub fn peak_attenuation_db(&self) -> f64 {
        -20.0 * self.min_drive_ratio.max(f64::MIN_POSITIVE).log10()
    }

    /// One solver tick at input `x` (output units of the source: 1 is the
    /// declared input peak; not finite: 0), the output in output units
    /// (1: the declared output peak). During a live swap both revisions
    /// tick on the same input and their outputs cross ([`live`]).
    /// Real-time safe.
    #[inline]
    pub fn sample(&mut self, x: f64) -> (f64, Played) {
        if self.swapping() {
            return self.sample_swapping(x);
        }
        self.play(x)
    }

    /// One tick of this revision alone.
    #[inline]
    fn play(&mut self, x: f64) -> (f64, Played) {
        let resets = self.latch.resets.load(Ordering::Acquire);
        if resets != self.seen_reset {
            // A reset call cleared the latch: start again from rest.
            self.seen_reset = resets;
            self.restart();
        }
        self.since_fault = self.since_fault.saturating_add(1);
        self.follow_fault();
        if self.mute.is_some() || self.latched() {
            return self.muted();
        }
        let volts = x * self.in_peak;
        let x = if volts.is_finite() {
            volts
        } else if self.bounded && x.is_finite() {
            f64::MAX.copysign(x)
        } else {
            0.0
        };
        let drive = self
            .recovery
            .as_ref()
            .map_or(x, |r| r.drive(x, self.fade_len));
        // Both revisions in a swap pass this point independently, after
        // resampling and recovery. Half-step inputs interpolate protected ticks.
        let drive = if self.bounded && drive.abs() > self.in_peak {
            let limited = super::gate::bounded_drive(drive, self.in_peak);
            self.bounded_ticks = self.bounded_ticks.saturating_add(1);
            self.min_drive_ratio = self.min_drive_ratio.min(limited / drive);
            limited
        } else {
            drive
        };
        let mut tick = self.lane.tick(drive);
        if let Some(kind) = self.forced {
            tick.kind = kind;
            tick.out = matches!(kind, TickKind::Full | TickKind::Half).then_some(self.rendered);
        }
        self.stats.iters += tick.evals as u64;
        self.stats.max_iter = self.stats.max_iter.max(tick.evals);
        let (y, played) = match tick.kind {
            TickKind::Full | TickKind::Half => {
                if tick.kind == TickKind::Full {
                    self.stats.full += 1;
                } else {
                    self.stats.halves += 1;
                }
                self.dark = 0;
                (tick.out, Played::Solved)
            }
            TickKind::Runaway => return self.fault(true),
            TickKind::Failed | TickKind::Skipped => {
                self.dark += 1;
                if self.dark >= WINDOW_TICKS {
                    return self.fault(false);
                }
                let played = if tick.kind == TickKind::Failed {
                    Played::Failed
                } else {
                    Played::Skipped
                };
                (None, played)
            }
        };
        let out = if self.recovery.is_none() {
            y.unwrap_or(self.rendered)
        } else {
            let clean = y.map(|v| v - self.rest);
            Recovery::render(&mut self.recovery, clean, self.fade_len) + self.rest
        };
        let out = if self.resume_ticks > 0 {
            let t = (self.fade_len - self.resume_ticks) as f64 / self.fade_len as f64;
            self.resume_ticks -= 1;
            out * t * t * (3.0 - 2.0 * t)
        } else {
            out
        };
        self.rendered = self.guard(out);
        self.stats.clipped += u64::from(self.rendered != out);
        (self.rendered / self.out_peak, played)
    }

    /// Inside the ceiling; not finite: rest.
    #[inline]
    fn guard(&self, v: f64) -> f64 {
        if v.is_finite() {
            v.clamp(-self.ceiling, self.ceiling)
        } else {
            self.rest
        }
    }

    /// A fault (module docs): restore and recover, or latch.
    fn fault(&mut self, runaway: bool) -> (f64, Played) {
        let repeat = self.since_fault < self.fault_window;
        self.since_fault = 0;
        self.faults += 1;
        self.dark = 0;
        if runaway || repeat {
            let why = if runaway {
                Latched::Runaway
            } else {
                Latched::RepeatedFault
            };
            self.latch_for(why);
            return self.muted();
        }
        self.lane.restore();
        self.recovery = Some(Recovery::begin(
            self.recovery,
            self.rendered - self.rest,
            self.fade_len,
        ));
        let out = Recovery::render(&mut self.recovery, None, self.fade_len) + self.rest;
        self.rendered = self.guard(out);
        self.stats.clipped += u64::from(self.rendered != out);
        (self.rendered / self.out_peak, Played::Fault)
    }

    /// Latched: fade the last output to zero over 1 ms, then silence.
    #[inline]
    fn muted(&mut self) -> (f64, Played) {
        if self.latch.state.holds_revision(self.revision) {
            self.resume_ticks = self.fade_len;
        }
        if self.mute.is_none() && self.latch.mutes(self.revision) {
            // The stage's latch only: a lane muted with its device (or a
            // revision muted by a newer one's latch) did not fault, so its
            // circuit's record stays as it is (a marked record reads
            // `OtherChannel` for a channel without a reason).
            self.latch
                .mute(self.channel, self.revision, Latched::OtherChannel);
        }
        let (from, n) = *self.mute.get_or_insert((self.rendered, 0));
        let t = n.min(self.fade_len) as f64 / self.fade_len as f64;
        let out = from * (1.0 - t * t * (3.0 - 2.0 * t));
        self.mute = Some((from, (n + 1).min(self.fade_len)));
        self.rendered = self.guard(out);
        self.stats.clipped += u64::from(self.rendered != out);
        (self.rendered / self.out_peak, Played::Muted)
    }
}

pub mod live;

#[cfg(test)]
mod tests;

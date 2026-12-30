//! Live value edits of a playing custom circuit.
//!
//! **Offer** (control side, off the locks and the audio thread). A deck
//! wired as the one a stage plays ([`Deck::same_wiring`]) with other
//! values goes to every playing stage of its device ([`offer`]): each
//! stage's kept admission verdict at its own solver rate and load (the
//! daemon's preflight admitted it), a ceiling inside the bound the chain
//! was planned with (else the edit rebuilds), then one fresh player per
//! channel at the new revision's rest, posted to the channel's mailbox
//! ([`Mail`]). A newer post replaces one not yet taken: a stale revision
//! is dropped, never played.
//!
//! **Swap** (audio thread, at a block boundary). The stage takes the
//! latest revision from each channel's mailbox when the previous swap has
//! retired. The incoming player starts from its own DC rest with its drive
//! ramped in over [`RAMP_MS`] and warms for [`WARM_MS`], unheard, then the
//! two cross over [`CROSS_MS`] with complementary raised-cosine weights.
//! Both revisions tick on the same solver samples through the stage's one
//! rate conversion, so they are aligned for latency by construction. Both
//! cost while they cross; each output is inside its own ceiling and the
//! mix inside the larger one. A serial swap ([`Swap::Serial`], when the
//! advisory budget has no room for both) fades the outgoing revision to
//! zero over [`OUT_MS`], swaps, and fades the incoming one in over
//! [`IN_MS`] with its drive ramped; a latched (silent) outgoing revision
//! swaps at once and fades in. An edit clears the latch: the latch mutes
//! by revision, so the incoming revision plays while the outgoing one
//! stays muted. Values whose fault record is marked (values that latched
//! on this device, as a refused edit's restore brings back) come in
//! silent and latch at their first tick ([`super::Fault`]).
//!
//! **Retirement.** The outgoing player goes back to the mailbox in the
//! box it came in and is freed off the audio thread by the next status
//! read or post ([`Mail::collect`]). A stage takes no new revision until
//! its last one retired. Players in a mailbox hold a detached latch, so a
//! dropped stage frees everything with it.
//!
//! **Line worker.** Every package carries a second player for the stage's
//! line worker job (the right channel's copy). Once the swap is done the
//! stage swaps it with the job's player, which retires in its place; until
//! then the worker refuses the copy and the channel renders inline.
//!
//! Real-time safe: [`Player::poll_live`] and the swap ticks neither
//! allocate, lock, log nor drop anything.

use super::{Latch, Played, Player, Ready, advisory_tick_micros, kept, playing, verdict};
use crate::harmonics::circuit::custom::compile::TerminalLoad;
use crate::harmonics::circuit::custom::deck::Deck;
use std::f64::consts::PI;
use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// The incoming revision's drive ramp, ms.
pub const RAMP_MS: usize = 2;
/// The incoming revision warms, unheard, before a crossfade, ms.
pub const WARM_MS: usize = 5;
/// The crossfade, ms.
pub const CROSS_MS: usize = 10;
/// A serial swap's fade out, ms.
pub const OUT_MS: usize = 5;
/// A serial swap's fade in, ms.
pub const IN_MS: usize = 5;

/// How a swap runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Swap {
    /// Both revisions play, crossing (both costs).
    Crossfade,
    /// Out, swap, in (one cost at a time).
    Serial,
}

/// Where a swap is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// The incoming revision warms from rest, unheard.
    Warm(usize),
    /// Complementary weights.
    Cross(usize),
    /// The outgoing revision fades to zero.
    Out(usize),
    /// Swapped: the incoming revision fades in.
    In(usize),
    /// Swapped and faded in: the outgoing player waits to retire.
    Done,
}

/// One revision for one channel, posted to its mailbox; after the swap,
/// the same box carries the outgoing players back.
#[derive(Clone, Debug)]
pub(crate) struct Incoming {
    revision: u64,
    serial: bool,
    /// The incoming player; after the swap, the outgoing one.
    player: Option<Box<Player>>,
    /// The line worker job's copy; after the hand over, the job's old one.
    spare: Option<Box<Player>>,
    spare_done: bool,
    phase: Phase,
}

/// One channel's mailboxes and live state, in the stage's latch.
#[derive(Debug, Default)]
pub(crate) struct Mail {
    /// The latest revision posted, not yet taken.
    inbox: AtomicPtr<Incoming>,
    /// A finished swap's outgoing players, to free off the audio thread.
    outbox: AtomicPtr<Incoming>,
    /// The newest revision the channel took (0: as built).
    revision: AtomicU64,
    /// 0: no swap; 1: crossfade; 2: serial.
    swap: AtomicU8,
    /// Revisions replaced in the inbox before the channel took them.
    dropped: AtomicU64,
    /// The circuit the channel plays ([`super::Ready::identity`]; 0: not
    /// registered), whose fault record status reads.
    pub(super) identity: AtomicU64,
}

impl Mail {
    /// The newest revision the channel took.
    pub(crate) fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// The circuit the channel plays (0: not registered).
    pub(crate) fn identity(&self) -> u64 {
        self.identity.load(Ordering::Acquire)
    }

    /// The swap in progress.
    pub(crate) fn swap(&self) -> Option<Swap> {
        match self.swap.load(Ordering::Acquire) {
            1 => Some(Swap::Crossfade),
            2 => Some(Swap::Serial),
            _ => None,
        }
    }

    /// Post `incoming`, dropping an older one not yet taken (control side).
    fn post(&self, incoming: Box<Incoming>) {
        let old = self.inbox.swap(Box::into_raw(incoming), Ordering::AcqRel);
        if !old.is_null() {
            // SAFETY: only `post` and `take` move boxes through the inbox,
            // each by an atomic swap, so `old` is a box no one else holds.
            drop(unsafe { Box::from_raw(old) });
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        self.collect();
    }

    /// Free a retired swap's players (control side).
    pub(crate) fn collect(&self) {
        let old = self.outbox.swap(ptr::null_mut(), Ordering::AcqRel);
        if !old.is_null() {
            // SAFETY: `retire` hands the box over by a successful exchange
            // and never reads it again.
            drop(unsafe { Box::from_raw(old) });
        }
    }

    /// A posted edit waiting for the next audio block.
    pub(super) fn waiting(&self) -> bool {
        !self.inbox.load(Ordering::Acquire).is_null()
    }

    /// The posted revision, if any. Real-time safe (moves a pointer).
    fn take(&self) -> Option<Box<Incoming>> {
        let p = self.inbox.swap(ptr::null_mut(), Ordering::AcqRel);
        // SAFETY: as in `post`: the swap gave this side the only pointer.
        (!p.is_null()).then(|| unsafe { Box::from_raw(p) })
    }

    /// Hand a finished swap back, or keep it while the last one is not
    /// yet freed. Real-time safe (moves a pointer).
    fn retire(&self, done: Box<Incoming>) -> Result<(), Box<Incoming>> {
        let raw = Box::into_raw(done);
        match self.outbox.compare_exchange(
            ptr::null_mut(),
            raw,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => Ok(()),
            // SAFETY: the exchange failed, so `raw` is still only ours.
            Err(_) => Err(unsafe { Box::from_raw(raw) }),
        }
    }
}

impl Drop for Mail {
    fn drop(&mut self) {
        for slot in [&self.inbox, &self.outbox] {
            let p = slot.swap(ptr::null_mut(), Ordering::AcqRel);
            if !p.is_null() {
                // SAFETY: the mail is going away; nothing else holds it.
                drop(unsafe { Box::from_raw(p) });
            }
        }
    }
}

/// What a playing stage's live edits are checked against (control side).
#[derive(Debug)]
pub(crate) struct Target {
    load: TerminalLoad,
    /// The solver rate, Hz.
    rate: f64,
    /// The stage's bound in output units: the ceiling the chain's headroom
    /// was planned with.
    bound: f64,
    /// The deck last posted (or built).
    deck: Mutex<Deck>,
}

impl Target {
    pub(crate) fn new(deck: &Deck, load: TerminalLoad, rate: f64, bound: f64) -> Self {
        Self {
            load,
            rate,
            bound,
            deck: Mutex::new(deck.clone()),
        }
    }
}

/// The latch players in a mailbox hold: shared by none of the stages, so a
/// stage's latch never owns itself through its own mailbox.
fn detached() -> Arc<Latch> {
    static DETACHED: OnceLock<Arc<Latch>> = OnceLock::new();
    Arc::clone(DETACHED.get_or_init(|| Latch::new("", 1)))
}

/// Raised cosine from 0 at `pos = 0` to 1 at `pos = len`.
#[inline]
fn rise(pos: usize, len: usize) -> f64 {
    let t = pos.min(len) as f64 / len.max(1) as f64;
    0.5 - 0.5 * (PI * t).cos()
}

/// Smoothstep from 0 to 1 over `len` (the drive ramp).
#[inline]
fn ramp(pos: usize, len: usize) -> f64 {
    let t = pos.min(len) as f64 / len.max(1) as f64;
    t * t * (3.0 - 2.0 * t)
}

impl Player {
    /// A live swap is in progress (not yet faded in).
    #[inline]
    pub(crate) fn swapping(&self) -> bool {
        self.incoming
            .as_ref()
            .is_some_and(|i| i.phase != Phase::Done)
    }

    /// Tests: a newer revision waits in this channel's mailbox.
    #[cfg(test)]
    pub(crate) fn has_mail(&self) -> bool {
        self.latch
            .state
            .mail
            .get(self.channel)
            .is_some_and(Mail::waiting)
    }

    /// At a block boundary: retire a finished swap, then take the latest
    /// revision posted. Real-time safe.
    pub(crate) fn poll_live(&mut self) {
        let channel = self.channel;
        if channel >= self.latch.state.mail.len() {
            return;
        }
        if let Some(done) = self.incoming.take() {
            if done.phase != Phase::Done || !done.spare_done {
                self.incoming = Some(done);
                return;
            }
            if let Err(kept) = self.latch.state.mail[channel].retire(done) {
                self.incoming = Some(kept);
                return;
            }
        }
        if let Some(next) = self.latch.state.mail[channel].take() {
            self.install(next);
        }
    }

    /// Start the swap to `next` (module docs, "Swap").
    fn install(&mut self, mut next: Box<Incoming>) {
        let Some(player) = next.player.as_mut() else {
            next.phase = Phase::Done;
            next.spare_done = true;
            self.incoming = Some(next);
            return;
        };
        // The stage's latch replaces the detached one: a count, no free.
        player.latch = Arc::clone(&self.latch);
        player.channel = self.channel;
        player.seen_reset = self.latch.resets.load(Ordering::Acquire);
        if player.fault_marked() {
            // Values that latched on this device (a refused edit's restore):
            // the incoming revision stays silent and latches at its first
            // tick, with its channel's reason.
            player.mute = Some((0.0, 0));
        }
        let silent = self.mute.is_some() || self.latched();
        self.latch.state.mail[self.channel]
            .revision
            .store(next.revision, Ordering::Release);
        self.latch.state.mail[self.channel]
            .identity
            .store(player.identity, Ordering::Release);
        // The outgoing revision's reason goes with it: the edit clears the
        // latch for the incoming one (which a latched revision never mutes).
        self.latch.lanes[self.channel].store(0, Ordering::Relaxed);
        self.latch.state.installed_revision();
        let swap = if silent {
            self.swap_now(&mut next);
            next.phase = Phase::In(0);
            2
        } else if next.serial {
            next.phase = Phase::Out(0);
            2
        } else {
            next.phase = Phase::Warm(0);
            1
        };
        self.latch.state.mail[self.channel]
            .swap
            .store(swap, Ordering::Release);
        self.incoming = Some(next);
    }

    /// The incoming player takes this one's place; the outgoing one waits
    /// in `next` to retire, with a detached latch.
    fn swap_now(&mut self, next: &mut Incoming) {
        let Some(player) = next.player.as_mut() else {
            return;
        };
        std::mem::swap(self, &mut **player);
        let old = &mut **player;
        // The stage's counters continue across the swap.
        self.stats = old.stats;
        self.faults += old.faults;
        old.latch = detached();
    }

    /// Complete a swap in progress at once (a reset).
    pub(super) fn finish_swap(&mut self) {
        let Some(mut next) = self.incoming.take() else {
            return;
        };
        match next.phase {
            Phase::Warm(_) | Phase::Cross(_) | Phase::Out(_) => self.swap_now(&mut next),
            Phase::In(_) | Phase::Done => {}
        }
        next.phase = Phase::Done;
        self.latch.state.mail[self.channel]
            .swap
            .store(0, Ordering::Release);
        self.incoming = Some(next);
    }

    /// One tick during a swap (module docs, "Swap"). Real-time safe.
    pub(super) fn sample_swapping(&mut self, x: f64) -> (f64, Played) {
        let Some(mut next) = self.incoming.take() else {
            return self.play(x);
        };
        let ms = self.fade_len;
        let (out, phase) = match (next.phase, next.player.as_mut()) {
            (Phase::Warm(pos), Some(incoming)) => {
                let played = self.play(x);
                incoming.play(x * ramp(pos, RAMP_MS * ms));
                let phase = if pos + 1 >= WARM_MS * ms {
                    Phase::Cross(0)
                } else {
                    Phase::Warm(pos + 1)
                };
                (played, phase)
            }
            (Phase::Cross(pos), Some(incoming)) => {
                let (a, pa) = self.play(x);
                let (b, pb) = incoming.play(x);
                let w = rise(pos, CROSS_MS * ms);
                let y = a * (1.0 - w) + b * w;
                let played = if pa == Played::Solved { pb } else { pa };
                let phase = if pos + 1 >= CROSS_MS * ms {
                    self.swap_now(&mut next);
                    Phase::Done
                } else {
                    Phase::Cross(pos + 1)
                };
                ((y, played), phase)
            }
            (Phase::Out(pos), Some(_)) => {
                let (a, pa) = self.play(x);
                let len = OUT_MS * ms;
                let y = a * (1.0 - rise(pos, len));
                if pos + 1 >= len {
                    self.swap_now(&mut next);
                    ((y, pa), Phase::In(0))
                } else {
                    ((y, pa), Phase::Out(pos + 1))
                }
            }
            (Phase::In(pos), _) => {
                let len = IN_MS * ms;
                let (b, pb) = self.play(x * ramp(pos, RAMP_MS * ms));
                let y = b * rise(pos, len);
                let phase = if pos + 1 >= len {
                    Phase::Done
                } else {
                    Phase::In(pos + 1)
                };
                ((y, pb), phase)
            }
            // Nothing incoming (never posted so) or already done.
            _ => (self.play(x), Phase::Done),
        };
        next.phase = phase;
        if phase == Phase::Done {
            self.latch.state.mail[self.channel]
                .swap
                .store(0, Ordering::Release);
        }
        self.incoming = Some(next);
        out
    }

    /// The finished swap's line worker copy, waiting to replace the job's
    /// player (`None`: nothing to hand over now).
    pub(crate) fn spare_waiting(&mut self) -> Option<&mut Box<Player>> {
        let next = self
            .incoming
            .as_mut()
            .filter(|n| n.phase == Phase::Done && !n.spare_done)?;
        next.spare.as_mut()
    }

    /// The finished swap's spare needs no hand over (no line worker), or
    /// has been handed over.
    pub(crate) fn spare_handled(&mut self) {
        if let Some(next) = self.incoming.as_mut().filter(|n| n.phase == Phase::Done) {
            next.spare_done = true;
        }
    }

    /// Swap `spare` (this channel's new revision, from
    /// [`Self::spare_waiting`]) into this job player's place: the job
    /// plays the new revision on this player's latch and channel, and
    /// `spare` holds the job's old player, detached, to retire.
    /// Real-time safe.
    pub(crate) fn adopt_spare(&mut self, spare: &mut Box<Player>, latch: &Arc<Latch>) {
        spare.latch = Arc::clone(latch);
        spare.channel = self.channel;
        spare.seen_reset = self.seen_reset;
        if spare.fault_marked() {
            // As in `install`: silent until its first tick latches it.
            spare.mute = Some((0.0, 0));
        }
        std::mem::swap(self, &mut **spare);
        spare.latch = detached();
    }
}

/// Why a live edit cannot play live.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OfferError {
    /// Admission refused it at a playing stage's rate and load: the gate's
    /// diagnostic. The playing revision stays.
    Refused(String),
    /// Its ceiling is above the bound the chain was planned with: apply it
    /// by a rebuild.
    Rebuild(String),
}

/// A live edit posted: the revision and the stages (with their lanes) it
/// went to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Offered {
    pub revision: u64,
    pub stages: usize,
    pub lanes: usize,
}

/// The latches of `device`'s playing stages a live edit to `deck` goes
/// to: wired as `deck`, playing other values.
fn targets(device: &str, deck: &Deck) -> Vec<Arc<Latch>> {
    let wanted = format!("{deck:?}");
    playing()
        .into_iter()
        .filter(|latch| {
            latch.device == device
                && latch.live.as_ref().is_some_and(|t| {
                    let now = t.deck.lock().unwrap_or_else(|e| e.into_inner());
                    now.same_wiring(deck) && format!("{now:?}") != wanted
                })
        })
        .collect()
}

/// `device`'s playing stages a live edit to `deck` would go to, and
/// whether every one of them has its verdict kept (no admission would run).
pub fn reach(device: &str, deck: &Deck) -> (usize, bool) {
    let targets = targets(device, deck);
    let cached = targets.iter().all(|latch| {
        let t = latch.live.as_ref().expect("a target has its live state");
        kept(deck, &t.load, t.rate).is_some()
    });
    (targets.len(), cached)
}

/// Some playing stage of `device` wired as `deck` was not posted it (built
/// from older values after the offer, or never offered): the edit has not
/// reached every lane, so the caller rebuilds instead.
pub fn lagging(device: &str, deck: &Deck) -> bool {
    !targets(device, deck).is_empty()
}

/// Whether `deck` can play live on every one of `device`'s playing stages
/// wired as it: each one's verdict at its rate and load (admitting on a
/// miss) and its ceiling inside the stage's bound. Off the audio thread.
pub fn check(device: &str, deck: &Deck) -> Result<(), OfferError> {
    ready_for(&targets(device, deck), deck).map(drop)
}

/// The verdict at each target, or why one cannot take `deck` live.
fn ready_for(targets: &[Arc<Latch>], deck: &Deck) -> Result<Vec<Arc<Ready>>, OfferError> {
    let mut ready = Vec::with_capacity(targets.len());
    for latch in targets {
        let t = latch.live.as_ref().expect("a target has its live state");
        let r = verdict(deck, &t.load, t.rate).map_err(OfferError::Refused)?;
        let bound = r.ceiling / deck.output().peak_v;
        if bound > t.bound * (1.0 + 1e-9) {
            return Err(OfferError::Rebuild(format!(
                "the new values raise the output ceiling to {:.1} V, above the {:.1} V \
                 the playing chain was planned for",
                r.ceiling,
                t.bound * deck.output().peak_v
            )));
        }
        ready.push(r);
    }
    Ok(ready)
}

/// Post `deck` as live revision `revision` of `device` to each of its
/// playing stages wired as it (module docs, "Offer"), crossfading or
/// `serial`. Nothing is posted unless every stage admits it within its
/// bound. Revisions must rise across calls (a latch mutes by revision).
/// Off the audio thread: admits on a verdict miss.
pub fn offer(
    device: &str,
    deck: &Deck,
    serial: bool,
    revision: u64,
) -> Result<Offered, OfferError> {
    // The timing check priced one Expert plan, never a concurrent pair.
    let serial = serial || deck.expert();
    let targets = targets(device, deck);
    let ready = ready_for(&targets, deck)?;
    let mut lanes = 0;
    for (latch, ready) in targets.iter().zip(&ready) {
        let t = latch.live.as_ref().expect("a target has its live state");
        let fault = super::fault_of(device, ready.identity);
        let made = |channel: usize| {
            let mut p = Player::new(ready);
            p.latch = detached();
            p.channel = channel;
            p.revision = revision;
            p.fault = Some(Arc::clone(&fault));
            Box::new(p)
        };
        for (channel, mail) in latch.state.mail.iter().enumerate() {
            mail.post(Box::new(Incoming {
                revision,
                serial,
                player: Some(made(channel)),
                spare: Some(made(channel)),
                spare_done: false,
                phase: Phase::Done,
            }));
            lanes += 1;
        }
        *t.deck.lock().unwrap_or_else(|e| e.into_inner()) = deck.clone();
    }
    Ok(Offered {
        revision,
        stages: targets.len(),
        lanes,
    })
}

/// The extra advisory load of the crossfades in progress: each crossing
/// lane's second revision, as a fraction of real time (the CPU figure adds
/// it while they cross).
pub fn crossfade_load() -> f64 {
    playing()
        .iter()
        .filter_map(|latch| {
            let t = latch.live.as_ref()?;
            let crossing = latch
                .state
                .mail
                .iter()
                .filter(|m| m.swap() == Some(Swap::Crossfade))
                .count();
            if crossing == 0 {
                return None;
            }
            let size = t.deck.lock().unwrap_or_else(|e| e.into_inner()).size();
            let tick = advisory_tick_micros(size.ports, size.reactives, size.sources);
            Some(crossing as f64 * tick * t.rate * 1e-6)
        })
        .sum()
}

/// The advisory load one more revision of `deck` adds while it crosses at
/// solver rate `rate` on `channels` lanes, as a fraction of real time.
pub fn crossfade_cost(deck: &Deck, rate: f64, channels: usize) -> f64 {
    let size = deck.size();
    channels as f64 * advisory_tick_micros(size.ports, size.reactives, size.sources) * rate * 1e-6
}

/// The solver rates and lane counts of `device`'s playing stages a live
/// edit to `deck` would go to.
pub fn target_rates(device: &str, deck: &Deck) -> Vec<(f64, usize)> {
    targets(device, deck)
        .iter()
        .filter_map(|latch| Some((latch.live.as_ref()?.rate, latch.state.mail.len())))
        .collect()
}

/// Revisions posted to `device`'s lanes and replaced before they played.
pub fn dropped(device: &str) -> u64 {
    playing()
        .iter()
        .filter(|l| l.device == device)
        .flat_map(|l| l.state.mail.iter())
        .map(|m| m.dropped.load(Ordering::Relaxed))
        .sum()
}

/// Tests and benches: `channels` players of `ready` (the admitted `deck`
/// into `load` at solver rate `rate`) sharing one latch registered for
/// `device` under a heard chain, as a playing stage's lanes: [`offer`]
/// reaches them, and [`Player::block_boundary`] takes what it posts.
#[doc(hidden)]
pub fn bench_lanes(
    device: &str,
    deck: &Deck,
    ready: &Ready,
    load: TerminalLoad,
    channels: usize,
) -> Vec<Player> {
    let rate = ready.admitted.compiled.rate();
    let bound = ready.ceiling / deck.output().peak_v;
    let latch = Latch::playing(device, channels, deck, load, rate, bound);
    let counts = Arc::new(crate::harmonics::circuit::channel::CircuitCounts::default());
    super::register(&latch, &counts);
    (0..channels)
        .map(|c| {
            let mut p = Player::new(ready);
            p.share_latch(&latch, c);
            p.enlist();
            p
        })
        .collect()
}

/// Tests and benches: a stereo stage of `deck` for `device` into `load`
/// at output rate `rate` (Standard solver tier), registered under a heard
/// chain, its right channel on `pool`'s line worker job (blocks up to
/// `frames`): [`offer`] reaches it, and its blocks swap, hand the new
/// revision to the job and retire as playback does.
#[doc(hidden)]
pub fn bench_stage(
    device: &str,
    deck: &Deck,
    load: &audivane_protocol::LoadRef,
    rate: f64,
    pool: &Arc<crate::chain::workers::LanePool>,
    frames: usize,
) -> Result<crate::harmonics::circuit::CircuitStage, String> {
    use crate::harmonics::circuit::{CircuitStage, channel::CircuitCounts};
    let tier = audivane_protocol::CircuitSolverRate::Standard;
    let mut stage = CircuitStage::new_custom(device, deck, tier, load, rate, 2, None)?;
    stage.share_counts(&Arc::new(CircuitCounts::default()));
    stage.attach_independent_line_worker(pool, frames);
    Ok(stage)
}

impl Player {
    /// Tests and benches: a stage's block boundary for a lane outside a
    /// stage (no line worker): retire, take, hand nothing over.
    /// Real-time safe.
    #[doc(hidden)]
    pub fn block_boundary(&mut self) {
        self.poll_live();
        self.spare_handled();
    }
}

#[cfg(test)]
mod tests;

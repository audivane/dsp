//! Both endpoint families behind the audio thread's two slots: the Windows
//! endpoints ("DSP (Audivane)", "Direct (Audivane)", the kernel driver) and
//! the player outputs ("Audivane DSP", "Audivane Direct"). Four sources
//! feed one chain and one DAC, so one of them plays at a time.
//!
//! The rule is first come, first served: the source that became active
//! first plays (owns the DAC) and keeps it until it has been inactive for
//! [`LINGER_NS`], so a gap between tracks does not hand the DAC over. The
//! user can make another active source play instead (the Device page,
//! [`InputsPort::request`]); that source then owns the DAC under the same
//! rule. Every other active source is muted: consumed at its own nominal
//! rate and discarded, so its app keeps real time, and a muted player's
//! rate changes are acknowledged.
//!
//! The audio thread sees only the owner, in its slot (DSP or Direct); the
//! other slot looks idle. The owner's format `seq` carries the source
//! ([`encode`]), so a change of owner is a new stream to the audio thread,
//! and the slot's transport epoch moves only when the owner's own
//! transport does. Ownership changes only in `refresh_state` and
//! `maintain`, never between the audio thread's `state` and `exchange`.
//!
//! Real-time rules: only atomics and the families' own non-blocking calls;
//! no allocation, no locks, no logging.

use crate::endpoint::{EP_DIRECT, EndpointBackend, EpFormat, EpState, Exchange, RateSource};
use crate::system::DacParams;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering::*};

/// How long an owner keeps the DAC after it went inactive.
pub(crate) const LINGER_NS: u64 = 1_500_000_000;
/// The longest stretch one pacing step covers (a stalled loop does not
/// dump a burst into the muted sources).
const PACE_MAX_NS: u64 = 100_000_000;

/// Family index of the Windows endpoints, and of the player outputs.
const WIN: usize = 0;
const PLAYER: usize = 1;
/// Sources: `family * 2 + slot` (Windows DSP, Windows Direct, player DSP,
/// player Direct).
const SOURCES: usize = 4;

const SEQ_SHIFT: u32 = 56;
const SEQ_MASK: u64 = (1 << SEQ_SHIFT) - 1;

/// A source's stream `seq` as the audio thread sees it: the source in the
/// top byte, so the same family `seq` from another source is another
/// stream. 0: no source.
pub(crate) fn encode(src: Option<usize>, seq: u64) -> u64 {
    src.map_or(0, |s| ((s as u64 + 1) << SEQ_SHIFT) | (seq & SEQ_MASK))
}

/// The source and family `seq` of an encoded `seq`.
pub(crate) fn decode(seq: u64) -> Option<(usize, u64)> {
    let tag = (seq >> SEQ_SHIFT) as usize;
    (1..=SOURCES)
        .contains(&tag)
        .then(|| (tag - 1, seq & SEQ_MASK))
}

/// The status word ([`InputsPort::status`]).
const ACTIVE_MASK: u32 = 0xf;
const HEARD_SHIFT: u32 = 4;
const HEARD_MASK: u32 = 0x7 << HEARD_SHIFT;
/// The player outputs are up.
pub(crate) const STATUS_PLAYER: u32 = 1 << 8;

/// What the Device page shows and asks for, lock-free.
#[derive(Default)]
pub(crate) struct InputsPort {
    /// Bits 0 to 3: the active sources; bits 4 to 6: the source heard + 1
    /// (0: none); [`STATUS_PLAYER`].
    pub status: AtomicU32,
    /// The source the user wants to hear + 1 (0: none), taken by the
    /// audio thread.
    pub request: AtomicU32,
}

impl InputsPort {
    /// The source index of a slot and family (`player`).
    pub(crate) fn source(slot: usize, player: bool) -> usize {
        usize::from(player) * 2 + slot
    }

    /// Ask to hear `src` (applied when it is active).
    pub(crate) fn request(&self, src: usize) {
        self.request.store(src as u32 + 1, Release);
    }

    /// The active sources (slot, player, heard), in source order.
    pub(crate) fn inputs(&self) -> impl Iterator<Item = (usize, bool, bool)> {
        let word = self.status.load(Acquire);
        let heard = ((word & HEARD_MASK) >> HEARD_SHIFT) as usize;
        (0..SOURCES)
            .filter(move |s| word & (1 << s) != 0)
            .map(move |s| (s % 2, s / 2 == PLAYER, heard == s + 1))
    }

    pub(crate) fn player_outputs(&self) -> bool {
        self.status.load(Acquire) & STATUS_PLAYER != 0
    }
}

fn mono_ns() -> u64 {
    static BASE: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let base = *BASE.get_or_init(std::time::Instant::now);
    base.elapsed().as_nanos() as u64 + 1
}

/// The two families as the audio thread's one backend.
pub struct Composite<W: EndpointBackend, P: EndpointBackend> {
    win: Option<W>,
    player: Option<P>,
    owner: Option<usize>,
    /// When the owner went inactive (0: it is active).
    idle_since: u64,
    /// When each source became active (0: inactive).
    since: [u64; SOURCES],
    /// Each source's family transport epoch, last seen.
    seen_epoch: [u64; SOURCES],
    /// Per slot: moves when its owner's transport moved.
    epoch: [u64; 2],
    /// Per slot: the source the last exchange planned for it.
    routed: [Option<usize>; 2],
    pace_last: u64,
    pace_acc: [u64; SOURCES],
    inputs: Arc<InputsPort>,
    clock: fn() -> u64,
}

impl<W: EndpointBackend, P: EndpointBackend> Composite<W, P> {
    pub fn new(win: Option<W>, player: Option<P>) -> Self {
        Self::with_clock(win, player, mono_ns)
    }

    pub(crate) fn with_clock(win: Option<W>, player: Option<P>, clock: fn() -> u64) -> Self {
        let mut c = Self {
            win,
            player,
            owner: None,
            idle_since: 0,
            since: [0; SOURCES],
            seen_epoch: [0; SOURCES],
            epoch: [0; 2],
            routed: [None; 2],
            pace_last: 0,
            pace_acc: [0; SOURCES],
            inputs: Arc::default(),
            clock,
        };
        c.seen_epoch =
            std::array::from_fn(|s| c.fam(s / 2).map_or(0, |f| f.transport_epoch(s % 2)));
        c
    }

    fn fam(&self, f: usize) -> Option<&dyn EndpointBackend> {
        if f == WIN {
            self.win.as_ref().map(|w| w as &dyn EndpointBackend)
        } else {
            self.player.as_ref().map(|p| p as &dyn EndpointBackend)
        }
    }

    fn fam_mut(&mut self, f: usize) -> Option<&mut dyn EndpointBackend> {
        if f == WIN {
            self.win.as_mut().map(|w| w as &mut dyn EndpointBackend)
        } else {
            self.player.as_mut().map(|p| p as &mut dyn EndpointBackend)
        }
    }

    /// Both families' endpoints (an absent family is idle).
    fn states(&self) -> [[EpState; 2]; 2] {
        std::array::from_fn(|f| self.fam(f).map_or([EpState::default(); 2], |b| b.state()))
    }

    /// The owner when it plays in `slot`.
    fn owner_on(&self, slot: usize) -> Option<usize> {
        self.owner.filter(|&o| o % 2 == slot)
    }

    /// Decide who plays: the user's request, the owner while it is active
    /// or lingers, else the source active the longest. Publishes the
    /// status and acknowledges muted players' streams.
    fn arbitrate(&mut self) {
        let now = (self.clock)();
        let st = self.states();
        let active: [bool; SOURCES] = std::array::from_fn(|s| st[s / 2][s % 2].active());
        for (s, since) in self.since.iter_mut().enumerate() {
            if !active[s] {
                *since = 0;
            } else if *since == 0 {
                *since = now;
            }
        }
        let request = self.inputs.request.swap(0, AcqRel);
        if let Some(s) = (request as usize).checked_sub(1)
            && s < SOURCES
            && active[s]
        {
            self.owner = Some(s);
            self.idle_since = 0;
        }
        if let Some(o) = self.owner {
            if active[o] {
                self.idle_since = 0;
            } else {
                if self.idle_since == 0 {
                    self.idle_since = now;
                }
                if now.saturating_sub(self.idle_since) >= LINGER_NS {
                    self.owner = None;
                    self.idle_since = 0;
                }
            }
        }
        if self.owner.is_none() {
            // Ties (sources seen in the same look) go to players, then
            // Direct.
            self.owner = (0..SOURCES)
                .filter(|&s| active[s])
                .min_by_key(|&s| (self.since[s], SOURCES - s));
        }
        let mut word = active
            .iter()
            .enumerate()
            .fold(0, |w, (s, &a)| w | (u32::from(a) << s))
            & ACTIVE_MASK;
        if let Some(o) = self.owner.filter(|&o| active[o]) {
            word |= (o as u32 + 1) << HEARD_SHIFT;
        }
        if self.player.is_some() {
            word |= STATUS_PLAYER;
        }
        if self.inputs.status.load(Relaxed) != word {
            self.inputs.status.store(word, Release);
        }
        // A muted player's stream (and its live rate changes) goes on at
        // its rate: acknowledged, so it is not held up or reset.
        if let Some(p) = self.player.as_mut() {
            for (slot, e) in st[PLAYER].iter().enumerate() {
                let s = PLAYER * 2 + slot;
                if self.owner != Some(s) && e.running {
                    p.stream_started(slot, e.format.seq);
                }
            }
        }
    }

    /// Move a slot's epoch when the transport of the source it plays moved.
    fn sync_epochs(&mut self) {
        for s in 0..SOURCES {
            let Some(e) = self.fam(s / 2).map(|f| f.transport_epoch(s % 2)) else {
                continue;
            };
            if e != self.seen_epoch[s] {
                self.seen_epoch[s] = e;
                let slot = s % 2;
                if self.owner == Some(s) || self.routed[slot] == Some(s) {
                    self.epoch[slot] = self.epoch[slot].wrapping_add(1);
                }
            }
        }
    }

    /// Frames each muted source gives up since the last pacing step, at
    /// its own rate. Sources in `fed` are the audio thread's.
    fn pace(&mut self, st: &[[EpState; 2]; 2], fed: [bool; SOURCES]) -> [usize; SOURCES] {
        let now = (self.clock)();
        let dt = if self.pace_last == 0 {
            0
        } else {
            now.saturating_sub(self.pace_last).min(PACE_MAX_NS)
        };
        self.pace_last = now;
        std::array::from_fn(|s| {
            let e = st[s / 2][s % 2];
            if self.owner == Some(s) || fed[s] || !e.active() || self.fam(s / 2).is_none() {
                self.pace_acc[s] = 0;
                return 0;
            }
            let total = self.pace_acc[s] + dt * u64::from(e.format.rate);
            self.pace_acc[s] = total % 1_000_000_000;
            (total / 1_000_000_000) as usize
        })
    }
}

impl<W: EndpointBackend, P: EndpointBackend> EndpointBackend for Composite<W, P> {
    fn state(&self) -> [EpState; 2] {
        let st = self.states();
        std::array::from_fn(|slot| match self.owner_on(slot) {
            Some(o) => {
                let mut e = st[o / 2][slot];
                e.format.seq = encode(Some(o), e.format.seq);
                e
            }
            None => EpState {
                format: EpFormat {
                    rate: crate::endpoint::IDLE_RATE.load(Relaxed),
                    channels: 2,
                    seq: 0,
                },
                running: false,
                readable: 0,
            },
        })
    }

    fn clock(&mut self, period: Option<DacParams>) {
        for f in [WIN, PLAYER] {
            if let Some(b) = self.fam_mut(f) {
                b.clock(period);
            }
        }
    }

    fn refresh_state(&mut self) {
        for f in [WIN, PLAYER] {
            if let Some(b) = self.fam_mut(f) {
                b.refresh_state();
            }
        }
        self.arbitrate();
        self.sync_epochs();
    }

    fn prepare_reopen(&mut self, reopen: u64, inhibit: &Arc<AtomicUsize>) {
        if let Some(w) = self.win.as_mut() {
            w.prepare_reopen(reopen, inhibit);
        }
    }

    fn begin_open(&mut self, reopen: u64) {
        if let Some(w) = self.win.as_mut() {
            w.begin_open(reopen);
        }
    }

    fn end_open(&mut self) {
        if let Some(w) = self.win.as_mut() {
            w.end_open();
        }
    }

    fn maintain(&mut self, heartbeat: bool) {
        for f in [WIN, PLAYER] {
            if let Some(b) = self.fam_mut(f) {
                b.maintain(heartbeat);
            }
        }
        self.arbitrate();
        self.sync_epochs();
        if !heartbeat {
            return;
        }
        // Muted sources keep real time while the audio thread plays
        // nothing (an idle or lingering owner, no device).
        let st = self.states();
        let shares = self.pace(&st, [false; SOURCES]);
        for f in [WIN, PLAYER] {
            let want = [shares[f * 2], shares[f * 2 + 1]];
            if want == [0, 0] {
                continue;
            }
            let Some(b) = self.fam_mut(f) else {
                continue;
            };
            if b.reopen_slot_pending() {
                continue;
            }
            // Positions of the other endpoint hold (the kernel's heartbeat
            // value); the player output reads 0 as nothing in flight.
            let hold = if f == WIN { i64::MAX } else { 0 };
            b.exchange(&Exchange {
                want,
                seq: st[f].map(|e| e.format.seq),
                in_flight: std::array::from_fn(|ep| if want[ep] > 0 { 0 } else { hold }),
                ..Exchange::default()
            });
        }
        self.sync_epochs();
    }

    fn reopen_slot_pending(&self) -> bool {
        self.win.as_ref().is_some_and(|w| w.reopen_slot_pending())
    }

    fn ready(&self, slot: usize) -> bool {
        self.owner_on(slot)
            .and_then(|o| self.fam(o / 2))
            .is_none_or(|f| f.ready(slot))
    }

    fn input_pending(&self, slot: usize) -> bool {
        self.owner_on(slot)
            .and_then(|o| self.fam(o / 2))
            .is_some_and(|f| f.input_pending(slot))
    }

    fn transport_epoch(&self, slot: usize) -> u64 {
        self.epoch[slot]
    }

    fn underfed(&self, slot: usize) -> bool {
        self.owner_on(slot)
            .and_then(|o| self.fam(o / 2))
            .is_some_and(|f| f.underfed(slot))
    }

    fn ending(&self, slot: usize) -> bool {
        self.owner_on(slot)
            .and_then(|o| self.fam(o / 2))
            .is_some_and(|f| f.ending(slot))
    }

    fn direct_pcm32(&self) -> bool {
        self.owner_on(EP_DIRECT)
            .and_then(|o| self.fam(o / 2))
            .is_some_and(|f| f.direct_pcm32())
    }

    fn dac_lost(&mut self) {
        for f in [WIN, PLAYER] {
            if let Some(b) = self.fam_mut(f) {
                b.dac_lost();
            }
        }
    }

    fn stream_refused(&mut self, slot: usize, seq: u64) {
        if let Some((s, under)) = decode(seq)
            && s % 2 == slot
            && let Some(b) = self.fam_mut(s / 2)
        {
            b.stream_refused(slot, under);
        }
    }

    fn stream_started(&mut self, slot: usize, seq: u64) {
        if let Some((s, under)) = decode(seq)
            && s % 2 == slot
            && let Some(b) = self.fam_mut(s / 2)
        {
            b.stream_started(slot, under);
        }
    }

    /// Player Direct plays native rates only; Windows Direct follows the
    /// user's conversion setting. Without the Windows endpoints, only
    /// players can play Direct.
    fn direct_native_only(&self) -> bool {
        self.owner_on(EP_DIRECT)
            .map_or(self.win.is_none(), |o| o / 2 == PLAYER)
    }

    fn set_rate_source(&mut self, rates: RateSource) {
        if let Some(p) = self.player.as_mut() {
            p.set_rate_source(rates);
        }
    }

    fn set_volume_port(&mut self, port: crate::driver::SinkVolumePort) {
        self.inputs = Arc::clone(&port.inputs);
        if self.player.is_some() {
            self.inputs.status.fetch_or(STATUS_PLAYER, AcqRel);
        }
        match self.win.as_mut() {
            Some(w) => w.set_volume_port(port.clone()),
            #[cfg(windows)]
            None => port.endpoint_connection(
                false,
                None,
                audivane_protocol::ipc::WindowsDriverState::NotInstalled,
            ),
            #[cfg(not(windows))]
            None => {}
        }
        if let Some(p) = self.player.as_mut() {
            p.set_volume_port(port);
        }
    }

    fn exchange(&mut self, x: &Exchange) -> [usize; 2] {
        let st = self.states();
        let mut xs = [0, 1].map(|f| Exchange {
            seq: st[f].map(|e| e.format.seq),
            qpc_ns: x.qpc_ns,
            io_deadline: x.io_deadline,
            ..Exchange::default()
        });
        let mut fed = [false; SOURCES];
        let mut routed = [None; 2];
        for slot in 0..2 {
            let Some((s, under)) = decode(x.seq[slot]) else {
                continue;
            };
            if s % 2 != slot || self.fam(s / 2).is_none() {
                continue;
            }
            let f = &mut xs[s / 2];
            f.want[slot] = x.want[slot];
            f.keep[slot] = x.keep[slot];
            f.seq[slot] = under;
            f.in_flight[slot] = x.in_flight[slot];
            fed[s] = true;
            routed[slot] = Some(s);
        }
        let shares = self.pace(&st, fed);
        for (s, &n) in shares.iter().enumerate() {
            if n > 0 {
                xs[s / 2].want[s % 2] = n;
            }
        }
        let got: [[usize; 2]; 2] =
            std::array::from_fn(|f| self.fam_mut(f).map_or([0; 2], |b| b.exchange(&xs[f])));
        self.routed = routed;
        self.sync_epochs();
        std::array::from_fn(|slot| routed[slot].map_or(0, |s| got[s / 2][slot]))
    }

    fn take(&mut self, slot: usize, dst: &mut [f32]) -> usize {
        match self.routed[slot] {
            Some(s) => self.fam_mut(s / 2).map_or(0, |b| b.take(slot, dst)),
            None => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoint::EP_DSP;
    use std::cell::Cell;

    thread_local! {
        static NOW: Cell<u64> = const { Cell::new(1) };
    }

    fn now() -> u64 {
        NOW.with(Cell::get)
    }

    fn advance_ms(ms: u64) {
        NOW.with(|n| n.set(n.get() + ms * 1_000_000));
    }

    /// A family whose endpoints the test sets; records every exchange.
    #[derive(Default)]
    struct Fake {
        st: [EpState; 2],
        epoch: [u64; 2],
        exchanges: Vec<Exchange>,
        started: Vec<(usize, u64)>,
        refused: Vec<(usize, u64)>,
        taken: [usize; 2],
    }

    impl Fake {
        fn play(&mut self, ep: usize, rate: u32, seq: u64) {
            self.st[ep] = EpState {
                format: EpFormat {
                    rate,
                    channels: 2,
                    seq,
                },
                running: true,
                readable: 10_000,
            };
        }

        fn stop(&mut self, ep: usize) {
            self.st[ep].running = false;
            self.st[ep].readable = 0;
        }
    }

    impl EndpointBackend for Fake {
        fn state(&self) -> [EpState; 2] {
            self.st
        }
        fn transport_epoch(&self, ep: usize) -> u64 {
            self.epoch[ep]
        }
        fn stream_started(&mut self, ep: usize, seq: u64) {
            self.started.push((ep, seq));
        }
        fn stream_refused(&mut self, ep: usize, seq: u64) {
            self.refused.push((ep, seq));
        }
        fn exchange(&mut self, x: &Exchange) -> [usize; 2] {
            self.exchanges.push(*x);
            std::array::from_fn(|ep| {
                if x.seq[ep] != self.st[ep].format.seq {
                    return 0;
                }
                let n = x.want[ep].min(self.st[ep].readable);
                if x.keep[ep] {
                    self.taken[ep] = n;
                }
                n
            })
        }
        fn take(&mut self, ep: usize, dst: &mut [f32]) -> usize {
            let n = std::mem::take(&mut self.taken[ep]).min(dst.len() / 2);
            dst[..n * 2].fill(ep as f32 + 1.0);
            n
        }
    }

    type C = Composite<Fake, Fake>;

    fn both() -> C {
        NOW.with(|n| n.set(1));
        Composite::with_clock(Some(Fake::default()), Some(Fake::default()), now)
    }

    fn win(c: &mut C) -> &mut Fake {
        c.win.as_mut().unwrap()
    }

    fn player(c: &mut C) -> &mut Fake {
        c.player.as_mut().unwrap()
    }

    /// The slot that plays and the source behind it.
    fn heard(c: &C) -> Option<(usize, usize)> {
        let st = c.state();
        (0..2)
            .find(|&slot| st[slot].active())
            .map(|slot| (slot, decode(st[slot].format.seq).unwrap().0))
    }

    #[test]
    fn the_first_active_source_plays_and_keeps_the_dac() {
        let mut c = both();
        win(&mut c).play(EP_DSP, 48_000, 3);
        c.refresh_state();
        assert_eq!(heard(&c), Some((EP_DSP, 0)));
        // A player starting later is muted, even on Direct.
        advance_ms(10);
        player(&mut c).play(EP_DIRECT, 96_000, 7);
        c.refresh_state();
        assert_eq!(heard(&c), Some((EP_DSP, 0)));
        assert!(!c.state()[EP_DIRECT].active());
        let inputs: Vec<_> = c.inputs.inputs().collect();
        assert_eq!(
            inputs,
            vec![(EP_DSP, false, true), (EP_DIRECT, true, false)]
        );
        // Windows Direct does not take over Windows DSP either.
        win(&mut c).play(EP_DIRECT, 44_100, 1);
        c.refresh_state();
        assert_eq!(heard(&c), Some((EP_DSP, 0)));
    }

    #[test]
    fn the_owner_lingers_then_the_longest_waiting_source_plays() {
        let mut c = both();
        player(&mut c).play(EP_DSP, 44_100, 1);
        c.refresh_state();
        advance_ms(5);
        win(&mut c).play(EP_DSP, 48_000, 2);
        c.refresh_state();
        advance_ms(5);
        player(&mut c).play(EP_DIRECT, 96_000, 3);
        c.refresh_state();
        assert_eq!(heard(&c), Some((EP_DSP, 2)));
        // Between tracks: nothing plays, nobody else takes over.
        player(&mut c).stop(EP_DSP);
        c.refresh_state();
        assert_eq!(heard(&c), None);
        advance_ms(1_400);
        c.refresh_state();
        assert_eq!(heard(&c), None);
        // The next track within the linger keeps the DAC.
        player(&mut c).play(EP_DSP, 44_100, 4);
        c.refresh_state();
        assert_eq!(heard(&c), Some((EP_DSP, 2)));
        player(&mut c).stop(EP_DSP);
        c.refresh_state();
        advance_ms(1_500);
        c.refresh_state();
        // Windows DSP waited longest.
        assert_eq!(heard(&c), Some((EP_DSP, 0)));
    }

    #[test]
    fn the_user_can_play_a_muted_source_until_it_stops() {
        let mut c = both();
        win(&mut c).play(EP_DSP, 48_000, 1);
        c.refresh_state();
        advance_ms(5);
        player(&mut c).play(EP_DIRECT, 88_200, 9);
        c.refresh_state();
        // A request for an inactive source does nothing.
        c.inputs.request(InputsPort::source(EP_DSP, true));
        c.refresh_state();
        assert_eq!(heard(&c), Some((EP_DSP, 0)));
        c.inputs.request(InputsPort::source(EP_DIRECT, true));
        c.refresh_state();
        assert_eq!(heard(&c), Some((EP_DIRECT, 3)));
        assert!(!c.state()[EP_DSP].active());
        assert_eq!(c.request_word(), 0);
        player(&mut c).stop(EP_DIRECT);
        c.refresh_state();
        advance_ms(1_500);
        c.refresh_state();
        assert_eq!(heard(&c), Some((EP_DSP, 0)));
    }

    impl C {
        fn request_word(&self) -> u32 {
            self.inputs.request.load(Relaxed)
        }
    }

    #[test]
    fn the_owner_is_fed_and_muted_sources_keep_real_time() {
        let mut c = both();
        player(&mut c).play(EP_DIRECT, 96_000, 5);
        c.refresh_state();
        advance_ms(1);
        win(&mut c).play(EP_DSP, 48_000, 8);
        win(&mut c).play(EP_DIRECT, 44_100, 2);
        c.refresh_state();
        let st = c.state();
        let mut x = Exchange {
            seq: st.map(|e| e.format.seq),
            qpc_ns: 77,
            ..Exchange::default()
        };
        x.want[EP_DIRECT] = 480;
        x.keep[EP_DIRECT] = true;
        x.in_flight[EP_DIRECT] = 33;
        // The first exchange starts the pacing clock.
        assert_eq!(c.exchange(&x), [0, 480]);
        advance_ms(10);
        assert_eq!(c.exchange(&x), [0, 480]);
        let p = player(&mut c).exchanges.last().copied().unwrap();
        assert_eq!(
            (p.want, p.keep, p.seq[EP_DIRECT]),
            ([0, 480], [false, true], 5)
        );
        assert_eq!((p.in_flight[EP_DIRECT], p.qpc_ns), (33, 77));
        // Windows sources discard 10 ms at their own rates.
        let w = win(&mut c).exchanges.last().copied().unwrap();
        assert_eq!((w.want, w.keep, w.seq), ([480, 441], [false; 2], [8, 2]));
        let mut buf = [0.0f32; 2048];
        assert_eq!(c.take(EP_DIRECT, &mut buf), 480);
        assert_eq!(buf[0], 2.0);
        assert_eq!(c.take(EP_DSP, &mut buf), 0);
    }

    #[test]
    fn muted_sources_are_paced_while_nothing_plays() {
        let mut c = both();
        player(&mut c).play(EP_DSP, 44_100, 1);
        c.refresh_state();
        advance_ms(1);
        win(&mut c).play(EP_DSP, 48_000, 4);
        c.maintain(true);
        advance_ms(20);
        c.maintain(true);
        let w = win(&mut c).exchanges.last().copied().unwrap();
        assert_eq!((w.want, w.in_flight), ([960, 0], [0, i64::MAX]));
        assert!(player(&mut c).exchanges.is_empty());
        // No heartbeat (a planned reopen): nothing is exchanged.
        let n = win(&mut c).exchanges.len();
        advance_ms(20);
        c.maintain(false);
        assert_eq!(win(&mut c).exchanges.len(), n);
    }

    #[test]
    fn a_stale_plan_takes_nothing_and_a_switch_is_a_new_stream() {
        let mut c = both();
        win(&mut c).play(EP_DSP, 48_000, 3);
        c.refresh_state();
        let old = c.state()[EP_DSP].format.seq;
        advance_ms(1);
        player(&mut c).play(EP_DSP, 48_000, 3);
        c.refresh_state();
        c.inputs.request(InputsPort::source(EP_DSP, true));
        c.refresh_state();
        let new = c.state()[EP_DSP].format.seq;
        // Same family seq and rate, another source: another stream.
        assert_ne!(old, new);
        assert_eq!(decode(new), Some((2, 3)));
        // A plan for the old owner still reaches its family (a reopen's
        // fade takes the outgoing stream's frames).
        let mut x = Exchange {
            seq: [old, 0],
            ..Exchange::default()
        };
        x.want[EP_DSP] = 64;
        x.keep[EP_DSP] = true;
        assert_eq!(c.exchange(&x), [64, 0]);
        assert_eq!(win(&mut c).exchanges.last().unwrap().want[EP_DSP], 64);
        assert_eq!(player(&mut c).exchanges.last().unwrap().want[EP_DSP], 0);
        // A seq naming no source takes nothing.
        x.seq = [12, 0];
        assert_eq!(c.exchange(&x), [0, 0]);
    }

    #[test]
    fn epochs_follow_the_owners_transport_only() {
        let mut c = both();
        player(&mut c).play(EP_DSP, 48_000, 1);
        c.refresh_state();
        advance_ms(1);
        win(&mut c).play(EP_DSP, 48_000, 1);
        c.refresh_state();
        // The muted Windows endpoints lose their transport: no gap.
        win(&mut c).epoch = [1, 1];
        c.refresh_state();
        assert_eq!(c.transport_epoch(EP_DSP), 0);
        player(&mut c).epoch[EP_DSP] = 1;
        c.refresh_state();
        assert_eq!(c.transport_epoch(EP_DSP), 1);
    }

    #[test]
    fn kernel_loss_while_a_player_plays_and_player_only() {
        let mut c = both();
        player(&mut c).play(EP_DIRECT, 192_000, 2);
        win(&mut c).play(EP_DSP, 48_000, 1);
        c.refresh_state();
        assert_eq!(heard(&c), Some((EP_DIRECT, 3)));
        // The kernel endpoints vanish: the player plays on.
        win(&mut c).stop(EP_DSP);
        win(&mut c).epoch = [5, 5];
        c.refresh_state();
        assert_eq!(heard(&c), Some((EP_DIRECT, 3)));
        assert_eq!(c.transport_epoch(EP_DIRECT), 0);
        assert!(c.direct_native_only());

        NOW.with(|n| n.set(1));
        let mut p: C = Composite::with_clock(None, Some(Fake::default()), now);
        assert!(p.direct_native_only());
        player(&mut p).play(EP_DSP, 44_100, 1);
        p.refresh_state();
        assert_eq!(heard(&p), Some((EP_DSP, 2)));
        assert!(p.inputs.player_outputs());
    }

    #[test]
    fn verdicts_reach_the_right_family_and_muted_players_are_acknowledged() {
        let mut c = both();
        win(&mut c).play(EP_DIRECT, 48_000, 6);
        c.refresh_state();
        assert!(!c.direct_native_only());
        advance_ms(1);
        player(&mut c).play(EP_DIRECT, 176_400, 11);
        c.refresh_state();
        assert!(player(&mut c).started.contains(&(EP_DIRECT, 11)));
        let seq = c.state()[EP_DIRECT].format.seq;
        c.stream_refused(EP_DIRECT, seq);
        assert_eq!(win(&mut c).refused, vec![(EP_DIRECT, 6)]);
        c.stream_started(EP_DIRECT, seq);
        assert_eq!(win(&mut c).started, vec![(EP_DIRECT, 6)]);
        assert!(player(&mut c).refused.is_empty());
    }
}

//! Queues and fade durations for follower chain swaps.

use crate::engine::processor::ActiveChain;
use std::f64::consts::PI;

pub(super) const SWAP_CROSSFADE_MS: f64 = 10.0;
pub(super) const SWAP_FADE_HALF_MS: f64 = 5.0;

// ---------------------------------------------------------------------------
// The follower's audio path.

/// The device open and the requested chain used for one build.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlaybackIdentity {
    pub open: u32,
    pub config: u32,
}

impl PlaybackIdentity {
    pub(super) fn from_bits(bits: u64) -> Self {
        Self {
            open: (bits >> 32) as u32,
            config: bits as u32,
        }
    }

    pub fn bits(self) -> u64 {
        (u64::from(self.open) << 32) | u64::from(self.config)
    }
}

/// A build for one open and one generation of the follower's chain.
pub struct OfferedChain {
    pub(super) chain: ActiveChain,
    pub(super) identity: PlaybackIdentity,
}

impl OfferedChain {
    /// Prepare a tagged offer for the control side's queue.
    pub fn new(chain: ActiveChain, identity: PlaybackIdentity) -> Self {
        Self { chain, identity }
    }
}

/// The queues a follower's chains come and go by: new chains from the
/// control side, the old ones back to it (never dropped on the audio path).
pub struct ChainSwaps {
    pub incoming: rtrb::Consumer<OfferedChain>,
    pub retired: rtrb::Producer<ActiveChain>,
}

/// The control side's ends of [`ChainSwaps`].
pub struct ChainSwapHost {
    pub incoming: rtrb::Producer<OfferedChain>,
    pub retired: rtrb::Consumer<ActiveChain>,
    /// The newest chain built that the queue had no room for: it goes in
    /// at the next [`ChainSwapHost::reap`] (a newer one replaces it, the
    /// older dropped here), so the last edit always lands.
    pending: Option<OfferedChain>,
    /// Lanes still owned by workers. Off the RT queue so a stall does not
    /// prevent later edits or unrelated chains from being recycled.
    in_flight: Vec<ActiveChain>,
}

impl ChainSwapHost {
    /// Drop the chains handed back; queue a pending one.
    pub fn reap(&mut self) {
        self.in_flight.retain(ActiveChain::follower_worker_pending);
        while let Ok(chain) = self.retired.pop() {
            if chain.follower_worker_pending() {
                self.in_flight.push(chain);
            }
        }
        if let Some(c) = self.pending.take()
            && let Err(rtrb::PushError::Full(c)) = self.incoming.push(c)
        {
            self.pending = Some(c);
        }
    }

    pub(super) fn keep_in_flight(&mut self, parked: &mut Vec<ActiveChain>) {
        self.reap();
        parked.append(&mut self.in_flight);
    }

    /// A chain built for the follower: queued, or pending (the newest
    /// only) while the queue is full.
    pub(super) fn offer(&mut self, chain: ActiveChain, identity: PlaybackIdentity) {
        drop(self.pending.replace(OfferedChain::new(chain, identity)));
        self.reap();
    }
}

/// How many new chains a follower's queue holds (the control side keeps
/// the newest beyond it pending).
pub(super) const CHAIN_QUEUE: usize = 2;

/// A pair of chain queues.
pub fn chain_swaps() -> (ChainSwapHost, ChainSwaps) {
    let (in_tx, in_rx) = rtrb::RingBuffer::new(CHAIN_QUEUE);
    let (out_tx, out_rx) = rtrb::RingBuffer::new(4);
    (
        ChainSwapHost {
            incoming: in_tx,
            retired: out_rx,
            pending: None,
            in_flight: Vec::new(),
        },
        ChainSwaps {
            incoming: in_rx,
            retired: out_tx,
        },
    )
}

/// The raised cosine from 0 to 1 at frame `pos` of `len`.
pub(super) fn rise(pos: usize, len: usize) -> f64 {
    let t = (pos as f64 + 0.5) / len.max(1) as f64;
    0.5 - 0.5 * (PI * t.min(1.0)).cos()
}

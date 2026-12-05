//! The volume target the RT processor plays at, and the seqlock it is
//! published through.

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

/// Target volume/balance/mute parameters published lock-free from control/engine
/// threads to the RT processor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VolumeTarget {
    /// The digital gain of the Direct path and of a chain's end without
    /// Harmonics: the knob plus any digital trim, dB.
    pub volume_db: f64,
    pub balance_db: f64,
    pub muted: bool,
    /// The knob alone, dB: what a chain's Harmonics stage applies at its
    /// volume point (the chain's end then takes `volume_db - knob_db`).
    pub knob_db: f64,
}

impl Default for VolumeTarget {
    fn default() -> Self {
        Self {
            volume_db: 0.0,
            balance_db: 0.0,
            muted: false,
            knob_db: 0.0,
        }
    }
}

/// Wait-free single-writer, RT-safe seqlock for [`VolumeTarget`].
///
/// The RT reader never allocates, blocks, or spins unboundedly: if a concurrent
/// write is observed in progress, it skips reading and picks up the update on
/// the next cycle.
#[derive(Debug)]
pub struct SharedVolume {
    seq: AtomicU64,
    volume_bits: AtomicU64,
    balance_bits: AtomicU64,
    knob_bits: AtomicU64,
    flags: AtomicU8,
}

impl Default for SharedVolume {
    fn default() -> Self {
        Self::new(VolumeTarget::default())
    }
}

impl SharedVolume {
    const FLAG_MUTED: u8 = 1 << 0;

    pub fn new(initial: VolumeTarget) -> Self {
        let flags = Self::encode_flags(initial);
        Self {
            // Start at even generation 2 so a fresh RT processor with volume_gen = 0
            // always synchronizes once on startup.
            seq: AtomicU64::new(2),
            volume_bits: AtomicU64::new(initial.volume_db.to_bits()),
            balance_bits: AtomicU64::new(initial.balance_db.to_bits()),
            knob_bits: AtomicU64::new(initial.knob_db.to_bits()),
            flags: AtomicU8::new(flags),
        }
    }

    #[inline]
    fn encode_flags(t: VolumeTarget) -> u8 {
        u8::from(t.muted)
    }

    /// Publish a new [`VolumeTarget`] from a non-RT serialized writer (e.g. under
    /// `BuilderState` lock).
    pub fn store(&self, target: VolumeTarget) {
        let g = self.seq.load(Ordering::Relaxed);
        let odd = g.wrapping_add(1) | 1;
        self.seq.store(odd, Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Release);
        self.volume_bits
            .store(target.volume_db.to_bits(), Ordering::Relaxed);
        self.balance_bits
            .store(target.balance_db.to_bits(), Ordering::Relaxed);
        self.knob_bits
            .store(target.knob_db.to_bits(), Ordering::Relaxed);
        self.flags
            .store(Self::encode_flags(target), Ordering::Relaxed);
        self.seq.store(odd.wrapping_add(1), Ordering::Release);
    }

    /// Read a newly published [`VolumeTarget`] without blocking on the RT thread.
    #[inline]
    pub fn read_if_changed(&self, last_gen: &mut u64) -> Option<VolumeTarget> {
        for _ in 0..2 {
            let g1 = self.seq.load(Ordering::Acquire);
            if g1 == *last_gen {
                return None;
            }
            if (g1 & 1) == 1 {
                std::hint::spin_loop();
                continue;
            }
            let volume_db = f64::from_bits(self.volume_bits.load(Ordering::Relaxed));
            let balance_db = f64::from_bits(self.balance_bits.load(Ordering::Relaxed));
            let knob_db = f64::from_bits(self.knob_bits.load(Ordering::Relaxed));
            let flags = self.flags.load(Ordering::Relaxed);
            std::sync::atomic::fence(Ordering::Acquire);
            let g2 = self.seq.load(Ordering::Acquire);
            if g1 == g2 {
                *last_gen = g1;
                return Some(VolumeTarget {
                    volume_db,
                    balance_db,
                    muted: flags & Self::FLAG_MUTED != 0,
                    knob_db,
                });
            }
        }
        None
    }
}

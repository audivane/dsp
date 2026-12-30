//! The control side's handles on a running follower: its trim, lateness,
//! level, period, and what its loop learnt about the pair.

use super::status::LevelWord;
use crate::engine::measure::MeasureSlot;
use audivane_dsp_core::time::drift::{BiasTracker, DriftLoop};
use audivane_protocol::ipc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// The trim's range, ms.
pub const MAX_TRIM_MS: f64 = 50.0;
/// The most a follower plays late when the master's alignment is at its
/// cap, ms: the tee ring holds that much on top of the alignment at the
/// highest graph rate.
pub const MAX_LAG_MS: f64 = crate::engine::tee::MAX_LAG_MS;

/// What the control side sets on a running follower.
#[derive(Debug)]
pub struct FollowerControls {
    trim_ms: AtomicU64,
    /// Its lateness beyond the trim when the master's alignment is at its
    /// cap (it plays unaligned), ms.
    lag_ms: AtomicU64,
    /// Its level state in one word ([`LevelWord`]): its own volume and,
    /// while it follows, its offset to the master's level. One load reads
    /// both, so the audio thread never pairs one's new value with the
    /// other's old one (an untick heard for a block at the old level).
    level: AtomicU64,
    enabled: AtomicBool,
    stop: AtomicBool,
    keep_dac_awake: AtomicBool,
    /// Shared with the host so a removed and re-added follower stays yielded.
    yielded: Arc<AtomicBool>,
    /// Its path is padded to the master's chain latency
    /// ([`TeeShared::master_chain_graph`](crate::engine::tee::TeeShared::master_chain_graph)); set by [`FollowerHost`](super::FollowerHost).
    compensate: AtomicBool,
    /// Reopen the device (its config wants another ratio).
    reopen: AtomicBool,
    /// Its device period, ms (`f64` bits; `NaN`: the default), read at
    /// each open.
    period_ms: AtomicU64,
    /// Measurement jobs for this follower (`measure_play`).
    measure: Arc<MeasureSlot>,
    /// What its loop has learnt about it with the current master, per
    /// device rate family (48 and 44.1 kHz: a DAC may have a crystal for
    /// each): the last locked rate state (ε, `NaN` before any) and both
    /// devices' short-window reading bias (RMS, seconds). A (re)open starts
    /// from it; [`FollowerHost`](super::FollowerHost) keeps it per pair, on disk.
    memory: [[AtomicU64; 3]; 2],
    /// Bumped when the memory is replaced (another master): the loop
    /// starts again from the new pair's.
    pub(super) pair_gen: AtomicU64,
}

/// What a follower's loop learnt about a master and follower pair at one
/// rate family.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ClockMemory {
    /// The follower's clock against the master's, ε units (`None`: never
    /// locked).
    pub eps: Option<f64>,
    /// The master's and the follower's short-window reading bias, RMS,
    /// seconds.
    pub master_bias_s: f64,
    pub follower_bias_s: f64,
}

/// A tracker's short-window bias RMS, seconds, where it is known (0: not).
pub(super) fn known_rms(t: &BiasTracker) -> f64 {
    if t.rms_known() { t.rms_s() } else { 0.0 }
}

/// Start a loop from what is remembered of its pair: placed from its first
/// readings at the remembered rate, or at the nominal one for a pair never
/// seen (heard at once either way).
pub(super) fn seed_loop(lp: &mut DriftLoop, mem: ClockMemory) {
    match mem.eps {
        Some(eps) => lp.seed(eps),
        None => lp.seed_nominal(),
    }
}

/// The rate family of a device rate: 0 for multiples of 8 kHz, 1 for
/// those of 11.025 kHz.
pub(super) fn rate_family(rate: u32) -> usize {
    usize::from(!rate.is_multiple_of(8000) && rate.is_multiple_of(11_025))
}

impl FollowerControls {
    pub fn new(trim_ms: f64, volume_db: f64) -> Self {
        Self {
            trim_ms: AtomicU64::new(f64::to_bits(trim_ms)),
            lag_ms: AtomicU64::new(f64::to_bits(0.0)),
            level: AtomicU64::new(LevelWord::new(volume_db, None).0),
            enabled: AtomicBool::new(true),
            stop: AtomicBool::new(false),
            keep_dac_awake: AtomicBool::new(false),
            yielded: Arc::new(AtomicBool::new(false)),
            compensate: AtomicBool::new(false),
            reopen: AtomicBool::new(false),
            period_ms: AtomicU64::new(f64::to_bits(f64::NAN)),
            measure: Arc::new(MeasureSlot::default()),
            memory: std::array::from_fn(|_| {
                [
                    AtomicU64::new(f64::to_bits(f64::NAN)),
                    AtomicU64::new(f64::to_bits(0.0)),
                    AtomicU64::new(f64::to_bits(0.0)),
                ]
            }),
            pair_gen: AtomicU64::new(0),
        }
    }

    pub(super) fn remember_rate(&self, device_rate: u32, eps: f64) {
        self.memory[rate_family(device_rate)][0].store(f64::to_bits(eps), Ordering::Relaxed);
    }

    pub(super) fn remember_bias(&self, device_rate: u32, master_s: f64, follower_s: f64) {
        let m = &self.memory[rate_family(device_rate)];
        m[1].store(f64::to_bits(master_s), Ordering::Relaxed);
        m[2].store(f64::to_bits(follower_s), Ordering::Relaxed);
    }

    /// What is remembered at family `family` (0: 48 kHz, 1: 44.1 kHz).
    pub fn memory_at(&self, family: usize) -> ClockMemory {
        let m = &self.memory[family.min(1)];
        let r = |i: usize| f64::from_bits(m[i].load(Ordering::Relaxed));
        let finite = |x: f64| if x.is_finite() && x >= 0.0 { x } else { 0.0 };
        ClockMemory {
            eps: Some(r(0)).filter(|e| e.is_finite()),
            master_bias_s: finite(r(1)),
            follower_bias_s: finite(r(2)),
        }
    }

    /// Install the memory of a pair (both families): another master, or
    /// what the disk had. The running loop starts again from it.
    pub fn install_memory(&self, mem: [ClockMemory; 2]) {
        for (m, x) in self.memory.iter().zip(mem) {
            m[0].store(f64::to_bits(x.eps.unwrap_or(f64::NAN)), Ordering::Relaxed);
            m[1].store(f64::to_bits(x.master_bias_s), Ordering::Relaxed);
            m[2].store(f64::to_bits(x.follower_bias_s), Ordering::Relaxed);
        }
        self.pair_gen.fetch_add(1, Ordering::Release);
    }

    /// Its device period from the next open on, ms (`None`: the default,
    /// [`ipc::FOLLOWER_DEFAULT_PERIOD_MS`]). Returns whether it changed.
    pub fn set_period_ms(&self, ms: Option<f64>) -> bool {
        let new = f64::to_bits(ms.filter(|m| m.is_finite() && *m > 0.0).unwrap_or(f64::NAN));
        self.period_ms.swap(new, Ordering::Relaxed) != new
    }

    /// Its device period, ms (the default when none is set).
    pub fn period_ms(&self) -> f64 {
        let ms = f64::from_bits(self.period_ms.load(Ordering::Relaxed));
        if ms.is_finite() {
            ms
        } else {
            ipc::FOLLOWER_DEFAULT_PERIOD_MS
        }
    }

    /// Pad its path to the master's chain latency (on with the host).
    pub fn set_compensate(&self, on: bool) {
        self.compensate.store(on, Ordering::Relaxed);
    }

    pub fn compensate(&self) -> bool {
        self.compensate.load(Ordering::Relaxed)
    }

    /// Ask the follower to reopen its device (taken once).
    pub fn request_reopen(&self) {
        self.reopen.store(true, Ordering::Release);
    }

    pub(super) fn take_reopen(&self) -> bool {
        self.reopen.swap(false, Ordering::AcqRel)
    }

    /// Where a measurement job for this follower is posted.
    pub fn measure_slot(&self) -> &Arc<MeasureSlot> {
        &self.measure
    }

    /// The follower's delay behind the master, ms (±[`MAX_TRIM_MS`]).
    pub fn set_trim_ms(&self, ms: f64) {
        let ms = if ms.is_finite() {
            ms.clamp(-MAX_TRIM_MS, MAX_TRIM_MS)
        } else {
            0.0
        };
        self.trim_ms.store(f64::to_bits(ms), Ordering::Relaxed);
    }

    pub fn trim_ms(&self) -> f64 {
        f64::from_bits(self.trim_ms.load(Ordering::Relaxed))
    }

    /// A new trim on a running follower. While it plays late (its
    /// lateness above 0: the alignment is at its cap), it cannot play
    /// earlier than it does, so a trim that moves it earlier goes into the
    /// lateness instead (the follower stays where it is, and the status
    /// says how late it is); a later one takes the lateness back first
    /// (down to 0: aligned again), and only the rest moves the follower.
    pub fn retrim(&self, ms: f64) {
        let before = self.trim_ms();
        self.set_trim_ms(ms);
        let earlier = before - self.trim_ms();
        let lag = self.lag_ms();
        if lag > 0.0 && earlier > 0.0 {
            self.set_lag_ms(lag + earlier);
        } else if lag > 0.0 && earlier < 0.0 {
            self.set_lag_ms((lag + earlier).max(0.0));
        }
    }

    /// Its lateness beyond the trim, ms (`0..=`[`MAX_LAG_MS`]).
    pub fn set_lag_ms(&self, ms: f64) {
        let ms = if ms.is_finite() {
            ms.clamp(0.0, MAX_LAG_MS)
        } else {
            0.0
        };
        self.lag_ms.store(f64::to_bits(ms), Ordering::Relaxed);
    }

    pub fn lag_ms(&self) -> f64 {
        f64::from_bits(self.lag_ms.load(Ordering::Relaxed))
    }

    /// Its level, in one store: its own digital volume `volume_db` (dB, at
    /// most 0) and, to follow the master's level
    /// ([`TeeShared::master_level`](crate::engine::tee::TeeShared::master_level)), its offset to it (its `volume_db`
    /// minus the master's level that was set at): the master's changes move
    /// it by as much, and its balance (on the first two inputs) and mute
    /// reach it. `None`: it plays at `volume_db` alone.
    pub fn set_level(&self, volume_db: f64, follow_offset_db: Option<f64>) {
        self.level.store(
            LevelWord::new(volume_db, follow_offset_db).0,
            Ordering::Relaxed,
        );
    }

    /// Its own volume and its offset to the master's, read together.
    pub fn level(&self) -> (f64, Option<f64>) {
        LevelWord(self.level.load(Ordering::Relaxed)).get()
    }

    /// Its own volume alone (its following unchanged).
    pub fn set_volume_db(&self, db: f64) {
        let _ = self
            .level
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |w| {
                Some(LevelWord::new(db, LevelWord(w).get().1).0)
            });
    }

    pub fn volume_db(&self) -> f64 {
        self.level().0
    }

    /// Its offset to the master's level, while it follows.
    pub fn follow_offset_db(&self) -> Option<f64> {
        self.level().1
    }

    /// Enabled: it may be heard (disabled, it keeps its lock, muted).
    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Relaxed);
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub(super) fn with_yield_latch(mut self, yielded: Arc<AtomicBool>) -> Self {
        self.yielded = yielded;
        self
    }

    pub(super) fn set_keep_dac_awake(&self, enabled: bool) {
        self.keep_dac_awake.store(enabled, Ordering::Release);
    }

    pub(super) fn keep_dac_awake(&self) -> bool {
        self.keep_dac_awake.load(Ordering::Acquire)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn request_yield(&self) -> bool {
        if !self.keep_dac_awake() {
            return false;
        }
        self.yielded.store(true, Ordering::Release);
        true
    }

    pub(super) fn yielded(&self) -> bool {
        self.yielded.load(Ordering::Acquire)
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    pub fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }
}

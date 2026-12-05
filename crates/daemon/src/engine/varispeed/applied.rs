//! The applied state the RT thread publishes.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering, fence};

#[derive(Debug, Default)]
pub struct VarispeedApplied {
    pub(super) wanted: AtomicBool,
    pub(super) running: AtomicBool,
    pub(super) stretch: AtomicBool,
    pub(super) phase: AtomicU8,
    pub(super) rate: AtomicU64,
    pub(super) speed: AtomicU64,
    /// A sequence count around the two halves of the step (odd while the
    /// RT thread writes them), so a reader never mixes two steps.
    pub(super) step_seq: AtomicU64,
    pub(super) step_hi: AtomicU64,
    pub(super) step_lo: AtomicU64,
    pub(super) target: AtomicU64,
    pub(super) requested: AtomicU64,
    pub(super) limit: AtomicU64,
    pub(super) ramping: AtomicBool,
    pub(super) fading: AtomicBool,
    pub(super) latency: AtomicU64,
    pub(super) latency_exact: AtomicBool,
    pub(super) fallbacks: AtomicU64,
    pub(super) gap_fades: AtomicU64,
    pub(super) installs: AtomicU64,
    pub(super) retired: AtomicU64,
    pub(super) refused_plans: AtomicU64,
    /// The last step a reader validated (control side only): what a read
    /// returns when the writer keeps it from validating a new one.
    pub(super) last_step: std::sync::Mutex<Option<u128>>,
}

/// A snapshot of [`VarispeedApplied`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct VarispeedAppliedSnapshot {
    /// Varispeed is enabled (a stage is installed or on its way).
    pub enabled: bool,
    /// The last block ran through the stage (DSP sink, DSP on, a stage for
    /// the running rate). Enabled at unity counts.
    pub active: bool,
    /// The installed stage is the key-locked stretch (Keep pitch).
    pub stretch: bool,
    /// 0 off, 1 enabling, 2 on, 3 fading out (disable, DSP off or a Keep
    /// pitch switch).
    pub phase: u8,
    /// The graph rate the installed stage was built for (0: none).
    pub stage_rate: u32,
    /// The applied speed (the step at the next output; 1 while inactive).
    pub speed: f64,
    /// Its exact 64.64 bits.
    pub step_bits: u128,
    pub target: f64,
    pub requested: f64,
    pub speed_limit: f64,
    pub ramping: bool,
    /// A cap drop's fade is in progress.
    pub fading: bool,
    /// The stage's delay (its look-ahead included), nominal frames (0
    /// while inactive).
    pub latency_frames: f64,
    pub latency_exact: bool,
    pub fallbacks: u64,
    /// Underfeed gaps faded over.
    pub gap_fades: u64,
    pub installs: u64,
    pub retired: u64,
    /// Blocks the stage could not plan (a guard: the driver splits periods
    /// to what one call takes); each played silence and is counted here.
    pub refused_plans: u64,
}

impl VarispeedApplied {
    pub fn snapshot(&self) -> VarispeedAppliedSnapshot {
        let f = |a: &AtomicU64| f64::from_bits(a.load(Ordering::Relaxed));
        let r = Ordering::Relaxed;
        VarispeedAppliedSnapshot {
            enabled: self.wanted.load(r),
            active: self.running.load(r),
            stretch: self.stretch.load(r),
            phase: self.phase.load(r),
            stage_rate: self.rate.load(r) as u32,
            speed: f(&self.speed),
            step_bits: self.step_bits(),
            target: f(&self.target),
            requested: f(&self.requested),
            speed_limit: f(&self.limit),
            ramping: self.ramping.load(r),
            fading: self.fading.load(r),
            latency_frames: f(&self.latency),
            latency_exact: self.latency_exact.load(r),
            fallbacks: self.fallbacks.load(r),
            gap_fades: self.gap_fades.load(r),
            installs: self.installs.load(r),
            retired: self.retired.load(r),
            refused_plans: self.refused_plans.load(r),
        }
    }

    /// The step's two halves from one write (a seqlock read; the writer is
    /// the RT thread and never waits). When the retries run out, the last
    /// step validated (unity before any): never a mixed or unchecked pair.
    fn step_bits(&self) -> u128 {
        let mut last = self.last_step.lock().unwrap_or_else(|e| e.into_inner());
        for _ in 0..(1 << 16) {
            let s1 = self.step_seq.load(Ordering::Acquire);
            if s1 & 1 == 1 {
                std::hint::spin_loop();
                continue;
            }
            let hi = self.step_hi.load(Ordering::Relaxed);
            let lo = self.step_lo.load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            if self.step_seq.load(Ordering::Relaxed) == s1 {
                let bits = (u128::from(hi) << 64) | u128::from(lo);
                *last = Some(bits);
                return bits;
            }
        }
        last.unwrap_or(1 << 64)
    }

    /// Write the step (RT side).
    pub(super) fn store_step(&self, bits: u128) {
        let s = self.step_seq.load(Ordering::Relaxed);
        self.step_seq.store(s.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        self.step_hi.store((bits >> 64) as u64, Ordering::Relaxed);
        self.step_lo.store(bits as u64, Ordering::Relaxed);
        self.step_seq.store(s.wrapping_add(2), Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn the_published_step_is_never_torn() {
        // The two halves around unity differ in both words: a reader that
        // mixed two writes would see 0 or about 2.
        let a = Arc::new(VarispeedApplied::default());
        let below: u128 = (1u128 << 64) - 1;
        let above: u128 = 1u128 << 64;
        a.store_step(below);
        let stop = Arc::new(AtomicBool::new(false));
        let writer = {
            let (a, stop) = (Arc::clone(&a), Arc::clone(&stop));
            std::thread::spawn(move || {
                let mut i = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    a.store_step(if i.is_multiple_of(2) { above } else { below });
                    i += 1;
                    for _ in 0..16 {
                        std::hint::spin_loop();
                    }
                }
            })
        };
        for _ in 0..2_000_000 {
            let b = a.snapshot().step_bits;
            assert!(b == below || b == above, "torn step {b:#x}");
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
    }
}

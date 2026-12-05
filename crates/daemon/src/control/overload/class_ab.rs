//! Playback-local Class AB cap control and its audio-thread mailbox.

use super::sample::{GOOD_AFTER, SETTLE, TICK};
use crate::api::StageLoad;
use audivane_protocol::ipc::ClassAbWorkCap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapLanding(u64);

impl CapLanding {
    pub(crate) fn main(chain_swap_seq: u64, source: u32, output: u32) -> Self {
        // Every supported graph rate fits in 20 bits and every supported
        // DAC rate in 22 bits. Leave a bit for the cap and keep the landing
        // in the same atomic word as the mode.
        debug_assert!(source < 1 << 20 && output < 1 << 22);
        Self((chain_swap_seq << 42 | u64::from(output) << 20 | u64::from(source)) & (u64::MAX >> 1))
    }

    pub(crate) fn follower(identity: u64) -> Self {
        Self(identity & (u64::MAX >> 1))
    }

    fn tag(self, mode: ClassAbWorkCap) -> u64 {
        self.0 << 1 | u64::from(mode == ClassAbWorkCap::Reduced)
    }

    fn mode(self, word: u64) -> Option<ClassAbWorkCap> {
        (word != 0 && word >> 1 == self.0).then_some(if word & 1 == 0 {
            ClassAbWorkCap::Extended
        } else {
            ClassAbWorkCap::Reduced
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CapFeedback {
    pub landing: CapLanding,
    pub mode: ClassAbWorkCap,
    pub periods: u64,
    /// Cumulative rendered periods with a denied Class AB solve.
    pub denials: u64,
    /// Cumulative periods with a worker miss, including misses before the
    /// circuit runs. A worker miss can still finish inline within budget.
    pub worker_misses: u64,
}

/// One audio writer and one control writer per output. Status reads the last
/// acknowledgment without consuming timing needed by the governor.
#[derive(Debug, Default)]
pub(crate) struct CapMailbox {
    request: AtomicU64,
    applied: AtomicU64,
    sequence: AtomicU64,
    rendered: AtomicU64,
    denials: AtomicU64,
    worker_misses: AtomicU64,
}

impl CapMailbox {
    pub(crate) fn request(&self, landing: CapLanding, mode: ClassAbWorkCap) {
        self.request.store(landing.tag(mode), Ordering::Release);
    }

    pub(crate) fn retire(&self, landing: CapLanding) {
        let request = self.request.load(Ordering::Relaxed);
        if landing.mode(request).is_some() {
            let _ = self
                .request
                .compare_exchange(request, 0, Ordering::Relaxed, Ordering::Relaxed);
        }
    }

    pub(crate) fn desired(&self, landing: CapLanding) -> ClassAbWorkCap {
        landing
            .mode(self.request.load(Ordering::Acquire))
            .unwrap_or_default()
    }

    pub(crate) fn acknowledge(&self, landing: CapLanding, mode: ClassAbWorkCap) {
        self.applied.store(landing.tag(mode), Ordering::Release);
    }

    pub(crate) fn applied(&self, landing: CapLanding) -> Option<ClassAbWorkCap> {
        landing.mode(self.applied.load(Ordering::Acquire))
    }

    pub(crate) fn inactive(&self) {
        self.applied.store(0, Ordering::Relaxed);
        self.rendered.store(0, Ordering::SeqCst);
    }

    pub(crate) fn missed_deadline(&self) {
        self.worker_misses.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn rendered(&self, landing: CapLanding, mode: ClassAbWorkCap, denied: bool) {
        let order = Ordering::SeqCst;
        self.sequence.fetch_add(1, order);
        if denied {
            self.denials.fetch_add(1, order);
        }
        self.rendered.store(landing.tag(mode), order);
        self.sequence.fetch_add(1, order);
    }

    pub(crate) fn feedback(&self, landing: CapLanding) -> Option<CapFeedback> {
        let order = Ordering::SeqCst;
        let sequence = self.sequence.load(order);
        if sequence & 1 != 0 {
            return None;
        }
        let mode = landing.mode(self.rendered.load(order))?;
        let denials = self.denials.load(order);
        let worker_misses = self.worker_misses.load(order);
        (self.sequence.load(order) == sequence).then_some(CapFeedback {
            landing,
            mode,
            periods: sequence / 2,
            denials,
            worker_misses,
        })
    }
}

pub(crate) fn hot(stages: StageLoad) -> bool {
    stages.class_ab >= super::MIN_STAGE_LOAD
        && stages.class_ab >= stages.upsampler
        && 2.0 * stages.class_ab >= stages.circuit
}

const RETRY_WINDOW: Duration = Duration::from_secs(30);
const BACKOFF_RESET: Duration = Duration::from_secs(60);
const MAX_CALM_POLLS: usize = (Duration::from_secs(60).as_millis() / TICK.as_millis()) as usize;

#[derive(Debug)]
struct RecoveryBackoff {
    required: usize,
    returned: Option<Instant>,
}

impl Default for RecoveryBackoff {
    fn default() -> Self {
        Self {
            required: GOOD_AFTER,
            returned: None,
        }
    }
}

impl RecoveryBackoff {
    fn tick(&mut self, now: Instant) {
        if self
            .returned
            .is_some_and(|at| now.duration_since(at) >= BACKOFF_RESET)
        {
            *self = Self::default();
        }
    }

    fn trip(&mut self, now: Instant) {
        self.tick(now);
        if self
            .returned
            .take()
            .is_some_and(|at| now.duration_since(at) < RETRY_WINDOW)
        {
            self.required = (self.required * 2).min(MAX_CALM_POLLS);
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct CapGovernor {
    last: Option<CapFeedback>,
    pending: Option<(CapLanding, ClassAbWorkCap, usize)>,
    settle: usize,
    calm: usize,
    backoff: RecoveryBackoff,
}

impl CapGovernor {
    pub(crate) fn requested(&mut self, landing: CapLanding, mode: ClassAbWorkCap, now: Instant) {
        if mode == ClassAbWorkCap::Reduced {
            self.backoff.trip(now);
        }
        self.pending = Some((landing, mode, SETTLE));
        self.settle = 0;
        self.calm = 0;
    }

    /// True after enough consecutive fresh polls without cap denials or
    /// deadline pressure attributed to this circuit by the output governor.
    pub(crate) fn observe(
        &mut self,
        feedback: Option<CapFeedback>,
        clean: bool,
        now: Instant,
    ) -> bool {
        let Some(feedback) = feedback else {
            self.calm = 0;
            return false;
        };
        let previous = self.last.replace(feedback);
        if previous.is_none_or(|prev| prev.landing != feedback.landing) {
            self.backoff = RecoveryBackoff::default();
        } else if feedback.mode == ClassAbWorkCap::Extended {
            if previous.is_some_and(|prev| prev.mode == ClassAbWorkCap::Reduced) {
                self.backoff.returned = Some(now);
            }
            self.backoff.tick(now);
        }
        if let Some((landing, mode, remaining)) = &mut self.pending {
            if *landing == feedback.landing && *mode != feedback.mode && *remaining > 0 {
                // A landing can leave and return between control polls.
                // Its old request may have been retired on the audio side.
                *remaining -= 1;
                return false;
            }
            self.pending = None;
        }
        if previous
            .is_none_or(|prev| prev.landing != feedback.landing || prev.mode != feedback.mode)
        {
            self.settle = if feedback.mode == ClassAbWorkCap::Reduced {
                SETTLE
            } else {
                0
            };
            self.calm = 0;
            return false;
        }
        if self.settle != 0 {
            self.settle -= 1;
            return false;
        }
        if clean
            && feedback.mode == ClassAbWorkCap::Reduced
            && previous
                .is_some_and(|p| p.periods != feedback.periods && p.denials == feedback.denials)
        {
            self.calm += 1;
        } else {
            self.calm = 0;
        }
        self.calm == self.backoff.required
    }

    pub(crate) fn current(&self, landing: CapLanding) -> Option<ClassAbWorkCap> {
        self.last
            .filter(|last| last.landing == landing)
            .map(|last| last.mode)
    }

    pub(crate) fn waiting(&self, landing: CapLanding) -> bool {
        self.pending
            .is_some_and(|(expected, _, _)| expected == landing)
            || self
                .last
                .is_some_and(|last| last.landing == landing && self.settle != 0)
    }
}

// For the paced measurement (`classab-research`). After the production code
// so its line numbers, and so the default binary, do not change.
#[cfg(feature = "classab-research")]
impl CapGovernor {
    pub(crate) fn calm_polls(&self) -> usize {
        self.calm
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ClassAbWorkCap::{Extended, Reduced};

    struct Recovery {
        cap: CapGovernor,
        feedback: CapFeedback,
        now: Instant,
    }

    impl Recovery {
        fn new() -> Self {
            let mut recovery = Self {
                cap: CapGovernor::default(),
                feedback: CapFeedback {
                    landing: CapLanding::main(1, 48_000, 48_000),
                    mode: Extended,
                    periods: 0,
                    denials: 0,
                    worker_misses: 0,
                },
                now: Instant::now(),
            };
            assert!(!recovery.poll(Extended));
            recovery
        }

        fn poll(&mut self, mode: ClassAbWorkCap) -> bool {
            self.now += TICK;
            self.feedback.mode = mode;
            self.feedback.periods += 1;
            self.cap.observe(Some(self.feedback), true, self.now)
        }

        fn trip_and_recover(&mut self, polls: usize) {
            self.cap.requested(self.feedback.landing, Reduced, self.now);
            for poll in 0..SETTLE + polls {
                assert!(
                    !self.poll(Reduced),
                    "recovered early at poll {poll} of {polls}"
                );
            }
            assert!(
                self.poll(Reduced),
                "did not recover after {polls} calm polls"
            );
            self.cap
                .requested(self.feedback.landing, Extended, self.now);
            assert!(!self.poll(Extended));
        }
    }

    #[test]
    fn class_ab_recovery_backoff_doubles_on_quick_retrips_and_caps_at_a_minute() {
        let mut recovery = Recovery::new();
        for calm in [30, 60, 120, 240, 480, 600, 600] {
            recovery.now += Duration::from_secs(29);
            recovery.trip_and_recover(calm);
        }
    }

    #[test]
    fn class_ab_recovery_backoff_only_doubles_inside_thirty_seconds_and_resets_after_sixty() {
        let mut recovery = Recovery::new();
        recovery.trip_and_recover(30);
        recovery.trip_and_recover(60);

        recovery.now += Duration::from_secs(30);
        recovery.trip_and_recover(60);
        recovery.now += Duration::from_secs(59);
        recovery.trip_and_recover(60);

        recovery.now += Duration::from_secs(60);
        assert!(!recovery.poll(Extended));
        recovery.trip_and_recover(30);
    }
}

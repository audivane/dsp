#[cfg(feature = "qualification")]
use super::super::{Amp, CircuitStage};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct FallbackAudit {
    samples: u64,
    longest: u64,
    run: u64,
}

impl FallbackAudit {
    pub(super) fn record(&mut self, fallback: bool) {
        if fallback {
            self.samples += 1;
            self.run += 1;
            self.longest = self.longest.max(self.run);
        } else {
            self.run = 0;
        }
    }
}

// Read by the optional music corpus qualification run.
#[cfg(feature = "qualification")]
impl CircuitStage {
    /// Total fallback circuit samples across lanes, and the longest
    /// contiguous run on a single lane.
    pub(crate) fn feedback_fallback_counts(&self) -> (u64, u64) {
        let mut result = (0, 0);
        for lane in &self.chans {
            if let Amp::SsFeedback(amp) = &lane.solver.amp {
                result.0 += amp.fallback_audit.samples;
                result.1 = result.1.max(amp.fallback_audit.longest);
            }
        }
        result
    }

    pub(crate) fn clear_feedback_fallback_counts(&mut self) {
        for lane in &mut self.chans {
            if let Amp::SsFeedback(amp) = &mut lane.solver.amp {
                amp.fallback_audit = FallbackAudit::default();
            }
        }
    }
}

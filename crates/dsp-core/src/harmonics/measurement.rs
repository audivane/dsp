//! Isolated offline probes. Playback clones deliberately keep their stereo
//! safety latch, but a fault in one test signal must never silence another.
use super::Harmonics;

impl Harmonics {
    pub(crate) fn measurement_clone(&self) -> Self {
        let mut stage = self.clone();
        stage.detach_measurement();
        stage
    }

    pub(crate) fn detach_measurement(&mut self) {
        self.for_each_circuit_mut(&mut super::circuit::CircuitStage::detach_custom_latch);
    }

    /// Include upstream stages even when measuring a downstream output jack.
    /// Half steps are converged solves. Clipping is a valid measurement too.
    pub(crate) fn measurement_failure(&mut self, samples: &[f64]) -> Option<String> {
        let mut failure = None;
        self.for_each_circuit_mut(&mut |c| {
            if failure.is_some() {
                return;
            }
            let stats = c.solve_stats();
            failure = if c.custom_muted() || stats.resets > 0 {
                Some("Circuit muted or reset during measurement")
            } else if stats.failed > 0 {
                Some("Circuit did not converge during measurement")
            } else if stats.skipped > 0 {
                Some("Circuit skipped samples during measurement")
            } else {
                None
            };
        });
        if samples.iter().any(|x| !x.is_finite()) {
            failure = Some("Non-finite measurement");
        }
        failure.map(str::to_owned)
    }
}

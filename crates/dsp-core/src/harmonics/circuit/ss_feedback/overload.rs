use super::{
    CREDIT_SHORT_FADES, FeedbackAmp, INPUT, NORMAL_RETRY_INTERVAL, NORMAL_RETRY_PASSES,
    RELEASE_DRIVE, Recovery, SOURCE, SPEAKER, SPEAKER_V,
};

/// A rendered estimate may outlive the retry budget. Keep its release
/// state until the electrical histories can restart at modest drive.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct OverloadOutput {
    capacitor: f64,
    pub(super) peak: f64,
    pub(super) blend: usize,
    estimate: f64,
    pub(super) strict_frames: usize,
    pub(super) subrail_frames: usize,
    pub(super) missed_frames: usize,
    pub(super) until_normal_retry: u8,
    pub(super) normal_checks: u8,
    pub(super) restart_retry: bool,
    pub(super) reseeded: bool,
}

impl OverloadOutput {
    pub(super) fn qualified(self) -> bool {
        self.normal_checks == NORMAL_RETRY_PASSES
    }
}

impl FeedbackAmp {
    #[cold]
    pub(super) fn prepare_overload_output(&mut self, input: f64, rails: [f64; 2]) {
        let Some(mut state) = self.overload_output else {
            return;
        };
        // A peak follower and a run of checked sub-rail frames distinguish
        // an ordinary tail from a zero crossing inside a clipping burst.
        // Rail proximity determines when to reseed the electrical histories.
        state.peak = input.abs().max(state.peak * (1.0 - 3_300.0 * self.h));
        state.until_normal_retry = state.until_normal_retry.saturating_sub(1);
        let released = self.release_drive(state.peak, rails);
        // A long gap can leave stale charge in the companions. Let
        // ordinary solves stabilize before reseeding at low drive.
        let stale = state.missed_frames >= 3 * self.fade_len;
        let aligned_clip = stale && state.qualified();
        if !released {
            state.subrail_frames = 0;
        }
        let settled_clip =
            aligned_clip && state.strict_frames >= 8 * self.fade_len && input.abs() < RELEASE_DRIVE;
        if !state.reseeded
            && (state.peak < RELEASE_DRIVE
                || state.subrail_frames >= 2 * self.fade_len
                || settled_clip)
        {
            // Restart the capacitor and load histories once the burst has
            // released. Keep the rail clock and crossfade from the render.
            let overload = self.overload;
            self.reset_circuit();
            self.overload = overload;
            state.reseeded = true;
            state.missed_frames = 0;
            state.blend = self.fade_len;
        }
        self.overload_output = Some(state);
    }

    fn estimate_overload(&self, state: OverloadOutput, input: f64, rails: [f64; 2]) -> f64 {
        let capacitor_mix = ((state.peak - RELEASE_DRIVE) / 0.9).clamp(0.0, 1.0);
        let demand = (input + capacitor_mix * state.capacitor) * self.feedback_gain;
        let [min, max] = Self::overload_bounds(rails);
        demand.clamp(min, max)
    }

    pub(super) fn overload_bounds(rails: [f64; 2]) -> [f64; 2] {
        [-(rails[1] - 2.4).max(0.0), (rails[0] - 2.4).max(0.0)]
    }

    #[cold]
    pub(super) fn render_overload(
        &mut self,
        solved: Option<f64>,
        input: f64,
        rails: [f64; 2],
    ) -> f64 {
        let input = self
            .recovery
            .as_ref()
            .map_or(input, |r| r.drive(input, self.fade_len));
        let state = self.overload_output;
        let previous = &self.point.volts;
        let mut next = state.unwrap_or(OverloadOutput {
            capacitor: previous[INPUT] - previous[SOURCE],
            peak: input.abs().max(self.requested.abs()),
            blend: self.fade_len,
            estimate: 0.0,
            strict_frames: 0,
            subrail_frames: 0,
            missed_frames: 0,
            until_normal_retry: NORMAL_RETRY_INTERVAL - 1,
            normal_checks: 0,
            restart_retry: false,
            reseeded: false,
        });
        if solved.is_none() {
            next.strict_frames = 0;
            next.subrail_frames = 0;
            next.missed_frames = next.missed_frames.saturating_add(1);
            if self.drive_near_rail(next.peak, rails) {
                next.reseeded = false;
            }
        }
        let mut last_estimate = state.map(|state| state.estimate);
        if solved.is_none() && next.blend == 0 {
            if !next.reseeded {
                next.capacitor = previous[INPUT] - previous[SOURCE];
                last_estimate = None;
            }
            next.blend = self.fade_len;
        }
        let estimate = self.estimate_overload(next, input, rails);
        let last_estimate =
            last_estimate.unwrap_or_else(|| self.estimate_overload(next, self.requested, rails));
        let predicted = self.rendered + self.idle.volts[SPEAKER] + (estimate - last_estimate);
        let max_correction = SPEAKER_V / self.fade_len as f64;
        let credit_short = self.since_skip <= CREDIT_SHORT_FADES * self.fade_len;
        let rendered = match solved {
            Some(_) if credit_short => {
                // Stay on the estimate until the lane keeps its credit.
                next.blend = next.blend.max(1);
                let correction = (estimate - predicted) / self.fade_len as f64;
                predicted + correction.clamp(-max_correction, max_correction)
            }
            Some(output) if next.blend > 0 => {
                // Follow the signal estimate from the sample actually heard.
                // Limit the correction even at the end of an interrupted fade.
                let difference = output - predicted;
                if next.blend == 1 && difference.abs() <= max_correction {
                    next.blend = 0;
                    output
                } else {
                    let correction = difference / next.blend as f64;
                    next.blend = (next.blend - 1).max(1);
                    predicted + correction.clamp(-max_correction, max_correction)
                }
            }
            Some(output) => output,
            None => {
                // Missing frames keep the crossfade's place. Remove its
                // offset gently while following the clipped signal.
                let correction = (estimate - predicted) / self.fade_len as f64;
                predicted + correction.clamp(-max_correction, max_correction)
            }
        };
        // The transported correction can carry charge from a previous
        // sample. Keep it within the estimate or checked solve's bounds.
        let [mut min, mut max] = Self::overload_bounds(rails);
        if let Some(output) = solved {
            min = min.min(output);
            max = max.max(output);
        }
        let rendered = rendered.clamp(min, max);
        next.estimate = estimate;
        self.overload_output =
            (next.blend != 0 || self.overload_active() || !next.reseeded).then_some(next);
        self.render_recovery(Some(rendered - self.idle.volts[SPEAKER]))
    }

    pub(super) fn begin_recovery(&mut self) {
        // The rectifier retains its phase and charge; the next sample
        // starts with quiescent draw and cleared signal histories.
        self.reset_circuit();
        self.recovery = Some(Recovery::begin(self.recovery, self.rendered, self.fade_len));
    }

    pub(super) fn render_recovery(&mut self, clean: Option<f64>) -> f64 {
        let output = Recovery::render(&mut self.recovery, clean, self.fade_len);
        self.rendered = output;
        self.rendered
    }
}

use super::step::{Frame, Point, Step};
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RailRelease {
    BufferCutoff,
    Discharge,
    Slew,
    Positive,
}

impl FeedbackAmp {
    #[inline]
    pub(super) fn near_release_region(&self) -> bool {
        let v = &self.point.volts;
        // At rated drive the VAS buffer stays on and the VAS collector
        // stays above saturation, including ordinary near-rail frames.
        v[VAS] - v[NEG] < 0.12 || v[MILLER_IN] - v[NEG] < 0.65
    }

    #[cold]
    pub(super) fn rail_release(&self, input: f64, rails: [f64; 2]) -> Option<RailRelease> {
        Self::release_at(
            &self.point,
            input,
            rails,
            &self.damped_steps[0],
            self.feedback_gain,
        )
    }

    pub(super) fn release_at(
        point: &Point,
        input: f64,
        rails: [f64; 2],
        step: &Step,
        gain: f64,
    ) -> Option<RailRelease> {
        let v = &point.volts;
        let change = input - v[SOURCE];
        let error = (v[INPUT] - v[FEEDBACK]) + change;
        if v[OUT] > 0.0 {
            let rail_shift = rails[0] - v[POS];
            let error = error - rail_shift / gain;
            let clipped =
                v[OUT] > 0.88 * v[POS] && v[POS] - v[BIAS_TOP] < step.bias_headroom + 0.18;
            return (clipped && change < 0.0 && error < -0.10).then_some(RailRelease::Positive);
        }

        let headroom = v[VAS] - v[NEG];
        let rail_shift = -rails[1] - v[NEG];
        let error = if headroom < 0.12 {
            error - rail_shift / gain
        } else {
            error
        };
        let mirror_bc = v[MIRROR] - v[MILLER_IN];
        let buffer_on = v[MILLER_IN] - v[VAS_BUFFER] > 0.68;
        if headroom < 0.05
            && mirror_bc < 0.47
            && change > 0.0
            && (error > 0.02 || (buffer_on && change > 0.16 && error > -0.05))
        {
            return Some(RailRelease::BufferCutoff);
        }

        // The mirror is already saturated once the buffer has cut off.
        // Use the remaining base charge to distinguish release from slew.
        if (headroom < 0.12 && error > 0.02 && mirror_bc > 0.47)
            || (change > 0.0 && error > 0.55 && mirror_bc > 0.56)
        {
            let stored_base_current =
                step.charge_g * (point.charge[5][0] + point.charge[5][1] - point.charge[4][0]);
            if stored_base_current < 0.45 * step.fixed[5].g {
                return Some(RailRelease::Slew);
            }
            if headroom < 0.025 {
                return Some(RailRelease::Discharge);
            }
        }
        None
    }

    #[cold]
    pub(super) fn predict_rail_release(
        &self,
        release: RailRelease,
        input: f64,
        rails: [f64; 2],
        frame: Frame,
        step: &Step,
        point: &Point,
    ) -> Voltages {
        let old = point.volts;
        let neg = -rails[1];
        let mut warm = match release {
            RailRelease::BufferCutoff | RailRelease::Discharge => {
                // The buffer cuts off before the reverse collector charge
                // in the VAS dissipates. Keep the output stage at the rail.
                let mut warm = old;
                let rail_shift = neg - old[NEG];
                let headroom = if matches!(release, RailRelease::BufferCutoff) {
                    0.001
                } else {
                    old[VAS] - old[NEG]
                };
                self.shift_output_guess(&mut warm, neg + headroom - old[VAS]);
                let coil = step.reactive[6];
                let g = coil.g + step.fixed[14].g;
                let history = coil.history(coil.branch.voltage(&old), point.current[6]);
                warm[SPEAKER] = (g * warm[OUT] + history - frame.load_current + frame.injection)
                    / (g + step.load_g);
                warm[INPUT] += input - old[SOURCE];
                warm[SOURCE] = input;
                warm[NEG] = neg;
                warm[POS] = rails[0];
                if matches!(release, RailRelease::BufferCutoff) {
                    warm[VAS_BUFFER] = neg + (old[VAS_BUFFER] - old[NEG] - 0.05).clamp(0.63, 0.76);
                    warm[MILLER_IN] = neg + 0.14;
                } else {
                    warm[VAS_BUFFER] += rail_shift;
                    warm[MILLER_IN] += rail_shift;
                }
                warm
            }
            RailRelease::Positive => {
                // The high-side current source is in compliance at the
                // positive rail. The conducting VAS pulls the whole
                // follower stack downward as the input pair changes sides.
                let error = old[INPUT] - old[FEEDBACK] + (input - old[SOURCE]);
                let demand = old[OUT] + self.feedback_gain * error;
                let swing = 0.001 * step.parts.tail_ma / step.reactive[2].g;
                let target = (old[OUT] - swing).max(demand);
                let mut warm =
                    self.predict_with::<true, true>(input, rails, frame, step, point, target);
                self.seed_conducting_vas(&mut warm);
                Self::seed_differential_pair(&mut warm, step);
                return warm;
            }
            RailRelease::Slew => {
                // Use half the tail current as an estimate of the net
                // Miller current once the VAS cuts off. The follower and
                // load prediction sets the output junctions at that swing.
                let swing = (0.0005 * step.parts.tail_ma / step.reactive[2].g)
                    .min(rails[0] + rails[1] - 4.0);
                let target = old[OUT] + swing;
                let error = (old[INPUT] - old[FEEDBACK]) + (input - old[SOURCE]);
                let demand = old[OUT] + self.feedback_gain * error;
                let target = target.min(demand);
                let mut warm =
                    self.predict_with::<true, true>(input, rails, frame, step, point, target);
                // The output can catch up with the input and steer the
                // differential pair back toward the conducting buffer.
                if target < rails[0] - 4.0 && warm[INPUT] - warm[FEEDBACK] < 0.12 {
                    self.seed_conducting_vas(&mut warm);
                    Self::seed_differential_pair(&mut warm, step);
                    return warm;
                }
                warm[MILLER_IN] = neg + if warm[VAS] - neg > 60.0 { 0.18 } else { 0.21 };
                warm[VAS_BUFFER] = neg + 0.20;
                warm
            }
        };
        Self::seed_differential_pair(&mut warm, step);

        // Seed the conducting mirror around its saturated state. The
        // forward-active prediction assumes one leg carries the tail.
        match release {
            RailRelease::BufferCutoff => {
                warm[MIRROR] = neg + 0.77;
                warm[MIRROR_EN] = neg + 0.13;
                warm[MIRROR_EP] = neg + 0.14;
            }
            RailRelease::Discharge => {
                for node in [MIRROR, MIRROR_EN, MIRROR_EP] {
                    warm[node] = old[node] + (neg - old[NEG]);
                }
            }
            RailRelease::Positive => unreachable!(),
            RailRelease::Slew => {
                warm[MIRROR] = warm[MILLER_IN] + 0.638;
                warm[MIRROR_EN] = neg + 0.13;
                warm[MIRROR_EP] = neg + 0.13;
            }
        }
        warm
    }
}

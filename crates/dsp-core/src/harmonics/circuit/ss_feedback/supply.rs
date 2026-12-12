//! Full-wave rectification of a center-tapped secondary by a single bridge.
//! Each reservoir charges through its winding half and one arm of the
//! bridge, with the center tap as the supply ground.

use std::f64::consts::TAU;

use audivane_protocol::circuit::FeedbackAmpSupply;

#[derive(Clone, Copy, Debug)]
pub(in crate::harmonics::circuit) struct Supply {
    parts: FeedbackAmpSupply,
    peak: f64,
    phase: f64,
    rail: [f64; 2],
    previous_net: [f64; 2],
}

impl Supply {
    pub(super) fn new(parts: FeedbackAmpSupply) -> Self {
        let peak = parts.secondary_rms_v * std::f64::consts::SQRT_2;
        Self {
            parts,
            peak,
            phase: 0.25,
            rail: [peak - parts.diode_v - 0.1; 2],
            previous_net: [0.0; 2],
        }
    }

    pub(in crate::harmonics::circuit) fn rail(&self) -> [f64; 2] {
        self.rail
    }

    #[cfg(test)]
    pub(super) fn phase(&self) -> f64 {
        self.phase
    }

    pub(in crate::harmonics::circuit) fn advance(&mut self, draw: [f64; 2], h: f64) {
        self.phase += self.parts.mains_hz * h;
        self.phase -= self.phase.floor();
        let source = self.peak * (TAU * self.phase).sin().abs() - self.parts.diode_v;
        let r = self.parts.winding_ohm + self.parts.diode_ohm;
        let z = 0.5 * h / (self.parts.reservoir_mf * 0.001);
        let bleeder = 1.0 / 10_000.0;
        for (i, load) in draw.into_iter().enumerate() {
            let open = (self.rail[i] + z * (self.previous_net[i] - load)) / (1.0 + z * bleeder);
            let charge = ((source - open) / (r + z / (1.0 + z * bleeder))).max(0.0);
            self.rail[i] = (open + z * charge / (1.0 + z * bleeder)).clamp(0.0, self.peak);
            self.previous_net[i] = charge - load - bleeder * self.rail[i];
        }
    }
}

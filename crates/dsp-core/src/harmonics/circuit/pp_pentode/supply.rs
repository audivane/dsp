//! Centre-tapped mains winding and full-wave rectifier into a CLC filter.

use crate::harmonics::circuit::devices::Rectifier;
use audivane_protocol::circuit::{PpPentodeRectifier, PpSupply};
use std::f64::consts::{PI, SQRT_2, TAU};

const BLEEDER_OHM: f64 = 220e3;
const PERIOD_STEPS: usize = 192;

#[derive(Clone, Copy, Debug)]
struct Filter {
    reservoir: f64,
    choke: f64,
    output: f64,
}

#[derive(Clone, Copy, Debug)]
enum Source {
    Mains {
        hz: f64,
        phase: f64,
        peak: f64,
        diode: Rectifier,
    },
    Average {
        dc: f64,
    },
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Supply {
    filter: Filter,
    source: Source,
    winding_ohm: f64,
    reservoir_f: f64,
    choke_h: f64,
    choke_ohm: f64,
    filter_f: f64,
}

impl Supply {
    fn physical(c: PpSupply, hz: f64, load: f64) -> Self {
        let peak = c.secondary_v_rms * SQRT_2;
        let diode = match c.rectifier {
            PpPentodeRectifier::Silicon => Rectifier::Silicon,
            PpPentodeRectifier::Tube => Rectifier::Tube,
        };
        let output = (peak - diode.drop(load) - (c.choke_ohm + c.winding_ohm) * load).max(0.0);
        Self {
            filter: Filter {
                reservoir: output + c.choke_ohm * load,
                choke: load,
                output,
            },
            source: Source::Mains {
                hz,
                phase: 0.0,
                peak,
                diode,
            },
            winding_ohm: c.winding_ohm,
            reservoir_f: c.reservoir_uf * 1e-6,
            choke_h: c.choke_h,
            choke_ohm: c.choke_ohm,
            filter_f: c.filter_uf * 1e-6,
        }
    }

    /// The idle mean and phase-coherent initial state come from the
    /// selected transformer voltage and the loaded rectifier, without
    /// trimming the secondary to meet an assumed B+ target.
    pub(crate) fn new(c: PpSupply, load: f64) -> (Self, f64) {
        let hz = c.mains_hz.unwrap_or(60.0);
        let mut supply = Self::physical(c, hz, load);
        let mean = supply.settle(load, hz);
        if c.mains_hz.is_none() {
            let extra = 0.01;
            let mut loaded = supply;
            let loaded_mean = loaded.settle(load + extra, hz);
            // Fit the rectifier and winding's incremental DC impedance
            // from two physical charging orbits. The choke and both caps
            // still run in the time-domain filter, with ripple suppressed.
            let additional_choke_load = extra + (loaded_mean.output - mean.output) / BLEEDER_OHM;
            supply.winding_ohm =
                ((mean.reservoir - loaded_mean.reservoir) / additional_choke_load).max(1.0);
            supply.source = Source::Average {
                dc: mean.reservoir + supply.winding_ohm * mean.choke,
            };
            supply.filter = mean;
        }
        (supply, mean.output)
    }

    fn settle(&mut self, load: f64, hz: f64) -> Filter {
        let h = 0.5 / (hz * PERIOD_STEPS as f64);
        let periods = (2.0 * hz).ceil() as usize;
        for _ in 0..periods - 1 {
            self.cycle(load, h);
        }
        self.cycle(load, h)
    }

    fn cycle(&mut self, load: f64, h: f64) -> Filter {
        let mut sum = Filter {
            reservoir: 0.0,
            choke: 0.0,
            output: 0.0,
        };
        for _ in 0..PERIOD_STEPS {
            self.advance(load, h, h);
            let Filter {
                reservoir,
                choke,
                output,
            } = self.filter;
            sum.reservoir += reservoir;
            sum.choke += choke;
            sum.output += output;
        }
        let n = PERIOD_STEPS as f64;
        Filter {
            reservoir: sum.reservoir / n,
            choke: sum.choke / n,
            output: sum.output / n,
        }
    }

    pub(crate) fn mains_hz(&self) -> Option<f64> {
        match self.source {
            Source::Mains { hz, .. } => Some(hz),
            Source::Average { .. } => None,
        }
    }

    #[cfg(test)]
    pub(in crate::harmonics::circuit) fn history_bits(&self) -> ([u64; 3], Option<u64>) {
        let Filter {
            reservoir,
            choke,
            output,
        } = self.filter;
        let phase = match self.source {
            Source::Mains { phase, .. } => Some(phase.to_bits()),
            Source::Average { .. } => None,
        };
        ([reservoir, choke, output].map(f64::to_bits), phase)
    }

    pub(crate) fn rail(&self) -> f64 {
        self.filter.output
    }

    #[inline]
    pub(crate) fn advance(&mut self, load: f64, h: f64, elapsed: f64) {
        let (open_voltage, diode) = match &mut self.source {
            Source::Mains {
                hz,
                phase,
                peak,
                diode,
            } => {
                *phase = (*phase + TAU * *hz * elapsed).rem_euclid(PI);
                (*peak * phase.sin(), Some(*diode))
            }
            Source::Average { dc } => (*dc, None),
        };
        // Backward-Euler companion equations. Eliminate the two capacitor
        // voltages and choke current to find the resistance seen by the
        // rectifier, then correct the choke and voltages for its current.
        let a = h / self.reservoir_f;
        let b = h / self.filter_f;
        let l = h / self.choke_h;
        let bleed = (1.0 + b / BLEEDER_OHM).recip();
        let gain = (1.0 + l * (self.choke_ohm + a + b * bleed)).recip();
        let output_no_choke = bleed * (self.filter.output - b * load);
        let choke = gain * (self.filter.choke + l * (self.filter.reservoir - output_no_choke));
        let rectifier_to_choke = gain * l * a;
        let reservoir_open = self.filter.reservoir - a * choke;
        let series = self.winding_ohm + a * (1.0 - rectifier_to_choke);
        let excess = open_voltage - reservoir_open;
        let rectified = match diode {
            None => (excess / series).max(0.0),
            Some(Rectifier::Silicon) => ((excess - 0.7) / (series + 1.0)).max(0.0),
            Some(Rectifier::Tube) if excess > 0.0 => {
                // V_excess = V_d + Z * I_d(V_d). The convex law converges
                // from V_excess without stepping through the diode knee.
                let mut voltage = excess;
                for _ in 0..5 {
                    let (i, g) = Rectifier::Tube.current(voltage);
                    voltage -= (voltage + series * i - excess) / (1.0 + series * g);
                }
                (excess - voltage) / series
            }
            Some(Rectifier::Tube) => 0.0,
        };
        let choke = choke + rectifier_to_choke * rectified;
        self.filter = Filter {
            reservoir: self.filter.reservoir + a * (rectified - choke),
            choke,
            output: (output_no_choke + b * bleed * choke).max(0.0),
        };
    }
}

/// Find the 63.2% crossing of a B+ load or release step, using whole
/// rectified periods so the envelope fit does not treat hum as sag.
pub(super) fn envelope_ms(supply: Supply, hz: f64, load: f64, initial: f64, target: f64) -> f64 {
    let mut supply = supply;
    let span = target - initial;
    if span.abs() < 1e-8 {
        return 1.0;
    }
    let period_s = 0.5 / hz;
    let h = period_s / PERIOD_STEPS as f64;
    let crossing = 1.0 - (-1.0_f64).exp();
    let mut previous = 0.0;
    for period in 0..(20.0 * hz).floor() as usize {
        let progress = (supply.cycle(load, h).output - initial) / span;
        if progress >= crossing {
            let fraction = (crossing - previous) / (progress - previous);
            // Each cycle average sits halfway through its time window.
            return ((period as f64 + fraction - 0.5) * period_s * 1000.0).max(0.1);
        }
        previous = progress;
    }
    10_000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use audivane_protocol::circuit::{PP_SILICON_SUPPLY, PP_TUBE_SUPPLY};

    #[test]
    fn real_filter_reduces_ripple_and_responds_to_load() {
        let hz = 60.0;
        let h = 1.0 / (2.0 * hz * PERIOD_STEPS as f64);
        for c in [PP_SILICON_SUPPLY, PP_TUBE_SUPPLY] {
            let c = PpSupply {
                mains_hz: Some(hz),
                ..c
            };
            let (idle, volts) = Supply::new(c, 0.085);
            let mut supply = idle;
            let mut ac = [(f64::INFINITY, f64::NEG_INFINITY); 2];
            for _ in 0..PERIOD_STEPS {
                supply.advance(0.085, h, h);
                for ((min, max), value) in
                    ac.iter_mut().zip([supply.filter.reservoir, supply.rail()])
                {
                    *min = min.min(value);
                    *max = max.max(value);
                }
            }
            let [(rmin, rmax), (omin, omax)] = ac;
            assert!(volts < c.secondary_v_rms * SQRT_2 && (340.0..430.0).contains(&volts));
            assert!(omax > omin && omax - omin < 0.25 * (rmax - rmin));
            let (louder, loaded) = Supply::new(c, 0.15);
            assert!(loaded < volts - 10.0);
            assert!(envelope_ms(idle, hz, 0.15, volts, loaded) > 5.0);
            assert!(envelope_ms(louder, hz, 0.085, loaded, volts) > 5.0);
        }
    }
}

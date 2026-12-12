//! A bridge, reservoir, series resistance and filter capacitor for one rail.

use super::mosfet::diode;
use audivane_protocol::circuit::FollowerSupply;

pub(super) const R_AVG: f64 = 0.4;
pub(super) const BLEEDER: f64 = 1000.0;

#[derive(Clone, Copy, Debug)]
struct State {
    reservoir: f64,
    output: f64,
    rectifier: f64,
    draw: f64,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Rail {
    state: State,
    idle: State,
    rectified: bool,
    input_r: f64,
    filter_g: f64,
    c1: f64,
    c2: f64,
    output_scale: f64,
    output_coupling: f64,
    reservoir_scale: f64,
}

impl Rail {
    pub(super) fn new(supply: FollowerSupply, rate: f64, voltage: f64, draw: f64) -> Self {
        let rectified = supply.mains_hz.is_some();
        let input_r = if rectified {
            supply.winding_ohm.max(0.01)
        } else {
            R_AVG
        };
        let filter_r = supply.series_ohm.max(0.01);
        let filter_g = filter_r.recip();
        let dt = 0.5 / rate;
        let c1 = dt / (supply.reservoir_uf * 1e-6);
        let c2 = dt / (supply.filter_uf * 1e-6);
        let output_scale = (1.0 + c2 * (filter_g + BLEEDER.recip())).recip();
        let output_coupling = output_scale * c2 * filter_g;
        let reservoir_scale = (1.0 + c1 * filter_g * (1.0 - output_coupling)).recip();
        let current = draw + voltage / BLEEDER;
        let idle = State {
            reservoir: voltage + filter_r * current,
            output: voltage,
            rectifier: current,
            draw,
        };
        Self {
            state: idle,
            idle,
            rectified,
            input_r,
            filter_g,
            c1,
            c2,
            output_scale,
            output_coupling,
            reservoir_scale,
        }
    }

    #[cfg(test)]
    pub(super) fn history_bits(&self) -> [u64; 4] {
        let State {
            reservoir,
            output,
            rectifier,
            draw,
        } = self.state;
        [reservoir, output, rectifier, draw].map(f64::to_bits)
    }

    pub(super) fn voltage(&self) -> f64 {
        self.state.output
    }

    /// Advance the two capacitor companions on the chassis solver clock.
    #[inline]
    pub(super) fn advance(&mut self, source: f64, source_peak: f64, draw: f64) {
        let past = self.state;
        let draw = if draw.is_finite() { draw } else { past.draw };
        let lead = (past.reservoir - past.output) * self.filter_g;
        let r_hist = past.reservoir + self.c1 * (past.rectifier - lead);
        let o_hist = past.output + self.c2 * (lead - past.output / BLEEDER - past.draw - draw);

        // Eliminate the series R and both capacitor companions. The
        // rectifier sees a single positive Thevenin impedance.
        let output_open = self.output_scale * o_hist;
        let open_v = self.reservoir_scale * (r_hist + self.c1 * self.filter_g * output_open);
        let z_cap = self.reservoir_scale * self.c1;
        let open = source - open_v;
        let impedance = self.input_r + z_cap;
        let current = if self.rectified {
            if open < 0.0 {
                0.0
            } else {
                let mut low = 0.0;
                let mut high = diode(open, 0.75, 0.01).0;
                let mut current = past.rectifier.clamp(low, high);
                for _ in 0..16 {
                    let (target, slope) = diode(open - impedance * current, 0.75, 0.01);
                    let error = current - target;
                    if error.abs() <= 1e-10 {
                        break;
                    }
                    if error > 0.0 {
                        high = current;
                    } else {
                        low = current;
                    }
                    let next = current - error / (1.0 + impedance * slope);
                    current = if low < next && next < high {
                        next
                    } else {
                        (low + high) * 0.5
                    };
                }
                current
            }
        } else {
            open / impedance
        };
        let reservoir = open_v + z_cap * current;
        let output = output_open + self.output_coupling * reservoir;
        let max_v = 2.0 * source_peak + self.idle.output;
        self.state =
            if reservoir.is_finite() && current.is_finite() && (0.0..=max_v).contains(&output) {
                State {
                    reservoir,
                    output,
                    rectifier: current,
                    draw,
                }
            } else {
                self.idle
            };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audivane_protocol::circuit::MOSFET_FOLLOWER_REFERENCE;

    #[test]
    fn averaged_rail_reaches_the_resistive_dc_drop() {
        let supply = FollowerSupply {
            regulated: false,
            mains_hz: None,
            ..MOSFET_FOLLOWER_REFERENCE.supply
        };
        let r = R_AVG + supply.series_ohm.max(0.01);
        let nominal = 20.0;
        let nominal_draw = 4.0;
        let source = nominal + r * (nominal_draw + nominal / BLEEDER);
        let mut rail = Rail::new(supply, 48_000.0, nominal, nominal_draw);
        rail.advance(source, source, nominal_draw);
        assert!((rail.voltage() - nominal).abs() < 1e-12);
        let loaded_draw = nominal_draw + 1.0;
        let want = (source - r * loaded_draw) / (1.0 + r / BLEEDER);
        for _ in 0..48_000 {
            rail.advance(source, source, loaded_draw);
        }
        assert!((rail.voltage() - want).abs() < 1e-8);
    }
}

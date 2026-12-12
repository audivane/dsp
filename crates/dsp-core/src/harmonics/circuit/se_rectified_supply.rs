//! Trapezoidal B+ supply for the connected SET layers. The audio path uses
//! the previous filter-capacitor voltage. Its signed driver feed and power
//! plate currents then load this step of the supply.

use super::{devices::Rectifier, solver::dk::Dk};
use audivane_protocol::circuit::{CircuitSupply, SupplyFilter, SupplyKind};

pub(super) const BLEEDER: f64 = 220e3;
pub(super) const CHOKE_SNUBBER_F: f64 = 10e-9;

#[derive(Clone, Copy, Debug)]
pub(super) struct RailState {
    reservoir: f64,
    choke: f64,
    pub(super) b_plus: f64,
    rectifier: f64,
    draw: f64,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Rail {
    pub(super) state: RailState,
    idle: RailState,
    rectifier: Rectifier,
    resistance: f64,
    c1: f64,
    c2: f64,
    l: f64,
    source_z: f64,
    winding_r: f64,
    choke_gain: f64,
    output_gain: f64,
}

impl Rail {
    pub(super) fn new(s: CircuitSupply, rate: f64, b_plus: f64, draw: f64) -> Self {
        let step = 0.5 / rate;
        let c1 = step
            / match s.filter {
                SupplyFilter::CapacitorInput => s.reservoir_uf * 1e-6,
                SupplyFilter::ChokeInput => CHOKE_SNUBBER_F,
            };
        let c2 = step / (s.filter_uf * 1e-6);
        let output_gain = 1.0 / (1.0 + c2 / BLEEDER);
        let l = step / s.choke_h;
        let resistance = s.choke_ohm.max(0.1);
        let choke_gain = 1.0 / (1.0 + l * (resistance + c1 + c2 * output_gain));
        let choke = draw + b_plus / BLEEDER;
        let idle = RailState {
            reservoir: b_plus + resistance * choke,
            choke,
            b_plus,
            rectifier: choke,
            draw,
        };
        let winding_r = s.winding_ohm.max(0.1);
        Self {
            state: idle,
            idle,
            rectifier: if s.kind == SupplyKind::TubeRectifier {
                Rectifier::Tube
            } else {
                Rectifier::Silicon
            },
            resistance,
            c1,
            c2,
            l,
            source_z: winding_r + c1 * (1.0 - choke_gain * l * c1),
            winding_r,
            choke_gain,
            output_gain,
        }
    }

    /// Reuse the last accepted load if the audio solve holds or skips.
    #[inline]
    pub(super) fn tick(&mut self, source: f64, source_peak: f64, draw: Option<f64>) {
        let prev = self.state;
        let draw = draw.filter(|i| i.is_finite()).unwrap_or(prev.draw);
        let reservoir = prev.reservoir + self.c1 * (prev.rectifier - prev.choke);
        let output = self.output_gain
            * (prev.b_plus + self.c2 * (prev.choke - prev.draw - prev.b_plus / BLEEDER - draw));
        let choke = self.choke_gain
            * (prev.choke
                + self.l
                    * (prev.reservoir - prev.b_plus - self.resistance * prev.choke + reservoir
                        - output));
        let open = source - (reservoir - self.c1 * choke);

        // Eliminate the linear companions. The rectifier then sees a
        // positive Thevenin impedance, with one monotone current root.
        let rectifier = if open <= -16.0 {
            // Even the soft tube knee is below 2e-25 A here.
            0.0
        } else {
            let mut low = 0.0;
            let mut high = self.rectifier.current(open).0;
            let mut current = prev.rectifier.clamp(low, high);
            for _ in 0..18 {
                let (target, slope) = self.rectifier.current(open - self.source_z * current);
                let error = current - target;
                if error.abs() <= 1e-11 {
                    break;
                }
                if error > 0.0 {
                    high = current;
                } else {
                    low = current;
                }
                let next = current - error / (1.0 + self.source_z * slope);
                current = if low < next && next < high {
                    next
                } else {
                    (low + high) * 0.5
                };
            }
            current
        };
        let choke = choke + self.choke_gain * self.l * self.c1 * rectifier;
        let reservoir = reservoir + self.c1 * (rectifier - choke);
        let b_plus = output + self.output_gain * self.c2 * choke;

        self.set_state(
            RailState {
                reservoir,
                choke,
                b_plus,
                rectifier,
                draw,
            },
            source_peak,
        );
    }

    /// Step the three embedded DK supply companions with the load current
    /// from their last accepted point. The signal companions stay put.
    pub(super) fn advance_coupled(&mut self, dk: &mut Dk, port: usize, source: f64, peak: f64) {
        let [(reservoir, reservoir_i), (_, choke), (b_plus, filter_i)] =
            dk.rectified_supply_histories();
        self.state = RailState {
            reservoir,
            choke,
            b_plus,
            rectifier: reservoir_i + choke,
            draw: choke - b_plus / BLEEDER - filter_i,
        };
        self.tick(source, peak, None);
        let p = self.state;
        dk.set_rectified_supply_histories(
            [
                (p.reservoir, p.rectifier - p.choke),
                (p.reservoir - p.b_plus - self.resistance * p.choke, p.choke),
                (p.b_plus, p.choke - p.draw - p.b_plus / BLEEDER),
            ],
            port,
            source - self.winding_r * p.rectifier - p.reservoir,
        );
    }

    pub(super) fn set_state(&mut self, state: RailState, source_peak: f64) {
        // Allow LC overshoot above idle and bound the main voltage in both
        // directions. Restore all companions together when out of range.
        let ceiling = 2.0 * source_peak + self.idle.b_plus;
        self.state = if (0.0..=ceiling).contains(&state.b_plus)
            && state.reservoir.is_finite()
            && state.choke.is_finite()
            && state.rectifier.is_finite()
            && state.draw.is_finite()
        {
            state
        } else {
            self.idle
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harmonics::circuit::{
        devices::{MAXOFF, Nonlinear},
        solver::dk::{Integrator, MAXK, Netlist, StepCtx},
    };
    use audivane_protocol::circuit::SE_TRIODE_REFERENCE;

    struct RectifierPort;

    impl Nonlinear for RectifierPort {
        fn eval(
            &self,
            _: StepCtx,
            v: &[f64],
            i: &mut [f64],
            jd: &mut [f64; MAXK],
            _: &mut [f64; MAXOFF],
        ) {
            (i[0], jd[0]) = Rectifier::Tube.current(v[0]);
        }

        fn commit(&mut self, _: StepCtx, _: &[f64], _: &[f64]) {}
    }

    #[test]
    fn a_missed_audio_sample_steps_the_embedded_supply_at_its_last_draw() {
        let supply = CircuitSupply {
            kind: SupplyKind::TubeRectifier,
            filter: SupplyFilter::CapacitorInput,
            ..SE_TRIODE_REFERENCE.supply
        };
        let mut net = Netlist::default();
        let source = net.node();
        let anode = net.node();
        let reservoir = net.node();
        let choke = net.node();
        let filter = net.node();
        net.vsrc(source, 0);
        net.r(source, anode, supply.winding_ohm.max(0.1));
        net.c(reservoir, 0, supply.reservoir_uf * 1e-6);
        net.l(reservoir, choke, supply.choke_h);
        net.r(choke, filter, supply.choke_ohm.max(0.1));
        net.c(filter, 0, supply.filter_uf * 1e-6);
        net.r(filter, 0, BLEEDER);
        net.isrc(filter, 0);
        let port = net.port(anode, reservoir);
        let rate = 96_000.0_f64;
        let mut full = Dk::new(&net, rate.recip(), Integrator::Trapezoidal).unwrap();
        for sample in 1..=6_000 {
            let source = 340.0 * (sample as f64 / 500.0).min(1.0);
            let draw = 0.073 * ((sample as f64 - 500.0) / 500.0).clamp(0.0, 1.0);
            assert!(
                full.solve(&[source, draw], &mut RectifierPort, &mut [], 60)
                    .1
            );
        }
        assert!(full.rectified_supply_histories()[2].0 > 100.0);

        let mut missed = full.clone();
        let before = missed.rectified_supply_histories();
        let mut rail = Rail::new(supply, rate, 315.0, 0.06);
        rail.advance_coupled(&mut missed, port, 338.0, 340.0);
        assert!(
            full.solve(&[338.0, 0.073], &mut RectifierPort, &mut [], 60)
                .1
        );

        for ((next, want), prev) in missed
            .rectified_supply_histories()
            .into_iter()
            .zip(full.rectified_supply_histories())
            .zip(before)
        {
            assert_ne!(next, prev);
            assert!((next.0 - want.0).abs() < 1e-6, "{next:?} vs {want:?}");
            assert!((next.1 - want.1).abs() < 1e-6, "{next:?} vs {want:?}");
        }
    }
}

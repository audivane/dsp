//! Sealed 26 mm radiator. The rear chamber adds a linear spring in parallel
//! with the suspension. The crossover capacitor carries the coil current.
use super::{COPPER, Coefficients, PI, PRESSURE, Sample, Speaker, TWEETER_OHM};

const AREA: f64 = PI * 0.013 * 0.013;
const MASS: f64 = 0.00018;
const DAMPING: f64 = 0.5;
const SUSPENSION: f64 = 4500.0;
const CHAMBER: f64 = 1500.0;
const BL: f64 = 3.2;
const RE: f64 = 6.4;
const LE: f64 = 0.00005;
const X_SCALE: f64 = 0.0005;
const HEAT_CAPACITY: f64 = 0.5;
const COOLING_TIME: f64 = 1.5;

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub(super) struct State {
    pub(super) cap_v: f64,
    flux: f64,
    back_emf: f64,
    velocity: f64,
    acceleration: f64,
}

#[derive(Clone)]
pub(super) struct Physical {
    cap_step: f64,
    cooling: f64,
}

fn coefficients(x: f64, scales: [f64; 5]) -> Coefficients {
    let [motor, spring, inductance, _, _] = scales;
    let z = x / X_SCALE;
    let g = 1.0 / (1.0 + z * z);
    Coefficients {
        bl: BL * (1.0 + motor * (0.03 - 0.24 * z) * z * g),
        k: CHAMBER + SUSPENSION * (1.0 + spring * (0.12 + 0.9 * z) * z * g),
        l: LE * (1.0 - 0.18 * inductance * z * g),
        dl_dx: -0.18 * inductance * LE / X_SCALE * (1.0 - z * z) * g * g,
    }
}

impl Physical {
    pub(super) fn new(h: f64, omega: f64) -> Self {
        Self {
            cap_step: h * TWEETER_OHM * omega,
            cooling: -(-2.0 * h / COOLING_TIME).exp_m1(),
        }
    }

    pub(super) fn trial(&self, speaker: &Speaker, next: &mut Sample) -> Result<(), String> {
        let h = speaker.h;
        let last = &speaker.last;
        let s = &last.tw;
        let i0 = last.tw_current_a;
        let r = RE * (1.0 + COPPER * last.tw_temp_c);
        // Eliminate Vc1 = Vc0 + h/C * (i0 + i1). The unknown drop
        // (h/C) i1 adds to R for this solve only, never to copper losses.
        let cap = s.cap_v + self.cap_step * i0;
        let flux = s.flux + h * ((last.volts - s.cap_v) - s.back_emf - r * i0 + (next.volts - cap));
        let x0 = last.tw_excursion_m + h * s.velocity;
        let momentum = MASS * (s.velocity + h * s.acceleration);
        let mut x = x0 + h * (s.velocity + 2.0 * h * s.acceleration);
        for _ in 0..24 {
            let c = coefficients(x, speaker.scales);
            let inv_mech = 1.0 / (MASS + h * DAMPING + h * h * c.k);
            let v0 = (momentum - h * c.k * x0) * inv_mech;
            let (i, v) = c.current_velocity(h, flux, r + self.cap_step, v0, inv_mech)?;
            let x1 = x0 + h * v;
            if (x1 - x).abs() <= 1e-13 * X_SCALE {
                let acceleration = (c.force(i, x1) - DAMPING * v) / MASS;
                let power = speaker.scales[4] * r * 0.5 * (i0 * i0 + i * i);
                let temp = last.tw_temp_c
                    + self.cooling * (power * COOLING_TIME / HEAT_CAPACITY - last.tw_temp_c);
                let cap_v = cap + self.cap_step * i;
                let flux = c.l * i;
                let back_emf = c.bl * v;
                if ![i, x1, v, acceleration, temp, cap_v, flux, back_emf]
                    .into_iter()
                    .all(f64::is_finite)
                {
                    return Err("nonfinite tweeter endpoint".into());
                }
                next.tw = State {
                    cap_v,
                    flux,
                    back_emf,
                    velocity: v,
                    acceleration,
                };
                next.tw_current_a = i;
                next.tw_excursion_m = x1;
                next.tw_temp_c = temp;
                next.tweeter_pa = PRESSURE * AREA * acceleration;
                return Ok(());
            }
            x = x1;
        }
        Err("tweeter endpoint did not converge".into())
    }
}
